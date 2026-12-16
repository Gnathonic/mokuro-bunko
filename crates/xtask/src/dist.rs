//! `xtask dist`: build one target/flavor and package it as a release archive.

use crate::archive;
use crate::licenses;
use crate::names::{self, BIN, Build, Ep, Flavor, WINDOW_BIN, WINDOW_FEATURES, WINDOW_PKG};
use crate::util;
use anyhow::{Context, Result, bail};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[derive(Debug, clap::Args)]
pub struct DistArgs {
    /// Rust target triple (default: the host).
    #[arg(long)]
    pub target: Option<String>,
    #[arg(long, value_enum)]
    pub flavor: Flavor,
    /// ONNX Runtime GPU execution provider for a full build (default: none, the release
    /// build; GPUs use the libtorch packs). `cuda` makes an unreleased `full-cuda`.
    #[arg(long, value_enum)]
    pub ep: Option<Ep>,
    /// Output directory for the archive.
    #[arg(long, default_value = "dist")]
    pub out: PathBuf,
    /// Build with `cargo zigbuild` (cross-compiling the musl/aarch64 targets).
    #[arg(long)]
    pub zig: bool,
    /// Pass `--locked` to cargo (CI).
    #[arg(long)]
    pub locked: bool,
    /// Windows: do not ship the Visual C++ runtime DLLs the executable imports next to
    /// it (they are then needed from the system, the "VC++ Redistributable").
    #[arg(long)]
    pub no_vc_runtime: bool,
    /// Package an existing build instead of running cargo (expects the binary in the
    /// target directory).
    #[arg(long)]
    pub no_build: bool,
    /// Don't run `--version` on the packaged binary even when the host can.
    #[arg(long)]
    pub no_smoke: bool,
    /// Package even if a dependency's licence is copyleft (never for a release).
    #[arg(long)]
    pub allow_copyleft: bool,
    /// Shared libraries next to the binary whose names contain one of these strings are
    /// left out (TensorRT providers: unused and very large).
    #[arg(long, value_delimiter = ',', default_value = "tensorrt")]
    pub exclude_lib: Vec<String>,
    /// Build without the desktop tray (the `tray` feature) and leave its files out (menu
    /// and autostart entries, icons, the macOS .app, the Windows app build). The Dockerfiles
    /// pass this: images have no desktop.
    #[arg(long)]
    pub no_tray: bool,
    /// Build without the models whose weights are not under a permissive licence (the
    /// `gpl-models` and `nc-models` features): the build neither offers, downloads nor
    /// runs them. For distribution where those licences are a problem.
    #[arg(long)]
    pub permissive_models: bool,
    /// Also build Bunko's window (`mokuro-bunko-window`: crates/bunko-window with its web
    /// view, docs/rust-port/GUI.md §8) and ship it beside the program. Desktop builds
    /// only; on Linux the build needs WebKitGTK 4.1's development files.
    #[arg(long, conflicts_with = "window_bin")]
    pub window: bool,
    /// Ship this `mokuro-bunko-window`, built elsewhere for the same target, beside the
    /// program (the Linux release: built on a runner with WebKitGTK 4.1, packaged in
    /// the manylinux container).
    #[arg(long)]
    pub window_bin: Option<PathBuf>,
}

