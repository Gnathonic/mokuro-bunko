//! Starting short-lived helpers (`mokuro-bunko gui`, the browser opener) without
//! failing silently: their stderr is kept, and one that exits with an error within a
//! few seconds is reported with its last stderr line, so a menu click that cannot
//! work says why instead of doing nothing.

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A helper that exited with an error soon after it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyExit {
    /// `exit code 1`, `killed`.
    pub status: String,
    /// The last non-empty stderr line (`Error: ` prefix dropped), if it printed one.
    pub last_line: Option<String>,
}

impl EarlyExit {
    /// "Permission denied (os error 13)", else "exit code 1".
    pub fn reason(&self) -> String {
        self.last_line
            .clone()
            .unwrap_or_else(|| self.status.clone())
    }
}

/// `line` with sign-in secrets blanked: the value after `c=`, `t=` or `token=` and
/// any run of 32+ hex digits (a helper may echo the URL it was given, and its stderr
/// ends up in the log, the menu and a notification).
pub fn redact(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while !rest.is_empty() {
        let key = ["c=", "t=", "token="].iter().find(|k| {
            rest.starts_with(*k) && (out.is_empty() || out.ends_with(['?', '&', ' ', '"', '\'']))
        });
        if let Some(k) = key {
            out.push_str(k);
            let n = rest[k.len()..]
                .find(['&', ' ', '"', '\'', '#'])
                .unwrap_or(rest.len() - k.len());
            if n > 0 {
                out.push('…');
            }
            rest = &rest[k.len() + n..];
            continue;
        }
        let hex = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
        if hex >= 32 {
            out.push('…');
            rest = &rest[hex..];
            continue;
        }
        let step = if hex > 0 {
            hex
        } else {
            rest.chars().next().map_or(1, char::len_utf8)
        };
        out.push_str(&rest[..step]);
        rest = &rest[step..];
    }
    out
}

/// `line` for the tray's log: [`redact`]ed, and every web address in it cut to its
/// scheme, host and port (never a path, query or code: an address of the control
/// channel carries a sign-in code, a provider's sign-in page its request).
pub fn for_log(line: &str) -> String {
    let line = redact(line);
    let mut out = String::with_capacity(line.len());
    let mut rest = line.as_str();
    loop {
        let at = ["http://", "https://"]
            .iter()
            .filter_map(|s| rest.find(s).map(|i| (i, s.len())))
            .min();
        let Some((i, scheme_len)) = at else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..i + scheme_len]);
        rest = &rest[i + scheme_len..];
        // The address runs to the first space, quote or bracket that ends it (not a
        // square bracket: an IPv6 host is in them).
        let end = rest
            .find(|c: char| c.is_whitespace() || "\"'<>(){},;`".contains(c))
            .unwrap_or(rest.len());
        let address = &rest[..end];
        let authority = address.split(['/', '?', '#']).next().unwrap_or_default();
        // Without a name or password in it.
        let host = authority.rsplit('@').next().unwrap_or_default();
        out.push_str(host);
        rest = &rest[end..];
    }
}

/// How long after the start an error exit counts as "it did not come up".
pub const EARLY: Duration = Duration::from_secs(10);

