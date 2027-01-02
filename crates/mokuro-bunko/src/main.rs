//! `mokuro-bunko` — the command-line entry point: one binary for the server, its admin
//! tools and (full build) the OCR processor. See `cli.rs` for the command tree.

mod autoupdate;
mod cfgfile;
mod cli;
mod cmd;
mod control;
#[cfg(feature = "ocr")]
mod gpu_env;
mod gui;
#[cfg(feature = "ocr")]
mod hwdetect;
mod local_ocr;
mod logging;
mod machine;
mod memory;
mod no_args;
#[cfg(feature = "ocr")]
mod ocr_install;
#[cfg(feature = "ocr")]
mod ocr_probe;
#[cfg(feature = "ocr")]
mod ocr_target;
mod out;
#[cfg(feature = "ocr")]
mod pack_removal;
mod prompt;
mod serve;
mod server_machine;

use clap::{CommandFactory, Parser};
use cli::{Cli, Command};
use out::Fail;

/// mimalloc, counting what each thread allocates (memory.rs).
#[global_allocator]
static GLOBAL: memory::Allocator = memory::Allocator;

/// `full` (local OCR linked in) or `lite` (server only).
/// The release flavor this binary updates to (the `artifacts[target][flavor]` key).
pub const FLAVOR: &str = if cfg!(feature = "cuda") {
    "full-cuda"
} else if cfg!(feature = "ocr") {
    "full"
} else {
    "lite"
};

/// The licence classes of the models this binary runs itself: the permissive one, and
/// those of its `gpl-models` and `nc-models` features (a lite build runs none itself;
/// its processors say what they run).
pub fn license_classes() -> Vec<bunko_core::engines::LicenseClass> {
    use bunko_core::engines::LicenseClass;
    let mut out = vec![LicenseClass::Permissive];
    if cfg!(feature = "gpl-models") {
        out.push(LicenseClass::Gpl);
    }
    if cfg!(feature = "nc-models") {
        out.push(LicenseClass::NonCommercial);
    }
    out
}

/// The flavor the updater looks up (`artifacts[target][flavor]`, `docker[flavor]`).
/// `MOKURO_UPDATE_FLAVOR` overrides it (a container that should be told to pull another
/// tag, e.g. `full-cuda` for `:<ver>-cuda`; the release images no longer set it: `-cuda`
/// is a tag of the full image).
pub fn update_flavor() -> &'static str {
    static F: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    F.get_or_init(|| match std::env::var("MOKURO_UPDATE_FLAVOR") {
        Ok(v) if !v.trim().is_empty() => Box::leak(v.trim().to_string().into_boxed_str()),
        _ => FLAVOR,
    })
}

/// Where the libraries this program unpacks to run are kept (bunko-ocr's
/// `runtime/library.rs`; Windows).
const RUNTIME_CACHE_ENV: &str = "MOKURO_RUNTIME_CACHE";

/// The [`RUNTIME_CACHE_ENV`] of a Windows portable copy, whose data folder is `data`,
/// however it was started: the desktop app, a command, `run.bat`. The processes it starts
/// inherit it. The owner's own choice (`set`) stays. None too when nothing can be written
/// there (a copy unpacked by an administrator, a read-only share): the libraries then go
/// where an installed copy keeps them.
fn portable_runtime_cache(
    data: Option<std::path::PathBuf>,
    set: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    match set.filter(|v| !v.is_empty()) {
        Some(_) => None,
        None => data.map(|d| d.join("runtime")).filter(|d| can_write(d)),
    }
}

/// Whether a new file can be written in `dir`, which is made when missing.
fn can_write(dir: &std::path::Path) -> bool {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let probe = dir.join(format!(".write-test.{}.{nanos}", std::process::id()));
    let written = std::fs::create_dir_all(dir).is_ok()
        && std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .is_ok();
    if written {
        let _ = std::fs::remove_file(&probe);
    }
    written
}

fn main() {
    // MOKURO_ADMIN_PASSWORD leaves the environment before anything is started, so no
    // child (a processor, the OCR worker, a tunnel, a restart) inherits it; the setup
    // keeps its value.
    // SAFETY: the first thing `main` does: one thread, nothing reads the environment.
    unsafe { bunko_server::accounts::take_admin_password_env() };
    if let Some(dir) = portable_runtime_cache(
        // Only the full build has libraries to unpack.
        bunko_core::storage::portable_data_dir().filter(|_| cfg!(feature = "ocr")),
        std::env::var_os(RUNTIME_CACHE_ENV),
    ) {
        // SAFETY: as above.
        unsafe { std::env::set_var(RUNTIME_CACHE_ENV, dir) };
    }
    // Old macOS versions pass -psn_… to apps the Finder starts.
    let args: Vec<std::ffi::OsString> = std::env::args_os()
        .enumerate()
        .filter(|(i, a)| *i == 0 || !a.to_string_lossy().starts_with("-psn_"))
        .map(|(_, a)| a)
        .collect();
    let mut both: Option<std::process::Child> = None;
    let cli = if args.len() == 1 {
        match no_args::start() {
            no_args::Start::Run(argv) => Cli::parse_from(argv),
            no_args::Start::Both(processor) => {
                // A library and a processor here, headless: the processor runs as a child
                // (stopped with this process), the library server in this one.
                both = no_args::spawn_processor(&processor);
                Cli::parse_from(["mokuro-bunko", "serve"])
            }
            no_args::Start::Message => {
                println!("{}", no_args::NOTHING_SET_UP);
                return;
            }
        }
    } else {
        Cli::parse_from(args)
    };
    // `serve` turns transparent huge pages off for itself (memory.rs), a setting that
    // survives fork and exec, and marks its children so. Every other command of this
    // binary that carries the mark (the server's OCR worker, `install-ocr --probe`,
    // `update prefetch`) turns them back on before anything else; a parent's own choice
    // passes through. A self-update re-runs `serve`, which turns them off again. Still
    // one thread here, as setting the environment needs.
    if matches!(cli.command, Some(Command::Serve(_))) {
        memory::mark_children_for_thp();
    } else {
        memory::restore_thp_if_serve_turned_it_off();
    }
    if cli.version {
        println!("mokuro-bunko, version {}", bunko_core::VERSION);
        println!("flavor: {FLAVOR}, target: {}", bunko_update::TARGET);
        return;
    }
    // SAFETY: still one thread, and no OCR library has started.
    #[cfg(feature = "ocr")]
    unsafe {
        gpu_env::set_defaults(cli.command.as_ref(), cli.config.as_deref())
    };
    let result = run(cli);
    if let Some(mut child) = both {
        let _ = child.kill();
        let _ = child.wait();
    }
    let code = match result {
        Ok(()) => 0,
        Err(Fail::Exit(code)) => code,
        Err(Fail::Error(msg)) => {
            out::say_err(format_args!("Error: {msg}"));
            1
        }
    };
    // `process::exit` skips this executable's C exit handlers on Windows (ExitProcess):
    // tear the Vulkan pack's runtimes down here, while the driver is still loaded.
    #[cfg(feature = "ocr")]
    bunko_engines::vulkan::shutdown();
    std::process::exit(code);
}

