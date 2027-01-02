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

use crate::cli::{Command, ModelsCmd, ProcessorCmd, UpdateCmd};
use crate::ocr_target::{Role, preference, role};

/// Sets the settings the user has not set, for a `command` that may open a backend pack on
/// a GPU ([`may_use_a_gpu`]).
///
/// # Safety
/// Only from `main`, while the process has one thread.
pub unsafe fn set_defaults(command: Option<&Command>, config: Option<&Path>) {
    let config = crate::cfgfile::resolve(config);
    let role = |flag| role(&config, flag);
    if command.is_some_and(|c| may_use_a_gpu(c, role, |r| preference(r, &config))) {
        // SAFETY: the caller's promise.
        unsafe { bunko_engines::torch::abi::set_gpu_env_defaults() };
    }
}

/// Whether `command` may open a backend pack on a GPU. Not where the owner chose the CPU,
/// by the `preference` the command itself goes by: that of its `role` (`--processor` given
/// or not), or what a worker was started with.
fn may_use_a_gpu(
    command: &Command,
    role: impl Fn(bool) -> Role,
    preference: impl Fn(Role) -> String,
) -> bool {
    let backend = match command {
        // With settings it cannot read, or a configuration, it says so and ends.
        Command::OcrWorker(args) => match (&args.settings, &args.ocr) {
            (Some(json), _) => serde_json::from_str::<crate::local_ocr::WorkerSettings>(json)
                .map(|s| s.backend(|| preference(Role::Processor)))
                .unwrap_or_default(),
            (None, Some(ocr)) => ocr.clone(),
            (None, None) => preference(Role::Library),
        },
        Command::Processor(ProcessorCmd::Serve { .. } | ProcessorCmd::Setup(_)) => {
            preference(Role::Processor)
        }
        Command::Doctor { processor } => preference(role(*processor)),
        Command::Models(ModelsCmd::List { target } | ModelsCmd::Download { target, .. }) => {
            preference(role(target.processor))
        }
        // They open the pack they install, whatever the owner chose, to see it work.
        Command::InstallOcr(_) | Command::Update(UpdateCmd::Prefetch { .. }) => String::new(),
        _ => return false,
    };
    bunko_engines::Backend::parse(&backend) != bunko_engines::Backend::Cpu
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    #[test]
    fn only_a_command_that_runs_ocr_on_a_gpu_sets_them() {
        // On a machine with a library and a processor, each with its preference.
        let ask = |args: &[&str], library: &str, processor: &str| {
            let cli = Cli::parse_from(["mokuro-bunko"].iter().chain(args));
            let role = |flag| crate::ocr_target::decide(flag, true, true);
            may_use_a_gpu(&cli.command.unwrap(), role, |r| match r {
                Role::Library => library.to_string(),
                Role::Processor => processor.to_string(),
            })
        };
        let worker =
            |settings: &'static str| ["ocr-worker", "--results", "r", "--settings", settings];
        // Each goes by its own preference only.
        let librarys = [
            &["doctor"][..],
            &["models", "list"],
            &["models", "download"],
            &["ocr-worker", "--results", "r"],
        ];
        let processors = [
            &["processor", "serve", "--config", "p.yaml"][..],
            &["doctor", "--processor"],
            &["models", "list", "--processor"],
            &["models", "download", "--processor"],
            &worker(r#"{"storage":"s","backend":"","jobs":1}"#),
        ];
        for args in librarys {
            assert!(ask(args, "auto", "cpu"), "{args:?}");
            assert!(ask(args, "rocm", "cpu"), "{args:?}");
            assert!(!ask(args, "cpu", "auto"), "{args:?}");
        }
        for args in processors {
            assert!(ask(args, "cpu", "auto"), "{args:?}");
            assert!(ask(args, "cpu", "rocm"), "{args:?}");
            assert!(!ask(args, "auto", "cpu"), "{args:?}");
        }
        // What a worker was started with goes before both; an installation has to see its
        // pack work.
        for args in [
            &worker(r#"{"storage":"s","backend":"auto","jobs":1}"#)[..],
            &["ocr-worker", "--results", "r", "--ocr", "auto"],
            &["install-ocr"],
        ] {
            assert!(ask(args, "cpu", "cpu"), "{args:?}");
        }
        // The other commands open no pack.
        for args in [
            &worker(r#"{"storage":"s","backend":"cpu","jobs":1}"#)[..],
            &["serve"],
            &["admin", "list-users"],
            &["update", "check"],
            &["models", "verify", "--processor"],
            &["processor", "status", "--config", "p.yaml"],
        ] {
            assert!(!ask(args, "auto", "auto"), "{args:?}");
        }
    }
}
