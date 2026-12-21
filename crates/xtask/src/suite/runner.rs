//! The pinned test runner, cargo-nextest: installed by `cargo xtask suite install` into
//! `target/tools` (works with a read-only home `.cargo`), found and version-checked
//! before every run. Every child started here (the install, each version probe, the run)
//! gets the same XDG homes under `target/xdg`, never the developer's own (on Windows the
//! children that run tests also get their own `LOCALAPPDATA`, [`Homes::vars`]); every
//! one loses git's hook variables ([`scrub_git_env`]).

use crate::children::Tied;
use crate::util;
use anyhow::{Context, Result, bail};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// The cargo-nextest version every machine and CI runs (`.config/nextest.toml` agrees).
pub const NEXTEST_VERSION: &str = "0.9.152";

/// The project's tool folder; the runner lands in its `bin`.
pub fn tools_dir(root: &Path) -> PathBuf {
    util::target_dir(root).join("tools")
}

/// What a child does, which decides the homes it gets ([`Homes::vars`]).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Purpose {
    /// Builds, installs or answers a version probe: the caller's `LOCALAPPDATA` (build
    /// tools on Windows may keep their caches there).
    Build,
    /// Runs tests: on Windows its own `LOCALAPPDATA`, where the application keeps its
    /// configuration and data.
    Run,
}

/// The platform a child's homes are chosen for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Os {
    Windows,
    Other,
}

impl Os {
    /// This machine's.
    pub fn this() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else {
            Os::Other
        }
    }
}

/// The homes the children get: `<target>/xdg/{config,data}` as the XDG config and data
/// homes, and `<target>/xdg/localappdata` as Windows' `LOCALAPPDATA` for the children
/// that run tests; those also get a temp folder of the worktree's own ([`scratch_dir`]).
pub struct Homes {
    config: PathBuf,
    data: PathBuf,
    local_app_data: PathBuf,
    tmp: PathBuf,
}

/// The temp folder of the tests of the worktree building into `target`:
/// `<system temp>/bunko-suite-<hash>`. A test that is killed (the time limits, Ctrl-C)
/// never drops its scratch folder; here the next run finds it. In the system's temp
/// folder, not under `target`: that may be RAM, and its short path fits a socket's name.
fn scratch_dir(target: &Path) -> PathBuf {
    use sha2::Digest as _;
    let id = hex::encode(sha2::Sha256::digest(target.to_string_lossy().as_bytes()));
    std::env::temp_dir().join(format!("bunko-suite-{}", &id[..8]))
}

/// Delete `path` and what is in it, never following a link. A test killed half way can
/// leave a folder it had made read-only: those are opened first.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    let Err(first) = std::fs::remove_dir_all(path) else {
        return Ok(());
    };
    #[cfg(unix)]
    if first.kind() == std::io::ErrorKind::PermissionDenied {
        use std::os::unix::fs::PermissionsExt;
        let mut dirs = vec![path.to_path_buf()];
        while let Some(d) = dirs.pop() {
            let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                // The entry's own type: a link to a folder is not one.
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    dirs.push(e.path());
                }
            }
        }
        return std::fs::remove_dir_all(path);
    }
    Err(first)
}

impl Homes {
    fn under(target: &Path) -> Homes {
        let xdg = target.join("xdg");
        Homes {
            config: xdg.join("config"),
            data: xdg.join("data"),
            local_app_data: xdg.join("localappdata"),
            tmp: scratch_dir(target),
        }
    }