fn run(cli: Cli) -> out::CmdResult {
    let Some(command) = cli.command else {
        // click's `invoke_without_command`: show the help, exit 0.
        let _ = Cli::command().print_help();
        println!();
        return Ok(());
    };
    let ctx = cmd::Ctx {
        config_path: cfgfile::resolve(cli.config.as_deref()),
        verbose: cli.verbose,
        cli_config: cli.config,
    };
    match command {
        Command::Serve(args) => cmd::serve::run(&ctx, args),
        Command::Setup { skip_if_exists } => cmd::setup::run(&ctx, skip_if_exists),
        Command::Doctor { processor } => cmd::doctor::run(&ctx, processor),
        Command::Admin(c) => cmd::admin::run(&ctx, c),
        Command::Config(c) => cmd::config::run(&ctx, c),
        Command::Ssl(c) => cmd::ssl::run(&ctx, c),
        Command::Tunnel(c) => cmd::tunnel::run(&ctx, c),
        Command::Dyndns(c) => cmd::dyndns::run(&ctx, c),
        Command::Library(c) => cmd::library::run(&ctx, c),
        Command::Update(c) => cmd::update::run(&ctx, c),
        #[cfg(feature = "ocr")]
        Command::Models(c) => cmd::models::run(&ctx, c),
        Command::InstallOcr(args) => cmd::install_ocr::run(&ctx, args),
        #[cfg(feature = "ocr")]
        Command::Processor(c) => cmd::processor::run(&ctx, c),
        Command::Healthcheck { url } => cmd::healthcheck::run(&ctx, url),
        Command::Gui(args) => cmd::gui::run(&ctx, args),
        #[cfg(feature = "tray")]
        Command::Tray(args) => cmd::tray::run(&ctx, args),
        #[cfg(feature = "testing")]
        Command::ProcessorFake(args) => cmd::processor_fake::run(&ctx, args),
        #[cfg(feature = "ocr")]
        Command::OcrWorker(args) => cmd::ocr_worker::run(&ctx, args),
    }
}

/// This is the GUI-subsystem build (Windows `mokuro-bunko.exe`: no console window).
pub fn windows_gui_subsystem() -> bool {
    #[cfg(windows)]
    {
        // SAFETY: the module handle of this executable stays valid while it runs; the
        // reads stay inside its mapped PE headers (DOS header e_lfanew, then the
        // optional header's Subsystem field at offset 68, the same in PE32 and PE32+).
        unsafe {
            let base = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null())
                as *const u8;
            if base.is_null() {
                return false;
            }
            let e_lfanew = std::ptr::read_unaligned(base.add(0x3c) as *const u32) as usize;
            let subsystem =
                std::ptr::read_unaligned(base.add(e_lfanew + 4 + 20 + 68) as *const u16);
            subsystem == bunko_update::layout::PE_SUBSYSTEM_GUI
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A portable copy keeps the unpacked libraries in its own folder however it is
    /// started, unless the owner says where; any other copy says nothing.
    #[test]
    fn a_portable_copy_has_its_own_library_cache() {
        let copy = tempfile::tempdir().unwrap();
        let data = || Some(copy.path().join("data"));
        assert_eq!(portable_runtime_cache(data(), Some("mine".into())), None);
        assert!(!copy.path().join("data").exists(), "nothing is tried then");
        let runtime = copy.path().join("data").join("runtime");
        for set in [None, Some("".into())] {
            assert_eq!(portable_runtime_cache(data(), set), Some(runtime.clone()));
        }
        assert_eq!(std::fs::read_dir(&runtime).unwrap().count(), 0);
        assert_eq!(portable_runtime_cache(None, None), None);
    }

    /// A portable copy whose folder takes no files leaves the choice to the library, as
    /// an installed copy does; the owner's own value is still not touched.
    #[test]
    fn a_portable_copy_that_cannot_be_written_has_no_library_cache() {
        let copy = tempfile::tempdir().unwrap();
        // No folder can be made under a file.
        let data = || Some(copy.path().join("data"));
        std::fs::write(copy.path().join("data"), "x").unwrap();
        assert_eq!(portable_runtime_cache(data(), None), None);
        assert_eq!(portable_runtime_cache(data(), Some("mine".into())), None);
        assert_eq!(
            std::fs::read_to_string(copy.path().join("data")).unwrap(),
            "x"
        );
    }
}