/// Returns the archive written.
pub fn run(args: &DistArgs) -> Result<PathBuf> {
    let root = util::workspace_root();
    let host = util::host_triple()?;
    let target = args.target.clone().unwrap_or_else(|| host.clone());
    let mut build = Build::new(&target, args.flavor, args.ep)?;
    build.no_tray = args.no_tray;
    build.permissive_models = args.permissive_models;
    let version = util::workspace_version(&root)?;
    let out_dir = if args.out.is_absolute() {
        args.out.clone()
    } else {
        root.join(&args.out)
    };
    std::fs::create_dir_all(&out_dir)?;

    eprintln!(
        "==> mokuro-bunko {version} for {target} ({})",
        build.manifest_flavor()
    );
    let (exe, native_dirs) = if args.no_build {
        let exe = util::target_dir(&root)
            .join(&target)
            .join("release")
            .join(build.exe_name());
        if !exe.is_file() {
            bail!("--no-build: {} does not exist", exe.display());
        }
        (exe, Vec::new())
    } else {
        cargo_build(&root, &build, args)?
    };

    // Bunko's window: built here, or the one given. Without either the archive is as
    // before (the pages open in the browser).
    let window = if args.window || args.window_bin.is_some() {
        if !build.has_tray() {
            bail!("Bunko's window ships only in a desktop build (with the tray)");
        }
        Some(match &args.window_bin {
            Some(bin) => {
                if !bin.is_file() {
                    bail!("--window-bin: {} does not exist", bin.display());
                }
                bin.clone()
            }
            None if args.no_build => {
                let bin = util::target_dir(&root)
                    .join(&target)
                    .join("release")
                    .join(build.window_exe_name());
                if !bin.is_file() {
                    bail!("--no-build --window: {} does not exist", bin.display());
                }
                bin
            }
            None => cargo_build_window(&root, &build, args)?,
        })
    } else {
        None
    };

    // Licences first: a copyleft dependency stops the release before anything is written.
    let report = licenses::collect(&root, &build, &version, &native_dirs, window.is_some())?;
    for c in report.unknown() {
        eprintln!(
            "warning: {} {} has an unreviewed licence: {}",
            c.name, c.version, c.license
        );
    }
    for c in report.missing_text() {
        eprintln!(
            "warning: {} {} ships no licence file ({})",
            c.name, c.version, c.license
        );
    }
    let copyleft = report.copyleft();
    if !copyleft.is_empty() {
        let list: Vec<_> = copyleft
            .iter()
            .map(|c| format!("{} {} ({})", c.name, c.version, c.license))
            .collect();
        if args.allow_copyleft {
            eprintln!(
                "warning: copyleft dependencies (allowed by --allow-copyleft): {}",
                list.join(", ")
            );
        } else {
            bail!("copyleft dependencies must not ship: {}", list.join(", "));
        }
    }
    eprintln!(
        "    {} third-party crates, all licences classified permissive: {}",
        report.components.len(),
        report.unknown().is_empty()
    );

    let stem = build.archive_stem(&version);
    let stage_root = out_dir.join(".stage");
    let stage = stage_root.join(&stem);
    if stage.exists() {
        std::fs::remove_dir_all(&stage)?;
    }
    std::fs::create_dir_all(&stage)?;

    let desktop = build.has_tray();
    // Windows with the tray: the console build is `mokuro-bunko-cli.exe` and the app
    // `mokuro-bunko.exe` (the same build with the GUI subsystem, stage_desktop). Every
    // other build: the one program.
    let cli_dir = stage.clone();
    let staged_cli = cli_dir.join(if build.is_windows() && desktop {
        names::WINDOWS_CLI_EXE.to_string()
    } else {
        build.exe_name()
    });
    std::fs::copy(&exe, &staged_cli).with_context(|| format!("copying {}", exe.display()))?;
    let staged_window = cli_dir.join(build.window_exe_name());
    if let Some(bin) = &window {
        std::fs::copy(bin, &staged_window).with_context(|| format!("copying {}", bin.display()))?;
        eprintln!("    {} (Bunko's window)", build.window_exe_name());
    }
    for dir in &native_dirs {
        for lib in shared_libs(dir, &args.exclude_lib, build.ep, build.is_windows())? {
            let name = lib.file_name().context("library name")?;
            // fs::copy follows ort's symlinks, so the archive holds real files.
            std::fs::copy(&lib, cli_dir.join(name))?;
            eprintln!("    bundling {}", name.to_string_lossy());
        }
    }
    let mut third_party = report.markdown.clone();
    if build.is_windows() && !args.no_vc_runtime {
        let mut wanted = crate::vcredist::imported_by(&exe)?;
        // The ONNX Runtime DLL the program carries and writes out loads its C++ runtime
        // from beside the program too.
        for dir in &native_dirs {
            let dll = dir.join("onnxruntime.dll");
            if dll.is_file() {
                for name in crate::vcredist::imported_by(&dll)? {
                    if !wanted.iter().any(|w| w.eq_ignore_ascii_case(&name)) {
                        wanted.push(name);
                    }
                }
            }
        }
        if let Some(bin) = &window {
            for dll in crate::vcredist::imported_by(bin)? {
                if !wanted.iter().any(|w| w.eq_ignore_ascii_case(&dll)) {
                    wanted.push(dll);
                }
            }
        }
        let names: Vec<&str> = wanted.iter().map(String::as_str).collect();
        for dll in crate::vcredist::find(&names)? {
            let name = dll.file_name().context("dll name")?;
            std::fs::copy(&dll, cli_dir.join(name))?;
            eprintln!("    bundling {} (VC++ runtime)", name.to_string_lossy());
        }
        if !names.is_empty() {
            third_party.push_str(&format!(
                "\n\n## Microsoft Visual C++ runtime\n\n{}\n",
                crate::vcredist::NOTICE
            ));
        }
    }
    stage_docs(&root, &build, &version, &stage, &third_party)?;
    if desktop {
        stage_desktop(&root, &build, &version, &stage)?;
    }

    if !args.no_smoke && util::can_run(&host, &target) {
        smoke_test(&staged_cli, &version, &build)?;
        if build.is_windows() && desktop {
            smoke_test(&stage.join(names::WINDOWS_GUI_EXE), &version, &build)?;
        }
        // A window built elsewhere was tested where it was built (here it may lack its
        // libraries: the manylinux container has no WebKitGTK 4.1).
        if window.is_some() && args.window_bin.is_none() {
            smoke_test_window(&staged_window, &version)?;
        }
    }

    let archive = out_dir.join(build.archive_name(&version));
    if build.is_windows() {
        archive::write_zip(&stage, &stem, &archive)?;
    } else {
        archive::write_tar_gz(&stage, &stem, &archive, util::build_epoch())?;
    }
    std::fs::remove_dir_all(&stage)?;
    let _ = std::fs::remove_dir(&stage_root);
    // No `.sha256` next to it: SHA256SUMS and the signed release.json have the checksums.
    let (sha256, size) = util::sha256_file(&archive)?;
    println!("{}  {sha256}  {size} bytes", archive.display());
    Ok(archive)
}

