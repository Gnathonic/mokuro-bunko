//! Bunko's own window (docs/rust-port/GUI.md §8): an optional helper program beside
//! this one, [`HELPER`], that shows a page of an instance's control listener in an
//! embedded web view. It gets the page's signed-in address on its standard input (one
//! line; never on its command line, which other local users can read), shows it, and
//! exits 0 once it did or handed it to its window that is open already; it exits with
//! an error at once when it cannot (no web view runtime, no display). Not shipped yet.
//! Without it, or after such an exit, the page opens in the system browser, as every
//! app page does.

use std::path::{Path, PathBuf};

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

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The address goes to the helper's standard input, not its command line.
    #[cfg(unix)]
    #[test]
    fn the_address_goes_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("got");
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(format!(
            "read u; printf '%s|%s' \"$u\" \"$#\" > '{}'",
            out.display()
        ));
        crate::launch::spawn_watched_input(
            cmd,
            Some("http://127.0.0.1:1/app/login?c=x".into()),
            crate::launch::EARLY,
            |_| panic!("it succeeded"),
        )
        .unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() || std::fs::read_to_string(&out).unwrap().is_empty() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "http://127.0.0.1:1/app/login?c=x|0"
        );
    }
}
