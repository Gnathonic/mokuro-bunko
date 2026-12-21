//! `install-ocr`: install the OCR backend pack for this machine (TORCH-BACKEND.md,
//! PACKAGING.md §8) and fetch the models.
//!
//! 1. Pick the pack variant: what the owner's `ocr.backend` asks for on this hardware
//!    ([`crate::hwdetect::preferred`]: `cu130` for NVIDIA with driver ≥ 580, `rocm7.1`
//!    for a supported AMD GPU on Linux, else `cpu`; in a container only GPUs passed in
//!    count); `--variant` overrides (`--variant auto`: the hardware alone).
//! 2. Find it in the signed `release.json` of **this** version (`backends[target]`;
//!    this binary opens the packs of `abi::OLDEST_PACK_RELEASE` up to its own release),
//!    download the archive (resuming), check its sha256, unpack it into
//!    `<storage>/backends/.staging-*`, check every file against `pack.json`.
//! 3. Fetch the libraries `pack.json` lists as external (NVIDIA's CUDA wheels on PyPI,
//!    pinned by sha256) and take the needed files out of them.
//! 4. Swap the verified pack into `<storage>/backends/torch-<variant>-<torch>/`.
//! 5. `models download` (the configured engines' models).
//!
//! Whose storage: the library server's, or with `--processor` (automatic on a machine
//! with a processor.yaml and no library configuration) the processor's
//! ([`crate::ocr_target`]). A processor also uses a pack found in the library's storage.
//!
//! `--if-needed` (the Docker image's entrypoint runs it on every start): nothing when
//! local OCR is off, `MOKURO_OCR_AUTO_INSTALL=false`, no enabled generation needs the
//! pack (ppocr-manga never does; a text-box engine, or a row on a block detector, needs
//! the pack only on a GPU), or a pack this release opens that serves the choice is
//! there (for `cpu`, a GPU pack also serves); otherwise the steps above, then the packs
//! the new one replaces are removed.
//!
//! `--from <dir>` installs from local files instead (air-gapped hosts, tests): the pack
//! archive (or its parts), optionally `release.json` + `.sig` (then checked like a
//! download) and the wheels. The 0.5.2 options `--backend cuda|rocm|cpu|auto` map to
//! `--variant`; `--engines`/`--detector` are ignored.

use super::Ctx;
use crate::cli::InstallOcrArgs;
use crate::out::CmdResult;

/// The lock two installs into one backends directory take (a background install of
/// the server, of a processor on the same storage, a `install-ocr` by hand).
pub const LOCK_FILE: &str = ".install.lock";

#[cfg(not(feature = "ocr"))]
pub fn run(ctx: &Ctx, args: InstallOcrArgs) -> CmdResult {
    let _ = (ctx, args);
    println!(
        "This is the lite build: OCR runs on remote processors ('mokuro-bunko processor serve' on a full build)."
    );
    Ok(())
}

#[cfg(feature = "ocr")]
pub use full::*;

#[cfg(feature = "ocr")]
mod full {
    use super::*;
    use crate::hwdetect;
    use crate::out::Fail;
    use bunko_core::temp_names::{self, Attempt, BACKEND_DOWNLOAD, BACKEND_STAGING};
    use bunko_update::backend::{self as pack, BackendArtifact, PackManifest};
    use bunko_update::retry::Retry;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// `$MOKURO_BACKEND_MANIFEST`: release.json URL or path to use instead of this
    /// version's GitHub release (mirrors, tests). Its `.sig` must sit next to it.
    const MANIFEST_ENV: &str = "MOKURO_BACKEND_MANIFEST";

    /// `MOKURO_INSTALL_EVENTS=1` (set by the background installer of `serve` and
    /// `processor serve`, [`crate::ocr_install`]): progress as machine-readable lines,
    /// [`EVENT_PREFIX`] + one JSON object, besides the usual text.
    pub const EVENTS_ENV: &str = "MOKURO_INSTALL_EVENTS";
    pub const EVENT_PREFIX: &str = "@@ocr-install ";
    /// `MOKURO_INSTALL_NO_EXTRAS=1` (set by the background installer for the libtorch
    /// pack): no Vulkan pack beside it. The background installer fetches that pack on
    /// its own, so a machine never waits for it and its failure is remembered.
    pub const NO_EXTRAS_ENV: &str = "MOKURO_INSTALL_NO_EXTRAS";
    /// Left in the backends directory by an install whose models did not all download
    /// (removed when they do): `--if-needed` then fetches them even though the pack is
    /// in place, so the background installer's retry finishes the job.
    pub const MODELS_INCOMPLETE: &str = ".models-incomplete";

    /// Whether the last install into `root` left models undownloaded.
    pub fn models_incomplete(root: &Path) -> bool {
        root.join(MODELS_INCOMPLETE).exists()
    }

    /// Models to fetch although the pack is in place: the last install's failed, or a
    /// model file the wanted engines need is missing (a processor's library asked for
    /// another engine).
    pub fn models_wanted(ocr: &crate::ocr_target::OcrTarget, root: &Path) -> bool {
        models_wanted_in(
            ocr,
            root,
            &ocr.engine_config(bunko_engines::Backend::Auto).store(),
            !bunko_ocr::models::cpu_runs_packs(),
        )
    }

    /// [`models_wanted`] for `store`, once `refuse` (no backend pack runs on this CPU)
    /// is known. Nothing for a library with no generation to run (`models download` by
    /// hand still fetches PP-OCR), and nothing while downloads are off: no automatic
    /// install could fetch a file then (the store refuses it, from an install folder
    /// too), and [`MODELS_INCOMPLETE`] stays for when they are on again.
    pub(crate) fn models_wanted_in(
        ocr: &crate::ocr_target::OcrTarget,
        root: &Path,
        store: &bunko_ocr::models::ModelStore,
        refuse: bool,
    ) -> bool {
        let no_rows = ocr.role == crate::ocr_target::Role::Library
            && ocr
                .library
                .as_ref()
                .is_none_or(|c| !c.ocr.generations.iter().any(|g| g.runnable()));
        !no_rows
            && store.can_download()
            && (models_incomplete(root)
                || super::super::models::wanted_missing_in(ocr, store, refuse))
    }

    fn events_on() -> bool {
        std::env::var(EVENTS_ENV).is_ok_and(|v| v == "1")
    }

    /// One progress event for the background installer (nothing unless it asked).
    pub fn event(v: serde_json::Value) {
        if events_on() {
            use std::io::Write as _;
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{EVENT_PREFIX}{v}");
            let _ = out.flush();
        }
    }