/// Run cargo; return the built executable and the ONNX Runtime prebuilt directories that
/// ort-sys linked from (their shared libraries are bundled).
fn cargo_build(root: &Path, build: &Build, args: &DistArgs) -> Result<(PathBuf, Vec<PathBuf>)> {
    let mut cmd = util::cargo();
    cmd.current_dir(root);
    cmd.arg(if args.zig { "zigbuild" } else { "build" });
    cmd.args([
        "--release",
        "-p",
        BIN,
        "--bin",
        BIN,
        "--target",
        &build.target,
        "--message-format=json-render-diagnostics",
    ]);
    if args.locked {
        cmd.arg("--locked");
    }
    let (no_default, features) = build.cargo_features();
    if no_default {
        cmd.arg("--no-default-features");
    }
    if !features.is_empty() {
        cmd.args(["--features", &features.join(",")]);
    }
    if build.ep == Ep::Cuda && std::env::var_os("ORT_CUDA_VERSION").is_none() {
        // ort ships CUDA 13 builds of ONNX Runtime only; say so instead of letting its
        // build script guess from the build machine.
        cmd.env("ORT_CUDA_VERSION", "13");
    }
    if build.flavor == Flavor::Full && build.target.contains("-linux-gnu") {
        // ONNX Runtime dlopen()s its provider libraries (CUDA) by bare name; an $ORIGIN
        // runpath finds them next to the real executable, even through a symlink.
        let var = format!(
            "CARGO_TARGET_{}_RUSTFLAGS",
            build.target.to_uppercase().replace(['-', '.'], "_")
        );
        let mut flags = std::env::var(&var).unwrap_or_default();
        if !flags.contains("rpath") {
            flags.push_str(" -C link-arg=-Wl,-rpath,$ORIGIN");
        }
        cmd.env(var, flags.trim());
    }
    cmd.stdout(Stdio::piped());
    eprintln!("+ {cmd:?}");
    let mut child = cmd.spawn().context("starting cargo")?;
    let stdout = child.stdout.take().context("cargo stdout")?;
    let mut exe = None;
    let mut native = Vec::new();
    for line in std::io::BufReader::new(stdout).lines() {
        let line = line?;
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match msg["reason"].as_str() {
            Some("compiler-artifact")
                if msg["target"]["name"] == BIN && msg["executable"].is_string() =>
            {
                exe = msg["executable"].as_str().map(PathBuf::from);
            }
            // bunko-ocr's build script leaves Microsoft's ONNX Runtime (the library the
            // program carries on x86_64 Windows and Linux) with its licence and notice
            // files in `$OUT_DIR/onnxruntime`.
            Some("build-script-executed")
                if msg["package_id"]
                    .as_str()
                    .is_some_and(|id| id.contains("bunko-ocr")) =>
            {
                if let Some(out) = msg["out_dir"].as_str() {
                    let dir = PathBuf::from(out).join("onnxruntime");
                    if dir.is_dir() && !native.contains(&dir) {
                        native.push(dir);
                    }
                }
            }
            Some("build-script-executed")
                if msg["package_id"]
                    .as_str()
                    .is_some_and(|id| id.contains("ort-sys")) =>
            {
                for p in msg["linked_paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.as_str())
                {
                    let dir = PathBuf::from(p.split_once('=').map_or(p, |(_, d)| d));
                    if dir.is_dir() && !native.contains(&dir) {
                        native.push(dir);
                    }
                }
            }
            _ => {}
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("cargo build failed: {status}");
    }
    let exe = exe.context("cargo reported no mokuro-bunko executable")?;
    if build.flavor == Flavor::Full && native.is_empty() {
        eprintln!(
            "warning: ort-sys reported no ONNX Runtime library directory for this full build; \
             the third-party notices will lack the licence and notice files shipped with \
             ONNX Runtime"
        );
    }
    Ok((exe, native))
}

/// Build Bunko's window for `build`'s target, with its web view; return the program.
fn cargo_build_window(root: &Path, build: &Build, args: &DistArgs) -> Result<PathBuf> {
    let mut cmd = util::cargo();
    cmd.current_dir(root);
    cmd.arg(if args.zig { "zigbuild" } else { "build" });
    cmd.args([
        "--release",
        "-p",
        WINDOW_PKG,
        "--bin",
        WINDOW_BIN,
        "--target",
        &build.target,
        "--features",
        &WINDOW_FEATURES.join(","),
        "--message-format=json-render-diagnostics",
    ]);
    if args.locked {
        cmd.arg("--locked");
    }
    cmd.stdout(Stdio::piped());
    eprintln!("+ {cmd:?}");
    let mut child = cmd.spawn().context("starting cargo")?;
    let stdout = child.stdout.take().context("cargo stdout")?;
    let mut exe = None;
    for line in std::io::BufReader::new(stdout).lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line?) else {
            continue;
        };
        if msg["reason"] == "compiler-artifact"
            && msg["target"]["name"] == WINDOW_BIN
            && msg["executable"].is_string()
        {
            exe = msg["executable"].as_str().map(PathBuf::from);
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("cargo build of {WINDOW_BIN} failed: {status}");
    }
    exe.with_context(|| format!("cargo reported no {WINDOW_BIN} executable"))
}

/// The ONNX Runtime libraries a build needs next to the executable. ONNX Runtime itself
/// is linked statically or carried inside the executable, so a release `full` build (no
/// GPU execution provider) needs none; only the (unreleased) EP builds load provider libraries at run time. Anything
/// else in ort-sys's link directories is not ours to ship: the DirectML.dll of ort's
/// Windows binaries, the Xcode sanitizer dylibs a macOS link path holds.
fn shared_libs(dir: &Path, exclude: &[String], ep: Ep, windows: bool) -> Result<Vec<PathBuf>> {
    let wanted = |name: &str| -> bool {
        match ep {
            Ep::None | Ep::Coreml => false,
            Ep::Cuda => {
                name.contains("onnxruntime_providers_cuda")
                    || name.contains("onnxruntime_providers_shared")
                    || (windows && name == "DirectML.dll")
            }
            Ep::Directml => name == "DirectML.dll",
            Ep::Webgpu => name.contains("webgpu") || name.contains("dawn"),
        }
    };
    let mut libs = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let is_lib = name.ends_with(".dll")
            || name.ends_with(".dylib")
            || name.ends_with(".so")
            || name.contains(".so.");
        if is_lib
            && p.is_file()
            && wanted(&name)
            && !exclude
                .iter()
                .any(|x| !x.is_empty() && name.contains(x.as_str()))
        {
            libs.push(p);
        }
    }
    libs.sort();
    Ok(libs)
}

