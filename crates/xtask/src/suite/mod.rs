//! `cargo xtask suite`: the test suite under cargo-nextest, against its time limits
//! (docs/design/0.8.1-test-cycle.md).

mod clock;
mod content;
mod runner;

use crate::util;
use anyhow::{Context, Result, bail};
use clock::{DOC_TESTS, EXTRA_RUNS, FAIL, Mode, Stop, TESTS, Times, Verdict};
use content::GitName;
use runner::Purpose;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SuiteArgs {
    #[command(subcommand)]
    cmd: Option<SuiteCmd>,
    /// Test only this crate (repeatable): the editing loop. Without it, the whole suite:
    /// the workspace, the extra feature runs and the doc tests.
    #[arg(short = 'p', long = "package", value_name = "CRATE")]
    packages: Vec<String>,
    /// Stop the run at 240 s of test time (else BUNKO_SUITE_ENFORCE, then git's
    /// bunko.suite.enforce; report-only by default).
    #[arg(long, conflicts_with = "report_only")]
    enforce: bool,
    /// Report the time limit without enforcing it.
    #[arg(long)]
    report_only: bool,
    /// Do not reuse an earlier pass.
    #[arg(long)]
    fresh: bool,
}

#[derive(clap::Subcommand)]
enum SuiteCmd {
    /// Install the pinned test runner (cargo-nextest) into target/tools.
    Install,
    /// Turn the pre-commit hook on in this clone (git's core.hooksPath = .githooks),
    /// record the mode, install the runner. Run it outside any sandbox: it writes the
    /// clone's git configuration.
    Setup {
        /// Enforce the time limit at commit in this clone (bunko.suite.enforce).
        #[arg(long)]
        enforce: bool,
        /// Run the hook's suite through this program, as `<wrapper> <worktree> cargo run
        /// --locked -p xtask -- suite hook`: a machine's own sandbox (bunko.suite.wrapper,
        /// or BUNKO_SUITE_WRAPPER for one command). One executable path, which may hold
        /// spaces; not a command line with arguments.
        #[arg(long, value_name = "PATH")]
        wrapper: Option<String>,
    },
    /// What the pre-commit hook runs: nothing for a commit of documentation only, else
    /// the full suite on the working tree (an earlier pass of the same content counts).
    Hook,
}

/// [`runner::install`] under the worktree's run lock: it deletes what it compiled in.
fn install(root: &Path) -> Result<()> {
    let _lock = lock(root)?;
    runner::install(root)
}

/// The hooks folder `suite setup` turns on (relative to the worktree).
const HOOKS: &str = ".githooks";

pub fn run(a: &SuiteArgs) -> Result<()> {
    let root = util::workspace_root();
    let passed = match &a.cmd {
        Some(SuiteCmd::Install) => return install(&root),
        Some(SuiteCmd::Setup { enforce, wrapper }) => {
            let git = || setup_git(&root);
            return setup(&root, *enforce, wrapper.as_deref(), git, install);
        }
        Some(SuiteCmd::Hook) => hook(&root)?,
        None => {
            let mode = resolve_mode(&root, a.report_only, a.enforce);
            if a.packages.is_empty() {
                run_full(&root, mode, a.fresh)?
            } else {
                run_suite(&root, &a.packages, mode)?.1.passed()
            }
        }
    };
    if !passed {
        std::process::exit(1);
    }
    Ok(())
}

/// The mode: the flags, then `BUNKO_SUITE_ENFORCE`, then git's `bunko.suite.enforce`.
fn resolve_mode(root: &Path, report_only: bool, enforce: bool) -> Mode {
    let env = std::env::var("BUNKO_SUITE_ENFORCE")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let git = git_setting(root, "bunko.suite.enforce");
    clock::mode(report_only, enforce, env.as_deref(), git.as_deref())
}

/// The fingerprint of the content to test, salted with the runner, the compiler and the
/// mode; `None` (said why) where there is none, for example outside a git checkout: the
/// run then neither reuses nor records a pass.
fn fingerprint(root: &Path, mode: Mode) -> Option<String> {
    let rustc = match rustc_probe(root).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => {
            eprintln!("suite: note: rustc -V failed; this run is not reused or recorded");
            return None;
        }
    };
    let salt = format!("{}\n{rustc}\n{}", runner::NEXTEST_VERSION, mode.profile());
    match content::fingerprint(root, &salt) {
        Ok(fp) => Some(fp),
        Err(e) => {
            eprintln!("suite: note: {e:#}; this run is not reused or recorded");
            None
        }
    }
}

/// `rustc -V` in `root` (`RUSTC` if set), git's variables removed as from the phases.
fn rustc_probe(root: &Path) -> Command {
    let mut cmd = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    runner::scrub_git_env(&mut cmd);
    cmd.current_dir(root).arg("-V");
    cmd
}

/// Why the hook skips the suite, if it does: nothing staged against HEAD (an amended
/// message, an empty commit), or documentation only.
fn skip_reason(staged: &[GitName], read_by_tests: &[String]) -> Option<&'static str> {
    if staged.is_empty() {
        Some("nothing staged")
    } else if staged.iter().all(|n| n.is_docs(read_by_tests)) {
        Some("documentation only")
    } else {
        None
    }
}

/// `cargo xtask suite hook`. Whether it passed.
fn hook(root: &Path) -> Result<bool> {
    hook_in(
        root,
        &suite_dir(root),
        waiting_line,
        || runner::find(root).map(drop),
        |mode, waited| Ok(run_locked(root, &[], mode, waited)?.1),
    )
}

