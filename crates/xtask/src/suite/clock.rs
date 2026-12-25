//! The suite's clock: the limits, the mode, the verdict and the summary line
//! (docs/design/0.8.1-test-cycle.md, decisions 1, 2, 7 and 8).

use std::time::Duration;

/// Over this, build and tests together, a passing run warns.
pub const WARN: Duration = Duration::from_secs(180);
/// At this much test time an enforcing run is stopped (`.config/nextest.toml`'s
/// `global-timeout` agrees).
pub const FAIL: Duration = Duration::from_secs(240);

/// The test phases, as the summary names them.
pub const TESTS: &str = "tests";
pub const EXTRA_RUNS: &str = "the extra feature runs";
pub const DOC_TESTS: &str = "doc tests";

/// Whether the time limit is enforced (the run is stopped at [`FAIL`]) or only reported.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Enforce,
    Report,
}

impl Mode {
    /// The nextest profile of the mode (`.config/nextest.toml`).
    pub fn profile(self) -> &'static str {
        match self {
            Mode::Enforce => "enforce",
            Mode::Report => "default",
        }
    }
}

/// The run's clock. `waited` (for another run in the worktree) counts towards nothing.
#[derive(Default, Clone, Copy)]
pub struct Times {
    pub waited: Duration,
    pub build: Duration,
    pub tests: Duration,
}

/// How a phase was stopped at the time limit.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Stop {
    /// nextest's own `global-timeout` ended the main phase ([`TESTS`]); it printed the
    /// tests still running (its SIGTERM lines).
    Timeout,
    /// xtask ended the phase at its deadline (its own clock, or the main phase's
    /// backstop): the phase's child was ended, its tests not listed.
    Ended,
    /// The deadline had passed before the phase could start.
    NoTimeLeft,
}

/// How the run ended.
#[derive(PartialEq, Debug)]
pub enum Verdict {
    Pass,
    /// Passed, over the [`WARN`] target (or, in report mode, over the [`FAIL`] limit).
    SlowPass,
    Failed,
    /// Stopped at the time limit in `phase`, as `how` says.
    Stopped {
        phase: &'static str,
        how: Stop,
    },
}

impl Verdict {
    /// Whether the command succeeds (exit 0).
    pub fn passed(&self) -> bool {
        matches!(self, Verdict::Pass | Verdict::SlowPass)
    }
}

/// The mode: the flags first (`--report-only` over `--enforce`), then the environment
/// (`BUNKO_SUITE_ENFORCE`), then git (`bunko.suite.enforce`); report-only by default.
pub fn mode(report_only: bool, enforce: bool, env: Option<&str>, git: Option<&str>) -> Mode {
    let on = if report_only {
        false
    } else if enforce {
        true
    } else if let Some(v) = env.or(git) {
        is_true(v)
    } else {
        false
    };
    if on { Mode::Enforce } else { Mode::Report }
}

/// A true value as git spells booleans (`true`, `yes`, `on`, `1`); anything else is false.
fn is_true(value: &str) -> bool {
    let v = value.trim();
    ["true", "yes", "on", "1"]
        .iter()
        .any(|t| v.eq_ignore_ascii_case(t))
}