const MAC_APP: &str = "mokuro-bunko.app";

/// Stage the desktop integration of a build with the tray (GUI.md §6):
/// * Windows: `mokuro-bunko.exe`, the app (the program with the GUI subsystem: no console
///   window, for itself or the instances it starts), next to `mokuro-bunko-cli.exe` (the
///   console build), + `mokuro-bunko.ico`;
/// * macOS: `mokuro-bunko.app` (LSUIElement agent) whose main program is the CLI (a hard
///   link of the top-level one: stored once in the archive; opening the app runs the
///   tray), with its icon; the disk image is made from it (`packaging/macos/make-dmg.sh`);
/// * Linux: `share/applications/` + `share/autostart/` desktop entries that run
///   `mokuro-bunko tray` (`install.sh` points their Exec at the installed path) and the
///   hicolor icons.
fn stage_desktop(root: &Path, build: &Build, version: &str, stage: &Path) -> Result<()> {
    let icons = root.join("packaging/icons");
    if build.is_windows() {
        let cli = stage.join(names::WINDOWS_CLI_EXE);
        let mut bytes = std::fs::read(&cli)?;
        bunko_update::layout::set_pe_subsystem(&mut bytes, bunko_update::layout::PE_SUBSYSTEM_GUI)
            .map_err(|e| anyhow::anyhow!("{}: {e}", cli.display()))?;
        std::fs::write(stage.join(names::WINDOWS_GUI_EXE), bytes)?;
        eprintln!("    {} (GUI subsystem)", names::WINDOWS_GUI_EXE);
        std::fs::copy(
            icons.join("mokuro-bunko.ico"),
            stage.join("mokuro-bunko.ico"),
        )?;
    } else if build.target.contains("apple-darwin") {
        let contents = stage.join(MAC_APP).join("Contents");
        std::fs::create_dir_all(contents.join("MacOS"))?;
        let cli = contents.join("MacOS").join(BIN);
        if std::fs::hard_link(stage.join(BIN), &cli).is_err() {
            std::fs::copy(stage.join(BIN), &cli)?;
        }
        // Bunko's window beside the program in the bundle (the tray looks beside its
        // own executable), stored once like the program.
        if stage.join(WINDOW_BIN).is_file() {
            let window = contents.join("MacOS").join(WINDOW_BIN);
            if std::fs::hard_link(stage.join(WINDOW_BIN), &window).is_err() {
                std::fs::copy(stage.join(WINDOW_BIN), &window)?;
            }
        }
        std::fs::create_dir_all(contents.join("Resources"))?;
        std::fs::copy(
            icons.join("mokuro-bunko.icns"),
            contents.join("Resources/mokuro-bunko.icns"),
        )?;
        let plist = std::fs::read_to_string(root.join("packaging/macos/Info.plist"))
            .context("reading packaging/macos/Info.plist")?;
        let v = names::strip_v(version);
        // CFBundleShortVersionString is numbers and dots only.
        let short = v.split(['-', '+']).next().unwrap_or(v);
        std::fs::write(
            contents.join("Info.plist"),
            plist
                .replace("@SHORT_VERSION@", short)
                .replace("@VERSION@", v),
        )?;
        std::fs::write(contents.join("PkgInfo"), "APPL????")?;
    } else {
        let template =
            std::fs::read_to_string(root.join("packaging/linux/mokuro-bunko-tray.desktop"))
                .context("reading packaging/linux/mokuro-bunko-tray.desktop")?;
        let entry = template.replace("@EXEC@", &format!("{BIN} tray"));
        let share = stage.join("share");
        std::fs::create_dir_all(share.join("applications"))?;
        std::fs::create_dir_all(share.join("autostart"))?;
        std::fs::write(share.join("applications/mokuro-bunko-tray.desktop"), &entry)?;
        std::fs::write(
            share.join("autostart/mokuro-bunko-tray.desktop"),
            format!("{entry}X-GNOME-Autostart-enabled=true\nX-KDE-autostart-after=panel\n"),
        )?;
        copy_tree(&icons.join("hicolor"), &share.join("icons/hicolor"))?;
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_dir() {
            copy_tree(&p, &to.join(e.file_name()))?;
        } else {
            std::fs::copy(&p, to.join(e.file_name()))?;
        }
    }
    Ok(())
}

