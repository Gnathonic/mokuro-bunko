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
    // Deliberately the caller's environment, not the test homes: git must read the
    // user's own configuration (its global file may live in their XDG config home).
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
    let (_lock, waited) = lock_with(&util::target_dir(root).join("suite"), || {
        println!("suite: waiting for another run in this worktree")
    })?;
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
        let mut main = nextest(&run);
        main.args(&scope);
        commands.push((TESTS, main, main_deadline));
        for args in extras {
            let mut cmd = nextest(&run);
            cmd.args(*args);
            commands.push((EXTRA_RUNS, cmd, deadline));
        }
        if full {
            let mut doc = util::cargo();
            homes.apply(&mut doc);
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
/// Returns whether every phase passed, and the phase the run stopped in.
fn run_tests(phases: Vec<TestPhase>, mode: Mode) -> Result<(bool, Option<&'static str>)> {
    let (mut ok, mut spent) = (true, Duration::ZERO);
    for (name, mut run) in phases {
        let phase = run()?;
        ok &= phase.ok;
        spent += phase.took;
        if phase.cut || (mode == Mode::Enforce && !phase.ok && spent >= FAIL) {
            return Ok((ok, Some(name)));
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
        assert_eq!((ok, cut), (false, Some(TESTS)));
        assert_eq!(*started.borrow(), [TESTS], "a later phase was started");
        let times = Times {
            tests: Duration::from_secs(240),
            ..Times::default()
        };
        assert_eq!(
            clock::verdict(&times, ok, cut, Mode::Enforce),
            Verdict::Stopped { phase: TESTS }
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
        let cut_extra: TestPhase = (
            EXTRA_RUNS,
            Box::new(|| {
                started.borrow_mut().push(EXTRA_RUNS);
                Ok(runner::Phase {
                    ok: false,
                    cut: true,
                    took: Duration::from_secs(10),
                })
            }),
        );
        let phases = vec![
            fake(&started, TESTS, true, 230),
            cut_extra,
            fake(&started, DOC_TESTS, true, 2),
        ];
        assert_eq!(
            run_tests(phases, Mode::Enforce).unwrap(),
            (false, Some(EXTRA_RUNS))
        );
        assert_eq!(*started.borrow(), [TESTS, EXTRA_RUNS]);
    }
}
