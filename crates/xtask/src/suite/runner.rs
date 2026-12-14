//! The pinned test runner, cargo-nextest: installed by `cargo xtask suite install` into
//! `target/tools` (works with a read-only home `.cargo`), found and version-checked
//! before every run.

use crate::util;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The cargo-nextest version every machine and CI runs (`.config/nextest.toml` agrees).
pub const NEXTEST_VERSION: &str = "0.9.152";

/// The project's tool folder; the runner lands in its `bin`.
pub fn tools_dir(root: &Path) -> PathBuf {
    util::target_dir(root).join("tools")
}

/// Compile and install the pinned cargo-nextest into [`tools_dir`], unless a runner of
/// the right version is already there.
pub fn install(root: &Path) -> Result<()> {
    let tools = tools_dir(root);
    let bin = tools.join("bin");
    if find_in(std::slice::from_ref(&bin)).is_err() {
        let target = util::target_dir(root);
        let mut cmd = util::cargo();
        cmd.current_dir(root)
            .args(["install", "cargo-nextest", "--version", NEXTEST_VERSION])
            // --force: replaces a runner of another version that cargo did not record.
            .args(["--locked", "--force", "--root"])
            .arg(&tools)
            .env("CARGO_TARGET_DIR", target.join("tools-build"));
        if !home_cargo_writable() {
            // A read-only home `.cargo` (a sandbox): the registry goes under target/, and
            // no compiler wrapper: a caching wrapper's server (sccache) may run outside
            // the sandbox, where target/ is not writable.
            cmd.env("CARGO_HOME", target.join("tools-cargo-home"))
                .env("RUSTC_WRAPPER", "");
        }
        util::run(&mut cmd)?;
    }
    let dir = find_in(std::slice::from_ref(&bin))?;
    println!("cargo-nextest {NEXTEST_VERSION} is in {}", dir.display());
    Ok(())
}

/// The folder holding the pinned `cargo-nextest`: [`tools_dir`]`/bin` first, then `PATH`.
#[allow(dead_code)] // the timed run (`cargo xtask suite`) arrives with the next change
pub fn find(root: &Path) -> Result<PathBuf> {
    let mut dirs = vec![tools_dir(root).join("bin")];
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    find_in(&dirs)
}

/// `cargo nextest` run from `root` with `runner_dir` first on `PATH`, and the XDG homes
/// under `target/xdg` so tests never touch the developer's own configuration or data.
#[allow(dead_code)] // the timed run (`cargo xtask suite`) arrives with the next change
pub fn nextest(root: &Path, runner_dir: &Path) -> Command {
    let xdg = util::target_dir(root).join("xdg");
    let (config, data) = (xdg.join("config"), xdg.join("data"));
    for dir in [&config, &data] {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("warning: creating {}: {e}", dir.display());
        }
    }
    let mut path = vec![runner_dir.to_path_buf()];
    if let Some(p) = std::env::var_os("PATH") {
        path.extend(std::env::split_paths(&p));
    }
    let mut cmd = util::cargo();
    cmd.current_dir(root)
        .arg("nextest")
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_DATA_HOME", data);
    match std::env::join_paths(path) {
        Ok(p) => {
            cmd.env("PATH", p);
        }
        Err(e) => eprintln!("warning: {} cannot go on PATH: {e}", runner_dir.display()),
    }
    cmd
}

fn not_installed() -> String {
    format!(
        "the test runner (cargo-nextest {NEXTEST_VERSION}) is not installed here: \
         run \"cargo xtask suite install\""
    )
}

/// The first of `dirs` holding a `cargo-nextest` of the pinned version.
fn find_in(dirs: &[PathBuf]) -> Result<PathBuf> {
    let exe = format!("cargo-nextest{}", std::env::consts::EXE_SUFFIX);
    let mut wrong = None;
    for dir in dirs {
        let bin = dir.join(&exe);
        if !bin.is_file() {
            continue;
        }
        let out = Command::new(&bin)
            .args(["nextest", "--version"])
            .output()
            .with_context(|| format!("running {} nextest --version", bin.display()))?;
        let text = String::from_utf8_lossy(&out.stdout);
        match check_version(text.lines().next().unwrap_or_default()) {
            Ok(()) => return Ok(dir.clone()),
            Err(e) => {
                wrong.get_or_insert_with(|| anyhow::anyhow!("{}: {e}", bin.display()));
            }
        }
    }
    Err(wrong.unwrap_or_else(|| anyhow::anyhow!(not_installed())))
}

/// `cargo-nextest nextest --version`'s first line names the pinned version.
fn check_version(first_line: &str) -> Result<()> {
    let mut words = first_line.split_whitespace();
    let version = match (words.next(), words.next()) {
        (Some("cargo-nextest"), Some(v)) => v,
        _ => first_line.trim(),
    };
    if version != NEXTEST_VERSION {
        bail!(
            "the test runner (cargo-nextest {NEXTEST_VERSION}) is not installed here, \
             found {version}: run \"cargo xtask suite install\""
        );
    }
    Ok(())
}

/// Whether cargo can write to its home folder (`CARGO_HOME`, else `~/.cargo`).
fn home_cargo_writable() -> bool {
    let home = match std::env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        Some(h) => PathBuf::from(h),
        None => match std::env::home_dir() {
            Some(h) => h.join(".cargo"),
            None => return false,
        },
    };
    if std::fs::create_dir_all(&home).is_err() {
        return false;
    }
    let probe = home.join(format!(".xtask-write-probe-{}", std::process::id()));
    let ok = std::fs::File::create(&probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configuration_and_the_code_agree() {
        let root = crate::util::workspace_root();
        let cfg: toml::Value = std::fs::read_to_string(root.join(".config/nextest.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(cfg["nextest-version"].as_str(), Some(NEXTEST_VERSION));
        let enforce = &cfg["profile"]["enforce"];
        assert_eq!(enforce["global-timeout"].as_str(), Some("240s"));
        assert_eq!(enforce["slow-timeout"]["period"].as_str(), Some("20s"));
        assert_eq!(
            enforce["slow-timeout"]["terminate-after"].as_integer(),
            Some(3)
        );
        let report = &cfg["profile"]["default"];
        assert_eq!(report["slow-timeout"]["period"].as_str(), Some("20s"));
        assert!(
            report.get("global-timeout").is_none()
                && report["slow-timeout"].get("terminate-after").is_none()
        );
    }

    #[test]
    fn a_missing_runner_names_the_install_command() {
        let empty = tempfile::tempdir().unwrap();
        let e = find_in(&[empty.path().to_path_buf()])
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("cargo xtask suite install") && e.contains("0.9.152"),
            "{e}"
        );
    }

    #[test]
    fn another_version_is_refused_by_name() {
        assert!(check_version("cargo-nextest 0.9.152 (26ebeda79 2026-11-13)").is_ok());
        let e = check_version("cargo-nextest 0.9.99 (abc 2025-01-01)")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("found 0.9.99") && e.contains("cargo xtask suite install"),
            "{e}"
        );
    }
}