fn stage_docs(
    root: &Path,
    build: &Build,
    version: &str,
    stage: &Path,
    third_party: &str,
) -> Result<()> {
    let packaging = root.join("packaging");
    let subst = |text: &str| {
        text.replace("@VERSION@", version)
            .replace("@TARGET@", &build.target)
            .replace("@FLAVOR@", &build.manifest_flavor())
    };
    if build.is_windows() {
        // Windows: the portable layout (run.bat, doctor.bat, data\ next to them).
        for name in [
            "run.bat",
            "doctor.bat",
            "_env.cmd",
            "README.txt",
            "PORTABLE.txt",
        ] {
            let text = std::fs::read_to_string(packaging.join("windows").join(name))
                .with_context(|| format!("reading packaging/windows/{name}"))?;
            std::fs::write(stage.join(name), crlf(&subst(&text)))?;
        }
        std::fs::write(
            stage.join("LICENSE.txt"),
            crlf(&std::fs::read_to_string(root.join("LICENSE"))?),
        )?;
        std::fs::write(stage.join("THIRD-PARTY-LICENSES.md"), crlf(third_party))?;
    } else {
        let readme = std::fs::read_to_string(packaging.join("dist/README.md"))
            .context("reading packaging/dist/README.md")?;
        std::fs::write(stage.join("README.md"), subst(&readme))?;
        std::fs::copy(root.join("LICENSE"), stage.join("LICENSE"))?;
        std::fs::write(stage.join("THIRD-PARTY-LICENSES.md"), third_party)?;
    }
    Ok(())
}

