//! Starting other programs from a process that may have no console.
//!
//! On Windows the app is `mokuro-bunko.exe`, a GUI-subsystem copy of the program, and
//! the tray starts the server and the processor from that same file: none of them has a
//! console. A console program started from such a process (`nvidia-smi`, `icacls`,
//! `cloudflared`) is given a console of its own, and Windows shows that console's
//! window for as long as the program runs: a flash for a probe, every few seconds for
//! a probe that repeats, a window that stays for a tunnel.
//!
//! [`Windowless::windowless`] starts the program with `CREATE_NO_WINDOW`: it gets its
//! console, and no window. It changes nothing for a program whose output is captured
//! or thrown away, which is the only kind to use it on; elsewhere it does nothing.

use std::time::{Duration, Instant};

/// How long [`retry_busy`] tries a program that is still "busy".
const BUSY_FOR: Duration = Duration::from_secs(2);

/// Start a program this process may just have written (an update's new executable):
/// `start` (a spawn, or an exec) again while it fails with ETXTBSY ("Text file busy"),
/// for up to two seconds, then its last result.
///
/// The file was written and closed, but a thread that forked a child meanwhile (to run
/// a probe, a worker, a tool) gave that child a copy of the write descriptor, which
/// close-on-exec closes only when the child gets to its own exec: until then the file
/// counts as open for writing, and Linux will not run it. Nothing ran when this error
/// comes back, so starting again is safe.
pub fn retry_busy<T>(mut start: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let until = Instant::now() + BUSY_FOR;
    let mut pause = Duration::from_millis(1);
    loop {
        match start() {
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy && Instant::now() < until =>
            {
                tracing::debug!("the program is still being written to ({e}); again");
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// `CREATE_NO_WINDOW`: a console program runs without a console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// See the module docs.
pub trait Windowless {
    /// On Windows, start this program without a console window.
    fn windowless(&mut self) -> &mut Self;
}

impl Windowless for std::process::Command {
    fn windowless(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

impl Windowless for tokio::process::Command {
    fn windowless(&mut self) -> &mut Self {
        #[cfg(windows)]
        self.creation_flags(CREATE_NO_WINDOW);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_program_is_started_again_and_other_errors_are_not() {
        let mut tries = 0;
        let r = retry_busy(|| {
            tries += 1;
            if tries < 4 {
                Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
            } else {
                Ok(tries)
            }
        });
        assert_eq!(r.unwrap(), 4);
        let mut tries = 0;
        let r: std::io::Result<()> = retry_busy(|| {
            tries += 1;
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(tries, 1);
    }

    /// The race itself: a script this process writes and runs at once while another
    /// thread keeps forking children. Without [`retry_busy`] some starts fail with
    /// ETXTBSY; with it, none does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_written_while_another_thread_forks_starts() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let stop = AtomicBool::new(false);
        let mut failed = Vec::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    let _ = std::process::Command::new("true").status();
                }
            });
            for i in 0..200 {
                let p = dir.path().join(format!("prog-{i}"));
                std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
                match retry_busy(|| std::process::Command::new(&p).status()) {
                    Ok(status) if status.success() => {}
                    other => failed.push(format!("{i}: {other:?}")),
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
        assert!(failed.is_empty(), "{failed:#?}");
    }

    /// The flag changes nothing about what a program is given or returns.
    #[test]
    fn a_windowless_program_still_runs_and_is_read() {
        let (program, args): (&str, &[&str]) = if cfg!(windows) {
            ("cmd", &["/C", "echo here"])
        } else {
            ("sh", &["-c", "echo here"])
        };
        let out = std::process::Command::new(program)
            .args(args)
            .windowless()
            .output()
            .expect("run");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "here");
    }
}