    /// Make the tests' temp folder and empty it of what an earlier run's killed tests
    /// left. Only with the worktree's run lock held: a run uses it from start to end. The
    /// folder itself stays, since a build tool's server started by a run may outlive it.
    pub fn empty_tmp(&self) -> Result<()> {
        let tmp = &self.tmp;
        match std::fs::create_dir(tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(e).with_context(|| format!("creating {}", tmp.display()));
            }
            _ => {}
        }
        let meta = std::fs::symlink_metadata(tmp)?;
        #[cfg(unix)]
        let ours = {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid cannot fail.
            meta.uid() == unsafe { libc::geteuid() }
        };
        #[cfg(not(unix))]
        let ours = true;
        if !meta.is_dir() || !ours {
            bail!("{} is not this user's folder: remove it", tmp.display());
        }
        for e in std::fs::read_dir(tmp)?.flatten() {
            let path = e.path();
            let removed = if e.file_type()?.is_dir() {
                remove_tree(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(e) = removed {
                eprintln!("suite: note: {} was not removed: {e}", path.display());
            }
        }
        Ok(())
    }

    /// The homes for `root`, created: call before starting any child.
    pub fn create(root: &Path) -> Result<Homes> {
        let homes = Homes::under(&util::target_dir(root));
        for dir in [&homes.config, &homes.data, &homes.local_app_data] {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating the test home {}", dir.display()))?;
        }
        Ok(homes)
    }

    /// The variables a child for `purpose` on `os` gets: the XDG homes always; a child
    /// that runs tests also the temp folder, and on Windows `LOCALAPPDATA`.
    pub fn vars(&self, purpose: Purpose, os: Os) -> Vec<(&'static str, &Path)> {
        let mut vars = vec![
            ("XDG_CONFIG_HOME", self.config.as_path()),
            ("XDG_DATA_HOME", self.data.as_path()),
        ];
        match (purpose, os) {
            (Purpose::Build, _) => {}
            (Purpose::Run, Os::Windows) => vars.extend([
                ("LOCALAPPDATA", self.local_app_data.as_path()),
                ("TMP", self.tmp.as_path()),
                ("TEMP", self.tmp.as_path()),
            ]),
            (Purpose::Run, Os::Other) => vars.push(("TMPDIR", self.tmp.as_path())),
        }
        vars
    }

    /// Point `cmd`, a child for `purpose`, at these homes ([`Homes::vars`]).
    pub(crate) fn apply<'c>(&self, cmd: &'c mut Command, purpose: Purpose) -> &'c mut Command {
        for (name, dir) in self.vars(purpose, Os::this()) {
            cmd.env(name, dir);
        }
        cmd
    }
}

