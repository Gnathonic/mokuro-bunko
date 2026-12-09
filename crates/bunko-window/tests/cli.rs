//! The helper's side of the launcher contract (bunko_tray::window): what it does with
//! its standard input before any window, and how fast it says it cannot show one.

use bunko_window::exit;
use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const CODE: &str = "0123456789abcdef0123456789abcdef";

/// Run the helper with `input` on stdin and no display at all (these tests never open
/// a window); return its output and how long it ran.
fn run(args: &[&str], input: Option<&str>) -> (Output, Duration) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mokuro-bunko-window"));
    cmd.args(args)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("GDK_BACKEND")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if let Some(text) = input {
        stdin.write_all(text.as_bytes()).unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    (out, started.elapsed())
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn version_and_help() {
    let (out, _) = run(&["--version"], None);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("mokuro-bunko-window {}", env!("CARGO_PKG_VERSION"))
    );
    let (out, _) = run(&["--help"], None);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("standard input"));
}

#[test]
fn arguments_are_refused() {
    let (out, _) = run(&["http://127.0.0.1:9/app/"], None);
    assert_eq!(out.status.code(), Some(exit::BAD_INPUT));
}

#[test]
fn no_address_or_a_wrong_one_exits_at_once_without_repeating_it() {
    for input in [
        None,
        Some("\n"),
        Some("https://example.com/\n"),
        Some(&*format!("http://localhost:9/app/login?c={CODE}\n")),
        Some(&*format!("http://127.0.0.1:9/control/stop?c={CODE}\n")),
    ] {
        let (out, took) = run(&[], input);
        assert_eq!(out.status.code(), Some(exit::BAD_INPUT), "{input:?}");
        assert!(took < Duration::from_secs(2), "{input:?}: {took:?}");
        let err = stderr(&out);
        assert!(err.starts_with("Error: "), "{err}");
        assert!(!err.contains(CODE), "{err}");
    }
}

/// A page it would show, but no web view here: no display (Linux), or a build without
/// the web view. "No web view" within a second or two, so the tray uses the browser.
/// (Windows and macOS builds with the web view would open a real window: not here.)
#[cfg(any(not(feature = "webview"), target_os = "linux"))]
#[test]
fn no_web_view_exits_at_once() {
    let (out, took) = run(
        &[],
        Some(&format!(
            "http://127.0.0.1:9/app/login?c={CODE}&next=/app/\n"
        )),
    );
    assert_eq!(
        out.status.code(),
        Some(exit::NO_WEB_VIEW),
        "{}",
        stderr(&out)
    );
    // Well inside the 10 s in which the tray takes an early exit for "use the browser"
    // (a loaded CI runner needs a little over 2 s to find it has no display).
    assert!(took < Duration::from_secs(6), "{took:?}");
    let err = stderr(&out);
    assert!(!err.contains(CODE), "{err}");
    assert!(
        err.lines().last().unwrap_or("").starts_with("Error: "),
        "{err}"
    );
}

/// Both sides together: the tray's launcher (`bunko_tray::window`) with this helper
/// where it cannot show a window reports the early exit with the helper's reason, the
/// cue to open the page in the browser instead.
#[cfg(any(not(feature = "webview"), target_os = "linux"))]
#[test]
fn the_tray_falls_back_when_this_helper_cannot_show_the_page() {
    let (tx, rx) = std::sync::mpsc::channel();
    let w = bunko_tray::window::Window::new();
    let shown = w
        .show(
            &format!("http://127.0.0.1:9/app/login?c={CODE}&next=/app/"),
            || {
                let mut c = Command::new(env!("CARGO_BIN_EXE_mokuro-bunko-window"));
                c.env_remove("DISPLAY")
                    .env_remove("WAYLAND_DISPLAY")
                    .env_remove("GDK_BACKEND");
                Ok(c)
            },
            move |e| tx.send(e).unwrap(),
        )
        .unwrap();
    assert!(matches!(shown, bunko_tray::window::Shown::Started(_)));
    let e = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(e.status, format!("exit code {}", exit::NO_WEB_VIEW));
    assert!(!e.reason().contains(CODE), "{}", e.reason());
}

/// The tray's version check (`bunko_tray::window::check_helper`) takes this helper's
/// `--version` answer for this release, and for no other: a helper an update left
/// beside a tray of another release is not started.
#[test]
fn the_tray_takes_this_helper_for_this_release_only() {
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_mokuro-bunko-window"));
    let wait = Duration::from_secs(10);
    assert_eq!(
        bunko_tray::window::check_helper(exe, env!("CARGO_PKG_VERSION"), wait),
        Ok(())
    );
    let e = bunko_tray::window::check_helper(exe, "0.0.1", wait).unwrap_err();
    assert!(e.contains("this program is 0.0.1"), "{e}");
}
