//! Bunko's own window (docs/rust-port/GUI.md §8): an optional helper program beside
//! this one, [`HELPER`] (crates/bunko-window), that shows a page of an instance's
//! control listener in an embedded web view.
//!
//! The contract:
//! * The page's signed-in address goes to the helper's standard input, one line; never
//!   on its command line, which other local users can read.
//! * The tray keeps that standard input open: the next page is one more line, and the
//!   window that is open shows it and comes to the front ([`Window::show`]). One tray
//!   per user (its lock), so one window per user. Standard input closing (the tray
//!   quit) closes the window.
//! * Exit codes: 0 the window closed; 1 an error after it opened; 2 no or a wrong
//!   address; 3 no web view (no display, no WebView2 runtime, a build without one).
//!   The helper checks all that before it opens anything, within a second or two.
//! * Any non-zero exit within [`crate::launch::EARLY`] (10 s) of its start counts as
//!   "it could not show the page": the page opens in the system browser with a fresh
//!   sign-in code. So does a helper that is missing or does not start.

use crate::launch::{self, EarlyExit, Piped};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

/// The helper's file name.
pub const HELPER: &str = if cfg!(windows) {
    "mokuro-bunko-window.exe"
} else {
    "mokuro-bunko-window"
};

/// The helper beside the program `exe` (the tray's own executable), when it is there.
pub fn helper_beside(exe: &Path) -> Option<PathBuf> {
    let helper = exe.parent()?.join(HELPER);
    helper.is_file().then_some(helper)
}

/// How [`Window::show`] showed a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// The open window took it (the helper's pid).
    Reused(u32),
    /// A new helper started with it (its pid).
    Started(u32),
}

/// The tray's one window: the helper it started last, while it runs.
#[derive(Default)]
pub struct Window {
    open: Mutex<Option<Piped>>,
}

impl Window {
    pub fn new() -> Window {
        Window::default()
    }

    /// Show `url` in the open window, or start a helper (`cmd`) with it. `on_early_exit`
    /// runs when a new helper fails within [`launch::EARLY`]; the caller then opens the
    /// page in the browser. An error: the helper did not start at all.
    pub fn show(
        &self,
        url: &str,
        cmd: impl FnOnce() -> Command,
        on_early_exit: impl FnOnce(EarlyExit) + Send + 'static,
    ) -> std::io::Result<Shown> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = open.as_mut()
            && !p.exited.load(Ordering::SeqCst)
            && writeln!(p.stdin, "{url}")
                .and_then(|()| p.stdin.flush())
                .is_ok()
        {
            return Ok(Shown::Reused(p.pid));
        }
        // None open (or it just went): a new one. The old pipe closes here.
        *open = None;
        let mut p = launch::spawn_watched_piped(cmd(), launch::EARLY, on_early_exit)?;
        // A fresh pipe: the line fits its buffer, so this does not wait on the helper.
        // A helper that is gone already is the early-exit watcher's to report.
        let _ = writeln!(p.stdin, "{url}").and_then(|()| p.stdin.flush());
        let pid = p.pid;
        *open = Some(p);
        Ok(Shown::Started(pid))
    }

    /// Close the window (its standard input; the helper exits on its own).
    pub fn close(&self) {
        self.open.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    #[test]
    fn the_helper_is_used_only_when_it_is_beside_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("mokuro-bunko");
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(helper_beside(&exe), None);
        std::fs::create_dir(dir.path().join(HELPER)).unwrap();
        assert_eq!(helper_beside(&exe), None, "a folder is no helper");
        std::fs::remove_dir(dir.path().join(HELPER)).unwrap();
        std::fs::write(dir.path().join(HELPER), b"").unwrap();
        assert_eq!(helper_beside(&exe), Some(dir.path().join(HELPER)));
    }

    #[cfg(unix)]
    fn sh(script: String) -> impl FnOnce() -> Command {
        move || {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(script);
            c
        }
    }

    /// Wait until `path` holds `want` lines; return them.
    #[cfg(unix)]
    fn lines(path: &Path, want: usize) -> Vec<String> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let got: Vec<String> = std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
            if got.len() >= want {
                return got;
            }
            assert!(Instant::now() < until, "{} has {got:?}", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The address goes to the helper's standard input, not its command line; the next
    /// page goes to the same helper, which sees the end of its input when the window is
    /// closed (the tray quits).
    #[cfg(unix)]
    #[test]
    fn pages_go_on_stdin_to_one_window() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("got");
        // A stand-in helper: "start" once, then each line it reads with its argument
        // count, then "eof".
        let script = format!(
            "echo start >> '{o}'; while read u; do printf '%s|%s\\n' \"$u\" \"$#\" >> '{o}'; done; echo eof >> '{o}'",
            o = out.display()
        );
        let w = Window::new();
        let first = w
            .show(
                "http://127.0.0.1:1/app/login?c=x",
                sh(script.clone()),
                |_| panic!("it failed"),
            )
            .unwrap();
        let Shown::Started(pid) = first else {
            panic!("{first:?}")
        };
        lines(&out, 2);
        let second = w
            .show("http://127.0.0.1:1/app/login?c=y", sh(script), |_| {
                panic!("it failed")
            })
            .unwrap();
        assert_eq!(second, Shown::Reused(pid));
        assert_eq!(
            lines(&out, 3),
            [
                "start",
                "http://127.0.0.1:1/app/login?c=x|0",
                "http://127.0.0.1:1/app/login?c=y|0"
            ]
        );
        w.close();
        assert_eq!(lines(&out, 4)[3], "eof");
    }

    /// A helper that exits at once with an error (no web view: 3) is reported, so the
    /// page goes to the browser; the next page starts a new helper.
    #[cfg(unix)]
    #[test]
    fn a_helper_that_cannot_show_the_page_is_reported_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("starts");
        let script = format!(
            "echo start >> '{}'; read u; echo 'Error: no display for the window' >&2; exit 3",
            out.display()
        );
        let w = Window::new();
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        w.show("http://127.0.0.1:1/app/", sh(script.clone()), move |e| {
            tx.send(e).unwrap()
        })
        .unwrap();
        let e = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(e.status, "exit code 3");
        assert_eq!(e.reason(), "no display for the window");
        let again = w
            .show("http://127.0.0.1:1/app/", sh(script), move |e| {
                tx2.send(e).unwrap()
            })
            .unwrap();
        assert!(matches!(again, Shown::Started(_)), "{again:?}");
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(lines(&out, 2), ["start", "start"]);
    }

    /// A helper that is not there (or not a program) is an error at once.
    #[test]
    fn a_missing_helper_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join(HELPER);
        let w = Window::new();
        let r = w.show(
            "http://127.0.0.1:1/app/",
            || Command::new(&missing),
            |_| panic!("not started, so no early exit"),
        );
        assert!(r.is_err());
    }
}