/// The variables git gives a hook that would point a child's own `git` at the commit
/// being made (its repository, its index, its author, the `git -c` settings of the
/// commit command): removed from every child that builds or runs the tests, so a test's
/// scratch repository is its own. [`scrub_git_env`] removes every other `GIT_` variable
/// too.
const GIT_HOOK_VARS: [&str; 15] = [
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_WORK_TREE",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_EXEC_PATH",
    "GIT_EDITOR",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// Remove from `cmd`'s environment git's hook variables ([`GIT_HOOK_VARS`], named so
/// the removal is explicit even where xtask did not inherit them) and every other
/// variable whose name starts with `GIT_`, inherited or set on `cmd`.
pub fn scrub_git_env(cmd: &mut Command) {
    scrub_git_env_from(cmd, std::env::vars_os().map(|(name, _)| name));
}

/// [`scrub_git_env`] with `inherited` as the names of xtask's own environment.
fn scrub_git_env_from(cmd: &mut Command, inherited: impl IntoIterator<Item = OsString>) {
    let set_on_cmd: Vec<OsString> = cmd
        .get_envs()
        .filter(|(_, value)| value.is_some())
        .map(|(name, _)| name.to_os_string())
        .collect();
    let names = GIT_HOOK_VARS
        .iter()
        .map(OsString::from)
        .chain(inherited)
        .chain(set_on_cmd);
    for name in names.filter(|n| is_git_var(n)) {
        cmd.env_remove(name);
    }
}

/// Whether `name` starts with `GIT_` (in any case on Windows, whose names ignore case).
fn is_git_var(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    if cfg!(windows) {
        name.to_ascii_uppercase().starts_with("GIT_")
    } else {
        name.starts_with("GIT_")
    }
}

/// Compile and install the pinned cargo-nextest into [`tools_dir`], unless a runner of
/// the right version is already there.
pub fn install(root: &Path) -> Result<()> {
    install_with(root, util::cargo())
}

/// [`install`] with `cmd` as cargo.
fn install_with(root: &Path, mut cmd: Command) -> Result<()> {
    let homes = Homes::create(root)?;
    let tools = tools_dir(root);
    let bin = tools.join("bin");
    let force = match probe(&homes, &bin.join(exe_name())) {
        Probe::Pinned => None,
        Probe::Missing => Some(false),
        // A runner of another version, possibly one cargo did not record: replace it.
        Probe::Other(_) => Some(true),
        Probe::Broken(why) => bail!(
            "{}: {why}; it is not a runner this command replaces: remove it and run \
             \"cargo xtask suite install\" again",
            bin.join(exe_name()).display()
        ),
    };
    if let Some(force) = force {
        let target = util::target_dir(root);
        homes.apply(&mut cmd, Purpose::Build);
        scrub_git_env(&mut cmd);
        cmd.current_dir(root)
            .args([
                "install",
                "cargo-nextest",
                "--version",
                NEXTEST_VERSION,
                "--locked",
            ])
            .args(force.then_some("--force"))
            .arg("--root")
            .arg(&tools)
            .env("CARGO_TARGET_DIR", target.join("tools-build"))
            // A user's own `build.build-dir` would take the intermediates elsewhere.
            .env("CARGO_BUILD_BUILD_DIR", target.join("tools-build"));
        if !home_cargo_writable() {
            // A read-only home `.cargo` (a sandbox): the registry goes under target/, and
            // no compiler wrapper: a caching wrapper's server (sccache) may run outside
            // the sandbox, where target/ is not writable.
            cmd.env("CARGO_HOME", target.join("tools-cargo-home"))
                .env("RUSTC_WRAPPER", "");
        }
        util::run(&mut cmd)?;
    }
    let dir = find_in(&homes, std::slice::from_ref(&bin))?;
    // The runner is there: what it was compiled from and into is not needed again (a
    // failed install keeps both, for the next try).
    for left in ["tools-build", "tools-cargo-home"] {
        let left = util::target_dir(root).join(left);
        // Never through a link.
        if std::fs::symlink_metadata(&left).is_ok_and(|m| m.is_dir())
            && let Err(e) = remove_tree(&left)
        {
            eprintln!("suite: note: {} was not removed: {e}", left.display());
        }
    }
    println!("cargo-nextest {NEXTEST_VERSION} is in {}", dir.display());
    Ok(())
}

/// The folder holding the pinned `cargo-nextest`: [`tools_dir`]`/bin` first, then `PATH`.
/// Creates the XDG homes [`nextest`] points at.
pub fn find(root: &Path) -> Result<PathBuf> {
    let homes = Homes::create(root)?;
    let mut dirs = vec![tools_dir(root).join("bin")];
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    find_in(&homes, &dirs)
}

/// The runner in `runner_dir` (from [`find`], which also creates the homes) started
/// directly as `cargo-nextest nextest`, so the binary that was checked is the one that
/// runs; cwd `root`, the homes under `target/xdg` for `purpose`.
pub fn nextest(root: &Path, runner_dir: &Path, purpose: Purpose) -> Command {
    let mut cmd = Command::new(runner_dir.join(exe_name()));
    Homes::under(&util::target_dir(root)).apply(&mut cmd, purpose);
    scrub_git_env(&mut cmd);
    cmd.current_dir(root).arg("nextest");
    cmd
}

/// How one phase of the run went.
pub struct Phase {
    /// It ran to the end and succeeded.
    pub ok: bool,
    /// It was ended at its deadline (or, not `started`, never begun).
    pub cut: bool,
    /// Its child was started: false only when its deadline had already passed.
    pub started: bool,
    pub took: Duration,
}

/// How long a phase ended at its deadline gets to stop after SIGTERM before it is killed.
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(10);

/// Run `cmd` with its output inherited. At `deadline` the process is ended and the
/// phase is `cut`; a deadline already past starts nothing. The child stays in this
/// process group, so a terminal's Ctrl-C reaches it and its tests together with xtask.
/// Git's hook variables are removed ([`scrub_git_env`]).
pub fn run_phase(cmd: &mut Command, deadline: Option<Instant>) -> Result<Phase> {
    scrub_git_env(cmd);
    let start = Instant::now();
    if deadline.is_some_and(|d| d <= start) {
        return Ok(Phase {
            ok: false,
            cut: true,
            started: false,
            took: Duration::ZERO,
        });
    }
    eprintln!("+ {cmd:?}");
    // The worktree's lock goes with xtask, so its tests must too.
    let mut child = cmd
        .tied()
        .spawn()
        .with_context(|| format!("starting {cmd:?}"))?;
    let Some(deadline) = deadline else {
        let status = child
            .wait()
            .with_context(|| format!("waiting for {cmd:?}"))?;
        return Ok(Phase {
            ok: status.success(),
            cut: false,
            started: true,
            took: start.elapsed(),
        });
    };
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Phase {
                ok: status.success(),
                cut: false,
                started: true,
                took: start.elapsed(),
            });
        }
        let now = Instant::now();
        if now >= deadline {
            end(&mut child)?;
            return Ok(Phase {
                ok: false,
                cut: true,
                started: true,
                took: start.elapsed(),
            });
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

/// End a phase at its deadline. On Unix SIGTERM to the child, which then has [`GRACE`]
/// to exit (cargo-nextest, the main phase's child, cancels its run, ends its tests and
/// prints its summary); then, and elsewhere at once, it is killed. A grandchild of a
/// later phase may outlive the cut by a moment.
fn end(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    if terminate(child.id()) {
        let until = Instant::now() + GRACE;
        loop {
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() >= until {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    if let Err(e) = child.kill() {
        // It may have exited since the last look; anything else is a child still running.
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        return Err(e).context("ending a phase at its deadline");
    }
    child
        .wait()
        .context("waiting for a phase ended at its deadline")?;
    Ok(())
}

/// `kill -TERM <pid>`: whether it was sent.
#[cfg(unix)]
fn terminate(pid: u32) -> bool {
    Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn exe_name() -> String {
    format!("cargo-nextest{}", std::env::consts::EXE_SUFFIX)
}

fn not_installed() -> String {
    format!(
        "the test runner (cargo-nextest {NEXTEST_VERSION}) is not installed here: \
         run \"cargo xtask suite install\""
    )
}

/// What one `cargo-nextest` candidate turned out to be.
#[derive(Debug, PartialEq)]
enum Probe {
    /// No file there.
    Missing,
    /// The pinned version.
    Pinned,
    /// cargo-nextest, another version (the message names it).
    Other(String),
    /// A file that does not run, fails, or does not print a cargo-nextest version.
    Broken(String),
}

/// `bin nextest --version` with the XDG homes, git's variables removed.
fn probe_command(homes: &Homes, bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    homes
        .apply(&mut cmd, Purpose::Build)
        .args(["nextest", "--version"]);
    scrub_git_env(&mut cmd);
    cmd
}

/// Run `bin nextest --version` ([`probe_command`]) and classify it.
fn probe(homes: &Homes, bin: &Path) -> Probe {
    if !bin.is_file() {
        return Probe::Missing;
    }
    let out = match probe_command(homes, bin).output() {
        Ok(out) => out,
        Err(e) => return Probe::Broken(format!("nextest --version did not start: {e}")),
    };
    if !out.status.success() {
        return Probe::Broken(format!("nextest --version failed: {}", out.status));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next().unwrap_or_default();
    match check_version(first) {
        Ok(()) => Probe::Pinned,
        Err(_) if parse_version(first).is_none() => {
            Probe::Broken(format!("nextest --version printed {first:?}"))
        }
        Err(e) => Probe::Other(e.to_string()),
    }
}

/// The version in `cargo-nextest <version> …` (a valid semver version); `None` for
/// anything else.
fn parse_version(first_line: &str) -> Option<&str> {
    let mut words = first_line.split_whitespace();
    match (words.next(), words.next()) {
        (Some("cargo-nextest"), Some(v)) if semver::Version::parse(v).is_ok() => Some(v),
        _ => None,
    }
}

/// The first of `dirs` holding a working `cargo-nextest` of the pinned version; other
/// versions and broken candidates are passed over, and named if nothing better is found.
/// Relative and empty entries are skipped, so the folder returned is absolute.
fn find_in(homes: &Homes, dirs: &[PathBuf]) -> Result<PathBuf> {
    let (mut wrong, mut broken) = (None, None);
    // Only absolute folders: a relative or empty `PATH` entry means a different file
    // from each working directory (the probe's and the run's), so it is never used.
    for dir in dirs.iter().filter(|d| d.is_absolute()) {
        let bin = dir.join(exe_name());
        match probe(homes, &bin) {
            Probe::Pinned => return Ok(dir.clone()),
            Probe::Missing => {}
            Probe::Other(msg) => {
                wrong.get_or_insert_with(|| anyhow::anyhow!("{}: {msg}", bin.display()));
            }
            Probe::Broken(why) => {
                broken.get_or_insert_with(|| {
                    anyhow::anyhow!("{}: {why}; {}", bin.display(), not_installed())
                });
            }
        }
    }
    Err(wrong
        .or(broken)
        .unwrap_or_else(|| anyhow::anyhow!(not_installed())))
}

/// `cargo-nextest nextest --version`'s first line names the pinned version: exactly
/// `cargo-nextest 0.9.152` as its first two words.
fn check_version(first_line: &str) -> Result<()> {
    match parse_version(first_line) {
        Some(v) if v == NEXTEST_VERSION => Ok(()),
        Some(v) => bail!(
            "the test runner (cargo-nextest {NEXTEST_VERSION}) is not installed here, \
             found {v}: run \"cargo xtask suite install\""
        ),
        None => bail!(
            "not a cargo-nextest version line: {first_line:?}; {}",
            not_installed()
        ),
    }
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
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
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
        let fail = crate::suite::clock::FAIL.as_secs();
        assert_eq!(
            enforce["global-timeout"].as_str(),
            Some(&*format!("{fail}s"))
        );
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
        let homes = Homes::under(empty.path());
        let e = find_in(&homes, &[empty.path().to_path_buf()])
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

    #[test]
    fn a_line_that_is_not_a_version_is_refused() {
        for line in ["0.9.152", "", "nextest 0.9.152", "cargo-nextest"] {
            let e = check_version(line).unwrap_err().to_string();
            assert!(e.contains("cargo xtask suite install"), "{line:?}: {e}");
        }
        assert!(check_version("cargo-nextest 0.9.1520").is_err());
    }

    #[test]
    fn the_run_starts_the_checked_binary_with_the_test_homes() {
        let root = Path::new("/the-root");
        let cmd = nextest(root, Path::new("/runner"), Purpose::Run);
        assert_eq!(
            Path::new(cmd.get_program()),
            Path::new("/runner").join(exe_name())
        );
        assert_eq!(cmd.get_args().next(), Some(std::ffi::OsStr::new("nextest")));
        assert_eq!(cmd.get_current_dir(), Some(root));
        let homes = Homes::under(&util::target_dir(root));
        let env: Vec<_> = cmd.get_envs().collect();
        assert!(env.contains(&(
            std::ffi::OsStr::new("XDG_CONFIG_HOME"),
            Some(homes.config.as_os_str())
        )));
        assert!(env.contains(&(
            std::ffi::OsStr::new("XDG_DATA_HOME"),
            Some(homes.data.as_os_str())
        )));
        // A run started by the commit hook gets none of git's hook variables.
        assert!(env.contains(&(std::ffi::OsStr::new("GIT_INDEX_FILE"), None)));
    }

    #[test]
    fn a_child_that_runs_tests_on_windows_gets_its_own_local_app_data() {
        let homes = Homes::under(Path::new("/t"));
        let names = |purpose, os| -> Vec<(&str, PathBuf)> {
            homes
                .vars(purpose, os)
                .into_iter()
                .map(|(n, p)| (n, p.to_path_buf()))
                .collect()
        };
        let xdg = vec![
            ("XDG_CONFIG_HOME", PathBuf::from("/t/xdg/config")),
            ("XDG_DATA_HOME", PathBuf::from("/t/xdg/data")),
        ];
        let tmp = scratch_dir(Path::new("/t"));
        assert_eq!(tmp.parent(), Some(&*std::env::temp_dir()));
        assert_ne!(tmp, scratch_dir(Path::new("/another")));
        let mut windows_run = xdg.clone();
        windows_run.extend([
            ("LOCALAPPDATA", PathBuf::from("/t/xdg/localappdata")),
            ("TMP", tmp.clone()),
            ("TEMP", tmp.clone()),
        ]);
        let mut other_run = xdg.clone();
        other_run.push(("TMPDIR", tmp));
        assert_eq!(names(Purpose::Run, Os::Windows), windows_run);
        // A build, an install or a version probe keeps the caller's (build tools use it).
        assert_eq!(names(Purpose::Build, Os::Windows), xdg);
        assert_eq!(names(Purpose::Run, Os::Other), other_run);
        assert_eq!(names(Purpose::Build, Os::Other), xdg);

        // The commands carry exactly that, for this platform. `get_envs` yields the
        // variables in the key order of the command's environment map, not in the order
        // they were set (a `BTreeMap`; on Windows its keys compare case-insensitively),
        // so both sides are compared sorted by name.
        let root = Path::new("/the-root");
        let target = util::target_dir(root);
        let here = Homes::under(&target);
        for purpose in [Purpose::Build, Purpose::Run] {
            let cmd = nextest(root, Path::new("/runner"), purpose);
            let mut set: Vec<_> = cmd
                .get_envs()
                .filter_map(|(n, v)| Some((n.to_str()?.to_string(), PathBuf::from(v?))))
                .collect();
            let mut want: Vec<_> = here
                .vars(purpose, Os::this())
                .into_iter()
                .map(|(n, p)| (n.to_string(), p.to_path_buf()))
                .collect();
            set.sort();
            want.sort();
            assert_eq!(set, want, "{purpose:?}");
        }
    }

    /// A fake `cargo-nextest` in a fresh folder under `parent`, running `body` (sh).
    #[cfg(unix)]
    fn fake_runner(parent: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join(exe_name());
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A process another test thread forked while the script was open for writing
        // holds it until that process execs ("Text file busy"): wait until it runs.
        for _ in 0..200 {
            match Command::new(&bin).output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                _ => break,
            }
        }
        dir
    }

    #[cfg(unix)]
    #[test]
    fn broken_candidates_are_passed_over_for_a_working_one() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = Homes::under(tmp.path());
        let failing = fake_runner(
            tmp.path(),
            "failing",
            "echo 'cargo-nextest 0.9.152 (fake)'; exit 1",
        );
        let garbled = fake_runner(tmp.path(), "garbled", "echo '0.9.152'");
        let not_runnable = tmp.path().join("not-runnable");
        std::fs::create_dir_all(&not_runnable).unwrap();
        std::fs::write(not_runnable.join(exe_name()), "not a program").unwrap();
        let older = fake_runner(tmp.path(), "older", "echo 'cargo-nextest 0.9.99 (fake)'");
        let good = fake_runner(tmp.path(), "good", "echo 'cargo-nextest 0.9.152 (fake)'");

        assert!(matches!(
            probe(&homes, &failing.join(exe_name())),
            Probe::Broken(_)
        ));
        assert!(matches!(
            probe(&homes, &garbled.join(exe_name())),
            Probe::Broken(_)
        ));
        assert!(matches!(
            probe(&homes, &not_runnable.join(exe_name())),
            Probe::Broken(_)
        ));
        let all = [&failing, &garbled, &not_runnable, &older, &good].map(|d| d.to_path_buf());
        assert_eq!(find_in(&homes, &all).unwrap(), good);

        let e = find_in(&homes, &all[..4]).unwrap_err().to_string();
        assert!(e.contains("found 0.9.99"), "{e}");
        let e = find_in(&homes, &all[..1]).unwrap_err().to_string();
        assert!(
            e.contains("failed") && e.contains("cargo xtask suite install"),
            "{e}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_version_probe_gets_the_test_homes() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = Homes::under(tmp.path());
        // The fake records what it saw; no path goes into the script's text.
        let body = "printf '%s\\n%s' \"$XDG_CONFIG_HOME\" \"$XDG_DATA_HOME\" > \"$0.seen\"\n\
                    echo 'cargo-nextest 0.9.152 (fake)'";
        let dir = fake_runner(tmp.path(), "checks-homes", body);
        let bin = dir.join(exe_name());
        assert_eq!(probe(&homes, &bin), Probe::Pinned);
        let seen = std::fs::read_to_string(dir.join(format!("{}.seen", exe_name()))).unwrap();
        let want = format!("{}\n{}", homes.config.display(), homes.data.display());
        assert_eq!(seen, want);
    }

    #[test]
    fn the_version_probe_loses_gits_variables() {
        let homes = Homes::under(Path::new("/t"));
        let cmd = probe_command(&homes, Path::new("/runner/cargo-nextest"));
        let env: Vec<_> = cmd.get_envs().collect();
        for name in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
            assert!(
                env.contains(&(std::ffi::OsStr::new(name), None)),
                "{name}: {env:?}"
            );
        }
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["nextest", "--version"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_version_that_does_not_parse_never_authorizes_a_replacement() {
        assert_eq!(parse_version("cargo-nextest garbage"), None);
        assert_eq!(parse_version("cargo-nextest 0.9"), None);
        assert_eq!(parse_version("cargo-nextest 0.9.99 (x)"), Some("0.9.99"));
        let tmp = tempfile::tempdir().unwrap();
        let homes = Homes::under(tmp.path());
        let dir = fake_runner(tmp.path(), "garbage", "echo 'cargo-nextest garbage'");
        // Broken, not Other: `install` refuses it instead of forcing a replacement.
        assert!(matches!(
            probe(&homes, &dir.join(exe_name())),
            Probe::Broken(_)
        ));
        let e = check_version("cargo-nextest garbage")
            .unwrap_err()
            .to_string();
        assert!(!e.contains("found"), "{e}");
    }

    #[test]
    fn the_hooks_git_variables_do_not_reach_the_tests() {
        use crate::suite::content::testing::{have_git, scratch, scratch_git};
        use std::ffi::OsStr;
        let mut cmd = Command::new("git");
        cmd.env("GIT_DIR", "/elsewhere/.git")
            .env("GIT_INDEX_FILE", "/elsewhere/.git/index")
            .env("GIT_WORK_TREE", "/elsewhere")
            // `git -c core.hooksPath=.githooks commit` gives its hook this.
            .env("GIT_CONFIG_PARAMETERS", "'core.hookspath'='.githooks'");
        scrub_git_env(&mut cmd);
        let env: Vec<_> = cmd.get_envs().collect();
        for name in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_WORK_TREE",
            "GIT_CONFIG_PARAMETERS",
        ] {
            assert!(env.contains(&(OsStr::new(name), None)), "{name}: {env:?}");
        }

        if !have_git() {
            return;
        }
        let first = scratch(&[]);
        let second = scratch(&[]);
        std::fs::write(first.repo().join("f"), "f\n").unwrap();
        let second_index = second.repo().join(".git").join("index");
        let index_before = std::fs::read(&second_index).unwrap();
        // What a hook started by the second repository's commit inherits.
        let mut add = scratch_git(first.repo());
        add.env("GIT_DIR", second.repo().join(".git"))
            .env("GIT_INDEX_FILE", &second_index)
            .args(["add", "f"]);
        scrub_git_env(&mut add);
        assert!(add.status().unwrap().success());
        let listed = scratch_git(first.repo())
            .args(["ls-files", "f"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&listed.stdout), "f\n");
        assert_eq!(std::fs::read(&second_index).unwrap(), index_before);
    }

    #[test]
    fn every_git_variable_is_scrubbed() {
        use std::ffi::{OsStr, OsString};
        let mut cmd = Command::new("git");
        cmd.env("GIT_CONFIG", "/elsewhere/config")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", "elsewhere")
            .env("GITHUB_TOKEN_LIKE", "kept")
            .env("NOT_GIT_DIR", "kept");
        // What xtask itself inherited.
        let inherited = ["GIT_TRACE", "GIT_SSH_COMMAND", "PATH", "GITHUB_ACTIONS"];
        scrub_git_env_from(&mut cmd, inherited.map(OsString::from));
        let env: Vec<_> = cmd.get_envs().collect();
        for name in [
            "GIT_CONFIG",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_TRACE",
            "GIT_SSH_COMMAND",
            "GIT_DIR",
        ] {
            assert!(env.contains(&(OsStr::new(name), None)), "{name}: {env:?}");
        }
        for (name, value) in [("GITHUB_TOKEN_LIKE", "kept"), ("NOT_GIT_DIR", "kept")] {
            assert!(env.contains(&(OsStr::new(name), Some(OsStr::new(value)))));
        }
        for name in ["PATH", "GITHUB_ACTIONS"] {
            assert!(!env.iter().any(|(k, _)| *k == OsStr::new(name)), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_sees_no_git_variable() {
        let mut cmd = Command::new("env");
        cmd.env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", "elsewhere")
            .env("GIT_SOMETHING_NEW", "x");
        scrub_git_env(&mut cmd);
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let git: Vec<_> = text.lines().filter(|l| l.starts_with("GIT_")).collect();
        assert!(git.is_empty(), "{git:?}");
    }

    /// The compiled runner is kept, what cargo built it from is not; a failed install
    /// keeps its build folder for the next try.
    #[cfg(unix)]
    #[test]
    fn an_install_leaves_only_the_runner() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("CARGO_TARGET_DIR").is_some() {
            return; // `target_dir` would answer that folder, not the scratch one.
        }
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let cargo = |body: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", body, "cargo"]);
            c
        };
        let builds = "mkdir -p \"$CARGO_TARGET_DIR/release/deps\" \"$CARGO_BUILD_BUILD_DIR/x\"; \
                      echo x > \"$CARGO_TARGET_DIR/release/deps/lib.rlib\"";
        assert!(install_with(tmp.path(), cargo(&format!("{builds}; exit 1"))).is_err());
        assert!(target.join("tools-build/release/deps/lib.rlib").is_file());

        // The runner cargo would put into the `--root` it is given, written here.
        let bin = target.join("tools/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let staged = tmp.path().join("staged");
        std::fs::write(&staged, "#!/bin/sh\necho 'cargo-nextest 0.9.152 (fake)'\n").unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let puts = format!("{builds}; cp ./staged target/tools/bin/{}", exe_name());
        install_with(tmp.path(), cargo(&puts)).unwrap();
        assert!(bin.join(exe_name()).is_file());
        assert!(!target.join("tools-build").exists());
    }

    /// A test cut at the time limit never removes its scratch folder: it is in the
    /// worktree's own temp folder, which the next run empties.
    #[cfg(unix)]
    #[test]
    fn what_a_killed_test_leaves_is_gone_at_the_next_run() {
        use std::os::unix::fs::PermissionsExt;
        let target = tempfile::tempdir().unwrap();
        let homes = Homes::under(target.path());
        homes.empty_tmp().unwrap();
        let mut cmd = Command::new("sh");
        homes.apply(&mut cmd, Purpose::Run);
        cmd.args([
            "-c",
            "mkdir -p \"$TMPDIR/.tmpA/ro\" && echo x > \"$TMPDIR/.tmpA/ro/f\" && \
             chmod 555 \"$TMPDIR/.tmpA/ro\"; echo x > \"$TMPDIR/file\"; exec sleep 30",
        ]);
        let p = run_phase(&mut cmd, Some(Instant::now() + Duration::from_millis(500))).unwrap();
        assert!(p.cut);
        let left = || {
            let names = std::fs::read_dir(&homes.tmp).unwrap().flatten();
            let mut v: Vec<_> = names.map(|e| e.file_name()).collect();
            v.sort();
            v
        };
        assert_eq!(left(), [".tmpA", "file"]);
        // A link in there goes; what it names stays as it is.
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("keep"), "mine").unwrap();
        std::fs::set_permissions(elsewhere.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
        for link in ["link", ".tmpA/link"] {
            std::os::unix::fs::symlink(elsewhere.path(), homes.tmp.join(link)).unwrap();
        }
        homes.empty_tmp().unwrap();
        assert!(left().is_empty(), "{:?}", left());
        assert_eq!(
            std::fs::read(elsewhere.path().join("keep")).unwrap(),
            b"mine"
        );
        let mode = std::fs::metadata(elsewhere.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o750);

        // The folder's name taken by a link: refused, not followed.
        std::fs::remove_dir(&homes.tmp).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &homes.tmp).unwrap();
        assert!(homes.empty_tmp().is_err());
        std::fs::remove_file(&homes.tmp).unwrap();
        assert!(elsewhere.path().join("keep").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_phase_past_its_deadline_is_cut() {
        let mut c = Command::new("sleep");
        c.arg("30");
        let p = run_phase(&mut c, Some(Instant::now() + Duration::from_millis(300))).unwrap();
        assert!(
            p.cut && p.started && !p.ok && p.took < Duration::from_secs(5),
            "{:?}",
            p.took
        );
        // A deadline already past starts nothing.
        let p = run_phase(&mut c, Some(Instant::now())).unwrap();
        assert!(p.cut && !p.started && p.took == Duration::ZERO);
    }

    #[cfg(unix)]
    #[test]
    fn relative_and_empty_path_entries_are_never_probed() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = Homes::under(tmp.path());
        let good = fake_runner(tmp.path(), "good", "echo 'cargo-nextest 0.9.152 (fake)'");
        // The same good runner, named relative to this process's working directory.
        let cwd = std::env::current_dir().unwrap();
        let mut relative = PathBuf::new();
        for _ in cwd.components().skip(1) {
            relative.push("..");
        }
        relative.push(good.strip_prefix("/").unwrap());
        assert!(relative.join(exe_name()).is_file() && relative.is_relative());

        let e = find_in(&homes, &[PathBuf::new(), relative.clone()]).unwrap_err();
        assert!(e.to_string().contains("cargo xtask suite install"), "{e}");
        let found = find_in(&homes, &[PathBuf::new(), relative, good.clone()]).unwrap();
        assert!(found.is_absolute());
        assert_eq!(found, good);
    }

    #[test]
    fn the_workflows_install_the_pinned_runner() {
        let root = crate::util::workspace_root();
        for wf in ["ci.yml", "release-build.yml"] {
            let text = std::fs::read_to_string(root.join(".github/workflows").join(wf)).unwrap();
            // The install step's own `tool:` line, not a mention in a comment.
            let pins: Vec<&str> = text
                .lines()
                .filter_map(|l| l.trim_start().strip_prefix("tool: cargo-nextest@"))
                .map(|rest| {
                    &rest[..rest
                        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                        .unwrap_or(rest.len())]
                })
                .collect();
            assert!(
                !pins.is_empty() && pins.iter().all(|v| *v == NEXTEST_VERSION),
                "{wf}: {pins:?}"
            );
        }
    }
}
