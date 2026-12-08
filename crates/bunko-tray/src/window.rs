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
//! * Before it starts a helper, the tray asks it `--version`
//!   (`mokuro-bunko-window <version>`) and uses it only when that is the tray's own
//!   release ([`Window::helper_is_ours`]): a helper of another release (one an update
//!   could not replace, one copied in by hand, the new one while this tray still runs
//!   the release it replaced) may not keep this contract, so the page opens in the
//!   browser instead. The answer is kept until the file changes.

use crate::launch::{self, EarlyExit, Piped};
use crate::selfupdate::{self, FileId};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The helper's file name.
pub const HELPER: &str = if cfg!(windows) {
    "mokuro-bunko-window.exe"
} else {
    "mokuro-bunko-window"
};

/// How long the helper has to answer `--version` (it answers before it looks for a
/// display or a web view: milliseconds; a virus scan of a new file can take seconds).
pub const VERSION_WAIT: Duration = Duration::from_secs(10);

/// The helper beside the program `exe` (the tray's own executable), when it is there.
pub fn helper_beside(exe: &Path) -> Option<PathBuf> {
    let helper = exe.parent()?.join(HELPER);
    helper.is_file().then_some(helper)
}

/// The release in the helper's `--version` answer (`mokuro-bunko-window 0.8.0`).
pub fn parse_helper_version(out: &str) -> Option<&str> {
    let v = out
        .lines()
        .next()?
        .trim()
        .strip_prefix("mokuro-bunko-window ")?
        .trim();
    (!v.is_empty() && !v.contains(char::is_whitespace)).then_some(v)
}

/// Whether the helper at `helper` is of release `want` (its `--version`, at most `wait`).
/// `Err`: why not, for the log.
pub fn check_helper(helper: &Path, want: &str, wait: Duration) -> Result<(), String> {
    let out = selfupdate::version_output(helper, wait)
        .ok_or_else(|| format!("{} did not tell its version", helper.display()))?;
    match parse_helper_version(&out) {
        Some(v) if v.trim_start_matches('v') == want.trim_start_matches('v') => Ok(()),
        Some(v) => Err(format!(
            "{} is release {v}, this program is {want}",
            helper.display()
        )),
        None => Err(format!("{} did not tell its version", helper.display())),
    }
}

/// How [`Window::show`] showed a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// The open window took it (the helper's pid).
    Reused(u32),
    /// A new helper started with it (its pid).
    Started(u32),
}

/// A version check's answer for one helper file: its path, the file, and the answer.
type Checked = (PathBuf, FileId, Result<(), String>);

/// The tray's one window: the helper it started last, while it runs.
#[derive(Default)]
pub struct Window {
    open: Mutex<Option<Piped>>,
    /// The last version check: the helper's path and file, and the answer.
    checked: Mutex<Option<Checked>>,
}

impl Window {
    pub fn new() -> Window {
        Window::default()
    }

    /// Whether the helper at `helper` is of release `want` ([`check_helper`]), asked
    /// once per file: the answer stands until the file is replaced.
    pub fn helper_is_ours(&self, helper: &Path, want: &str) -> Result<(), String> {
        let id = selfupdate::file_id(helper)
            .ok_or_else(|| format!("{} is not there", helper.display()))?;
        let mut checked = self.checked.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((p, i, r)) = checked.as_ref()
            && p == helper
            && *i == id
        {
            return r.clone();
        }
        let r = check_helper(helper, want, VERSION_WAIT);
        *checked = Some((helper.to_path_buf(), id, r.clone()));
        r
    }

    /// Show `url` in the open window, or start a helper (`cmd`) with it. `on_early_exit`
    /// runs when a new helper fails within [`launch::EARLY`]; the caller then opens the
    /// page in the browser. An error: no helper started (`cmd` refused one, or it did
    /// not start at all).
    pub fn show(
        &self,
        url: &str,
        cmd: impl FnOnce() -> std::io::Result<Command>,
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
        let mut p = launch::spawn_watched_piped(cmd()?, launch::EARLY, on_early_exit)?;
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
    fn sh(script: String) -> impl FnOnce() -> std::io::Result<Command> {
        move || {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(script);
            Ok(c)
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
            || Ok(Command::new(&missing)),
            |_| panic!("not started, so no early exit"),
        );
        assert!(r.is_err());
    }

    #[test]
    fn the_helper_version_line() {
        assert_eq!(
            parse_helper_version("mokuro-bunko-window 0.8.0\n"),
            Some("0.8.0")
        );
        assert_eq!(
            parse_helper_version("mokuro-bunko-window 0.8.0-beta.2"),
            Some("0.8.0-beta.2")
        );
        assert_eq!(parse_helper_version("mokuro-bunko, version 0.8.0"), None);
        assert_eq!(parse_helper_version("mokuro-bunko-window \n"), None);
        assert_eq!(
            parse_helper_version("mokuro-bunko-window 0.8.0 extra"),
            None
        );
        assert_eq!(parse_helper_version(""), None);
    }

    /// A stand-in helper at `dir/HELPER` that answers `--version` with `line` (and
    /// counts how often it was asked in `dir/asked`).
    #[cfg(unix)]
    fn helper_answering(dir: &Path, line: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(HELPER);
        let script = format!(
            "#!/bin/sh\necho x >> '{}'\n[ \"$1\" = --version ] && echo '{line}'\n",
            dir.join("asked").display()
        );
        // Through a new file: a rewrite of the same file is a new file to the cache
        // only through its size or time, which a test cannot count on.
        let tmp = dir.join(".helper.new");
        std::fs::write(&tmp, script).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, &p).unwrap();
        p
    }

    /// Only a helper of the tray's own release is used; the answer is kept until the
    /// file is replaced (an update), and asked again then.
    #[cfg(unix)]
    #[test]
    fn only_a_helper_of_this_release_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let asked = || {
            std::fs::read_to_string(dir.path().join("asked"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        let w = Window::new();
        let h = helper_answering(dir.path(), "mokuro-bunko-window 0.8.1");
        let e = w.helper_is_ours(&h, "0.8.0").unwrap_err();
        assert!(e.contains("is release 0.8.1, this program is 0.8.0"), "{e}");
        assert!(w.helper_is_ours(&h, "0.8.0").is_err());
        assert_eq!(asked(), 1, "asked once per file");
        // The update put this release's in its place.
        let h = helper_answering(dir.path(), "mokuro-bunko-window 0.8.0");
        assert_eq!(w.helper_is_ours(&h, "0.8.0"), Ok(()));
        assert_eq!(w.helper_is_ours(&h, "0.8.0"), Ok(()));
        assert_eq!(asked(), 2);
        // One that does not answer as the helper does (or not at all) is not used.
        let h = helper_answering(dir.path(), "something else");
        assert!(w.helper_is_ours(&h, "0.8.0").is_err());
        let none = dir.path().join("gone");
        assert!(check_helper(&none, "0.8.0", Duration::from_secs(5)).is_err());
        assert!(w.helper_is_ours(&none, "0.8.0").is_err());
    }

    /// A helper refused by the caller's command (another release) starts nothing: the
    /// caller opens the browser.
    #[test]
    fn a_refused_helper_starts_nothing() {
        let w = Window::new();
        let r = w.show(
            "http://127.0.0.1:1/app/",
            || {
                Err(std::io::Error::other(
                    "mokuro-bunko-window is release 0.8.1",
                ))
            },
            |_| panic!("not started, so no early exit"),
        );
        assert!(r.unwrap_err().to_string().contains("0.8.1"));
    }
}
