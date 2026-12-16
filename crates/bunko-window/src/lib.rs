//! `mokuro-bunko-window`: Bunko's own window (docs/rust-port/GUI.md §8). The pieces
//! that need no web view, so they are tested everywhere: which addresses the window
//! accepts and shows ([`policy`]), where it keeps its size and position ([`state`]),
//! and its exit codes ([`exit`]).
//!
//! The contract with the tray (`bunko_tray::window`):
//! * The page's signed-in address comes as one line on standard input, never on the
//!   command line (which other local users can read). It must be a page of an
//!   instance's control channel: `http://127.0.0.1:<port>/app/...` (or `[::1]`).
//! * Every further line is another such address: the open window shows it and comes
//!   to the front. One window per launcher, so one per user (the tray is one per user).
//! * Standard input closing (the tray quit) closes the window.
//! * The helper never logs an address of the control channel: the sign-in code is in it.

pub mod policy;
pub mod state;

/// The exit codes. The tray falls back to the browser after any non-zero exit within
/// its "exits at once" window (`bunko_tray::launch::EARLY`, 10 s); this helper reports
/// a failure to start within a second or two.
pub mod exit {
    /// The window was shown and then closed (by the user, or the tray quit).
    pub const CLOSED: i32 = 0;
    /// Something failed after the window was up.
    pub const FAILED: i32 = 1;
    /// No address, or not one of the control channel: nothing was shown.
    pub const BAD_INPUT: i32 = 2;
    /// No web view here: no display, no WebView2 runtime, or a build without the
    /// `webview` feature. Nothing was shown.
    pub const NO_WEB_VIEW: i32 = 3;
}

/// The window's title.
pub const TITLE: &str = "Mokuro Bunko";