/// Windows batch files must have CRLF line endings (cmd.exe misparses labels otherwise).
fn crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// `mokuro-bunko-window --version` (it starts without a display for that).
fn smoke_test_window(exe: &Path, version: &str) -> Result<()> {
    let out = std::process::Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", exe.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || text.trim() != format!("{WINDOW_BIN} {}", names::strip_v(version)) {
        bail!(
            "smoke test: `{} --version` printed {:?} (status {})",
            exe.display(),
            text.trim(),
            out.status
        );
    }
    eprintln!("    smoke test: {}", text.trim());
    Ok(())
}

fn smoke_test(exe: &Path, version: &str, build: &Build) -> Result<()> {
    let out = std::process::Command::new(exe)
        .arg("--version")
        .output()
        .with_context(|| format!("running {}", exe.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !text.contains(version) {
        bail!(
            "smoke test: `{} --version` printed {:?} (status {})",
            exe.display(),
            text.trim(),
            out.status
        );
    }
    // The flavor is part of --version today; don't fail if the CLI later drops it.
    let want = if build.flavor == Flavor::Lite {
        "lite"
    } else {
        "full"
    };
    let other = if build.flavor == Flavor::Lite {
        "full"
    } else {
        "lite"
    };
    if text.contains(other) && !text.contains(want) {
        bail!(
            "smoke test: a {want} build reports itself as {other}: {:?}",
            text.trim()
        );
    }
    eprintln!("    smoke test: {}", text.trim());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bunko's window sits beside the program: in the macOS bundle's `Contents/MacOS`
    /// too (the tray looks beside its own executable), stored once (a hard link), with
    /// the executable bit in the archive.
    #[test]
    fn the_window_goes_beside_the_program() {
        let root = util::workspace_root();
        let dir = tempfile::tempdir().unwrap();
        let build = Build::new("aarch64-apple-darwin", Flavor::Full, None).unwrap();
        std::fs::write(dir.path().join(BIN), b"program").unwrap();
        std::fs::write(dir.path().join(WINDOW_BIN), b"window").unwrap();
        stage_desktop(&root, &build, "0.0.0", dir.path()).unwrap();
        let macos = dir.path().join(MAC_APP).join("Contents/MacOS");
        assert_eq!(std::fs::read(macos.join(WINDOW_BIN)).unwrap(), b"window");
        assert_eq!(std::fs::read(macos.join(BIN)).unwrap(), b"program");
        // Without the window the bundle is as before.
        let bare = tempfile::tempdir().unwrap();
        std::fs::write(bare.path().join(BIN), b"program").unwrap();
        stage_desktop(&root, &build, "0.0.0", bare.path()).unwrap();
        let names: Vec<_> = std::fs::read_dir(bare.path().join(MAC_APP).join("Contents/MacOS"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [BIN]);
        assert!(archive::is_executable(Path::new(WINDOW_BIN)));
        assert!(archive::is_executable(Path::new("mokuro-bunko-window.exe")));
        let win = Build::new("x86_64-pc-windows-msvc", Flavor::Full, None).unwrap();
        assert_eq!(win.window_exe_name(), "mokuro-bunko-window.exe");
    }

    #[test]
    fn crlf_is_idempotent() {
        assert_eq!(crlf("a\nb\r\nc"), "a\r\nb\r\nc");
    }

    #[test]
    fn shared_lib_filter() {
        let dir = tempfile::tempdir().unwrap();
        for n in [
            "libonnxruntime.a",
            "libonnxruntime_providers_cuda.so",
            "libonnxruntime_providers_shared.so",
            "libonnxruntime_providers_tensorrt.so",
            "DirectML.dll",
            "x.so.1",
            "libclang_rt.asan_osx_dynamic.dylib",
        ] {
            std::fs::write(dir.path().join(n), b"").unwrap();
        }
        let names = |ep, windows| -> Vec<String> {
            shared_libs(dir.path(), &["tensorrt".into()], ep, windows)
                .unwrap()
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
                .collect()
        };
        // The release build: ONNX Runtime is static, nothing is bundled.
        assert!(names(Ep::None, true).is_empty());
        assert!(names(Ep::None, false).is_empty());
        assert!(names(Ep::Coreml, false).is_empty());
        assert_eq!(
            names(Ep::Cuda, false),
            [
                "libonnxruntime_providers_cuda.so",
                "libonnxruntime_providers_shared.so"
            ]
        );
        assert_eq!(
            names(Ep::Cuda, true),
            [
                "DirectML.dll",
                "libonnxruntime_providers_cuda.so",
                "libonnxruntime_providers_shared.so"
            ]
        );
        assert_eq!(names(Ep::Directml, true), ["DirectML.dll"]);
    }
}
