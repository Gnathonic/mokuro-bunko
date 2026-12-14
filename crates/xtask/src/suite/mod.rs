//! `cargo xtask suite`: the test suite under cargo-nextest, against its time limits
//! (docs/design/0.8.1-test-cycle.md).

mod clock;
mod runner;

use crate::util;
use anyhow::{Context, Result};
use clock::{DOC_TESTS, EXTRA_RUNS, FAIL, Mode, TESTS, Times, Verdict};
use std::fs::{File, TryLockError};
use std::path::Path;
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
}

pub fn run(a: &SuiteArgs) -> Result<()> {
    let root = util::workspace_root();
    match a.cmd {
        Some(SuiteCmd::Install) => runner::install(&root),
        None => {
            // `--fresh` matters once passes are recorded; nothing is reused yet.
            let _ = a.fresh;
            let env = std::env::var("BUNKO_SUITE_ENFORCE")
                .ok()
                .filter(|v| !v.trim().is_empty());
            let git = git_setting(&root, "bunko.suite.enforce");
            let mode = clock::mode(a.report_only, a.enforce, env.as_deref(), git.as_deref());
            let (_, verdict) = run_suite(&root, &a.packages, mode)?;
            if !verdict.passed() {
                std::process::exit(1);
            }
            Ok(())
        }
    }
}

/// `git config --get <key>` in `root`; `None` when unset or when git fails.
fn git_setting(root: &Path, key: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(["config", "--get", key])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The extra feature runs of a full run, in order (each `cargo nextest run` arguments).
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
    let runner_dir = runner::find(root)?;
    let homes = runner::Homes::create(root)?;
    let (_lock, waited) = lock(&util::target_dir(root).join("suite"))?;
    let full = packages.is_empty();
    let scope: Vec<&str> = if full {
        vec!["--workspace"]
    } else {
        packages.iter().flat_map(|p| ["-p", p.as_str()]).collect()
    };
    let extras: &[&[&str]] = if full { &EXTRAS } else { &[] };
    let nextest = |args: &[&str]| {
        let mut cmd = runner::nextest(root, &runner_dir);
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
        let mut cmd = nextest(&["run", "--no-run", "--locked"]);
        let phase = runner::run_phase(cmd.args(args), None)?;
        built &= phase.ok;
        times.build += phase.took;
    }

    // The tests, one clock. A failed phase does not stop the later ones; a cut one does.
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
        let run = [
            "run",
            "--locked",
            "--no-input-handler",
            "-P",
            mode.profile(),
        ];
        let mut phases: Vec<(&'static str, Command, Option<Instant>)> = Vec::new();
        let mut main = nextest(&run);
        main.args(&scope);
        phases.push((TESTS, main, main_deadline));
        for args in extras {
            let mut cmd = nextest(&run);
            cmd.args(*args);
            phases.push((EXTRA_RUNS, cmd, deadline));
        }
        if full {
            let mut doc = util::cargo();
            homes.apply(&mut doc);
            doc.current_dir(root)
                .args(["test", "--workspace", "--doc", "--locked"]);
            phases.push((DOC_TESTS, doc, deadline));
        }
        for (name, mut cmd, deadline) in phases {
            let phase = runner::run_phase(&mut cmd, deadline)?;
            ok &= phase.ok;
            if phase.cut {
                cut = Some(name);
                break;
            }
        }
        times.tests = started.elapsed();
    } else {
        eprintln!("suite: the build failed; no tests were run");
    }

    let verdict = clock::verdict(&times, ok, cut, mode);
    let mut line = clock::summary(&times, &verdict, mode, clock::load());
    if !full {
        line.push_str(&format!(" [{}]", packages.join(", ")));
    }
    println!("{line}");
    Ok((times, verdict))
}

/// The worktree's run lock, `<dir>/lock` (`<target>/suite/lock`), held until the
/// returned file is dropped, and how long it took to get it (another run held it).
fn lock(dir: &Path) -> Result<(File, Duration)> {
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
            println!("suite: waiting for another run in this worktree");
            let started = Instant::now();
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

    #[test]
    fn a_second_run_waits_for_the_first_and_counts_the_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let (first, waited) = lock(tmp.path()).unwrap();
        assert_eq!(waited, Duration::ZERO);
        let dir = tmp.path().to_path_buf();
        let second = std::thread::spawn(move || lock(&dir).unwrap().1);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!second.is_finished(), "the second run did not wait");
        drop(first);
        let waited = second.join().unwrap();
        assert!(waited >= Duration::from_millis(250), "{waited:?}");
    }
}