/// [`hook`] with the worktree's suite folder `dir` (lock and record), the wait notice
/// and the run. Every `git` read here, the fingerprint's included, has the environment
/// git gave the hook; every child the run starts is scrubbed.
fn hook_in(
    root: &Path,
    dir: &Path,
    on_wait: impl FnOnce(),
    check_runner: impl FnOnce() -> Result<()>,
    run: impl FnOnce(Mode, Duration) -> Result<Verdict>,
) -> Result<bool> {
    let read_by_tests = content::read_exceptions(root)?;
    let staged = content::staged(root)?;
    if let Some(why) = skip_reason(&staged, &read_by_tests) {
        println!("suite: skipped ({why})");
        return Ok(true);
    }
    let unstaged = content::unstaged_tested(root, &read_by_tests)?;
    let mode = resolve_mode(root, false, false);
    if !unstaged.is_empty() {
        println!(
            "suite: note: the working tree is tested as it is, including {} file(s) with \
             changes that are not staged",
            unstaged.len()
        );
    }
    // The fingerprint is taken under the lock: of the content the run tests, even when
    // the worktree changed while another run held the lock.
    run_full_in(
        dir,
        false,
        on_wait,
        check_runner,
        || fingerprint(root, mode),
        |waited| run(mode, waited),
    )
}

/// The `git` command `suite setup` runs in `root`: the caller's environment untouched, so
/// it reads and writes the configuration the caller's git would (`GIT_CONFIG_GLOBAL`,
/// `GIT_CONFIG_SYSTEM` and the like included). Only the children that build and run the
/// tests are scrubbed.
fn setup_git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root);
    cmd
}