    /// What `--if-needed` would do here.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Need {
        /// Local OCR is off: nothing to install.
        Off(String),
        /// A fitting pack is installed, or nothing enabled needs one.
        Satisfied(String),
        /// The pack of this variant is missing: local OCR has no backend.
        Install { variant: String, reason: String },
        /// The pack in use fits (`have`), and an optional pack beside it is missing:
        /// the Vulkan pack, on a machine no libtorch pack covers. OCR runs without
        /// it, so nothing that waits for a backend waits for it.
        Extra {
            variant: String,
            reason: String,
            have: String,
            /// The optional pack is this machine's only GPU route: the libtorch choice
            /// is the CPU (`ocr.backend: vulkan`, AMD or Intel on Windows, an AMD GPU
            /// with no ROCm build, an NVIDIA driver too old for CUDA). Its first fetch
            /// is waited for, as an install is, so the machine is not benchmarked on
            /// the CPU meanwhile; after a failure it runs on the CPU.
            route: bool,
        },
    }

    /// Whether the library's enabled generations need the backend pack `variant`:
    /// hayai-nova and paddle-manga always (libtorch is their only route); a text-box
    /// engine (nar-small, charspot-small), or a row on a block detector (AnimeText),
    /// only on a GPU, since on the CPU they read on ONNX Runtime and a cpu pack would
    /// never be used; ppocr-manga never. A processor runs whatever its library asks
    /// for: always. On an x86-64 CPU without AVX2 and FMA no pack runs, whatever the
    /// card (`bunko_ocr::models::cpu_pack_refusal`): never.
    pub fn needs_backend(
        ocr: &crate::ocr_target::OcrTarget,
        variant: &str,
        hw: &hwdetect::Hardware,
    ) -> bool {
        use bunko_engines::models;
        if hw.cpu_below_v3 {
            return false;
        }
        match (&ocr.role, &ocr.library) {
            (crate::ocr_target::Role::Library, Some(c)) => {
                let gpu = variant != "cpu";
                c.ocr.generations.iter().filter(|g| g.runnable()).any(|g| {
                    g.engine == models::HAYAI
                        || g.engine == models::PADDLE
                        || (gpu
                            && (models::textbox_engine(&g.engine)
                                || models::block_detector(g.effective_detector())))
                })
            }
            _ => true,
        }
    }

    /// The Vulkan backend pack's variant (docs/rust-port/VULKAN.md).
    pub const VULKAN: &str = "vulkan";

    /// Install the Vulkan pack beside the libtorch one when it is missing; a failure is
    /// a warning (the release may have no Vulkan pack for this platform).
    fn install_vulkan_extra(
        ocr: &crate::ocr_target::OcrTarget,
        args: &InstallOcrArgs,
        root: &Path,
        search: &[PathBuf],
        why: &str,
    ) {
        if !args.force
            && let Some(kept) = already_fits(search, VULKAN)
        {
            println!("Vulkan backend: {kept}");
            return;
        }
        println!("Vulkan backend pack: fetching it first (about 20 MB; {why})");
        event(serde_json::json!({"stage": "checking", "variant": VULKAN}));
        let Ok(_lock) = lock_installs(root) else {
            println!(
                "Warning: the Vulkan backend pack was not installed (backends directory locked)"
            );
            return;
        };
        let from = args
            .from
            .clone()
            .or_else(|| install_from_setting(ocr))
            .or_else(bundled_offline_dir);
        let source = ReleaseSource::for_target(ocr, bunko_core::VERSION);
        let r = crate::out::runtime()
            .map_err(|e| e.to_string())
            .and_then(|rt| {
                rt.block_on(install(
                    root,
                    VULKAN,
                    bunko_update::TARGET,
                    from.as_deref(),
                    &source,
                ))
                .map_err(|f| f.to_string())
            });
        match r {
            Ok(dir) => {
                println!("Installed {}", dir.display());
                event(serde_json::json!({"stage": "installed", "variant": VULKAN,
                    "pack": dir.file_name().map(|n| n.to_string_lossy().into_owned())}));
            }
            Err(e) => println!(
                "Warning: the Vulkan backend pack was not installed ({e}); the GPU reads with libtorch, or the CPU"
            ),
        }
    }

    /// The variant `--if-needed` wants: the owner's `ocr.backend` on this hardware,
    /// unless a variant was picked by hand at the last install (the setup wizard, `--variant`)
    /// and neither the hardware nor `ocr.backend` (still `auto`) changed since.
    pub fn wanted_choice(
        ocr: &crate::ocr_target::OcrTarget,
        hw: &hwdetect::Hardware,
        root: &Path,
    ) -> hwdetect::Choice {
        let target = bunko_update::TARGET;
        let pref = ocr.backend_preference();
        let wanted = hwdetect::preferred(&pref, hw, target);
        // No pack is used on a CPU without AVX2 and FMA: no saved choice either.
        if !hw.cpu_below_v3
            && pref.trim().eq_ignore_ascii_case("auto")
            && let Some(rec) = HardwareRecord::read(root)
            && let Some(chosen) = rec.chosen.as_deref()
            && rec.auto_variant == hwdetect::choose(hw, target).variant
            && let Some(v) = ["cpu", "cu130", "rocm7.1"]
                .into_iter()
                .find(|v| *v == chosen)
        {
            return hwdetect::Choice {
                variant: v,
                reason: format!("{v} picked at the last install"),
                hint: None,
            };
        }
        wanted
    }

    /// What `--if-needed` would do for this role (the auto-install setting aside).
    pub fn need(ocr: &crate::ocr_target::OcrTarget, hw: &hwdetect::Hardware) -> Need {
        if let Some(why) = ocr.local_ocr_off() {
            return Need::Off(why);
        }
        let root = ocr.backends_dir();
        let choice = wanted_choice(ocr, hw, &root);
        if hw.cpu_below_v3 {
            return Need::Satisfied(bunko_ocr::models::cpu_pack_refusal());
        }
        if !needs_backend(ocr, choice.variant, hw) {
            return Need::Satisfied(
                "no enabled OCR generation needs the OCR backend here (ppocr-manga, and on the CPU the text-box engines, run without it)"
                    .into(),
            );
        }
        match already_fits(&ocr.backends_dirs(), choice.variant) {
            Some(m) => {
                match hwdetect::vulkan_wanted(&ocr.backend_preference(), hw, bunko_update::TARGET) {
                    Some(why) if already_fits(&ocr.backends_dirs(), VULKAN).is_none() => {
                        Need::Extra {
                            variant: VULKAN.to_string(),
                            reason: why,
                            have: m,
                            route: choice.variant == "cpu",
                        }
                    }
                    _ => Need::Satisfied(m),
                }
            }
            None => Need::Install {
                variant: choice.variant.to_string(),
                reason: choice.reason,
            },
        }
    }

    /// Hold `<root>/.install.lock` for the install (blocking while another holds it).
    fn lock_installs(root: &Path) -> Result<std::fs::File, Fail> {
        std::fs::create_dir_all(root).map_err(|e| Fail::msg(format!("{}: {e}", root.display())))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(root.join(LOCK_FILE))
            .map_err(|e| Fail::msg(format!("{}: {e}", root.join(LOCK_FILE).display())))?;
        match fs4::FileExt::try_lock(&file) {
            Ok(()) => return Ok(file),
            Err(fs4::TryLockError::WouldBlock) => {}
            Err(fs4::TryLockError::Error(e)) => {
                return Err(Fail::msg(format!(
                    "{}: {e}",
                    root.join(LOCK_FILE).display()
                )));
            }
        }
        println!(
            "Another OCR install into {} is running; waiting for it to finish...",
            root.display()
        );
        event(
            serde_json::json!({"stage": "waiting", "message": "another OCR install on this machine is running"}),
        );
        fs4::FileExt::lock(&file)
            .map_err(|e| Fail::msg(format!("{}: {e}", root.join(LOCK_FILE).display())))?;
        Ok(file)
    }

    pub fn run(ctx: &Ctx, args: InstallOcrArgs) -> CmdResult {
        crate::logging::init_console(ctx.verbose);
        if args.engines.is_some() || args.detector.is_some() {
            println!("Note: --engines/--detector are 0.5 options and are ignored.");
        }
        if args.if_needed {
            let (on, note) = auto_install_setting(|n| std::env::var(n).ok());
            if let Some(n) = note {
                println!("{n}");
            }
            if !on {
                println!(
                    "Automatic OCR install is off (MOKURO_OCR_AUTO_INSTALL=false): local OCR has no backend until 'mokuro-bunko install-ocr' is run."
                );
                return Ok(());
            }
        }
        let ocr = crate::ocr_target::resolve(ctx, args.processor)?;
        if args.if_needed
            && let Some(why) = ocr.local_ocr_off()
        {
            println!("Local OCR is off ({why}): no OCR backend to install.");
            return Ok(());
        }
        println!("{}", ocr.describe());
        install_for(&ocr, &args, &hwdetect::detect(), &|t| {
            super::super::models::download(t, None)
        })
    }

    /// The models fetch of an install (`mokuro-bunko models download`; tests put
    /// another in its place).
    pub type Download<'a> = &'a dyn Fn(&crate::ocr_target::OcrTarget) -> CmdResult;

    /// [`run`] for a resolved role on hardware `hw`.
    pub fn install_for(
        ocr: &crate::ocr_target::OcrTarget,
        args: &InstallOcrArgs,
        hw: &hwdetect::Hardware,
        download: Download,
    ) -> CmdResult {
        let root = args.dir.clone().unwrap_or_else(|| ocr.backends_dir());
        // Where an installed pack counts: `--dir` alone, else every directory this
        // role's OCR runtime searches.
        let search = match &args.dir {
            Some(d) => vec![d.clone()],
            None => ocr.backends_dirs(),
        };
        let target = bunko_update::TARGET;
        let auto = hwdetect::choose(hw, target);
        // No --variant: what the owner's `ocr.backend` asks for on this hardware (or
        // the variant picked by hand at the last install, the hardware unchanged).
        let wanted = wanted_choice(ocr, hw, &root);
        let requested = match (&args.variant, args.backend.as_deref()) {
            (Some(v), _) => Some(v.clone()),
            (None, Some(b)) => Some(legacy_backend(b)?.to_string()),
            (None, None) => None,
        };
        let choice = match requested.as_deref() {
            None => Some(&wanted),
            Some("auto") => Some(&auto),
            Some(_) => None,
        };
        let variant = match choice {
            Some(c) => c.variant.to_string(),
            None => requested.clone().unwrap_or_default(),
        };
        if args.list {
            print_status(hw, &wanted, &ocr.backend_preference(), &root, &search);
            return Ok(());
        }
        if args.probe {
            return probe(ocr, args.dir.as_deref());
        }
        // No backend pack is used on an x86-64 CPU without AVX2 and FMA, whatever the
        // card or the variant asked for (`--variant cu130` too): none is fetched or
        // opened. The models of the rows that run here are fetched as where a pack is
        // already in place.
        if hw.cpu_below_v3 {
            println!("{}", bunko_ocr::models::cpu_pack_refusal());
            return models_without_pack(ocr, args, &root, download);
        }
        println!(
            "OCR backend: {variant}{}",
            match choice {
                Some(c) => format!(" ({})", c.reason),
                None => String::new(),
            }
        );
        if let Some(h) = choice.and_then(|c| c.hint.as_ref()) {
            println!("  {h}");
        }

        if args.if_needed && requested.is_none() && !args.force && !needs_backend(ocr, &variant, hw)
        {
            println!(
                "No enabled OCR generation needs the OCR backend here (ppocr-manga, and on the CPU the text-box engines, run without it): no pack to install."
            );
            return models_without_pack(ocr, args, &root, download);
        }
        // The Vulkan pack beside the libtorch one (smallest first), on a machine no
        // libtorch pack covers. Never fatal: the libtorch pack serves
        // without it.
        if matches!(requested.as_deref(), None | Some("auto"))
            && variant != VULKAN
            && !std::env::var(NO_EXTRAS_ENV).is_ok_and(|v| v == "1")
            && let Some(why) = hwdetect::vulkan_wanted(&ocr.backend_preference(), hw, target)
        {
            install_vulkan_extra(ocr, args, &root, &search, &why);
        }
        if args.if_needed
            && !args.force
            && !models_wanted(ocr, &root)
            && let Some(kept) = already_fits(&search, &variant)
        {
            println!("{kept}");
            return Ok(());
        }
        event(serde_json::json!({"stage": "checking", "variant": variant}));
        // One install per backends directory at a time; whoever waited finds what the
        // other one installed.
        let _lock = lock_installs(&root)?;
        if args.if_needed
            && !args.force
            && !models_wanted(ocr, &root)
            && let Some(kept) = already_fits(&search, &variant)
        {
            println!("{kept}");
            return Ok(());
        }

        // No `--from`: the folder `ocr.install_from` names, then the offline OCR files
        // bundled with this copy (the macOS app), if any, else the network.
        let from: Option<PathBuf> = match &args.from {
            Some(f) => Some(f.clone()),
            None => install_from_setting(ocr)
                .inspect(|d| {
                    println!(
                        "Installing the backend pack from {} ({INSTALL_FROM_ENV} / ocr.install_from)",
                        d.display()
                    )
                })
                .or_else(|| {
                    bundled_offline_dir().inspect(|d| {
                        println!(
                            "Installing from the OCR files bundled with this app: {}",
                            d.display()
                        )
                    })
                }),
        };

        // Already there (installed, or baked into a Docker image)?
        let pack_dir = if !args.force
            && let Some((dir, m)) = find_installed(&search, &variant)
        {
            println!(
                "Already installed: {} ({}, mokuro-bunko {})",
                dir.display(),
                m.name,
                m.bunko_version
            );
            dir
        } else {
            let rt = crate::out::runtime()?;
            let source = ReleaseSource::for_target(ocr, bunko_core::VERSION);
            let dir = rt
                .block_on(install(&root, &variant, target, from.as_deref(), &source))
                .map_err(|f| {
                    event(serde_json::json!({
                        "stage": "failed", "message": f.message,
                        "needs_owner": f.needs_owner, "action": f.action,
                        "lasting": f.lasting,
                    }));
                    Fail::msg(f.to_string())
                })?;
            println!("Installed {}", dir.display());
            if args.if_needed {
                // The packs this one replaces (another GPU, a GPU that is gone, another
                // release): never opened again, often gigabytes.
                for (other, m) in pack::installed(&root) {
                    // The Vulkan pack sits beside a libtorch pack: neither replaces the other.
                    if other != dir && (m.variant == VULKAN) == (variant == VULKAN) {
                        println!(
                            "Removing {} ({} for mokuro-bunko {}): replaced by {}",
                            other.display(),
                            m.variant,
                            if m.bunko_version.is_empty() {
                                "a development build"
                            } else {
                                m.bunko_version.as_str()
                            },
                            variant
                        );
                        remove_replaced(&root, &other);
                    }
                }
            }
            dir
        };
        // What this machine's GPU called for when the pack went in: a later change of
        // GPU is then told apart from a deliberate choice (doctor, GUI.md "Automatic
        // updates").
        // A variant picked by hand (not what `ocr.backend` would pick here) is kept
        // by later `--if-needed` runs while the hardware stays the same.
        // The record is the libtorch pack's: the Vulkan pack beside it (installed on its
        // own by the background installer) must not replace a variant picked by hand.
        if variant != VULKAN {
            let chosen = requested
                .as_deref()
                .filter(|r| *r != "auto" && *r != wanted.variant)
                .map(str::to_string);
            HardwareRecord {
                auto_variant: auto.variant.to_string(),
                reason: auto.reason.clone(),
                chosen,
            }
            .write(&root);
        }
        event(serde_json::json!({"stage": "installed", "variant": variant,
            "pack": pack_dir.file_name().map(|n| n.to_string_lossy().into_owned())}));
        if let Some((_, m)) = find_installed(&search, &variant) {
            let missing = missing_system_libs(&m.requires.system_libs);
            if !missing.is_empty() {
                println!(
                    "Warning: this {} pack needs these libraries from the system, which were not found: {}",
                    m.variant,
                    missing.join(", ")
                );
                println!("  {}", system_lib_hint(&missing));
            }
        }

        if args.no_models {
            return Ok(());
        }
        println!("Fetching the OCR models for this machine (mokuro-bunko models download)...");
        event(serde_json::json!({"stage": "models"}));
        // Prefetch for this pack: left alone, the loader would pick by its own order
        // (a GPU pack before cpu, only in the configured backends dir), so
        // `--variant cpu` beside an installed cu130 pack, or `--dir`, would fetch
        // the compiled packages of another pack.
        // SAFETY: set before this process opens the backend or starts any thread that
        // reads the environment (the install runtime above has shut down); only this
        // process sees it.
        if variant == VULKAN {
            // The Vulkan pack's runtimes (and the libtorch pack found beside it).
            unsafe { std::env::set_var(bunko_engines::vulkan::PACK_ENV, &pack_dir) };
        } else {
            unsafe { std::env::set_var(bunko_engines::torch::PACK_ENV, &pack_dir) };
        }
        fetch_models(ocr, &root, from.as_deref(), download)?;
        if variant == VULKAN {
            return Ok(());
        }
        check_engines(ocr)
    }

    /// The models where no pack is installed (none is used on this CPU, or no enabled
    /// row needs one): fetched as an
    /// install whose pack is already in place fetches them, so not with `--no-models`,
    /// and under `--if-needed` only while some are missing or the last fetch failed
    /// ([`models_wanted`]). A failure fails the install and leaves
    /// [`MODELS_INCOMPLETE`], so the background installer tries again.
    fn models_without_pack(
        ocr: &crate::ocr_target::OcrTarget,
        args: &InstallOcrArgs,
        root: &Path,
        download: Download,
    ) -> CmdResult {
        if args.no_models || (args.if_needed && !args.force && !models_wanted(ocr, root)) {
            return Ok(());
        }
        let _lock = lock_installs(root)?;
        let from = args
            .from
            .clone()
            .or_else(|| install_from_setting(ocr))
            .or_else(bundled_offline_dir);
        println!("Fetching the OCR models for this machine (mokuro-bunko models download)...");
        event(serde_json::json!({"stage": "models"}));
        fetch_models(ocr, root, from.as_deref(), download)
    }

    /// The models step of an install: from `from` first (an offline package may hold
    /// the model files under their release names), then the network;
    /// [`MODELS_INCOMPLETE`] in `root` while any is missing.
    fn fetch_models(
        ocr: &crate::ocr_target::OcrTarget,
        root: &Path,
        from: Option<&Path>,
        download: Download,
    ) -> CmdResult {
        if let Some(from) = from {
            let from = std::path::absolute(from).unwrap_or_else(|_| from.to_path_buf());
            for var in [
                bunko_ocr::models::TORCH_MIRROR_ENV,
                bunko_ocr::models::MODELS_MIRROR_ENV,
                bunko_ocr::models::VULKAN_MIRROR_ENV,
            ] {
                if std::env::var_os(var).is_none_or(|v| v.is_empty()) {
                    // SAFETY: set before this process opens a backend or starts any
                    // thread that reads the environment; only this process sees it.
                    unsafe { std::env::set_var(var, &from) };
                }
            }
        }
        let fetched = download(ocr);
        let marker = root.join(MODELS_INCOMPLETE);
        match &fetched {
            Ok(()) => {
                let _ = std::fs::remove_file(&marker);
            }
            Err(_) => {
                let _ = std::fs::write(&marker, bunko_core::VERSION);
            }
        }
        fetched
    }

    /// The last part of an install: open each enabled generation of the library once,
    /// as this server's OCR worker will (its models load on the device it reads on),
    /// so that an install that cannot read shows here and not at the first volume.
    /// A processor runs whatever its library asks for: nothing to check here.
    pub fn check_engines(ocr: &crate::ocr_target::OcrTarget) -> CmdResult {
        use bunko_processor::PagePipeline as _;
        let Some(config) = ocr.library.as_ref() else {
            return Ok(());
        };
        let rows: Vec<&bunko_core::generations::Generation> = config
            .ocr
            .generations
            .iter()
            .filter(|g| g.runnable())
            .collect();
        if rows.is_empty() {
            return Ok(());
        }
        println!("Checking that the OCR engines start...");
        event(serde_json::json!({"stage": "check"}));
        let pipeline = bunko_engines::EnginePipeline::new(crate::local_ocr::engine_config(config));
        for g in rows {
            event(serde_json::json!({"stage": "check", "label": g.name}));
            let spec = bunko_proto::RowSpec {
                id: g.id.clone(),
                name: g.name.clone(),
                engine: g.engine.clone(),
                detector: g.detector.clone(),
                patch_budget: g.patch_budget,
                precision: g.precision.clone(),
                pools: bunko_proto::PoolsSpec {
                    stage_workers: g.pools.stage_workers.clone(),
                    queue_capacity: g.pools.queue_capacity.clone(),
                    stage_device: g.pools.stage_device.clone(),
                },
                precision_pick: None,
                precision_why: String::new(),
                primary: g.primary,
            };
            let started = std::time::Instant::now();
            let opened =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pipeline.open(&spec)))
                    .unwrap_or_else(|_| Err("loading the models panicked".into()));
            match opened {
                Ok(runner) => {
                    drop(runner);
                    pipeline.session_ended();
                    println!(
                        "  {}: {} started ({:.1} s)",
                        g.name,
                        g.engine,
                        started.elapsed().as_secs_f64()
                    );
                }
                // A row this CPU cannot run (no AVX2 and FMA) and no GPU here takes:
                // skipped, as the model downloads skip it; the other rows are checked.
                Err(e) if e.contains(bunko_ocr::models::CPU_REFUSAL) => {
                    println!("  {}: skipped: {e}", g.name);
                }
                Err(e) => {
                    let message = format!("{} ({}) did not start: {e}", g.name, g.engine);
                    event(serde_json::json!({
                        "stage": "failed", "message": message, "needs_owner": true,
                        "part": "check",
                        "action": "Retry; if it fails again, the server log and Diagnostics (doctor) say more.",
                    }));
                    return Err(Fail::msg(message));
                }
            }
        }
        event(serde_json::json!({"stage": "checked"}));
        println!("The OCR engines start.");
        Ok(())
    }

    /// The pack's host libraries that the dynamic loader cannot find (`ldconfig -p`,
    /// then the usual library directories). The NVIDIA driver library is skipped: the
    /// container toolkit only mounts it into running GPU containers.
    pub fn missing_system_libs(libs: &[String]) -> Vec<String> {
        if !cfg!(target_os = "linux") {
            return Vec::new();
        }
        let cache = ["/sbin/ldconfig", "/usr/sbin/ldconfig", "ldconfig"]
            .iter()
            .find_map(|c| std::process::Command::new(c).arg("-p").output().ok())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        libs.iter()
            .filter(|l| l.as_str() != "libcuda.so.1")
            .filter(|l| !hwdetect::library_in(&cache, l, |p| p.exists()))
            .cloned()
            .collect()
    }

    fn system_lib_hint(missing: &[String]) -> String {
        let mut deb = Vec::new();
        let mut arch = Vec::new();
        for m in missing {
            let (d, a) = match m.as_str() {
                "libnuma.so" => ("libnuma-dev", "numactl"),
                "libnuma.so.1" => ("libnuma1", "numactl"),
                "libelf.so.1" | "libdw.so.1" => ("libelf1 libdw1", "elfutils"),
                "libzstd.so.1" => ("libzstd1", "zstd"),
                "liblzma.so.5" => ("liblzma5", "xz"),
                "libbz2.so.1" => ("libbz2-1.0", "bzip2"),
                "libatomic.so.1" => ("libatomic1", "gcc-libs"),
                "libz.so.1" => ("zlib1g", "zlib"),
                _ => continue,
            };
            if !deb.contains(&d) {
                deb.push(d);
            }
            if !arch.contains(&a) {
                arch.push(a);
            }
        }
        format!(
            "Debian/Ubuntu: sudo apt install {}; Arch: sudo pacman -S {}",
            deb.join(" "),
            arch.join(" ")
        )
    }

    /// The variable that names a folder to install the backend pack from (the
    /// environment form of `ocr.install_from`).
    pub const INSTALL_FROM_ENV: &str = "MOKURO_OCR_INSTALL_FROM";

    /// The folder every install without `--from` takes the backend pack from:
    /// `ocr.install_from` of the library's configuration (`MOKURO_OCR_INSTALL_FROM`
    /// included), else, for a processor, that variable. None: the release (or the
    /// files bundled with this copy).
    pub fn install_from_setting(ocr: &crate::ocr_target::OcrTarget) -> Option<PathBuf> {
        let configured = ocr
            .library
            .as_ref()
            .map(|c| c.ocr.install_from.trim().to_string())
            .filter(|v| !v.is_empty());
        configured
            .or_else(|| {
                std::env::var(INSTALL_FROM_ENV)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            })
            .map(PathBuf::from)
    }

    /// Where the install folder was set, to name it to the owner: the variable
    /// `MOKURO_OCR_INSTALL_FROM` when `env` has it (it wins over the file), else the
    /// configuration's `ocr.install_from`.
    pub fn install_from_named_by(env: impl Fn(&str) -> Option<String>) -> &'static str {
        if env(INSTALL_FROM_ENV).is_some_and(|v| !v.trim().is_empty()) {
            INSTALL_FROM_ENV
        } else {
            "ocr.install_from"
        }
    }

    /// The pack archive of `variant` in the install folder and its size: what an
    /// install from there unpacks (None: no folder is set, or it holds no such
    /// archive).
    pub fn install_from_pack(
        ocr: &crate::ocr_target::OcrTarget,
        variant: &str,
    ) -> Option<(PathBuf, u64)> {
        let dir = install_from_setting(ocr)?;
        let parts = local_parts(&dir, bunko_update::TARGET, variant, bunko_core::VERSION);
        if parts.is_empty() {
            return None;
        }
        let size = parts
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        Some((dir, size))
    }

    /// What an install from the pack archive `parts` downloads on top of it: the NVIDIA
    /// CUDA wheels its `pack.json` lists (fetched from PyPI), less the ones lying in
    /// `wheels` (the install folder, or the files bundled with this copy) and the ones
    /// an installed pack under `root` has already (taken from it). None: the archive's
    /// `pack.json` could not be read (then the size is not known before the install).
    pub fn external_fetch_bytes(
        parts: &[PathBuf],
        wheels: Option<&Path>,
        root: &Path,
    ) -> Option<u64> {
        let m = pack::read_archive_manifest(parts).ok()?;
        Some(external_to_fetch(&m, wheels, &pack::installed(root)))
    }

    /// [`external_fetch_bytes`] for the manifest `m`, as the install decides it: a
    /// wheel is local when its file name is in `wheels`; one is taken from an installed
    /// pack of the same variant that lists the same wheel (same sha256) with every file
    /// this pack takes from it (`reuse_external`: a 0.8.0-beta.1 cu130 pack has cuDNN's
    /// dispatcher only, so the cuDNN wheel is downloaded again).
    pub fn external_to_fetch(
        m: &PackManifest,
        wheels: Option<&Path>,
        installed: &[(PathBuf, PackManifest)],
    ) -> u64 {
        m.external
            .iter()
            .filter(|ext| {
                let file = ext.url.rsplit('/').next().unwrap_or(&ext.name);
                let local = wheels.is_some_and(|d| d.join(file).is_file());
                let have = installed.iter().any(|(_, i)| {
                    i.variant == m.variant
                        && i.external.iter().any(|e| {
                            e.sha256.eq_ignore_ascii_case(&ext.sha256)
                                && ext.files.iter().all(|f| {
                                    e.files.iter().any(|g| {
                                        g.path == f.path
                                            && g.size == f.size
                                            && g.sha256.eq_ignore_ascii_case(&f.sha256)
                                    })
                                })
                        })
                });
                !local && !have
            })
            .map(|e| e.size)
            .sum()
    }

    /// The offline OCR files (pack archive + model files, what `--from` takes) shipped
    /// with this copy of the program: inside the macOS app
    /// (`Mokuro Bunko.app/Contents/Resources/ocr-offline`), or `ocr-offline` next to the
    /// executable. `install-ocr` and the setup wizard use it when no `--from` is given.
    pub fn bundled_offline_dir() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        bundled_offline_in(exe.parent()?)
    }

    /// [`bundled_offline_dir`] for an executable in `exe_dir`: a folder counts when it
    /// holds a backend pack archive (`mokuro-bunko-backend-*.tar.zst`, or its first part).
    pub fn bundled_offline_in(exe_dir: &Path) -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if exe_dir.ends_with("Contents/MacOS")
            && let Some(contents) = exe_dir.parent()
        {
            candidates.push(contents.join("Resources").join("ocr-offline"));
        }
        candidates.push(exe_dir.join("ocr-offline"));
        candidates.into_iter().find(|d| holds_pack_archive(d))
    }

    fn holds_pack_archive(dir: &Path) -> bool {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.filter_map(|e| e.ok()).any(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("mokuro-bunko-backend-")
                    && (name.ends_with(".tar.zst") || name.ends_with(".tar.zst.001"))
                    && e.path().is_file()
            })
        })
    }

    /// Packs baked into a Docker image or shipped next to the executable.
    pub fn bundled_dir() -> Option<PathBuf> {
        std::env::current_exe()
            .ok()?
            .parent()
            .map(|d| d.join("backends"))
    }

    fn legacy_backend(b: &str) -> Result<&'static str, Fail> {
        Ok(match b {
            "auto" => "auto",
            "cuda" => "cu130",
            "rocm" | "hip" => "rocm7.1",
            "cpu" => "cpu",
            "skip" => {
                return Err(Fail::msg(
                    "--backend skip: nothing to install (set ocr.backend: skip in the config instead)",
                ));
            }
            other => {
                return Err(Fail::msg(format!(
                    "unknown backend '{other}' (auto, cuda, rocm, cpu)"
                )));
            }
        })
    }

    /// `install-ocr --if-needed`: a pack this release opens that serves `variant` is
    /// installed (the message to print), or None. For `cpu` an installed GPU pack
    /// counts too: it runs on the CPU as well, and keeping it costs no download when
    /// the container next starts with its GPU again.
    pub fn already_fits(roots: &[PathBuf], variant: &str) -> Option<String> {
        if let Some((dir, m)) = find_installed(roots, variant) {
            return Some(format!(
                "Already installed: {} ({}, mokuro-bunko {}); nothing to download",
                dir.display(),
                m.name,
                m.bunko_version
            ));
        }
        if variant != "cpu" {
            return None;
        }
        ["cu130", "rocm7.1"].into_iter().find_map(|gpu| {
            find_installed(roots, gpu).map(|(dir, m)| {
                format!(
                    "Keeping the installed {} pack ({}): it runs on the CPU too; nothing to download",
                    m.variant,
                    dir.display()
                )
            })
        })
    }

    /// Whether `install-ocr --if-needed` may install (default yes), and a note to print.
    /// `MOKURO_OCR_AUTO_INSTALL=false` turns it off. 0.5.2's `OCR_AUTO_INSTALL=true`
    /// still turns it on; its `OCR_AUTO_INSTALL=false` (the 0.5.2 Unraid template's
    /// default) never stopped 0.5.2's server from installing OCR on start, so it does
    /// not stop this one either.
    pub fn auto_install_setting(var: impl Fn(&str) -> Option<String>) -> (bool, Option<String>) {
        fn parse(v: &str) -> Option<bool> {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            }
        }
        // The 0.5.2 variable's `false` is worth a word whenever the install goes ahead
        // (the image sets MOKURO_OCR_AUTO_INSTALL=true itself).
        let legacy_off = var("OCR_AUTO_INSTALL").as_deref().and_then(parse) == Some(false);
        let legacy_note = || {
            legacy_off.then(|| {
                "Note: OCR_AUTO_INSTALL=false (0.5.2's setting) does not turn the automatic OCR install off, as it did not in 0.5.2; set MOKURO_OCR_AUTO_INSTALL=false for that."
                    .to_string()
            })
        };
        match var("MOKURO_OCR_AUTO_INSTALL").filter(|v| !v.trim().is_empty()) {
            Some(v) => match parse(&v) {
                Some(false) => (false, None),
                Some(true) => (true, legacy_note()),
                None => (
                    true,
                    Some(format!(
                        "MOKURO_OCR_AUTO_INSTALL={v:?} is not true/false: installing as by default"
                    )),
                ),
            },
            None => (true, legacy_note()),
        }
    }

    /// An installed pack of `variant` for this target, in `roots` (in order) or the
    /// bundled directory, whose files are all present with the right sizes (hashing
    /// gigabytes on every call would be slow; `install-ocr --force` re-verifies
    /// everything).
    pub fn find_installed(roots: &[PathBuf], variant: &str) -> Option<(PathBuf, PackManifest)> {
        // MOKURO_TORCH_PACK (the loader's override; set by the Docker images) first.
        let pinned = std::env::var_os("MOKURO_TORCH_PACK")
            .map(PathBuf::from)
            .filter(|d| d.join(pack::PACK_JSON).is_file());
        let mut candidates: Vec<(PathBuf, PackManifest)> = pinned
            .and_then(|d| {
                let m = PackManifest::parse(&std::fs::read(d.join(pack::PACK_JSON)).ok()?).ok()?;
                Some((d, m))
            })
            .into_iter()
            .collect();
        for r in roots.iter().cloned().chain(bundled_dir()) {
            candidates.extend(pack::installed(&r));
        }
        {
            for (dir, m) in candidates {
                if m.variant != variant || m.target != bunko_update::TARGET {
                    continue;
                }
                // Only a pack of a release this build opens counts: an update from one of
                // those keeps its pack (the same files this release would download).
                if !bunko_engines::torch::abi::release_opens_pack(
                    &m.bunko_version,
                    bunko_core::VERSION,
                ) {
                    continue;
                }
                if pack_complete(&dir, &m) {
                    return Some((dir, m));
                }
            }
        }
        None
    }

    /// The installed pack in `dir`, when an update to `version` keeps it: a complete pack
    /// for this target of a release `version` opens (`abi::release_opens_pack`). A
    /// development pack (no release) is never kept: an update brings the release's own.
    pub fn pack_this_release_keeps(dir: &Path, version: &str) -> Option<PackManifest> {
        let m = PackManifest::parse(&std::fs::read(dir.join(pack::PACK_JSON)).ok()?).ok()?;
        (!m.bunko_version.trim().is_empty()
            && m.target == bunko_update::TARGET
            && bunko_engines::torch::abi::release_opens_pack(&m.bunko_version, version)
            && pack_complete(dir, &m))
        .then_some(m)
    }

    /// Every file of the pack (archive and external) is there with its size.
    pub fn pack_complete(dir: &Path, m: &PackManifest) -> bool {
        m.files
            .iter()
            .map(|f| (&f.path, f.size))
            .chain(
                m.external
                    .iter()
                    .flat_map(|e| &e.files)
                    .map(|f| (&f.path, f.size)),
            )
            .all(|(p, size)| std::fs::metadata(dir.join(p)).is_ok_and(|md| md.len() == size))
    }

    fn print_status(
        hw: &hwdetect::Hardware,
        wanted: &hwdetect::Choice,
        pref: &str,
        root: &Path,
        search: &[PathBuf],
    ) {
        println!("Target: {}", bunko_update::TARGET);
        match &hw.nvidia_driver {
            Some(d) => println!(
                "NVIDIA: driver {}{}",
                if d.is_empty() { "present" } else { d },
                if hw.nvidia_gpus.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", hw.nvidia_gpus.join(", "))
                }
            ),
            None => println!("NVIDIA: none"),
        }
        println!(
            "AMD ROCm: {}",
            if hw.amd_gfx.is_empty() {
                "none".to_string()
            } else {
                hw.amd_gfx.join(", ")
            }
        );
        // Every adapter DXGI lists, for reports from machines we never had (the AMD and
        // Intel ones become `Vulkan only` below; software adapters never count).
        #[cfg(windows)]
        for a in hwdetect::dxgi_adapters() {
            println!(
                "Display adapter: {} [vendor {:04x}{}, LUID {}]",
                a.label(),
                a.vendor_id,
                if a.software { ", software" } else { "" },
                a.luid
            );
        }
        if !hw.vulkan_gpus.is_empty() {
            println!(
                "Vulkan only: {}",
                hw.vulkan_gpus
                    .iter()
                    .map(hwdetect::Adapter::label)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for h in &hw.hidden {
            println!("Hidden: {h}");
        }
        println!("{}", would_install(hw, wanted));
        if let Some(h) = &wanted.hint {
            println!("  {h}");
        }
        if let Some(why) = hwdetect::vulkan_wanted(pref, hw, bunko_update::TARGET) {
            println!("Also installs: {VULKAN} ({why})");
        }
        println!(
            "Variants: cpu, cu130 (NVIDIA, Linux/Windows), rocm7.1 (AMD, Linux), vulkan (any Vulkan GPU, Linux/Windows)"
        );
        let mut any = false;
        let mut seen: Vec<PathBuf> = Vec::new();
        for r in search.iter().cloned().chain(bundled_dir()) {
            if seen.contains(&r) {
                continue;
            }
            seen.push(r.clone());
            for (dir, m) in pack::installed(&r) {
                any = true;
                println!(
                    "Installed: {} ({} {}, ABI {}, built by mokuro-bunko {})",
                    dir.display(),
                    m.variant,
                    m.target,
                    m.abi,
                    m.bunko_version
                );
            }
        }
        if !any {
            println!("Installed: none (in {})", root.display());
        }
    }

    /// `--list`'s line for the pack `wanted`: none on a CPU without AVX2 and FMA.
    pub(crate) fn would_install(hw: &hwdetect::Hardware, wanted: &hwdetect::Choice) -> String {
        if hw.cpu_below_v3 {
            format!(
                "Would install: no backend pack ({})",
                bunko_ocr::models::cpu_pack_refusal()
            )
        } else {
            format!("Would install: {} ({})", wanted.variant, wanted.reason)
        }
    }

    /// `<backends>/.hardware.json`: the variant this machine's hardware called for when
    /// a pack was last installed there.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct HardwareRecord {
        pub auto_variant: String,
        #[serde(default)]
        pub reason: String,
        /// The variant picked by hand at that install, when it was not the one
        /// `ocr.backend` picks here (`--variant`, the setup wizard).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub chosen: Option<String>,
    }

    impl HardwareRecord {
        pub const FILE: &'static str = ".hardware.json";

        pub fn write(&self, root: &Path) {
            let _ = std::fs::create_dir_all(root);
            let _ = std::fs::write(
                root.join(Self::FILE),
                serde_json::to_string_pretty(self).unwrap_or_default(),
            );
        }

        pub fn read(root: &Path) -> Option<HardwareRecord> {
            serde_json::from_str(&std::fs::read_to_string(root.join(Self::FILE)).ok()?).ok()
        }
    }

    /// Where a release's signed `release.json` is and the key that checks it.
    #[derive(Debug, Clone)]
    pub struct ReleaseSource {
        /// URL or path of the release's `release.json` (its `.sig` beside it).
        pub manifest: String,
        pub public_key: String,
    }

    impl ReleaseSource {
        /// Release `version`'s manifest for this role: `$MOKURO_BACKEND_MANIFEST`
        /// (when installing this binary's own release), else derived from the role's
        /// `update.manifest_url` (config.yaml, or processor.yaml's `update:`), checked
        /// with its `update.public_key` (config file only) or the compiled-in key.
        pub fn for_target(ocr: &crate::ocr_target::OcrTarget, version: &str) -> ReleaseSource {
            let (url, key) = role_update_settings(ocr);
            let manifest = match std::env::var(MANIFEST_ENV) {
                Ok(m) if !m.trim().is_empty() && version == bunko_core::VERSION => m,
                _ => bunko_update::auto::release_manifest_url(&url, version),
            };
            let (public_key, custom) = bunko_update::auto::release_key(&key);
            if custom {
                tracing::warn!(
                    "{}",
                    bunko_update::auto::custom_key_warning(&public_key, "update.public_key")
                );
            }
            ReleaseSource {
                manifest,
                public_key,
            }
        }
    }

    /// `(update.manifest_url, update.public_key)` of the role's config file.
    pub fn role_update_settings(ocr: &crate::ocr_target::OcrTarget) -> (String, String) {
        match ocr.role {
            crate::ocr_target::Role::Library => {
                let c = ocr.library.clone().unwrap_or_default();
                (c.update.manifest_url, c.update.public_key)
            }
            crate::ocr_target::Role::Processor => {
                let c = ocr
                    .processor_config
                    .as_deref()
                    .and_then(|p| bunko_processor::load_processor_config(p).ok())
                    .map(|c| c.update)
                    .unwrap_or_default();
                (c.manifest_url, c.public_key)
            }
        }
    }

    /// Why a pack was not installed; `needs_owner`: retrying will not help.
    #[derive(Debug, Clone)]
    pub struct PackFailure {
        pub message: String,
        pub needs_owner: bool,
        pub action: Option<String>,
        /// The release has nothing to download yet (it is not published): asking again
        /// within minutes finds the same.
        pub lasting: bool,
    }

    impl PackFailure {
        fn retry(message: impl std::fmt::Display) -> PackFailure {
            PackFailure {
                message: message.to_string(),
                needs_owner: false,
                action: None,
                lasting: false,
            }
        }

        fn owner(message: impl Into<String>, action: impl Into<String>) -> PackFailure {
            PackFailure {
                message: message.into(),
                needs_owner: true,
                action: Some(action.into()),
                lasting: false,
            }
        }
    }

    impl std::fmt::Display for PackFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.message)?;
            if let Some(a) = &self.action {
                write!(f, " ({a})")?;
            }
            Ok(())
        }
    }

    /// The signed release manifest's entry for this target and variant, from release
    /// `version` only (a pack belongs to one release).
    async fn signed_artifact(
        client: &reqwest::Client,
        retry: &Retry,
        source: &ReleaseSource,
        version: &str,
        target: &str,
        variant: &str,
    ) -> Result<BackendArtifact, PackFailure> {
        let loc = &source.manifest;
        let m = match bunko_update::fetch_signed_with(client, loc, &source.public_key, retry).await
        {
            Ok(m) => m,
            Err(e @ bunko_update::UpdateError::BadSignature) => {
                return Err(PackFailure::owner(
                    format!("{loc}: {e}"),
                    "The release manifest is not signed by the release key: do not install it. If you use a mirror or a fork, check update.manifest_url (and update.public_key) in the config file.",
                ));
            }
            Err(e @ bunko_update::UpdateError::NotPublished(_)) => {
                return Err(PackFailure {
                    lasting: true,
                    ..PackFailure::retry(format!("{loc}: {e}"))
                });
            }
            Err(e) => return Err(PackFailure::retry(format!("{loc}: {e}"))),
        };
        if m.version.trim_start_matches('v') != version.trim_start_matches('v') {
            return Err(PackFailure::retry(format!(
                "{loc} is release {}, not {version}: the backend pack must come from the same release",
                m.version
            )));
        }
        m.backends
            .get(target)
            .and_then(|v| v.get(variant))
            .cloned()
            .ok_or_else(|| {
                let have: Vec<String> = m
                    .backends
                    .get(target)
                    .map(|v| v.keys().cloned().collect())
                    .unwrap_or_default();
                PackFailure::owner(
                    format!(
                        "release {} has no {variant} backend pack for {target} (it has: {})",
                        m.version,
                        if have.is_empty() {
                            "none".into()
                        } else {
                            have.join(", ")
                        }
                    ),
                    "Install another variant with 'mokuro-bunko install-ocr --variant <variant>', or stay on this release.",
                )
            })
    }

    /// The host requirements a pack states that this machine does not meet (the
    /// NVIDIA driver version): the owner must act.
    pub fn unmet_requirements(
        requires: &bunko_update::backend::Requires,
        hw: &hwdetect::Hardware,
    ) -> Option<PackFailure> {
        let need = requires.nvidia_driver.as_deref()?.trim();
        if need.is_empty() {
            return None;
        }
        let parse = |v: &str| -> Vec<u32> {
            v.split('.')
                .map(|p| p.trim().parse::<u32>().unwrap_or(0))
                .collect()
        };
        match hw.nvidia_driver.as_deref() {
            Some(have) if !have.is_empty() && parse(have) >= parse(need) => None,
            Some("") => None,
            Some(have) => Some(PackFailure::owner(
                format!(
                    "this backend pack needs NVIDIA driver {need} or newer; this machine has {have}"
                ),
                format!(
                    "Update the NVIDIA driver to {need} or newer, then restart; until then this machine stays on mokuro-bunko {}.",
                    bunko_core::VERSION
                ),
            )),
            None => Some(PackFailure::owner(
                format!(
                    "this backend pack needs NVIDIA driver {need} or newer; no NVIDIA driver is loaded"
                ),
                "Install the NVIDIA driver, or switch to another variant with 'mokuro-bunko install-ocr --variant cpu'.",
            )),
        }
    }

    /// `update prefetch` (run by a downloaded release before it is installed; see
    /// `crate::autoupdate`): stage THIS release's pack for the variant installed here,
    /// load it in this process, fetch this release's models with it. Never touches the
    /// installed pack.
    pub fn prefetch(
        ocr: &crate::ocr_target::OcrTarget,
        manifest_url: &str,
    ) -> crate::autoupdate::PrefetchResult {
        // The pack the running release uses: its variant is the one to bring along.
        let current = std::env::var_os(bunko_engines::torch::PACK_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                bunko_engines::torch::discover_all(&ocr.backends_dirs())
                    .into_iter()
                    .next()
            });
        prefetch_on(
            ocr,
            manifest_url,
            &hwdetect::detect(),
            current,
            &ocr.backends_dir(),
            &|t| super::super::models::download(t, None),
        )
    }

    /// The variant of the pack in `dir` (its `pack.json`), or None.
    pub(crate) fn pack_variant(dir: &Path) -> Option<String> {
        std::fs::read(dir.join(pack::PACK_JSON))
            .ok()
            .and_then(|b| PackManifest::parse(&b).ok())
            .map(|m| m.variant)
    }

    /// [`prefetch`] on hardware `hw`, with `current` the pack the running release uses
    /// and `root` where this release's pack is staged; `download` fetches the models
    /// where no pack is brought along.
    pub(crate) fn prefetch_on(
        ocr: &crate::ocr_target::OcrTarget,
        manifest_url: &str,
        hw: &hwdetect::Hardware,
        current: Option<PathBuf>,
        root: &Path,
        download: Download,
    ) -> crate::autoupdate::PrefetchResult {
        use crate::autoupdate::{PrefetchResult, StagedPackInfo};
        let version = bunko_core::VERSION;
        let fail = |f: PackFailure| PrefetchResult {
            ok: false,
            message: Some(f.message),
            needs_owner: f.needs_owner,
            action: f.action,
            pack: None,
        };
        let variant = current.as_deref().and_then(pack_variant);
        let kept = current
            .as_deref()
            .and_then(|d| pack_this_release_keeps(d, version));
        // No pack is used on a CPU without AVX2 and FMA: an installed one is not brought
        // along, as with no pack at all.
        if hw.cpu_below_v3 && variant.is_some() {
            println!("{}", bunko_ocr::models::cpu_pack_refusal());
        }
        let Some(variant) = variant.filter(|_| !hw.cpu_below_v3) else {
            // No OCR backend here: only the models that need none.
            println!("No OCR backend pack installed here: fetching the models only");
            if let Err(e) = download(ocr) {
                println!("Note: {e} (no backend pack: the compiled packages are not needed)");
            }
            return PrefetchResult {
                ok: true,
                ..Default::default()
            };
        };
        let want = hwdetect::choose(hw, bunko_update::TARGET);
        if want.variant != "cpu" && want.variant != variant {
            println!(
                "Note: this machine now fits the {} pack ({}); the update keeps the installed {variant} pack",
                want.variant, want.reason
            );
        }
        // The installed pack is one this release opens: the pack it would download (the
        // releases from abi::OLDEST_PACK_RELEASE up to it build the same one). Keep it:
        // check it loads in this release and fetch the models with it; nothing to switch.
        if let Some(m) = kept {
            let dir = current.as_deref().unwrap_or(Path::new(""));
            println!(
                "Keeping the installed {variant} backend pack ({}, mokuro-bunko {}): release {version} opens it",
                dir.display(),
                m.bunko_version
            );
            // SAFETY: no other thread runs yet in this short-lived child.
            unsafe { std::env::set_var(bunko_engines::torch::PACK_ENV, dir) };
            let pipeline =
                bunko_engines::EnginePipeline::new(ocr.engine_config(bunko_engines::Backend::Auto));
            match probe_in_time(&pipeline) {
                Ok(lines) => lines.iter().for_each(|l| println!("{l}")),
                Err(e) => {
                    return fail(PackFailure::owner(
                        format!(
                            "its OCR backend (the installed {variant} pack of {}) does not load in release {version}: {e}",
                            m.bunko_version
                        ),
                        format!(
                            "This machine stays on its current release. Check 'mokuro-bunko doctor'; release {version} may not support this GPU/driver."
                        ),
                    ));
                }
            }
            if let Err(e) = super::super::models::download(ocr, None) {
                return fail(PackFailure::retry(format!(
                    "its models could not be fetched: {e}"
                )));
            }
            return PrefetchResult {
                ok: true,
                ..Default::default()
            };
        }
        let (_, key) = role_update_settings(ocr);
        let source = ReleaseSource {
            manifest: bunko_update::auto::release_manifest_url(manifest_url, version),
            public_key: bunko_update::auto::release_key(&key).0,
        };
        println!(
            "Staging the {variant} backend pack of {version} in {}",
            root.display()
        );
        // Neither an install nor a sweep of the folder's leftovers meanwhile.
        let _lock = match lock_installs(root) {
            Ok(l) => l,
            Err(Fail::Error(e)) => return fail(PackFailure::retry(e)),
            Err(e) => return fail(PackFailure::retry(format!("{e:?}"))),
        };
        let rt = match crate::out::runtime() {
            Ok(rt) => rt,
            Err(e) => return fail(PackFailure::retry(format!("{e:?}"))),
        };
        let staged = rt.block_on(stage(
            root,
            &variant,
            bunko_update::TARGET,
            None,
            &source,
            version,
        ));
        drop(rt);
        let staged = match staged {
            Ok(s) => s,
            Err(f) => return fail(f),
        };
        // Load it here, in the new release, and fetch the models with it.
        // SAFETY: no other thread reads the environment now (the runtime above is gone).
        unsafe { std::env::set_var(bunko_engines::torch::PACK_ENV, &staged.staging.path) };
        let pipeline =
            bunko_engines::EnginePipeline::new(ocr.engine_config(bunko_engines::Backend::Auto));
        match probe_in_time(&pipeline) {
            Ok(lines) => lines.iter().for_each(|l| println!("{l}")),
            Err(e) => {
                return fail(PackFailure::owner(
                    format!(
                        "its OCR backend ({variant} for {version}) does not load on this machine: {e}"
                    ),
                    format!(
                        "This machine stays on its current release. Check 'mokuro-bunko doctor'; release {version} may not support this GPU/driver."
                    ),
                ));
            }
        }
        if let Err(e) = super::super::models::download(ocr, None) {
            return fail(PackFailure::retry(format!(
                "its models could not be fetched: {e}"
            )));
        }
        PrefetchResult {
            ok: true,
            pack: Some(StagedPackInfo {
                root: root.to_path_buf(),
                staging: StagingDir::hand_over(staged.staging),
                name: staged.manifest.name,
                variant,
            }),
            ..Default::default()
        }
    }

    /// [`probe_pipeline`], for `update prefetch`: when a driver does not answer, this says
    /// so to the updater, in the words of a result, and ends this process.
    fn probe_in_time(pipeline: &bunko_engines::EnginePipeline) -> Result<Vec<String>, String> {
        use crate::autoupdate::{PROBE_WAIT, PrefetchResult, within};
        let late = || {
            let result = PrefetchResult {
                message: Some(format!(
                    "its OCR backend does not load on this machine: no answer within {} minutes",
                    PROBE_WAIT.as_secs() / 60
                )),
                needs_owner: true,
                action: Some(
                    "This machine stays on its current release. Check 'mokuro-bunko doctor' and the GPU driver.".into(),
                ),
                ..Default::default()
            };
            println!("{}", serde_json::to_string(&result).unwrap_or_default());
            std::process::exit(crate::autoupdate::PREFETCH_NEEDS_OWNER);
        };
        within(PROBE_WAIT, late, || probe_pipeline(pipeline))
    }

    /// `install-ocr --probe`: open the pack this role would use (or `dir`) here and
    /// list its devices. Exit 1 when it does not load.
    fn probe(ocr: &crate::ocr_target::OcrTarget, dir: Option<&Path>) -> CmdResult {
        if let Some(d) = dir {
            // SAFETY: set before the backend is opened; this process only probes.
            unsafe { std::env::set_var(bunko_engines::torch::PACK_ENV, d) };
        }
        let pipeline =
            bunko_engines::EnginePipeline::new(ocr.engine_config(bunko_engines::Backend::Auto));
        match probe_pipeline(&pipeline) {
            Ok(lines) => {
                for l in lines {
                    println!("{l}");
                }
                Ok(())
            }
            Err(e) => Err(Fail::msg(format!("the OCR backend does not load: {e}"))),
        }
    }

    /// Open the backend of `pipeline` and check it drives what its variant promises (a
    /// GPU pack must list a GPU here). Ok: a line per device.
    pub fn probe_pipeline(pipeline: &bunko_engines::EnginePipeline) -> Result<Vec<String>, String> {
        let tb = pipeline.torch()?;
        let m = &tb.pack.manifest;
        let release = if m.bunko_version.is_empty() {
            "a development build".to_string()
        } else {
            m.bunko_version.clone()
        };
        let mut lines = vec![format!(
            "pack: {} ({} for {release}, torch {}) at {}",
            m.dir_name(),
            m.variant,
            tb.report.torch,
            tb.pack.dir.display()
        )];
        let gpus = tb.report.devices.iter().filter(|d| d.kind != "cpu").count();
        for d in &tb.report.devices {
            lines.push(format!("device: {} {} ({})", d.kind, d.name, d.arch));
        }
        if m.variant != "cpu" && gpus == 0 {
            return Err(format!(
                "the {} pack loaded but found no GPU it can drive on this machine",
                m.variant
            ));
        }
        Ok(lines)
    }

    /// Every [`pack_platform`] packs are made for.
    pub const PACK_PLATFORMS: [&str; 3] = ["linux-x64", "windows", "macos"];

    /// The pack platform of `target` in the archive names (`linux-x64`, `windows`,
    /// `macos`; xtask's `names::pack_platform`).
    fn pack_platform(target: &str) -> &str {
        match target {
            "x86_64-unknown-linux-gnu" => "linux-x64",
            "x86_64-pc-windows-msvc" => "windows",
            "aarch64-apple-darwin" => "macos",
            other => other,
        }
    }

    /// Pack archive files for `variant` in a local directory: the whole archive or its
    /// numbered parts, preferring this version's:
    /// `mokuro-bunko-backend-<ver>-<platform>-<variant>.tar.zst`.
    /// The file name of release `version`'s pack archive of `variant` for `target`
    /// (what an install folder must hold, whole or in `.001`… parts).
    pub fn pack_file_name(target: &str, variant: &str, version: &str) -> String {
        format!(
            "mokuro-bunko-backend-{version}-{}-{variant}.tar.zst",
            pack_platform(target)
        )
    }

    pub fn local_parts(dir: &Path, target: &str, variant: &str, version: &str) -> Vec<PathBuf> {
        let platform = pack_platform(target);
        let new_ours = format!("mokuro-bunko-backend-{version}-{platform}-{variant}.tar.zst");
        let new_suffix = format!("-{platform}-{variant}.tar.zst");
        let mut whole: Vec<PathBuf> = Vec::new();
        let mut parts: Vec<PathBuf> = Vec::new();
        let is_part = |n: &str, ours: &str| {
            n.starts_with(ours)
                && n.len() == ours.len() + 4
                && n[ours.len() + 1..].chars().all(|c| c.is_ascii_digit())
        };
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n == new_ours {
                    return vec![e.path()];
                }
                if n.starts_with("mokuro-bunko-backend-") && n.ends_with(&new_suffix) {
                    whole.push(e.path());
                } else if is_part(&n, &new_ours) {
                    parts.push(e.path());
                }
            }
        }
        if !parts.is_empty() {
            parts.sort();
            return parts;
        }
        whole.sort();
        whole.into_iter().last().into_iter().collect()
    }

    /// A line every 25% (`MOKURO_PROGRESS_STEP` sets the step: the desktop app asks for
    /// 2 to drive its progress bar).
    /// [`progress`], also as events of `stage` ([`event`]): the bytes of the whole
    /// stage, `before` of its `total` done before this file.
    fn progress_in(label: String, stage: Option<(&'static str, u64, u64)>) -> impl FnMut(u64, u64) {
        let step = std::env::var("MOKURO_PROGRESS_STEP")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| (1..=100).contains(s))
            .unwrap_or(25);
        let mut last = 0u64;
        let mut last_event: Option<(u64, std::time::Instant)> = None;
        let events = events_on();
        move |done, total| {
            let pct = (done * 100).checked_div(total).unwrap_or(100);
            // With events the background installer logs the progress itself.
            if !events && (pct >= last + step || (done == total && last < 100)) {
                last = pct;
                println!("  {label}: {pct}% of {}", mb(total));
            }
            if let Some((stage, before, all)) = stage.filter(|_| events) {
                let all = all.max(before + total);
                let at = before + done;
                let pct_all = (at * 100).checked_div(all).unwrap_or(100);
                let due = match last_event {
                    None => true,
                    Some((p, t)) => pct_all != p && (t.elapsed().as_millis() >= 500 || at == all),
                };
                if due {
                    last_event = Some((pct_all, std::time::Instant::now()));
                    event(serde_json::json!({
                        "stage": stage, "label": label, "done": at, "total": all,
                    }));
                }
            }
        }
    }

    /// A size as the setup page writes it (1 MB = 1024 x 1024 bytes).
    pub(crate) fn mb(n: u64) -> String {
        format!("{:.0} MB", n as f64 / (1024.0 * 1024.0))
    }

    /// Download (or take from `from`), verify and activate this release's pack.
    /// Returns its dir.
    pub async fn install(
        root: &Path,
        variant: &str,
        target: &str,
        from: Option<&Path>,
        source: &ReleaseSource,
    ) -> Result<PathBuf, PackFailure> {
        let staged = stage(root, variant, target, from, source, bunko_core::VERSION).await?;
        activate_staged(root, &staged).map_err(PackFailure::retry)
    }

    /// The folder one attempt at an install unpacks into: `<root>/.staging-<variant>-<id>`,
    /// its own, and held ([`Attempt`]) until the last one who works in it is done. It is
    /// deleted then, unless the pack was switched in or handed over.
    #[derive(Debug)]
    pub struct StagingDir {
        pub path: PathBuf,
        attempt: Option<Attempt>,
    }

    impl StagingDir {
        fn new(root: &Path, variant: &str) -> std::io::Result<StagingDir> {
            let attempt = Attempt::new(root, &BACKEND_STAGING, variant)?;
            Ok(StagingDir {
                path: root.join(BACKEND_STAGING.name(&attempt.of)),
                attempt: Some(attempt),
            })
        }

        /// The pack stays for the process that waits for this one: its path.
        fn hand_over(dir: Arc<StagingDir>) -> PathBuf {
            let path = dir.path.clone();
            // Nobody else works in it any more: this is the only one.
            if let Some(attempt) = Arc::into_inner(dir).and_then(|mut d| d.attempt.take()) {
                attempt.leave();
            }
            path
        }
    }

    impl Drop for StagingDir {
        fn drop(&mut self) {
            if self.attempt.is_some() && self.path.exists() {
                temp_names::delete_folder(&self.path);
            }
        }
    }

    /// A verified pack waiting in its [`StagingDir`].
    #[derive(Debug, Clone)]
    pub struct StagedPack {
        pub staging: Arc<StagingDir>,
        pub manifest: PackManifest,
    }

    /// Put a staged pack in place as `<root>/<name>` and remove the other packs of its
    /// variant (older releases).
    pub fn activate_staged(root: &Path, staged: &StagedPack) -> Result<PathBuf, String> {
        let dir = pack::activate(&staged.staging.path, root, &staged.manifest.name)
            .map_err(|e| e.to_string())?;
        for (other, m) in pack::installed(root) {
            if m.variant == staged.manifest.variant && other != dir {
                println!("Removing the old {}", other.display());
                remove_replaced(root, &other);
            }
        }
        let _ = std::fs::remove_dir_all(root.join(BACKEND_DOWNLOAD.name("")));
        Ok(dir)
    }

    /// Delete a pack another one replaced: whole, or it stays whole and installed
    /// ([`temp_names::remove_folder`]).
    fn remove_replaced(root: &Path, dir: &Path) {
        if let Err(e) = temp_names::remove_folder(root, dir) {
            println!("Warning: {} could not be removed: {e}", dir.display());
        }
    }

    /// Download (or take from `from`) release `version`'s pack for `variant`, check it
    /// (signature, sha256, every file, the host's requirements, the disk space) and
    /// unpack it into a [`StagingDir`], without touching the installed packs.
    pub async fn stage(
        root: &Path,
        variant: &str,
        target: &str,
        from: Option<&Path>,
        source: &ReleaseSource,
        version: &str,
    ) -> Result<StagedPack, PackFailure> {
        let io = |e: std::io::Error| PackFailure::retry(format!("{}: {e}", root.display()));
        std::fs::create_dir_all(root).map_err(io)?;
        let downloads = root.join(BACKEND_DOWNLOAD.name(""));
        std::fs::create_dir_all(&downloads).map_err(io)?;
        // A stalled connection fails (and `pack::download` tries again) instead of
        // hanging. The read timeout is per read: no `.timeout()`, which would cap the
        // whole multi-gigabyte transfer.
        let client = bunko_update::download_client(bunko_update::READ_TIMEOUT)
            .map_err(PackFailure::retry)?;
        // The attempts of the release reads: the signed manifest, the pack's parts, the
        // NVIDIA wheels.
        let retry = Retry::default();
        let hw = hwdetect::detect();

        // The archive parts and, when signed, the whole-archive checksum.
        let (parts, whole): (Vec<PathBuf>, Option<(String, u64)>) = match from {
            Some(dir) => {
                let files = local_parts(dir, target, variant, version);
                if files.is_empty() {
                    return Err(PackFailure::owner(
                        format!(
                            "no {} in {}",
                            pack_file_name(target, variant, version),
                            dir.display()
                        ),
                        "Put the pack archive of this release in that folder, or install without --from.",
                    ));
                }
                let manifest = dir.join("release.json");
                let whole = if manifest.is_file() && dir.join("release.json.sig").is_file() {
                    let local = ReleaseSource {
                        manifest: manifest.display().to_string(),
                        public_key: source.public_key.clone(),
                    };
                    let a =
                        signed_artifact(&client, &retry, &local, version, target, variant).await?;
                    println!(
                        "Checking {} against the signed release.json",
                        files[0].display()
                    );
                    Some((a.sha256, a.size))
                } else {
                    println!(
                        "Warning: no signed release.json in {}: only pack.json's checksums are checked.",
                        dir.display()
                    );
                    None
                };
                (files, whole)
            }
            None => {
                println!("Release manifest: {}", source.manifest);
                let a = signed_artifact(&client, &retry, source, version, target, variant).await?;
                if let Some(f) = a.requires.as_ref().and_then(|r| unmet_requirements(r, &hw)) {
                    return Err(f);
                }
                let need = a.size + a.external_size + a.installed_size;
                if let Err(e) = bunko_update::auto::check_space(root, need) {
                    return Err(PackFailure::owner(
                        e,
                        format!(
                            "Free disk space where {} is (or move the storage), then try again.",
                            root.display()
                        ),
                    ));
                }
                println!(
                    "Downloading {} ({} archive, {} more from NVIDIA/PyPI, {} on disk)",
                    a.name,
                    mb(a.size),
                    mb(a.external_size),
                    mb(a.installed_size)
                );
                event(serde_json::json!({
                    "stage": "downloading", "variant": variant, "pack": a.name,
                    "done": 0, "total": a.size,
                }));
                let mut files = Vec::new();
                let mut before = 0u64;
                for (i, p) in a.parts.iter().enumerate() {
                    let name = p.url.rsplit('/').next().unwrap_or("pack").to_string();
                    let dest = downloads.join(&name);
                    let at = before;
                    before += p.size;
                    pack::download_with(
                        &client,
                        &p.url,
                        &dest,
                        &p.sha256,
                        p.size,
                        progress_in(
                            format!("{name} [{}/{}]", i + 1, a.parts.len()),
                            Some(("downloading", at, a.size)),
                        ),
                        &retry,
                    )
                    .await
                    .map_err(|e| match e {
                        pack::PackError::Checksum { .. } | pack::PackError::Size { .. } => {
                            PackFailure::retry(format!("{name}: {e} (downloaded again next time)"))
                        }
                        other => PackFailure::retry(format!("{name}: {other}")),
                    })?;
                    files.push(dest);
                }
                (files, Some((a.sha256, a.size)))
            }
        };

        let staging = Arc::new(StagingDir::new(root, variant).map_err(io)?);
        println!("Unpacking and verifying...");
        let staging2 = staging.clone();
        let manifest = bunko_core::mem::spawn_blocking(move || {
            pack::unpack_archive_progress(
                &parts,
                whole.as_ref().map(|(s, n)| (s.as_str(), *n)),
                &staging2.path,
                progress_in("unpacking".into(), Some(("unpacking", 0, 0))),
            )
        })
        .await
        .map_err(PackFailure::retry)?
        .map_err(PackFailure::retry)?;
        if manifest.variant != variant || manifest.target != target {
            return Err(PackFailure::owner(
                format!(
                    "the archive holds a {} pack for {}, not {variant} for {target}",
                    manifest.variant, manifest.target
                ),
                "Use the pack archive of this machine's variant and platform.",
            ));
        }
        if !bunko_engines::torch::abi::release_opens_pack(&manifest.bunko_version, version) {
            return Err(PackFailure::owner(
                format!(
                    "the archive holds the backend pack of mokuro-bunko {}; release {version} opens the packs of {} to {version}",
                    manifest.bunko_version,
                    bunko_engines::torch::abi::OLDEST_PACK_RELEASE
                ),
                format!("Use the pack archive of release {version}."),
            ));
        }
        if let Some(f) = unmet_requirements(&manifest.requires, &hw) {
            return Err(f);
        }

        let local_wheel = |ext: &bunko_update::backend::ExternalArchive| {
            let file = ext.url.rsplit('/').next().unwrap_or(&ext.name).to_string();
            from.map(|d| d.join(&file)).filter(|p| p.is_file())
        };
        // The NVIDIA files an installed pack of this variant already has (an update to
        // the next release): linked from it rather than downloaded again.
        let installed: Vec<PathBuf> = pack::installed(root)
            .into_iter()
            .filter(|(_, m)| m.variant == variant)
            .map(|(d, _)| d)
            .collect();
        let mut fetch = Vec::new();
        for ext in &manifest.external {
            let (e2, st, inst) = (ext.clone(), staging.clone(), installed.clone());
            let reused =
                bunko_core::mem::spawn_blocking(move || pack::reuse_external(&inst, &e2, &st.path))
                    .await
                    .map_err(PackFailure::retry)?
                    .unwrap_or(false);
            if reused {
                println!(
                    "  {} {}: taken from the installed pack",
                    ext.name, ext.version
                );
            } else {
                fetch.push(ext.clone());
            }
        }
        if !fetch.is_empty() {
            let size: u64 = fetch.iter().map(|e| e.size).sum();
            let offline = fetch.iter().all(|e| local_wheel(e).is_some());
            println!(
                "{} {} {} (NVIDIA licence terms; texts in {}/licenses/):",
                if offline { "Unpacking" } else { "Fetching" },
                mb(size),
                match from.filter(|_| offline) {
                    Some(d) => format!("of NVIDIA's packages from {}", d.display()),
                    None => "from NVIDIA's packages on PyPI".to_string(),
                },
                manifest.name
            );
        }
        let fetch_total: u64 = fetch.iter().map(|e| e.size).sum();
        let mut fetched = 0u64;
        for ext in &fetch {
            let at = fetched;
            fetched += ext.size;
            let file = ext.url.rsplit('/').next().unwrap_or(&ext.name).to_string();
            let local = local_wheel(ext);
            let dest = downloads.join(&file);
            let src = match local {
                Some(p) => p.display().to_string(),
                None => ext.url.clone(),
            };
            pack::download_with(
                &client,
                &src,
                &dest,
                &ext.sha256,
                ext.size,
                progress_in(
                    format!("{} {} ({})", ext.name, ext.version, ext.license),
                    Some(("libraries", at, fetch_total)),
                ),
                &retry,
            )
            .await
            .map_err(PackFailure::retry)?;
            let (e2, st) = (ext.clone(), staging.clone());
            bunko_core::mem::spawn_blocking(move || pack::unpack_external(&dest, &e2, &st.path))
                .await
                .map_err(PackFailure::retry)?
                .map_err(PackFailure::retry)?;
        }
        Ok(StagedPack { staging, manifest })
    }
}