/// The verdict. `tests_ok`: every test phase passed; `cut`: the phase the run stopped
/// in at the limit, and how. The warning counts build and tests, the stop counts tests
/// only.
pub fn verdict(
    t: &Times,
    tests_ok: bool,
    cut: Option<(&'static str, Stop)>,
    mode: Mode,
) -> Verdict {
    if let Some((phase, how)) = cut {
        return Verdict::Stopped { phase, how };
    }
    if !tests_ok {
        // nextest's own `global-timeout` ends the main phase: a failure at the limit.
        if mode == Mode::Enforce && t.tests >= FAIL {
            return Verdict::Stopped {
                phase: TESTS,
                how: Stop::Timeout,
            };
        }
        return Verdict::Failed;
    }
    if t.build + t.tests > WARN || (mode == Mode::Report && t.tests >= FAIL) {
        Verdict::SlowPass
    } else {
        Verdict::Pass
    }
}

/// The one summary line of a full run. `load`: the machine's one-minute load, printed
/// on a stop.
#[allow(dead_code)] // the plan's interface; the run itself calls `summary_for`
pub fn summary(t: &Times, v: &Verdict, mode: Mode, load: Option<f32>) -> String {
    summary_for(t, v, mode, load, &[])
}

/// [`summary`] for a run filtered to `filters` (the `-p` crates; empty: a full run),
/// named in brackets after `[report-only]`; the report-mode over-limit clause still
/// ends the line.
pub fn summary_for(
    t: &Times,
    v: &Verdict,
    mode: Mode,
    load: Option<f32>,
    filters: &[String],
) -> String {
    let waited = if t.waited > Duration::ZERO {
        format!(", waited {} s for another run", secs(t.waited))
    } else {
        String::new()
    };
    let times = format!(
        "(build {} s, tests {} s{waited})",
        secs(t.build),
        secs(t.tests)
    );
    let total = secs(t.build + t.tests);
    let mut line = match v {
        Verdict::Pass => format!("suite: PASS in {total} s {times}"),
        Verdict::SlowPass => format!(
            // Rounded up: 180.4 s is over the 180 s target, and says so.
            "suite: PASS, SLOW: {} s is over the {} s target {times}",
            (t.build + t.tests).as_secs_f64().ceil() as u64,
            secs(WARN)
        ),
        Verdict::Failed => format!("suite: FAILED in {total} s {times}"),
        Verdict::Stopped { phase, how } => {
            let load = load.map(|l| format!(" Load {l}.")).unwrap_or_default();
            let limit = secs(FAIL);
            let retry = format!("{load} One retry is allowed.");
            match how {
                // Only nextest's own timeout names the tests it ended. xtask infers this
                // stop from a failure past the limit, which an ordinary late failure also
                // is: the SIGTERM lines are named only as what they would be.
                Stop::Timeout => format!(
                    "suite: STOPPED at {limit} s of test time in {phase} (limit {limit} s{waited}). \
                     If the runner stopped the run, the tests still running are the SIGTERM \
                     lines above.{retry}"
                ),
                Stop::Ended => format!(
                    "suite: STOPPED at {limit} s of test time in {phase} (limit {limit} s{waited}): \
                     the phase was ended.{retry}"
                ),
                Stop::NoTimeLeft => format!(
                    "suite: STOPPED: no test time left for {phase} (limit {limit} s{waited}).{retry}"
                ),
            }
        }
    };
    if mode == Mode::Report {
        line.push_str(" [report-only]");
    }
    if !filters.is_empty() {
        line.push_str(&format!(" [{}]", filters.join(", ")));
    }
    if mode == Mode::Report && *v == Verdict::SlowPass && t.tests >= FAIL {
        line.push_str(&format!(
            "; over the {} s limit, not enforced here",
            secs(FAIL)
        ));
    }
    line
}

/// Whole seconds, rounded.
fn secs(d: Duration) -> u64 {
    d.as_secs_f64().round() as u64
}

/// The first field of `/proc/loadavg`; `None` where there is none.
pub fn load() -> Option<f32> {
    std::fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(build: u64, tests: u64) -> Times {
        Times {
            waited: Duration::ZERO,
            build: Duration::from_secs(build),
            tests: Duration::from_secs(tests),
        }
    }

    #[test]
    fn the_warning_counts_build_and_tests_the_stop_counts_tests_only() {
        assert_eq!(verdict(&t(4, 92), true, None, Mode::Enforce), Verdict::Pass);
        assert_eq!(
            verdict(&t(80, 121), true, None, Mode::Enforce),
            Verdict::SlowPass
        );
        // A cold build of 400 s warns and cannot fail.
        assert_eq!(
            verdict(&t(400, 92), true, None, Mode::Enforce),
            Verdict::SlowPass
        );
        assert_eq!(
            verdict(&t(4, 240), false, None, Mode::Enforce),
            Verdict::Stopped {
                phase: "tests",
                how: Stop::Timeout
            }
        );
        assert_eq!(
            verdict(
                &t(4, 240),
                false,
                Some(("doc tests", Stop::Ended)),
                Mode::Enforce
            ),
            Verdict::Stopped {
                phase: "doc tests",
                how: Stop::Ended
            }
        );
        assert_eq!(
            verdict(&t(4, 92), false, None, Mode::Enforce),
            Verdict::Failed
        );
    }

    #[test]
    fn report_only_never_stops_and_never_hides_a_failure() {
        assert_eq!(
            verdict(&t(4, 900), true, None, Mode::Report),
            Verdict::SlowPass
        );
        assert_eq!(
            verdict(&t(4, 900), false, None, Mode::Report),
            Verdict::Failed
        );
    }

    #[test]
    fn waiting_for_another_run_is_not_counted() {
        let mut times = t(4, 92);
        times.waited = Duration::from_secs(500);
        assert_eq!(verdict(&times, true, None, Mode::Enforce), Verdict::Pass);
    }

    #[test]
    fn the_mode_follows_flag_then_environment_then_git() {
        assert_eq!(mode(false, false, None, None), Mode::Report);
        assert_eq!(mode(false, false, None, Some("true")), Mode::Enforce);
        assert_eq!(mode(false, false, Some("0"), Some("true")), Mode::Report);
        assert_eq!(mode(false, true, Some("0"), None), Mode::Enforce);
        assert_eq!(mode(true, true, Some("1"), Some("true")), Mode::Report);
    }

    #[test]
    fn the_summary_lines() {
        assert_eq!(
            summary(&t(4, 92), &Verdict::Pass, Mode::Enforce, None),
            "suite: PASS in 96 s (build 4 s, tests 92 s)"
        );
        assert_eq!(
            summary(&t(80, 121), &Verdict::SlowPass, Mode::Report, None),
            "suite: PASS, SLOW: 201 s is over the 180 s target (build 80 s, tests 121 s) [report-only]"
        );
        let s = summary(
            &t(4, 240),
            &Verdict::Stopped {
                phase: "tests",
                how: Stop::Timeout,
            },
            Mode::Enforce,
            Some(14.2),
        );
        assert!(
            s.starts_with("suite: STOPPED at 240 s of test time in tests (limit 240 s)."),
            "{s}"
        );
        assert!(
            s.contains("SIGTERM lines above")
                && s.contains("Load 14.2")
                && s.ends_with("One retry is allowed."),
            "{s}"
        );
    }

    #[test]
    fn an_ordinary_failure_at_the_clock_boundary_does_not_claim_sigterm() {
        // The main phase failed after 240 s of xtask's time: nextest may have stopped it
        // or a test may simply have failed late. xtask cannot tell which.
        let times = t(4, 241);
        let v = verdict(&times, false, None, Mode::Enforce);
        assert!(
            matches!(
                v,
                Verdict::Stopped {
                    phase: TESTS,
                    how: Stop::Timeout
                }
            ),
            "{v:?}"
        );
        let s = summary(&times, &v, Mode::Enforce, Some(2.0));
        assert!(
            !s.contains("(limit 240 s). The tests still running are the SIGTERM lines above."),
            "{s}"
        );
        assert!(
            s.contains(
                "(limit 240 s). If the runner stopped the run, the tests still running are \
                 the SIGTERM lines above. Load 2. One retry is allowed."
            ),
            "{s}"
        );
    }

    #[test]
    fn only_nextests_own_timeout_points_at_the_sigterm_lines() {
        let stopped = |phase, how| Verdict::Stopped { phase, how };
        assert_eq!(
            summary(
                &t(4, 240),
                &stopped(TESTS, Stop::Timeout),
                Mode::Enforce,
                Some(3.5)
            ),
            "suite: STOPPED at 240 s of test time in tests (limit 240 s). If the runner \
             stopped the run, the tests still running are the SIGTERM lines above. Load 3.5. \
             One retry is allowed."
        );
        assert_eq!(
            summary(
                &t(4, 240),
                &stopped(DOC_TESTS, Stop::Ended),
                Mode::Enforce,
                Some(3.5)
            ),
            "suite: STOPPED at 240 s of test time in doc tests (limit 240 s): the phase was \
             ended. Load 3.5. One retry is allowed."
        );
        assert_eq!(
            summary(
                &t(4, 240),
                &stopped(TESTS, Stop::Ended),
                Mode::Enforce,
                None
            ),
            "suite: STOPPED at 240 s of test time in tests (limit 240 s): the phase was \
             ended. One retry is allowed."
        );
        assert_eq!(
            summary(
                &t(4, 241),
                &stopped(EXTRA_RUNS, Stop::NoTimeLeft),
                Mode::Enforce,
                Some(3.5)
            ),
            "suite: STOPPED: no test time left for the extra feature runs (limit 240 s). \
             Load 3.5. One retry is allowed."
        );
    }

    #[test]
    fn a_filtered_run_names_its_filters_before_the_unenforced_limit() {
        let filters = ["bunko-dav".to_string()];
        assert_eq!(
            summary_for(&t(4, 92), &Verdict::Pass, Mode::Report, None, &filters),
            "suite: PASS in 96 s (build 4 s, tests 92 s) [report-only] [bunko-dav]"
        );
        assert_eq!(
            summary_for(&t(4, 900), &Verdict::SlowPass, Mode::Report, None, &filters),
            "suite: PASS, SLOW: 904 s is over the 180 s target (build 4 s, tests 900 s) \
             [report-only] [bunko-dav]; over the 240 s limit, not enforced here"
        );
        let two = ["bunko-dav".to_string(), "bunko-db".to_string()];
        assert_eq!(
            summary_for(&t(4, 92), &Verdict::Failed, Mode::Enforce, None, &two),
            "suite: FAILED in 96 s (build 4 s, tests 92 s) [bunko-dav, bunko-db]"
        );
    }

    #[test]
    fn a_slow_total_is_never_printed_at_the_target() {
        let times = Times {
            build: Duration::from_millis(400),
            tests: Duration::from_secs(180),
            ..Times::default()
        };
        let v = verdict(&times, true, None, Mode::Enforce);
        assert_eq!(v, Verdict::SlowPass);
        assert_eq!(
            summary(&times, &v, Mode::Enforce, None),
            "suite: PASS, SLOW: 181 s is over the 180 s target (build 0 s, tests 180 s)"
        );
    }

    #[test]
    fn the_wait_and_the_unenforced_limit_are_named() {
        let mut times = t(4, 92);
        times.waited = Duration::from_secs(41);
        assert_eq!(
            summary(&times, &Verdict::Failed, Mode::Enforce, Some(1.0)),
            "suite: FAILED in 96 s (build 4 s, tests 92 s, waited 41 s for another run)"
        );
        let s = summary(
            &times,
            &Verdict::Stopped {
                phase: "doc tests",
                how: Stop::Ended,
            },
            Mode::Enforce,
            None,
        );
        assert!(
            s.starts_with(
                "suite: STOPPED at 240 s of test time in doc tests \
                 (limit 240 s, waited 41 s for another run): the phase was ended. "
            ) && !s.contains("Load"),
            "{s}"
        );
        assert_eq!(
            summary(&t(4, 900), &Verdict::SlowPass, Mode::Report, None),
            "suite: PASS, SLOW: 904 s is over the 180 s target (build 4 s, tests 900 s) \
             [report-only]; over the 240 s limit, not enforced here"
        );
    }
}