/// `cargo xtask suite setup`: `install` the runner, record the mode (and the wrapper),
/// then turn the hook on in the clone at `root` (`core.hooksPath`, last: a setup that
/// stops early leaves no hook that cannot run). `git` makes a `git` command for the
/// clone. A clone with hooks of its own (another `core.hooksPath`, a hook in its hooks
/// folder) is left as it is: `core.hooksPath` would turn them off.
fn setup(
    root: &Path,
    enforce: bool,
    wrapper: Option<&str>,
    git: impl Fn() -> Command,
    install: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    // The reads and the writes alike: `git()` as it comes, the caller's environment.
    let read = |args: &[&str]| -> Result<std::process::Output> {
        git()
            .args(args)
            .output()
            .with_context(|| format!("starting git {}", args.join(" ")))
    };
    // Nothing is written until both checks are conclusive.
    let hooks_path = read(&["config", "--get", "core.hooksPath"])?;
    match hooks_path.status.code() {
        Some(0) => {
            // Compared as written: only the line end git adds is dropped.
            let raw = String::from_utf8_lossy(&hooks_path.stdout);
            let current = raw.strip_suffix('\n').unwrap_or(&raw);
            if current != HOOKS {
                bail!(
                    "suite setup changed nothing: core.hooksPath is already set to \
                     {current:?}, and the suite's hook would replace those hooks"
                );
            }
        }
        // Not set.
        Some(1) => {}
        _ => bail!(
            "suite setup changed nothing: git could not read core.hooksPath ({})",
            String::from_utf8_lossy(&hooks_path.stderr).trim()
        ),
    }
    let common = read(&["rev-parse", "--git-common-dir"])?;
    if !common.status.success() {
        bail!(
            "suite setup changed nothing: git rev-parse --git-common-dir failed: {}",
            String::from_utf8_lossy(&common.stderr).trim()
        );
    }
    let common = String::from_utf8_lossy(&common.stdout);
    let hooks = root
        .join(common.strip_suffix('\n').unwrap_or(&common))
        .join("hooks");
    let unlisted = |e: std::io::Error| {
        anyhow::anyhow!(
            "suite setup changed nothing: {} cannot be listed ({e}), and may hold hooks of \
             this clone that core.hooksPath would turn off",
            hooks.display()
        )
    };
    match std::fs::read_dir(&hooks) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(unlisted(e)),
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(unlisted)?;
                let is_dir = entry.file_type().map_err(unlisted)?.is_dir();
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_dir && !name.ends_with(".sample") {
                    bail!(
                        "suite setup changed nothing: {} is a hook of this clone, and \
                         core.hooksPath would turn it off",
                        hooks.join(&name).display()
                    );
                }
            }
        }
    }

    install(root)?;
    let enforce = if enforce { "true" } else { "false" };
    let mut settings = vec![("bunko.suite.enforce", enforce)];
    if let Some(w) = wrapper {
        settings.push(("bunko.suite.wrapper", w));
    }
    settings.push(("core.hooksPath", HOOKS));
    for (key, value) in settings {
        let out = read(&["config", key, value])?;
        if !out.status.success() {
            bail!(
                "git could not write its configuration ({key}: {}): run \
                 `cargo xtask suite setup` outside the sandbox",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        println!("suite: set {key} = {value}");
    }
    Ok(())
}

/// `git config --get <key>` in `root`; `None` when unset or when git fails.
fn git_setting(root: &Path, key: &str) -> Option<String> {
    // Deliberately the caller's environment, not the test homes: git must read the
    // user's own configuration (its global file may live in their XDG config home).
    let out = content::read_git(root)
        .args(["config", "--get", key])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The extra feature runs of a full run, in order (each `cargo nextest run` arguments).
///
/// 1. This server's OCR runs in a worker process, which never outlives it.
/// 2. xtask's `live` feature (the live runs' sign-in commands, on the cloud simulator).
/// 3. The lite build compiles and tests on every OS.
const EXTRAS: [&[&str]; 3] = [
    &[
        "-p",
        "mokuro-bunko",
        "--features",
        "testing",
        "--test",
        "local_ocr_worker_cli",
    ],
    &["-p", "xtask", "--features", "live"],
    &["-p", "mokuro-bunko", "--no-default-features"],
];

/// The run: take the worktree's lock, build, run the tests against the clock, print the
/// summary line. `packages` empty is the full suite. Returns the times and the verdict;
/// the caller turns the verdict into the exit status.
pub(crate) fn run_suite(root: &Path, packages: &[String], mode: Mode) -> Result<(Times, Verdict)> {
    let (_lock, waited) = lock(root)?;
    run_locked(root, packages, mode, waited)
}

/// The full run with the record of passes. Whether it passed.
fn run_full(root: &Path, mode: Mode, fresh: bool) -> Result<bool> {
    run_full_in(
        &suite_dir(root),
        fresh,
        waiting_line,
        || runner::find(root).map(drop),
        || fingerprint(root, mode),
        |waited| Ok(run_locked(root, &[], mode, waited)?.1),
    )
}

/// Under the lock in `dir` (`<target>/suite`): the runner is checked (`check_runner`),
/// the content's `fingerprint` is taken, and a content that already passed (the record,
/// `<dir>/passed`) is not tested again unless `fresh`. Otherwise its record is withdrawn,
/// `run` (told the wait) runs it, and a pass is recorded if the fingerprint, taken
/// again, is unchanged.
fn run_full_in(
    dir: &Path,
    fresh: bool,
    on_wait: impl FnOnce(),
    check_runner: impl FnOnce() -> Result<()>,
    fingerprint: impl Fn() -> Option<String>,
    run: impl FnOnce(Duration) -> Result<Verdict>,
) -> Result<bool> {
    let (_lock, waited) = lock_with(dir, on_wait)?;
    // A pass is reused only where the suite could run: the pinned runner is in place.
    check_runner()?;
    let fp = fingerprint();
    let record = dir.join("passed");
    if let Some(fp) = fp.as_deref().filter(|_| !fresh)
        && let Some(when) = content::passed(&record, fp)
    {
        println!("suite: PASS (reused: this content passed at {when})");
        return Ok(true);
    }
    // A run starts: an earlier pass of this content stands again only if this run passes
    // (a forced rerun that fails, stops or is interrupted withdraws it).
    if let Some(fp) = &fp {
        content::forget(&record, fp)?;
    }
    let verdict = run(waited)?;
    if let Some(fp) = &fp
        && verdict.passed()
    {
        // The content may have changed while it was built and tested (an editor, another
        // worker): the pass is recorded only for the content still there.
        match fingerprint() {
            Some(now) if now == *fp => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if let Err(e) = content::record(&record, fp, &verdict, &util::iso_utc(now)) {
                    eprintln!("suite: note: the pass was not recorded: {e:#}");
                }
            }
            Some(_) => println!(
                "suite: note: the working tree changed during the run; this pass is not recorded"
            ),
            // `fingerprint` said why.
            None => {}
        }
    }
    Ok(verdict.passed())
}

/// The worktree's suite folder: its run lock and its record of passes.
fn suite_dir(root: &Path) -> PathBuf {
    util::target_dir(root).join("suite")
}

fn waiting_line() {
    println!("suite: waiting for another run in this worktree");
}

/// The worktree's run lock, `<target>/suite/lock`, and how long it took to get it.
fn lock(root: &Path) -> Result<(File, Duration)> {
    lock_with(&suite_dir(root), waiting_line)
}

/// The run itself, the worktree's lock held (`waited` for it).
fn run_locked(
    root: &Path,
    packages: &[String],
    mode: Mode,
    waited: Duration,
) -> Result<(Times, Verdict)> {
    let runner_dir = runner::find(root)?;
    let homes = runner::Homes::create(root)?;
    homes.empty_tmp()?;
    let full = packages.is_empty();
    let scope: Vec<&str> = if full {
        vec!["--workspace"]
    } else {
        packages.iter().flat_map(|p| ["-p", p.as_str()]).collect()
    };
    let extras: &[&[&str]] = if full { &EXTRAS } else { &[] };
    let nextest = |purpose, args: &[&str]| {
        let mut cmd = runner::nextest(root, &runner_dir, purpose);
        cmd.args(args);
        cmd
    };
    let mut times = Times {
        waited,
        ..Times::default()
    };

    // The build: what every nextest phase runs, compiled before the test clock starts.
    let mut built = true;
    for args in std::iter::once(scope.as_slice()).chain(extras.iter().copied()) {
        let mut cmd = nextest(Purpose::Build, &["run", "--no-run", "--locked"]);
        let phase = runner::run_phase(cmd.args(args), None)?;
        built &= phase.ok;
        times.build += phase.took;
    }

    // The tests, one clock.
    let (mut ok, mut cut) = (built, None);
    if built {
        let started = Instant::now();
        // In enforce mode nextest's own `global-timeout` stops the main phase (and lists
        // the unfinished tests): its deadline here is a backstop.
        let (main_deadline, deadline) = match mode {
            Mode::Enforce => (
                Some(started + FAIL + Duration::from_secs(30)),
                Some(started + FAIL),
            ),
            Mode::Report => (None, None),
        };
        let run = ["run", "--locked", "-P", mode.profile()];
        let mut commands: Vec<(&'static str, Command, Option<Instant>)> = Vec::new();
        let mut main = nextest(Purpose::Run, &run);
        main.args(&scope);
        commands.push((TESTS, main, main_deadline));
        for args in extras {
            let mut cmd = nextest(Purpose::Run, &run);
            cmd.args(*args);
            commands.push((EXTRA_RUNS, cmd, deadline));
        }
        if full {
            let mut doc = util::cargo();
            homes.apply(&mut doc, Purpose::Run);
            doc.current_dir(root)
                .args(["test", "--workspace", "--doc", "--locked"]);
            commands.push((DOC_TESTS, doc, deadline));
        }
        let phases = commands
            .into_iter()
            .map(|(name, mut cmd, deadline)| -> TestPhase {
                (
                    name,
                    Box::new(move || runner::run_phase(&mut cmd, deadline)),
                )
            })
            .collect();
        (ok, cut) = run_tests(phases, mode)?;
        times.tests = started.elapsed();
    } else {
        eprintln!("suite: the build failed; no tests were run");
    }

    let verdict = clock::verdict(&times, ok, cut, mode);
    let line = clock::summary_for(&times, &verdict, mode, clock::load(), packages);
    println!("{line}");
    Ok((times, verdict))
}

/// A test phase: the name the summary prints, and the run of it (against its deadline).
type TestPhase<'a> = (&'static str, Box<dyn FnMut() -> Result<runner::Phase> + 'a>);

/// Run the test phases in order. A failed phase does not stop the later ones (the whole
/// suite is reported); the run stops in a phase cut at its deadline, and, in enforce
/// mode, in a phase that failed with the test clock (the phases' time) at [`FAIL`]:
/// nextest's own `global-timeout` ended it, and the later phases have no time left.
/// Returns whether every phase passed, and the phase the run stopped in and how
/// ([`Stop`]: only the main phase is ended by nextest's own timeout).
fn run_tests(phases: Vec<TestPhase>, mode: Mode) -> Result<(bool, Option<(&'static str, Stop)>)> {
    let (mut ok, mut spent) = (true, Duration::ZERO);
    for (name, mut run) in phases {
        let phase = run()?;
        ok &= phase.ok;
        spent += phase.took;
        if phase.cut {
            let how = if phase.started {
                Stop::Ended
            } else {
                Stop::NoTimeLeft
            };
            return Ok((ok, Some((name, how))));
        }
        if mode == Mode::Enforce && !phase.ok && spent >= FAIL {
            let how = if name == TESTS {
                Stop::Timeout
            } else {
                Stop::Ended
            };
            return Ok((ok, Some((name, how))));
        }
    }
    Ok((ok, None))
}

/// The worktree's run lock, `<dir>/lock` (`<target>/suite/lock`), held until the
/// returned file is dropped, and how long it took to get it: when another run holds it,
/// `on_wait` is called and the wait is timed from just before.
fn lock_with(dir: &Path, on_wait: impl FnOnce()) -> Result<(File, Duration)> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok((file, Duration::ZERO)),
        Err(TryLockError::WouldBlock) => {
            let started = Instant::now();
            on_wait();
            file.lock()
                .with_context(|| format!("locking {}", path.display()))?;
            Ok((file, started.elapsed()))
        }
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use content::testing::{Scratch, have_git, scratch, scratch_git};

    /// `git config --get <key>` in the scratch repository.
    fn setting(s: &Scratch, key: &str) -> Option<String> {
        let out = scratch_git(s.repo())
            .args(["config", "--get", key])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// `suite setup` on the scratch repository, the install step recorded, not run.
    fn setup_scratch(s: &Scratch, enforce: bool, wrapper: Option<&str>) -> (Result<()>, bool) {
        let installed = std::cell::Cell::new(false);
        let r = setup(
            s.repo(),
            enforce,
            wrapper,
            || scratch_git(s.repo()),
            |_| {
                installed.set(true);
                Ok(())
            },
        );
        (r, installed.get())
    }

    #[test]
    fn setup_turns_the_hook_on_and_records_the_settings() {
        if !have_git() {
            return;
        }
        let s = scratch(&[]);
        let (r, installed) = setup_scratch(&s, true, Some("/opt/my sandbox/run"));
        r.unwrap();
        assert!(installed);
        assert_eq!(setting(&s, "core.hooksPath").as_deref(), Some(".githooks"));
        assert_eq!(setting(&s, "bunko.suite.enforce").as_deref(), Some("true"));
        assert_eq!(
            setting(&s, "bunko.suite.wrapper").as_deref(),
            Some("/opt/my sandbox/run")
        );
        // Again, report-only and without a wrapper: the hook is already ours.
        let (r, installed) = setup_scratch(&s, false, None);
        r.unwrap();
        assert!(installed);
        assert_eq!(setting(&s, "bunko.suite.enforce").as_deref(), Some("false"));
        assert_eq!(
            setting(&s, "bunko.suite.wrapper").as_deref(),
            Some("/opt/my sandbox/run")
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_where_git_cannot_write_says_to_run_outside_the_sandbox() {
        use std::os::unix::fs::PermissionsExt;
        if !have_git() {
            return;
        }
        let s = scratch(&[]);
        let git_dir = s.repo().join(".git");
        let mode = |m| std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(m));
        // A read-only git folder, as inside the sandbox: no config.lock can be made.
        mode(0o555).unwrap();
        if std::fs::write(git_dir.join("probe"), "").is_ok() {
            mode(0o755).unwrap();
            eprintln!("skipped: a read-only folder is writable here (root)");
            return;
        }
        let (r, installed) = setup_scratch(&s, false, None);
        mode(0o755).unwrap();
        let e = r.unwrap_err().to_string();
        assert!(
            e.contains("could not write") && e.contains("outside the sandbox"),
            "{e}"
        );
        // The runner is installed first; the hook was never turned on.
        assert!(installed);
        assert_eq!(setting(&s, "core.hooksPath"), None);
    }

    #[test]
    fn setup_installs_first_and_turns_the_hook_on_last() {
        if !have_git() {
            return;
        }
        // An install that fails: nothing is written.
        let s = scratch(&[]);
        let r = setup(
            s.repo(),
            true,
            Some("w"),
            || scratch_git(s.repo()),
            |_| bail!("the install failed"),
        );
        assert!(r.unwrap_err().to_string().contains("install failed"));
        for key in [
            "core.hooksPath",
            "bunko.suite.enforce",
            "bunko.suite.wrapper",
        ] {
            assert_eq!(setting(&s, key), None, "{key}");
        }
        // The install runs before any setting is written.
        let r = setup(
            s.repo(),
            true,
            Some("w"),
            || scratch_git(s.repo()),
            |_| {
                assert_eq!(setting(&s, "core.hooksPath"), None);
                assert_eq!(setting(&s, "bunko.suite.enforce"), None);
                Ok(())
            },
        );
        r.unwrap();
        assert_eq!(setting(&s, "core.hooksPath").as_deref(), Some(".githooks"));
    }

    /// The hook script starts a wrapper whose path holds a space, as one program.
    #[cfg(unix)]
    #[test]
    fn the_hook_starts_a_wrapper_whose_path_holds_spaces() {
        use std::os::unix::fs::PermissionsExt;
        if !have_git() {
            return;
        }
        let s = scratch(&[]);
        let tools = tempfile::tempdir().unwrap();
        let dir = tools.path().join("my sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("run it");
        // The fake records its arguments, one per line; no path goes into its text.
        std::fs::write(&wrapper, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.seen\"\n").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hook = util::workspace_root().join(".githooks").join("pre-commit");
        let run = || {
            let mut cmd = Command::new("sh");
            runner::scrub_git_env(&mut cmd);
            cmd.arg(&hook)
                .current_dir(s.repo())
                .env("BUNKO_SUITE_WRAPPER", &wrapper)
                .output()
                .unwrap()
        };
        // A process another test thread forked while the script was open for writing
        // holds it until that process execs ("Text file busy"): wait until it runs.
        let mut out = run();
        for _ in 0..200 {
            if out.status.success() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            out = run();
        }
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let seen = std::fs::read_to_string(dir.join("run it.seen")).unwrap();
        let args: Vec<&str> = seen.lines().collect();
        let root = String::from_utf8(
            scratch_git(s.repo())
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(
            args,
            [
                root.trim_end(),
                "cargo",
                "run",
                "--locked",
                "-p",
                "xtask",
                "--",
                "suite",
                "hook"
            ]
        );
    }

    #[test]
    fn the_hook_skips_only_documentation_or_nothing() {
        use content::GitName::{NotUtf8, Utf8};
        let ex = vec!["docs/rust-port/GUI-COVERAGE.md".to_string()];
        let u = |n: &str| Utf8(n.to_string());
        assert_eq!(skip_reason(&[], &ex), Some("nothing staged"));
        assert_eq!(
            skip_reason(&[u("docs/a.md"), u("README.md")], &ex),
            Some("documentation only")
        );
        assert_eq!(skip_reason(&[u("docs/a.md"), u("src.rs")], &ex), None);
        assert_eq!(
            skip_reason(&[u("docs/rust-port/GUI-COVERAGE.md")], &ex),
            None
        );
        assert_eq!(
            skip_reason(&[NotUtf8("docs/bad\u{fffd}.md".to_string())], &ex),
            None
        );
    }

    #[test]
    fn the_hook_fingerprints_the_content_it_tests_after_the_wait() {
        if !have_git() {
            return;
        }
        let s = scratch(&[("src.rs", "fn a() {}\n")]);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("suite");
        let record = dir.join("passed");
        let mode = resolve_mode(s.repo(), false, false);
        let earlier = fingerprint(s.repo(), mode).unwrap();
        content::record(&record, &earlier, &Verdict::Pass, "earlier").unwrap();

        // Another run holds the worktree's lock; the hook waits for it.
        let (held, _) = lock_with(&dir, || panic!("the first run waited")).unwrap();
        let (waiting, is_waiting) = std::sync::mpsc::channel();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let passed = std::thread::scope(|scope| {
            let hook = scope.spawn(|| {
                hook_in(
                    s.repo(),
                    &dir,
                    move || waiting.send(()).unwrap(),
                    || Ok(()),
                    |_, _| {
                        ran.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(Verdict::Pass)
                    },
                )
            });
            is_waiting.recv().unwrap();
            // The content changes while the hook waits.
            content::testing::write(s.repo(), "src.rs", "fn b() {}\n");
            drop(held);
            hook.join().unwrap().unwrap()
        });
        assert!(passed);
        assert!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            "a pass of the earlier content was reused"
        );
        let tested = fingerprint(s.repo(), mode).unwrap();
        assert_ne!(tested, earlier);
        assert!(
            content::passed(&record, &tested).is_some(),
            "the content tested was not recorded"
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_refuses_when_it_cannot_tell_whether_the_clone_has_hooks() {
        use std::os::unix::fs::PermissionsExt;
        if !have_git() {
            return;
        }
        // A hooks folder that can be entered but not listed: its hooks still run.
        let s = scratch(&[]);
        let hooks = s.repo().join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let mode = |m| std::fs::set_permissions(&hooks, std::fs::Permissions::from_mode(m));
        mode(0o311).unwrap();
        if std::fs::read_dir(&hooks).is_ok() {
            mode(0o755).unwrap();
            eprintln!("skipped: an unlistable folder is listable here (root)");
            return;
        }
        let (r, installed) = setup_scratch(&s, true, Some("w"));
        mode(0o755).unwrap();
        let e = r.unwrap_err().to_string();
        assert!(e.contains("changed nothing") && !e.contains('\n'), "{e}");
        assert!(!installed);
        assert_eq!(setting(&s, "core.hooksPath"), None);
        assert_eq!(setting(&s, "bunko.suite.enforce"), None);

        // A configuration git cannot read.
        let s = scratch(&[]);
        std::fs::write(s.repo().join(".git").join("config"), "[core\nnot a line\n").unwrap();
        let (r, installed) = setup_scratch(&s, true, None);
        let e = r.unwrap_err().to_string();
        assert!(
            e.contains("changed nothing") && e.contains("core.hooksPath"),
            "{e}"
        );
        assert!(!installed);
    }

    #[test]
    fn setup_compares_the_hooks_path_as_written() {
        if !have_git() {
            return;
        }
        let s = scratch(&[]);
        assert!(
            scratch_git(s.repo())
                .args(["config", "core.hooksPath", ".githooks "])
                .status()
                .unwrap()
                .success()
        );
        let (r, installed) = setup_scratch(&s, true, None);
        let e = r.unwrap_err().to_string();
        assert!(e.contains("\".githooks \""), "{e}");
        assert!(!installed);
        assert_eq!(setting(&s, "bunko.suite.enforce"), None);
    }

    #[test]
    fn the_compiler_probe_loses_gits_variables() {
        let cmd = rustc_probe(Path::new("/the-root"));
        let env: Vec<_> = cmd.get_envs().collect();
        for name in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
            assert!(
                env.contains(&(std::ffi::OsStr::new(name), None)),
                "{name}: {env:?}"
            );
        }
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/the-root")));
    }

    #[test]
    fn setup_reads_git_with_the_callers_environment() {
        let root = Path::new("/the-root");
        let cmd = setup_git(root);
        let changed: Vec<_> = cmd.get_envs().collect();
        assert!(changed.is_empty(), "{changed:?}");
        assert_eq!(cmd.get_current_dir(), Some(root));

        if !have_git() {
            return;
        }
        // A global configuration the caller's environment chose, with its own hooks.
        let s = scratch(&[]);
        let global = s.repo().parent().unwrap().join("chosen-global-config");
        std::fs::write(&global, "[core]\n\thooksPath = global-hooks\n").unwrap();
        let installed = std::cell::Cell::new(false);
        let r = setup(
            s.repo(),
            true,
            Some("w"),
            || {
                // Inherited git variables (a hook's `GIT_DIR`) shed first, so this setup
                // can only reach the scratch repository; then the configuration chosen.
                let mut cmd = setup_git(s.repo());
                runner::scrub_git_env(&mut cmd);
                cmd.env("GIT_CONFIG_GLOBAL", &global)
                    .env("GIT_CONFIG_NOSYSTEM", "1");
                cmd
            },
            |_| {
                installed.set(true);
                Ok(())
            },
        );
        let e = r.unwrap_err().to_string();
        assert!(e.contains("global-hooks") && !e.contains('\n'), "{e}");
        assert!(!installed.get());
        assert_eq!(setting(&s, "core.hooksPath"), None);
        assert_eq!(setting(&s, "bunko.suite.enforce"), None);
        assert_eq!(setting(&s, "bunko.suite.wrapper"), None);
    }

    /// Setup through a fake `git` that records every `GIT_` variable it is started with
    /// and answers: nothing set, git folder `.git` (no hooks folder), writes succeed.
    #[cfg(unix)]
    #[test]
    fn setup_adds_nothing_to_the_callers_git_environment() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let seen = tmp.path().join("seen");
        let calls_file = tmp.path().join("calls");
        let fake = tmp.path().join("fake-git");
        let script = "#!/bin/sh\n\
                      env | grep '^GIT_' >> \"$SEEN\"\n\
                      printf '%s\\n' \"$*\" >> \"$CALLS\"\n\
                      case \"$1 $2\" in\n\
                      'config --get') exit 1 ;;\n\
                      'rev-parse --git-common-dir') echo .git ;;\n\
                      esac\n\
                      exit 0\n";
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A process another test thread forked while the script was open for writing holds
        // it until that process execs ("Text file busy"): wait until it runs.
        for _ in 0..200 {
            let mut probe = Command::new(&fake);
            runner::scrub_git_env(&mut probe);
            // Both files the script appends to are this test's own: a `CALLS` the caller
            // exported is never written.
            probe
                .env("SEEN", tmp.path().join("probe"))
                .env("CALLS", tmp.path().join("probe-calls"));
            match probe.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => break,
            }
        }
        let calls = std::cell::Cell::new(0);
        let installed = std::cell::Cell::new(false);
        setup(
            tmp.path(),
            true,
            Some("w"),
            || {
                calls.set(calls.get() + 1);
                // The caller's own environment, its inherited git variables shed: what
                // the fake then sees of `GIT_` came from setup.
                let mut cmd = Command::new(&fake);
                runner::scrub_git_env(&mut cmd);
                cmd.current_dir(tmp.path())
                    .env("SEEN", &seen)
                    .env("CALLS", &calls_file);
                cmd
            },
            |_| {
                installed.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(installed.get());
        assert_eq!(calls.get(), 5, "config --get, rev-parse, three writes");
        let added = std::fs::read_to_string(&seen).unwrap_or_default();
        assert_eq!(added, "", "setup changed the caller's git environment");
        // The settings, the hook last.
        let calls = std::fs::read_to_string(&calls_file).unwrap();
        let writes: Vec<_> = calls.lines().skip(2).collect();
        assert_eq!(
            writes,
            [
                "config bunko.suite.enforce true",
                "config bunko.suite.wrapper w",
                "config core.hooksPath .githooks"
            ]
        );
    }

    #[test]
    fn setup_never_turns_off_the_clones_own_hooks() {
        if !have_git() {
            return;
        }
        // Another hooks folder.
        let s = scratch(&[]);
        assert!(
            scratch_git(s.repo())
                .args(["config", "core.hooksPath", "my-hooks"])
                .status()
                .unwrap()
                .success()
        );
        let (r, installed) = setup_scratch(&s, true, Some("w"));
        let e = r.unwrap_err().to_string();
        assert!(
            e.contains("core.hooksPath") && e.contains("my-hooks"),
            "{e}"
        );
        assert!(!e.contains('\n'), "{e}");
        assert!(!installed);
        assert_eq!(setting(&s, "core.hooksPath").as_deref(), Some("my-hooks"));
        assert_eq!(setting(&s, "bunko.suite.enforce"), None);
        assert_eq!(setting(&s, "bunko.suite.wrapper"), None);

        // A hook of the clone's own (the samples git ships are not hooks).
        let s = scratch(&[]);
        let hooks = s.repo().join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("pre-commit.sample"), "#!/bin/sh\n").unwrap();
        let (r, installed) = setup_scratch(&s, false, None);
        r.unwrap();
        assert!(installed);
        assert!(
            scratch_git(s.repo())
                .args(["config", "--unset", "core.hooksPath"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(hooks.join("commit-msg"), "#!/bin/sh\n").unwrap();
        let (r, installed) = setup_scratch(&s, true, None);
        let e = r.unwrap_err().to_string();
        assert!(e.contains("commit-msg"), "{e}");
        assert!(!e.contains('\n'), "{e}");
        assert!(!installed);
        assert_eq!(setting(&s, "core.hooksPath"), None);
        assert_eq!(setting(&s, "bunko.suite.enforce").as_deref(), Some("false"));
    }

    /// [`run_full_in`] on the suite folder `dir`, the content's fingerprint `fp`, the
    /// runner's check `check` and the run `run`.
    fn full_in(
        dir: &Path,
        fresh: bool,
        check: Result<()>,
        fp: impl Fn() -> Option<String>,
        run: impl FnOnce(Duration) -> Result<Verdict>,
    ) -> Result<bool> {
        run_full_in(dir, fresh, || {}, || check, fp, run)
    }

    #[test]
    fn a_forced_rerun_that_does_not_pass_withdraws_the_earlier_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("suite");
        let record = dir.join("passed");
        let fp = "f".repeat(64);
        let same = || Some(fp.clone());
        type Outcome = fn() -> Result<Verdict>;
        let outcomes: [(&str, Outcome); 3] = [
            ("a failure", || Ok(Verdict::Failed)),
            ("a stop", || {
                Ok(Verdict::Stopped {
                    phase: TESTS,
                    how: Stop::Timeout,
                })
            }),
            ("an interruption", || bail!("interrupted")),
        ];
        for (what, outcome) in outcomes {
            assert!(full_in(&dir, false, Ok(()), same, |_| Ok(Verdict::Pass)).unwrap());
            assert!(content::passed(&record, &fp).is_some());
            let forced = full_in(&dir, true, Ok(()), same, |_| outcome());
            assert!(!forced.is_ok_and(|passed| passed), "{what}");
            assert_eq!(
                content::passed(&record, &fp),
                None,
                "{what}: still recorded"
            );
            // The next ordinary run tests again.
            let ran = std::cell::Cell::new(false);
            let passed = full_in(&dir, false, Ok(()), same, |_| {
                ran.set(true);
                Ok(Verdict::Pass)
            });
            assert!(
                passed.unwrap() && ran.get(),
                "{what}: the earlier pass was reused"
            );
        }
    }

    #[test]
    fn a_pass_is_not_recorded_when_the_content_changed_during_the_run() {
        if !have_git() {
            return;
        }
        let s = scratch(&[("src.rs", "fn a() {}\n")]);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("suite");
        let fp = || content::fingerprint(s.repo(), "salt").ok();
        let before = fp().unwrap();
        let passed = full_in(&dir, false, Ok(()), fp, |_| {
            // An editor saves while the suite runs.
            content::testing::write(s.repo(), "src.rs", "fn b() {}\n");
            Ok(Verdict::Pass)
        });
        assert!(passed.unwrap(), "the run itself passed");
        let after = fp().unwrap();
        assert_ne!(after, before);
        let record = dir.join("passed");
        assert_eq!(
            content::passed(&record, &before),
            None,
            "the content before"
        );
        assert_eq!(content::passed(&record, &after), None, "the content after");
        // Unchanged during the run, it is recorded.
        assert!(full_in(&dir, false, Ok(()), fp, |_| Ok(Verdict::Pass)).unwrap());
        assert!(content::passed(&record, &after).is_some());
    }

    #[test]
    fn a_pass_is_reused_only_with_the_pinned_runner_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("suite");
        let fp = "f".repeat(64);
        let same = || Some(fp.clone());
        assert!(full_in(&dir, false, Ok(()), same, |_| Ok(Verdict::Pass)).unwrap());
        let missing = || Err(anyhow::anyhow!("the test runner is not installed here"));
        let r = full_in(&dir, false, missing(), same, |_| Ok(Verdict::Pass));
        let e = r.expect_err("a pass was reused without the runner");
        assert!(e.to_string().contains("not installed"), "{e}");
        // With the runner, it is reused.
        let r = full_in(&dir, false, Ok(()), same, |_| panic!("ran again"));
        assert!(r.unwrap());
    }

    #[test]
    fn a_second_run_waits_for_the_first_and_counts_the_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let (first, waited) = lock_with(tmp.path(), || panic!("the first run waited")).unwrap();
        assert_eq!(waited, Duration::ZERO);
        let dir = tmp.path().to_path_buf();
        let (blocked, is_blocked) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || lock_with(&dir, || blocked.send(()).unwrap()));
        // The second run found the lock taken: from here its wait is on the clock.
        is_blocked.recv().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!second.is_finished(), "the second run did not wait");
        drop(first);
        let waited = second.join().unwrap().unwrap().1;
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
    }

    /// A phase that records that it started and returns `phase`.
    fn fake<'a>(
        started: &'a std::cell::RefCell<Vec<&'static str>>,
        name: &'static str,
        ok: bool,
        took: u64,
    ) -> TestPhase<'a> {
        let run = move || {
            started.borrow_mut().push(name);
            Ok(runner::Phase {
                ok,
                cut: false,
                started: true,
                took: Duration::from_secs(took),
            })
        };
        (name, Box::new(run))
    }

    #[test]
    fn a_main_phase_ended_by_the_global_timeout_stops_the_run_in_tests() {
        let started = std::cell::RefCell::new(Vec::new());
        // A full run: nextest's own global timeout ended the main phase (not ok, at the
        // limit, not cut by xtask).
        let phases = || {
            vec![
                fake(&started, TESTS, false, 240),
                fake(&started, EXTRA_RUNS, true, 5),
                fake(&started, DOC_TESTS, true, 2),
            ]
        };
        let (ok, cut) = run_tests(phases(), Mode::Enforce).unwrap();
        assert_eq!((ok, cut), (false, Some((TESTS, Stop::Timeout))));
        assert_eq!(*started.borrow(), [TESTS], "a later phase was started");
        let times = Times {
            tests: Duration::from_secs(240),
            ..Times::default()
        };
        assert_eq!(
            clock::verdict(&times, ok, cut, Mode::Enforce),
            Verdict::Stopped {
                phase: TESTS,
                how: Stop::Timeout
            }
        );

        // Report mode enforces nothing: every phase runs and the failure is reported.
        started.borrow_mut().clear();
        let (ok, cut) = run_tests(phases(), Mode::Report).unwrap();
        assert_eq!((ok, cut), (false, None));
        assert_eq!(*started.borrow(), [TESTS, EXTRA_RUNS, DOC_TESTS]);

        // A main phase that failed under the limit: the later phases still run.
        started.borrow_mut().clear();
        let phases = vec![
            fake(&started, TESTS, false, 92),
            fake(&started, EXTRA_RUNS, true, 5),
            fake(&started, DOC_TESTS, true, 2),
        ];
        assert_eq!(run_tests(phases, Mode::Enforce).unwrap(), (false, None));
        assert_eq!(*started.borrow(), [TESTS, EXTRA_RUNS, DOC_TESTS]);
    }

    #[test]
    fn a_cut_phase_ends_the_run() {
        let started = std::cell::RefCell::new(Vec::new());
        let cut = |name: &'static str, began: bool| -> TestPhase {
            let started = &started;
            (
                name,
                Box::new(move || {
                    started.borrow_mut().push(name);
                    Ok(runner::Phase {
                        ok: false,
                        cut: true,
                        started: began,
                        took: Duration::from_secs(if began { 10 } else { 0 }),
                    })
                }),
            )
        };
        let phases = vec![
            fake(&started, TESTS, true, 230),
            cut(EXTRA_RUNS, true),
            fake(&started, DOC_TESTS, true, 2),
        ];
        assert_eq!(
            run_tests(phases, Mode::Enforce).unwrap(),
            (false, Some((EXTRA_RUNS, Stop::Ended)))
        );
        assert_eq!(*started.borrow(), [TESTS, EXTRA_RUNS]);

        // A phase whose deadline had passed before it could start: no time left.
        started.borrow_mut().clear();
        let phases = vec![
            fake(&started, TESTS, true, 240),
            cut(EXTRA_RUNS, false),
            fake(&started, DOC_TESTS, true, 2),
        ];
        assert_eq!(
            run_tests(phases, Mode::Enforce).unwrap(),
            (false, Some((EXTRA_RUNS, Stop::NoTimeLeft)))
        );
        // The main phase ended by xtask's backstop: ended, not nextest's timeout.
        started.borrow_mut().clear();
        let phases = vec![cut(TESTS, true), fake(&started, EXTRA_RUNS, true, 5)];
        assert_eq!(
            run_tests(phases, Mode::Enforce).unwrap(),
            (false, Some((TESTS, Stop::Ended)))
        );
    }
}