#[cfg(all(test, feature = "ocr"))]
pub(crate) mod tests {
    use super::*;
    use std::path::Path;

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    /// The install folder is named by where it was set: the variable when it is set
    /// (blank counts as unset), else the configuration key.
    #[test]
    fn the_install_folder_is_named_by_where_it_was_set() {
        let env = |v: Option<&'static str>| {
            move |k: &str| {
                (k == INSTALL_FROM_ENV)
                    .then_some(v)
                    .flatten()
                    .map(str::to_string)
            }
        };
        assert_eq!(
            install_from_named_by(env(Some("/packs"))),
            "MOKURO_OCR_INSTALL_FROM"
        );
        assert_eq!(install_from_named_by(env(Some("  "))), "ocr.install_from");
        assert_eq!(install_from_named_by(env(None)), "ocr.install_from");
    }

    /// The setup's estimate counts NVIDIA's wheels an install would fetch from PyPI:
    /// not the ones lying in the install folder, not the ones an installed pack of the
    /// same variant has already.
    #[test]
    fn the_estimate_counts_the_nvidia_wheels_to_fetch() {
        let ext = |name: &str, sha: &str, size: u64| {
            serde_json::json!({
                "name": name, "version": "13", "url": format!("https://example.com/{name}.whl"),
                "sha256": sha, "size": size, "license": "LicenseRef-NVIDIA-CUDA-EULA", "files": []
            })
        };
        let manifest = |variant: &str, external: Vec<serde_json::Value>| {
            serde_json::from_value::<bunko_update::backend::PackManifest>(serde_json::json!({
                "format": 1, "name": format!("torch-{variant}-2.13.0"), "variant": variant,
                "torch": "2.13.0", "target": bunko_update::TARGET, "os": "windows",
                "arch": "x86_64", "abi": 1, "library": "", "bunko_version": "0.8.0",
                "files": [], "external": external
            }))
            .unwrap()
        };
        let mb = 1024 * 1024;
        let m = manifest(
            "cu130",
            vec![
                ext("nvidia-cublas", "aa", 900 * mb),
                ext("nvidia-cudnn", "bb", 529 * mb),
            ],
        );
        assert_eq!(external_to_fetch(&m, None, &[]), 1429 * mb);
        // A wheel in the install folder is unpacked from there.
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("nvidia-cudnn.whl"));
        assert_eq!(external_to_fetch(&m, Some(dir.path()), &[]), 900 * mb);
        // One an installed pack of this variant has: taken from it.
        let old = (
            dir.path().join("torch-cu130-old"),
            manifest("cu130", vec![ext("nvidia-cublas", "AA", 900 * mb)]),
        );
        assert_eq!(external_to_fetch(&m, Some(dir.path()), &[old]), 0);
        // Another variant's pack is no source.
        let rocm = (
            dir.path().join("torch-rocm"),
            manifest("rocm7.1", vec![ext("nvidia-cublas", "aa", 900 * mb)]),
        );
        assert_eq!(external_to_fetch(&m, None, &[rocm]), 1429 * mb);
        // A pack that took fewer files from the same wheel (0.8.0-beta.1's cu130 pack:
        // cuDNN's dispatcher alone) is no source for this pack's other files.
        let file = |path: &str| {
            serde_json::json!({"from": format!("nvidia/cudnn/lib/{path}"),
                "path": format!("lib/{path}"), "sha256": "cc", "size": 1})
        };
        let with = |files: Vec<serde_json::Value>| {
            let mut e = ext("nvidia-cudnn", "bb", 529 * mb);
            e["files"] = files.into();
            manifest("cu130", vec![e])
        };
        let new = with(vec![file("libcudnn.so.9"), file("libcudnn_cnn.so.9")]);
        let beta1 = (
            dir.path().join("torch-cu130-beta1"),
            with(vec![file("libcudnn.so.9")]),
        );
        assert_eq!(external_to_fetch(&new, None, &[beta1]), 529 * mb);
        let same = (dir.path().join("torch-cu130-same"), new.clone());
        assert_eq!(external_to_fetch(&new, None, &[same]), 0);
        // The CPU pack fetches nothing.
        assert_eq!(external_to_fetch(&manifest("cpu", vec![]), None, &[]), 0);
    }

    #[test]
    fn a_driver_too_old_for_the_pack_needs_the_owner() {
        let need = bunko_update::backend::Requires {
            nvidia_driver: Some("580.65.06".into()),
            ..Default::default()
        };
        let hw = |d: Option<&str>| crate::hwdetect::Hardware {
            nvidia_driver: d.map(str::to_string),
            ..Default::default()
        };
        assert!(unmet_requirements(&need, &hw(Some("595.58.03"))).is_none());
        assert!(unmet_requirements(&need, &hw(Some("580.65.06"))).is_none());
        let old = unmet_requirements(&need, &hw(Some("570.1"))).unwrap();
        assert!(old.needs_owner);
        assert!(
            old.message
                .contains("needs NVIDIA driver 580.65.06 or newer; this machine has 570.1")
        );
        assert!(old.action.unwrap().starts_with("Update the NVIDIA driver"));
        assert!(unmet_requirements(&need, &hw(None)).unwrap().needs_owner);
        assert!(unmet_requirements(&Default::default(), &hw(None)).is_none());
    }

    #[test]
    fn only_a_pack_this_release_opens_counts_as_installed() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("torch-cpu-2.13.0");
        std::fs::create_dir_all(&pack).unwrap();
        let write = |v: &str| {
            let m = serde_json::json!({
                "format": 1, "name": "torch-cpu-2.13.0", "variant": "cpu", "torch": "2.13.0",
                "target": bunko_update::TARGET, "os": "linux", "arch": "x86_64", "abi": 1,
                "library": "", "bunko_version": v, "files": []
            });
            std::fs::write(pack.join("pack.json"), m.to_string()).unwrap();
        };
        let roots = vec![dir.path().to_path_buf()];
        write("0.0.1");
        assert!(
            find_installed(&roots, "cpu").is_none(),
            "the pack of a release older than OLDEST_PACK_RELEASE"
        );
        write("999.0.0");
        assert!(
            find_installed(&roots, "cpu").is_none(),
            "a newer release's pack"
        );
        write(bunko_core::VERSION);
        assert!(find_installed(&roots, "cpu").is_some());
        // An update from a release that builds the same pack keeps it.
        write(bunko_engines::torch::abi::OLDEST_PACK_RELEASE);
        assert!(find_installed(&roots, "cpu").is_some());
        write("");
        assert!(
            find_installed(&roots, "cpu").is_some(),
            "a development pack"
        );
    }

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |n| {
            pairs
                .iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn automatic_install_is_on_unless_turned_off() {
        assert_eq!(auto_install_setting(lookup(&[])), (true, None));
        for off in ["false", "0", "no", "OFF"] {
            assert_eq!(
                auto_install_setting(lookup(&[("MOKURO_OCR_AUTO_INSTALL", off)])),
                (false, None),
                "{off}"
            );
        }
        assert_eq!(
            auto_install_setting(lookup(&[("MOKURO_OCR_AUTO_INSTALL", "true")])),
            (true, None)
        );
        // 0.5.2's variable: true still means on; its template's `false` never stopped
        // 0.5.2 from installing, so it is noted and ignored.
        assert_eq!(
            auto_install_setting(lookup(&[("OCR_AUTO_INSTALL", "true")])),
            (true, None)
        );
        let (on, note) = auto_install_setting(lookup(&[("OCR_AUTO_INSTALL", "false")]));
        assert!(on);
        assert!(note.unwrap().contains("MOKURO_OCR_AUTO_INSTALL=false"));
        // The new variable decides when both are set; the image sets it to true, and
        // the old `false` is still noted then.
        assert_eq!(
            auto_install_setting(lookup(&[
                ("OCR_AUTO_INSTALL", "true"),
                ("MOKURO_OCR_AUTO_INSTALL", "false")
            ])),
            (false, None)
        );
        let (on, note) = auto_install_setting(lookup(&[
            ("OCR_AUTO_INSTALL", "false"),
            ("MOKURO_OCR_AUTO_INSTALL", "true"),
        ]));
        assert!(on && note.is_some());
        let (on, note) = auto_install_setting(lookup(&[("MOKURO_OCR_AUTO_INSTALL", "maybe")]));
        assert!(on && note.is_some());
    }

    #[test]
    fn an_update_keeps_a_pack_its_release_opens() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("torch-cu130-2.13.0");
        std::fs::create_dir_all(pack.join("lib")).unwrap();
        std::fs::write(pack.join("lib/libtorch.so"), b"1234").unwrap();
        let write = |version: &str, target: &str, size: u64| {
            let m = serde_json::json!({
                "format": 1, "name": "torch-cu130-2.13.0", "variant": "cu130", "torch": "2.13.0",
                "target": target, "os": "linux", "arch": "x86_64", "abi": 1, "library": "",
                "bunko_version": version,
                "files": [{"path": "lib/libtorch.so", "size": size, "sha256": "00"}]
            });
            std::fs::write(pack.join("pack.json"), m.to_string()).unwrap();
        };
        let oldest = bunko_engines::torch::abi::OLDEST_PACK_RELEASE;
        let t = bunko_update::TARGET;
        // A real target that is not this build's (macOS CI builds aarch64-apple-darwin).
        let other = if t == "aarch64-apple-darwin" {
            "x86_64-unknown-linux-gnu"
        } else {
            "aarch64-apple-darwin"
        };
        write(oldest, t, 4);
        let kept = pack_this_release_keeps(&pack, bunko_core::VERSION).unwrap();
        assert_eq!(kept.bunko_version, oldest);
        // Not kept: an older or newer release's, another target's, an incomplete one, or a
        // development pack (an update brings the release's own).
        for (version, target, size) in [
            ("0.0.1", t, 4),
            ("999.0.0", t, 4),
            (oldest, other, 4),
            (oldest, t, 5),
            ("", t, 4),
        ] {
            write(version, target, size);
            assert!(
                pack_this_release_keeps(&pack, bunko_core::VERSION).is_none(),
                "{version} {target} {size}"
            );
        }
        // An unreadable pack.json neither.
        std::fs::write(pack.join("pack.json"), "{").unwrap();
        assert!(pack_this_release_keeps(&pack, bunko_core::VERSION).is_none());
    }

    #[test]
    fn if_needed_keeps_a_fitting_pack() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().to_path_buf()];
        let add = |variant: &str, version: &str| {
            let pack = dir.path().join(format!("torch-{variant}-2.13.0"));
            std::fs::create_dir_all(&pack).unwrap();
            let m = serde_json::json!({
                "format": 1, "name": format!("torch-{variant}-2.13.0"), "variant": variant,
                "torch": "2.13.0", "target": bunko_update::TARGET, "os": "linux",
                "arch": "x86_64", "abi": 1, "library": "", "bunko_version": version,
                "files": []
            });
            std::fs::write(pack.join("pack.json"), m.to_string()).unwrap();
        };
        // Nothing installed: install.
        assert!(already_fits(&roots, "cpu").is_none());
        assert!(already_fits(&roots, "rocm7.1").is_none());
        // The pack of a release this one does not open does not count.
        add("rocm7.1", "0.0.1");
        assert!(already_fits(&roots, "rocm7.1").is_none());
        assert!(already_fits(&roots, "cpu").is_none());
        // This release's GPU pack serves its GPU, and the CPU too (no cpu download)...
        add("rocm7.1", bunko_core::VERSION);
        assert!(
            already_fits(&roots, "rocm7.1")
                .unwrap()
                .starts_with("Already installed")
        );
        let kept = already_fits(&roots, "cpu").unwrap();
        assert!(
            kept.starts_with("Keeping the installed rocm7.1 pack"),
            "{kept}"
        );
        // ...but not another GPU: a new GPU gets its own pack.
        assert!(already_fits(&roots, "cu130").is_none());
        // A cpu pack serves cpu only.
        std::fs::remove_dir_all(dir.path().join("torch-rocm7.1-2.13.0")).unwrap();
        add("cpu", bunko_core::VERSION);
        assert!(already_fits(&roots, "cpu").is_some());
        assert!(already_fits(&roots, "rocm7.1").is_none());
    }

    /// `p`, after checking it lies inside the test's own folder `tmp`: the guard a test
    /// runs before it writes or deletes there, whatever `MOKURO_*` says.
    pub(crate) fn inside(tmp: &Path, p: &Path) -> std::path::PathBuf {
        assert!(
            p.starts_with(tmp),
            "{} is outside the test's folder {}",
            p.display(),
            tmp.display()
        );
        p.to_path_buf()
    }

    /// A pack of this release for `variant` (no files: complete) in `root`.
    pub(crate) fn fake_pack(root: &Path, variant: &str) {
        let name = if variant == VULKAN {
            "vulkan-test".to_string()
        } else {
            format!("torch-{variant}-test")
        };
        let pack = root.join(&name);
        std::fs::create_dir_all(&pack).unwrap();
        let m = serde_json::json!({
            "format": 1, "name": name, "variant": variant, "torch": "2.13.0",
            "target": bunko_update::TARGET, "os": "linux", "arch": "x86_64", "abi": 1,
            "library": "", "bunko_version": bunko_core::VERSION, "files": []
        });
        std::fs::write(pack.join("pack.json"), m.to_string()).unwrap();
    }

    /// [`fake_pack`] built by mokuro-bunko `version`, named so it can sit beside one.
    pub(crate) fn fake_pack_of(root: &Path, variant: &str, version: &str) {
        let name = if variant == VULKAN {
            "vulkan-old".to_string()
        } else {
            format!("torch-{variant}-old")
        };
        let pack = root.join(&name);
        std::fs::create_dir_all(&pack).unwrap();
        let m = serde_json::json!({
            "format": 1, "name": name, "variant": variant, "torch": "2.13.0",
            "target": bunko_update::TARGET, "os": "linux", "arch": "x86_64", "abi": 1,
            "library": "", "bunko_version": version, "files": []
        });
        std::fs::write(pack.join("pack.json"), m.to_string()).unwrap();
    }

    /// Round 3, item 7: an update's prefetch on a CPU without AVX2 and FMA, with an
    /// NVIDIA or AMD card and its pack carried over from a newer machine: the pack is
    /// not brought along (neither kept, loaded nor staged); only the models are fetched.
    #[test]
    fn an_old_cpus_prefetch_brings_no_carried_pack_along() {
        let old = |hw: crate::hwdetect::Hardware| crate::hwdetect::Hardware {
            cpu_below_v3: true,
            ..hw
        };
        let amd = crate::hwdetect::Hardware {
            amd_gfx: vec!["gfx1100".into()],
            ..Default::default()
        };
        for (hw, variant) in [(old(nvidia()), "cu130"), (old(amd), "rocm7.1")] {
            // The carried pack and the staging folder are the test's own, passed in:
            // no `MOKURO_*` setting moves them.
            let dir = tempfile::tempdir().unwrap();
            let backends = inside(dir.path(), &dir.path().join("backends"));
            let target = crate::ocr_target::OcrTarget {
                role: crate::ocr_target::Role::Processor,
                storage: dir.path().join("storage"),
                processor_config: None,
                library: None,
                reason: String::new(),
            };
            fake_pack(&backends, variant);
            let current = backends.join(format!("torch-{variant}-test"));
            assert_eq!(pack_variant(&current).as_deref(), Some(variant));
            let calls = std::cell::Cell::new(0);
            let download = |_: &crate::ocr_target::OcrTarget| -> CmdResult {
                calls.set(calls.get() + 1);
                Ok(())
            };
            let r = prefetch_on(
                &target,
                "http://192.0.2.1/release.json",
                &hw,
                Some(current),
                &backends,
                &download,
            );
            assert!(r.ok && r.message.is_none(), "{variant}: {:?}", r.message);
            assert!(r.pack.is_none(), "{variant}");
            assert_eq!(calls.get(), 1, "{variant}");
            let entries: Vec<_> = std::fs::read_dir(&backends)
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect();
            assert_eq!(entries.len(), 1, "something was staged: {entries:?}");
        }
    }

    /// What the NEW binary's `update prefetch` decides (autoupdate.rs): an update to
    /// 0.8 replaces every 0.7.x pack (O3, packs are tied to the release), and every
    /// 0.8.0-beta.1 pack (beta.1's NVIDIA pack lacks cuDNN's component libraries).
    #[test]
    fn an_update_replaces_every_0_7_and_beta_1_pack() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("torch-cu130-2.13.0");
        std::fs::create_dir_all(pack.join("lib")).unwrap();
        std::fs::write(pack.join("lib/libtorch.so"), b"1234").unwrap();
        let write = |version: &str| {
            let m = serde_json::json!({
                "format": 1, "name": "torch-cu130-2.13.0", "variant": "cu130", "torch": "2.13.0",
                "target": bunko_update::TARGET, "os": "linux", "arch": "x86_64", "abi": 1, "library": "",
                "bunko_version": version,
                "files": [{"path": "lib/libtorch.so", "size": 4, "sha256": "00"}]
            });
            std::fs::write(pack.join("pack.json"), m.to_string()).unwrap();
        };
        for (v, kept) in [
            ("0.7.4", false),
            ("0.7.12", false),
            ("0.8.0-beta.1", false),
            ("0.8.0-beta.2", true),
            ("0.8.0", true),
            ("v0.8.0", true),
        ] {
            write(v);
            assert_eq!(
                pack_this_release_keeps(&pack, "0.8.0").is_some(),
                kept,
                "{v} in 0.8.0"
            );
        }
        for (v, kept) in [
            ("0.7.4", false),
            ("0.7.12", false),
            ("0.8.0-beta.1", false),
            ("0.8.0-beta.2", true),
            ("0.8.0", false),
        ] {
            write(v);
            assert_eq!(
                pack_this_release_keeps(&pack, "0.8.0-beta.2").is_some(),
                kept,
                "{v} in 0.8.0-beta.2"
            );
        }
    }

    /// A binary replaced by hand, or a container recreated on 0.8, over a 0.7.x pack:
    /// the pack does not count as installed, so the install runs before the backend
    /// starts. The Vulkan pack goes through the same floor.
    #[test]
    fn need_installs_over_an_older_release_pack() {
        let hw = nvidia_and_polaris();
        // The libtorch pack this build's target gives the machine: the CPU pack (its
        // NVIDIA driver is too old for CUDA 13; macOS has no CUDA pack anyway).
        let gpu = crate::hwdetect::choose(&hw, bunko_update::TARGET).variant;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        std::fs::write(
            &config,
            format!("storage:\n  base_path: {}\n", dir.path().display()),
        )
        .unwrap();
        let target = || crate::ocr_target::OcrTarget {
            role: crate::ocr_target::Role::Library,
            storage: dir.path().to_path_buf(),
            processor_config: None,
            library: Some(crate::cfgfile::load_effective_quiet(&config).unwrap()),
            reason: String::new(),
        };
        // The guard before the first write: `MOKURO_BACKENDS_DIR` may point elsewhere.
        let backends = inside(dir.path(), &target().backends_dir());
        fake_pack_of(&backends, gpu, "0.7.12");
        match need(&target(), &hw) {
            Need::Install { variant, .. } => assert_eq!(variant, gpu),
            other => panic!("a 0.7.12 pack must not count as installed: {other:?}"),
        }
        assert!(already_fits(std::slice::from_ref(&backends), gpu).is_none());
        assert!(
            already_fits(std::slice::from_ref(&backends), "cpu").is_none(),
            "nor serve the CPU"
        );
        fake_pack(&backends, gpu);
        assert!(!matches!(need(&target(), &hw), Need::Install { .. }));
        // The Vulkan pack goes through the same floor.
        if crate::hwdetect::vulkan_wanted("auto", &hw, bunko_update::TARGET).is_some() {
            fake_pack_of(&backends, VULKAN, "0.7.12");
            let n = need(&target(), &hw);
            assert!(
                matches!(&n, Need::Extra { variant, .. } if variant == VULKAN),
                "{n:?}"
            );
        }
    }

    /// A 0.8.0-beta.1 pack in the folder this release's pack also uses
    /// (`torch-<variant>-2.13.0`): not installed for start-up, `--if-needed` or an
    /// update's prefetch, so it is replaced (beta.1's NVIDIA pack lacks cuDNN's
    /// component libraries). This release's own pack in that folder is kept.
    #[test]
    fn a_beta_1_pack_in_the_same_folder_is_replaced() {
        let hw = nvidia();
        let gpu = crate::hwdetect::choose(&hw, bunko_update::TARGET).variant;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        std::fs::write(
            &config,
            format!("storage:\n  base_path: {}\n", dir.path().display()),
        )
        .unwrap();
        let target = || crate::ocr_target::OcrTarget {
            role: crate::ocr_target::Role::Library,
            storage: dir.path().to_path_buf(),
            processor_config: None,
            library: Some(crate::cfgfile::load_effective_quiet(&config).unwrap()),
            reason: String::new(),
        };
        // The guard before the first write: `MOKURO_BACKENDS_DIR` may point elsewhere.
        let backends = inside(dir.path(), &target().backends_dir());
        let name = format!("torch-{gpu}-2.13.0");
        let pack = backends.join(&name);
        std::fs::create_dir_all(pack.join("lib")).unwrap();
        std::fs::write(pack.join("lib/libtorch.so"), b"1234").unwrap();
        let write = |version: &str| {
            let m = serde_json::json!({
                "format": 1, "name": name, "variant": gpu, "torch": "2.13.0",
                "target": bunko_update::TARGET, "os": "linux", "arch": "x86_64", "abi": 1,
                "library": "", "bunko_version": version,
                "files": [{"path": "lib/libtorch.so", "size": 4, "sha256": "00"}]
            });
            std::fs::write(pack.join("pack.json"), m.to_string()).unwrap();
        };
        let roots = vec![backends.clone()];
        write("0.8.0-beta.1");
        match need(&target(), &hw) {
            Need::Install { variant, .. } => assert_eq!(variant, gpu),
            other => panic!("a beta.1 pack must not count as installed: {other:?}"),
        }
        assert!(find_installed(&roots, gpu).is_none());
        assert!(already_fits(&roots, gpu).is_none());
        assert!(already_fits(&roots, "cpu").is_none(), "nor serve the CPU");
        assert!(pack_this_release_keeps(&pack, bunko_core::VERSION).is_none());
        write(bunko_core::VERSION);
        assert!(!matches!(need(&target(), &hw), Need::Install { .. }));
        assert!(find_installed(&roots, gpu).is_some());
        assert!(pack_this_release_keeps(&pack, bunko_core::VERSION).is_some());
    }

    /// An NVIDIA machine whose driver takes the cu130 pack.
    pub(crate) fn nvidia() -> crate::hwdetect::Hardware {
        crate::hwdetect::Hardware {
            nvidia_driver: Some("595.58.03".into()),
            nvidia_gpus: vec!["NVIDIA GeForce RTX 4090".into()],
            ..Default::default()
        }
    }

    /// An NVIDIA card whose driver is too old for CUDA 13 beside an AMD Polaris card: no
    /// libtorch pack covers the machine, so it wants the Vulkan pack. With the cu130 pack
    /// picked by hand ([`cu130_picked_by_hand`]) the Vulkan pack is an extra beside it.
    pub(crate) fn nvidia_and_polaris() -> crate::hwdetect::Hardware {
        crate::hwdetect::Hardware {
            nvidia_driver: Some("550.120".into()),
            amd_gfx: vec!["gfx803".into()],
            ..nvidia()
        }
    }

    /// [`nvidia_and_polaris`] with cu130 picked by hand at the last install (the setup
    /// wizard): since one covered GPU keeps a machine off the Vulkan pack, this is how a
    /// GPU libtorch pack and the optional Vulkan pack meet.
    pub(crate) fn cu130_picked_by_hand(backends: &Path) {
        HardwareRecord {
            auto_variant: crate::hwdetect::choose(&nvidia_and_polaris(), bunko_update::TARGET)
                .variant
                .into(),
            reason: String::new(),
            chosen: Some("cu130".into()),
        }
        .write(backends);
    }

    /// The Vulkan pack beside the libtorch pack is optional: a machine whose libtorch
    /// pack is in place lacks no backend without it, so
    /// nothing that waits for a backend may wait for it.
    #[test]
    fn a_missing_vulkan_pack_is_no_missing_backend() {
        let hw = nvidia_and_polaris();
        if crate::hwdetect::vulkan_wanted("auto", &hw, bunko_update::TARGET).is_none() {
            return; // No Vulkan pack on this platform.
        }
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        std::fs::write(
            &config,
            format!("storage:\n  base_path: {}\n", dir.path().display()),
        )
        .unwrap();
        let target = || crate::ocr_target::OcrTarget {
            role: crate::ocr_target::Role::Library,
            storage: dir.path().to_path_buf(),
            processor_config: None,
            library: Some(crate::cfgfile::load_effective_quiet(&config).unwrap()),
            reason: String::new(),
        };
        // The guard before the first write: `MOKURO_BACKENDS_DIR` may point elsewhere.
        let backends = inside(dir.path(), &target().backends_dir());
        cu130_picked_by_hand(&backends);
        // No pack: the libtorch one is what is missing.
        match need(&target(), &hw) {
            Need::Install { variant, .. } => assert_eq!(variant, "cu130"),
            other => panic!("{other:?}"),
        }
        // The cu130 pack in place, the Vulkan pack missing: no backend is missing.
        fake_pack(&backends, "cu130");
        let n = need(&target(), &hw);
        assert!(
            !matches!(n, Need::Install { .. }),
            "the optional Vulkan pack counts as a missing backend: {n:?}"
        );
        assert!(
            matches!(&n, Need::Extra { variant, have, route: false, .. } if variant == VULKAN && have.contains("torch-cu130-test")),
            "{n:?}"
        );
        // Pinned to Vulkan, the libtorch choice is the CPU floor: the Vulkan pack is
        // the machine's GPU route, and its first fetch is waited for.
        std::fs::write(
            &config,
            format!(
                "storage:\n  base_path: {}\nocr:\n  backend: vulkan\n",
                dir.path().display()
            ),
        )
        .unwrap();
        let n = need(&target(), &hw);
        assert!(
            matches!(&n, Need::Extra { variant, route: true, .. } if variant == VULKAN),
            "{n:?}"
        );
        std::fs::write(
            &config,
            format!("storage:\n  base_path: {}\n", dir.path().display()),
        )
        .unwrap();
        // Both in place: nothing at all.
        fake_pack(&backends, VULKAN);
        assert!(matches!(need(&target(), &hw), Need::Satisfied(_)));
    }

    /// A text-box engine reads on ONNX Runtime on the CPU: a CPU-only library of them
    /// installs no pack it never uses, and a GPU host still installs the GPU pack before
    /// OCR starts. A row on the AnimeText block detector is the same (L10).
    #[test]
    fn a_text_box_library_needs_a_pack_only_for_a_gpu() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        // `rows` are YAML flow-mapping bodies; the first row is the primary.
        let library = |rows: &[&str]| {
            let mut yaml = format!(
                "storage:\n  base_path: {}\nocr:\n  generations:\n",
                dir.path().display()
            );
            for (i, row) in rows.iter().enumerate() {
                yaml += &format!(
                    "    - {{name: g{i}, {row}, primary: {}, enabled: true}}\n",
                    i == 0
                );
            }
            std::fs::write(&config, yaml).unwrap();
            crate::ocr_target::OcrTarget {
                role: crate::ocr_target::Role::Library,
                storage: dir.path().to_path_buf(),
                processor_config: None,
                library: Some(crate::cfgfile::load_effective_quiet(&config).unwrap()),
                reason: String::new(),
            }
        };
        // Whether this build's target has a CUDA pack for the NVIDIA host (not macOS).
        #[cfg(feature = "nc-models")]
        let cuda = crate::hwdetect::choose(&nvidia(), bunko_update::TARGET).variant == "cu130";
        let rows = |engine: &str| library(&[&format!("engine: {engine}")]);
        #[cfg(feature = "nc-models")]
        {
            assert!(!needs_backend(
                &rows("nar-small"),
                "cpu",
                &crate::hwdetect::Hardware::default()
            ));
            assert!(!needs_backend(
                &rows("charspot-small"),
                "cpu",
                &crate::hwdetect::Hardware::default()
            ));
            assert!(needs_backend(
                &rows("nar-small"),
                "cu130",
                &crate::hwdetect::Hardware::default()
            ));
            assert!(needs_backend(
                &rows("charspot-small"),
                "rocm7.1",
                &crate::hwdetect::Hardware::default()
            ));
            // On the CPU, need() says Satisfied, not Install.
            let n = need(&rows("nar-small"), &crate::hwdetect::Hardware::default());
            assert!(matches!(n, Need::Satisfied(_)), "{n:?}");
            // With an NVIDIA GPU, the pack is installed before OCR starts.
            let n = need(&rows("nar-small"), &nvidia());
            if cuda {
                assert!(
                    matches!(&n, Need::Install { variant, .. } if variant == "cu130"),
                    "{n:?}"
                );
            } else {
                assert!(matches!(n, Need::Satisfied(_)), "{n:?}");
            }
        }
        #[cfg(all(feature = "nc-models", feature = "gpl-models"))]
        {
            // L10: a ppocr-manga row plus a row on the AnimeText detector needs the GPU
            // pack on a GPU host, and no pack on a CPU-only host.
            let at = || {
                library(&[
                    "engine: ppocr-manga",
                    "engine: charspot-small, detector: animetext-blocks",
                ])
            };
            assert!(needs_backend(
                &at(),
                "cu130",
                &crate::hwdetect::Hardware::default()
            ));
            assert!(needs_backend(
                &at(),
                "rocm7.1",
                &crate::hwdetect::Hardware::default()
            ));
            assert!(!needs_backend(
                &at(),
                "cpu",
                &crate::hwdetect::Hardware::default()
            ));
            let n = need(&at(), &nvidia());
            if cuda {
                assert!(
                    matches!(&n, Need::Install { variant, .. } if variant == "cu130"),
                    "{n:?}"
                );
            } else {
                assert!(matches!(n, Need::Satisfied(_)), "{n:?}");
            }
            let n = need(&at(), &crate::hwdetect::Hardware::default());
            assert!(matches!(n, Need::Satisfied(_)), "{n:?}");
        }
        #[cfg(feature = "gpl-models")]
        {
            // ppocr-manga brings its own detector: a `detector:` on its row is ignored,
            // so the row reads with ppocr-manga and needs no pack anywhere.
            let pp = library(&["engine: ppocr-manga, detector: animetext-blocks"]);
            assert_eq!(
                pp.library.as_ref().unwrap().ocr.generations[0].effective_detector(),
                "ppocr-manga"
            );
            assert!(!needs_backend(
                &pp,
                "cu130",
                &crate::hwdetect::Hardware::default()
            ));
        }
        assert!(needs_backend(
            &rows("hayai-nova"),
            "cpu",
            &crate::hwdetect::Hardware::default()
        ));
        assert!(needs_backend(
            &rows("paddle-manga"),
            "cpu",
            &crate::hwdetect::Hardware::default()
        ));
        assert!(!needs_backend(
            &rows("ppocr-manga"),
            "cu130",
            &crate::hwdetect::Hardware::default()
        ));
    }

    /// I7: on an x86-64 CPU without AVX2 and FMA the cpu pack runs nothing, so the
    /// default hayai-nova row asks for no pack there (the install neither fetches nor
    /// waits for one); a GPU pack still serves it.
    #[test]
    fn a_cpu_without_avx2_needs_no_pack_whatever_the_card() {
        let old = |hw: crate::hwdetect::Hardware| crate::hwdetect::Hardware {
            cpu_below_v3: true,
            ..hw
        };
        let amd = crate::hwdetect::Hardware {
            amd_gfx: vec!["gfx1100".into()],
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        std::fs::write(
            &config,
            format!(
                "storage:\n  base_path: {}\nocr:\n  generations:\n    - {{name: g0, engine: hayai-nova, primary: true, enabled: true}}\n",
                dir.path().display()
            ),
        )
        .unwrap();
        let target = |role| crate::ocr_target::OcrTarget {
            role,
            storage: dir.path().to_path_buf(),
            processor_config: None,
            library: (role == crate::ocr_target::Role::Library)
                .then(|| crate::cfgfile::load_effective_quiet(&config).unwrap()),
            reason: String::new(),
        };
        let hayai = target(crate::ocr_target::Role::Library);
        let processor = target(crate::ocr_target::Role::Processor);
        // A card no libtorch pack covers (Polaris): the Vulkan pack's case.
        let polaris = crate::hwdetect::Hardware {
            amd_gfx: vec!["gfx803".into()],
            ..Default::default()
        };
        // A CPU that runs the packs: the covered cards' packs are needed.
        assert!(needs_backend(&hayai, "cu130", &nvidia()));
        assert!(needs_backend(&hayai, "rocm7.1", &amd));
        for hw in [
            old(nvidia()),
            old(amd),
            old(polaris),
            old(Default::default()),
        ] {
            for variant in ["cpu", "cu130", "rocm7.1", VULKAN] {
                assert!(!needs_backend(&hayai, variant, &hw), "{variant} {hw:?}");
            }
            match need(&hayai, &hw) {
                Need::Satisfied(why) => {
                    assert!(why.contains(bunko_ocr::models::CPU_REFUSAL), "{why}")
                }
                n => panic!("{n:?}"),
            }
            assert!(!needs_backend(&processor, "cu130", &hw));
        }
        assert!(needs_backend(&processor, "cpu", &Default::default()));
    }

    /// Round 3, item 1: a pack variant asked for by hand on a CPU without AVX2 and FMA
    /// keeps the sentence and stages nothing; the models follow what the same command
    /// does where the pack already fits: fetched, not with `--no-models`.
    #[test]
    fn an_old_cpu_refuses_a_hand_picked_pack_and_fetches_models_as_asked() {
        // The install's folder is the test's own (`--dir`), and so is the storage: no
        // config file or `MOKURO_*` setting moves the lock or the marker.
        let dir = tempfile::tempdir().unwrap();
        let backends = inside(dir.path(), &dir.path().join("backends"));
        let target = crate::cmd::models::tests::library_with(
            &dir.path().join("storage"),
            &[(bunko_engines::models::PPOCR, None)],
        );
        let old = crate::hwdetect::Hardware {
            cpu_below_v3: true,
            ..Default::default()
        };
        let calls = std::cell::Cell::new(0);
        let download = |_: &crate::ocr_target::OcrTarget| -> CmdResult {
            calls.set(calls.get() + 1);
            Ok(())
        };
        for (variant, no_models, fetched) in [
            ("cu130", true, 0),
            ("rocm7.1", true, 0),
            (VULKAN, true, 0),
            ("cu130", false, 1),
            ("cpu", false, 2),
        ] {
            let args = InstallOcrArgs {
                variant: Some(variant.into()),
                no_models,
                dir: Some(backends.clone()),
                ..Default::default()
            };
            install_for(&target, &args, &old, &download).unwrap();
            assert_eq!(calls.get(), fetched, "{variant} --no-models {no_models}");
            assert!(bunko_update::backend::installed(&backends).is_empty());
        }
    }

    /// #181 item 5: with downloads off the marker of a failed models install alone
    /// schedules nothing, since no automatic install could fetch (an install folder
    /// supplies files only through a download), and the marker stays for when they
    /// are on again. With downloads on, the marker alone schedules the models.
    #[test]
    fn with_downloads_off_the_marker_alone_schedules_no_models() {
        let dir = tempfile::tempdir().unwrap();
        let root = inside(dir.path(), &dir.path().join("backends"));
        let storage = dir.path().join("storage");
        let target = crate::cmd::models::tests::library_with(
            &storage,
            &[(bunko_engines::models::PPOCR, None)],
        );
        // Every file in place: only the marker says the models are wanted.
        let on = crate::cmd::models::tests::store_in(&storage, true);
        let (rows, _) = crate::cmd::models::split_refused(
            crate::cmd::models::wanted_rows(&target, None),
            false,
        );
        for id in crate::cmd::models::row_files(&target, None, &rows, false) {
            let f = on.manifest().get(id).unwrap();
            let p = inside(dir.path(), &on.store_path(f));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::File::create(&p).unwrap().set_len(f.size).unwrap();
        }
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(MODELS_INCOMPLETE), bunko_core::VERSION).unwrap();
        assert!(models_wanted_in(&target, &root, &on, false));
        let off = crate::cmd::models::tests::store_in(&storage, false);
        assert!(!models_wanted_in(&target, &root, &off, false));
        assert!(models_incomplete(&root), "the marker was removed");
    }

    /// Round 3, item 4: on a CPU without AVX2 and FMA a saved choice (cu130 picked by
    /// hand when the hardware called for cpu) is not restored, and `--list` says no
    /// pack is used there instead of "Would install: cpu".
    #[test]
    fn an_old_cpu_restores_no_saved_choice_and_lists_no_pack() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("backends");
        HardwareRecord {
            auto_variant: "cpu".into(),
            reason: String::new(),
            chosen: Some("cu130".into()),
        }
        .write(&root);
        let target = crate::ocr_target::OcrTarget {
            role: crate::ocr_target::Role::Processor,
            storage: dir.path().to_path_buf(),
            processor_config: None,
            library: None,
            reason: String::new(),
        };
        let newer = crate::hwdetect::Hardware::default();
        let old = crate::hwdetect::Hardware {
            cpu_below_v3: true,
            ..Default::default()
        };
        // Where packs run, the hand-picked variant is kept.
        assert_eq!(wanted_choice(&target, &newer, &root).variant, "cu130");
        let w = wanted_choice(&target, &old, &root);
        assert_eq!(w.variant, "cpu");
        assert!(
            w.reason.contains(bunko_ocr::models::CPU_REFUSAL),
            "{}",
            w.reason
        );
        let line = would_install(&old, &w);
        assert!(line.starts_with("Would install: no backend pack"), "{line}");
        assert!(line.contains(bunko_ocr::models::CPU_REFUSAL), "{line}");
        assert_eq!(
            would_install(&newer, &wanted_choice(&target, &newer, &root)),
            "Would install: cu130 (cu130 picked at the last install)"
        );
    }

    #[test]
    fn finds_the_ocr_files_bundled_with_the_program() {
        let dir = tempfile::tempdir().unwrap();
        // The macOS app: Contents/MacOS/mokuro-bunko + Contents/Resources/ocr-offline.
        let app = dir.path().join("Mokuro Bunko.app/Contents");
        let macos = app.join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        assert_eq!(bundled_offline_in(&macos), None);
        let offline = app.join("Resources/ocr-offline");
        // A folder without a pack archive does not count.
        touch(&offline.join("hayai-nova_config.json"));
        assert_eq!(bundled_offline_in(&macos), None);
        touch(&offline.join("mokuro-bunko-backend-0.7.0-macos-cpu.tar.zst"));
        assert_eq!(bundled_offline_in(&macos), Some(offline));
        assert_eq!(
            local_parts(
                &app.join("Resources/ocr-offline"),
                "aarch64-apple-darwin",
                "cpu",
                "0.7.0"
            ),
            [app.join("Resources/ocr-offline/mokuro-bunko-backend-0.7.0-macos-cpu.tar.zst")]
        );

        // Elsewhere: ocr-offline next to the executable (split archives count too).
        let plain = dir.path().join("mb");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(bundled_offline_in(&plain), None);
        touch(&plain.join("ocr-offline/mokuro-bunko-backend-0.7.0-linux-x64-rocm7.1.tar.zst.001"));
        assert_eq!(bundled_offline_in(&plain), Some(plain.join("ocr-offline")));
        touch(&plain.join("ocr-offline/mokuro-bunko-backend-0.7.0-linux-x64-rocm7.1.tar.zst.002"));
        assert_eq!(
            local_parts(
                &plain.join("ocr-offline"),
                "x86_64-unknown-linux-gnu",
                "rocm7.1",
                "0.7.0"
            )
            .len(),
            2
        );
        // `Resources/` is only looked at inside an app bundle.
        let outside = dir.path().join("lib/bin");
        std::fs::create_dir_all(&outside).unwrap();
        touch(
            &dir.path()
                .join("lib/Resources/ocr-offline/mokuro-bunko-backend-0.7.0-macos-cpu.tar.zst"),
        );
        assert_eq!(bundled_offline_in(&outside), None);
    }
}