/// A child this module started, while it runs: [`Running::stop`] ends it (until then
/// it is not reaped, so its pid cannot name another process).
#[derive(Clone)]
pub struct Running {
    pub pid: u32,
    /// Set once the child has exited (and was reaped).
    pub exited: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Running {
    pub fn has_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Ask the child to end: SIGTERM on Unix (it shuts down as on Ctrl+C); Windows
    /// has no such request, so it is ended there. Nothing once it has exited.
    pub fn terminate(&self) {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let Some(child) = guard.as_mut() else { return };
        #[cfg(unix)]
        if let Ok(pid) = libc::pid_t::try_from(child.id()) {
            // SAFETY: plain kill(2) on our own child, not reaped yet (we hold it).
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        #[cfg(not(unix))]
        let _ = child.kill();
    }

    /// End the child now (SIGKILL / TerminateProcess). Nothing once it has exited.
    pub fn kill(&self) {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }

    /// Wait up to `wait` for the child to exit; true when it did.
    pub fn wait_exit(&self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        while !self.has_exited() {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }
}

/// Spawn `cmd` (stdin closed, stdout discarded, stderr kept), reap it in the
/// background, and call `on_early_exit` if it exits unsuccessfully within `window`.
pub fn spawn_watched(
    cmd: Command,
    window: Duration,
    on_early_exit: impl FnOnce(EarlyExit) + Send + 'static,
) -> std::io::Result<Running> {
    spawn(cmd, false, window, None, on_early_exit).map(|(running, _)| running)
}

/// A child started by [`spawn_watched_piped`]: its standard input stays open for
/// more lines.
pub struct Piped {
    pub running: Running,
    pub stdin: ChildStdin,
}

/// [`spawn_watched`] with the child's standard input kept open (Bunko's window: each
/// line is a page to show; closing it closes the window). Each line the child writes
/// to its standard error goes to the tray's log, as `<log_as> (pid N): <line>` with
/// its addresses cut to scheme, host and port ([`for_log`]).
pub fn spawn_watched_piped(
    cmd: Command,
    window: Duration,
    log_as: &'static str,
    on_early_exit: impl FnOnce(EarlyExit) + Send + 'static,
) -> std::io::Result<Piped> {
    let (running, stdin) = spawn(cmd, true, window, Some(log_as), on_early_exit)?;
    let stdin = stdin.ok_or_else(|| std::io::Error::other("no standard input"))?;
    Ok(Piped { running, stdin })
}

fn spawn(
    mut cmd: Command,
    piped: bool,
    window: Duration,
    log_as: Option<&'static str>,
    on_early_exit: impl FnOnce(EarlyExit) + Send + 'static,
) -> std::io::Result<(Running, Option<ChildStdin>)> {
    cmd.stdin(if piped { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let exited = Arc::new(AtomicBool::new(false));
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    // Its own thread reads standard error as it comes: the child never waits on a
    // full pipe, and nothing here waits on the child.
    let reader = child.stderr.take().map(|err| {
        let lines = lines.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let line = for_log(line.trim());
                if line.is_empty() {
                    continue;
                }
                match log_as {
                    Some(name) => tracing::info!("{name} (pid {pid}): {line}"),
                    None => tracing::debug!("pid {pid}: {line}"),
                }
                let mut l = lines.lock().unwrap_or_else(|e| e.into_inner());
                l.push(line);
                if l.len() > 20 {
                    l.remove(0);
                }
            }
        })
    });
    let child = Arc::new(Mutex::new(Some(child)));
    let running = Running {
        pid,
        exited: exited.clone(),
        child: child.clone(),
    };
    std::thread::spawn(move || {
        // Polled, not waited on: `Running` takes the lock to signal the child, and
        // the child stays unreaped (its pid its own) until this sees it exit.
        let status = loop {
            let polled = {
                let mut guard = child.lock().unwrap_or_else(|e| e.into_inner());
                let polled = guard.as_mut().map(Child::try_wait);
                if matches!(polled, Some(Ok(Some(_)) | Err(_))) {
                    *guard = None;
                }
                polled
            };
            match polled {
                Some(Ok(Some(status))) => break Ok(status),
                Some(Err(e)) => break Err(e),
                None => return,
                Some(Ok(None)) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        exited.store(true, Ordering::SeqCst);
        if let Some(r) = reader {
            let _ = r.join();
        }
        let Ok(status) = status else { return };
        if status.success() || started.elapsed() > window {
            return;
        }
        let last_line = lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .map(|l| l.strip_prefix("Error: ").unwrap_or(l).to_string());
        on_early_exit(EarlyExit {
            status: match status.code() {
                Some(c) => format!("exit code {c}"),
                None => "killed".into(),
            },
            last_line,
        });
    });
    Ok((running, stdin))
}

/// A desktop notification for a failure the user caused by clicking (macOS only:
/// `osascript`, no extra dependency); at most one every 30 s.
pub fn notify(title: &str, text: &str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
            return;
        }
        *last = Some(Instant::now());
    }
    if cfg!(target_os = "macos") {
        let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            q(text),
            q(title)
        );
        let _ = Command::new("osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|mut c| std::thread::spawn(move || c.wait()));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn an_early_failure_is_reported_with_its_last_stderr_line() {
        let (tx, rx) = mpsc::channel();
        spawn_watched(
            sh("echo starting >&2; echo 'Error: Permission denied (os error 13)' >&2; exit 1"),
            EARLY,
            move |e| tx.send(e).unwrap(),
        )
        .unwrap();
        let e = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(e.status, "exit code 1");
        assert_eq!(e.reason(), "Permission denied (os error 13)");
    }

    #[test]
    fn success_and_late_failures_are_quiet() {
        let (tx, rx) = mpsc::channel::<EarlyExit>();
        let tx2 = tx.clone();
        spawn_watched(sh("echo fine >&2; exit 0"), EARLY, move |e| {
            tx.send(e).unwrap()
        })
        .unwrap();
        // A window already over: the failure is not "early".
        spawn_watched(
            sh("sleep 0.3; exit 3"),
            Duration::from_millis(50),
            move |e| tx2.send(e).unwrap(),
        )
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_err());
    }

    #[test]
    fn no_stderr_names_the_exit_code() {
        let (tx, rx) = mpsc::channel();
        spawn_watched(sh("exit 2"), EARLY, move |e| tx.send(e).unwrap()).unwrap();
        let e = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(e.reason(), "exit code 2");
    }

    #[test]
    fn sign_in_secrets_are_blanked() {
        let code = "0123456789abcdef0123456789abcdef";
        let line = format!("open http://127.0.0.1:9/app/login?c={code}&next=/app/ failed");
        let r = redact(&line);
        assert!(!r.contains(code), "{r}");
        assert_eq!(r, "open http://127.0.0.1:9/app/login?c=…&next=/app/ failed");
        assert_eq!(redact(&format!("token {code}")), "token …");
        assert_eq!(redact("t=abc next"), "t=… next");
        assert_eq!(
            redact("Error: Permission denied (os error 13)"),
            "Error: Permission denied (os error 13)"
        );
        // Words that merely contain "c=" or short hex stay.
        assert_eq!(redact("abc=1 deadbeef"), "abc=1 deadbeef");
    }

    /// A line the window writes goes to the tray's log with every address cut to its
    /// scheme, host and port: never a path, a query or a code.
    #[test]
    fn forwarded_lines_show_addresses_as_scheme_host_and_port() {
        let code = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            for_log(&format!(
                "the page handed the window over to another listener (http://127.0.0.1:41234/app/login?c={code}&next=/app/library/)"
            )),
            "the page handed the window over to another listener (http://127.0.0.1:41234)"
        );
        assert_eq!(
            for_log("refused a page (https://accounts.example.com/o/oauth2/auth?state=xyz#frag)"),
            "refused a page (https://accounts.example.com)"
        );
        assert_eq!(
            for_log("two: http://[::1]:9/a and 'https://user:pw@example.net/p?q'"),
            "two: http://[::1]:9 and 'https://example.net'"
        );
        assert_eq!(
            for_log("showing another page of the app (http://127.0.0.1:5)"),
            "showing another page of the app (http://127.0.0.1:5)"
        );
        // Nothing else changes; a bare code is still blanked.
        assert_eq!(
            for_log("no web view runtime (3)"),
            "no web view runtime (3)"
        );
        assert_eq!(for_log(&format!("token {code}")), "token …");
    }

    /// The window's lines are read as they come (it never waits on a full pipe) and
    /// the last one, cut as [`for_log`] cuts it, explains an early exit.
    #[test]
    fn a_piped_childs_lines_are_cut_for_the_log() {
        let (tx, rx) = mpsc::channel();
        let p = spawn_watched_piped(
            sh(
                "i=0; while [ $i -lt 2000 ]; do echo 'filler line of the window log' >&2; i=$((i+1)); done; echo 'could not show http://127.0.0.1:9/app/login?c=secret' >&2; exit 1",
            ),
            EARLY,
            "window",
            move |e| tx.send(e).unwrap(),
        )
        .unwrap();
        let e = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(e.reason(), "could not show http://127.0.0.1:9");
        assert!(p.running.wait_exit(Duration::from_secs(5)));
    }

    /// A child can be ended while it runs, and not once it has exited.
    #[test]
    fn a_running_child_can_be_stopped() {
        let r = spawn_watched(sh("while :; do sleep 0.1; done"), EARLY, |_| {}).unwrap();
        assert!(!r.has_exited());
        r.terminate();
        assert!(r.wait_exit(Duration::from_secs(5)));
        r.terminate();
        r.kill();
    }
}
