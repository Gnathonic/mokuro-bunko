//! `mokuro-bunko-window`: Bunko's own window (docs/rust-port/GUI.md §8; the contract
//! with the tray is in this crate's lib.rs).

// No console window on Windows (the tray starts it; its stderr still goes to the tray
// through the pipe the tray gives it).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use bunko_window::{exit, policy};

#[cfg(feature = "webview")]
mod app;

const HELP: &str = "\
mokuro-bunko-window: shows a page of the Mokuro Bunko desktop app in a window.

The tray starts it with the page's signed-in address on standard input (one line;
every further line is another page for the same window). It takes no arguments.

Exit codes: 0 the window closed, 1 an error after it opened, 2 no or a wrong
address, 3 no web view here (no display, no WebView2 runtime).

Options: --version, --help";

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    if let Some(arg) = std::env::args_os().nth(1) {
        return match arg.to_str() {
            Some("--version" | "-V") => {
                println!("mokuro-bunko-window {}", env!("CARGO_PKG_VERSION"));
                exit::CLOSED
            }
            Some("--help" | "-h") => {
                println!("{HELP}");
                exit::CLOSED
            }
            _ => {
                eprintln!(
                    "Error: mokuro-bunko-window takes no arguments (the address comes on standard input)"
                );
                exit::BAD_INPUT
            }
        };
    }
    // The first line, through stdin's shared buffer: the window's thread reads the
    // next ones from the same buffer.
    let mut first = String::new();
    if std::io::stdin().read_line(&mut first).is_err() {
        first.clear();
    }
    let start = match policy::start_url(&first) {
        Ok(url) => url,
        Err(e) => {
            // Never the address itself: it carries a sign-in code.
            eprintln!("Error: not a page of the app on standard input ({e})");
            return exit::BAD_INPUT;
        }
    };
    show(start)
}

#[cfg(feature = "webview")]
fn show(start: url::Url) -> i32 {
    app::run(start)
}

#[cfg(not(feature = "webview"))]
fn show(_start: url::Url) -> i32 {
    eprintln!(
        "Error: this mokuro-bunko-window has no web view (built without the `webview` feature)"
    );
    exit::NO_WEB_VIEW
}
