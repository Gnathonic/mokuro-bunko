//! What xtask starts ends with it. Every party of a run is stopped by its `Drop`, which a
//! signal that ends xtask never runs; `rclone serve` ignores a hang-up as well, so a
//! closed terminal used to leave it serving for good.
//!
//! * [`Tied::tied`] (Linux): the child gets a signal from the kernel when the thread that
//!   started it is gone, however that happened (SIGKILL and the OOM killer included).
//! * [`stop_with_us`] (Unix): on SIGHUP, SIGINT and SIGTERM, the children are ended before
//!   this process is.

use std::process::Command;

pub trait Tied {
    /// SIGTERM when the *thread* that spawns this ends: spawn from one that outlives it.
    /// Never SIGHUP, which rclone ignores. Nothing on other systems.
    fn tied(&mut self) -> &mut Self;
}

impl Tied for Command {
    fn tied(&mut self) -> &mut Self {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let us = std::process::id();
            // SAFETY: only async-signal-safe calls (prctl, getppid, _exit) between fork
            // and exec.
            unsafe {
                self.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // xtask died before the line above.
                    if libc::getppid() as u32 != us {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
        }
        self
    }
}

#[cfg(unix)]
static CAUGHT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn caught(signal: libc::c_int) {
    CAUGHT.store(signal, std::sync::atomic::Ordering::Release);
}

/// From here on SIGHUP, SIGINT and SIGTERM end this process's children first (SIGTERM,
/// then SIGKILL after 10 s), then this process. One that is ignored (`nohup`) stays so.
pub fn stop_with_us() {
    #[cfg(unix)]
    {
        use std::sync::atomic::Ordering;
        for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            // SAFETY: zeroed is a valid sigaction (SIG_DFL, no flags); the handler only
            // stores into an atomic.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(signal, std::ptr::null(), &mut old);
                if old.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = caught as extern "C" fn(libc::c_int) as libc::sighandler_t;
                new.sa_flags = libc::SA_RESTART;
                libc::sigaction(signal, &new, std::ptr::null_mut());
            }
        }
        std::thread::spawn(|| {
            loop {
                let signal = CAUGHT.load(Ordering::Acquire);
                if signal != 0 {
                    eprintln!("xtask: signal {signal}: stopping what this run started");
                    end_children(std::time::Duration::from_secs(10));
                    // SAFETY: ends the process at once, whatever the main thread is doing.
                    unsafe { libc::_exit(128 + signal) }
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
    }
}

/// End every child of this process and reap it: SIGTERM until `grace` is over, then
/// SIGKILL. A child started meanwhile gets it too.
#[cfg(unix)]
fn end_children(grace: std::time::Duration) {
    let start = std::time::Instant::now();
    loop {
        let signal = if start.elapsed() < grace {
            "-TERM"
        } else {
            "-KILL"
        };
        // By parent, so no list of pids has to be kept right.
        let _ = Command::new("pkill")
            .args([signal, "-P", &std::process::id().to_string()])
            .status();
        let pause = std::time::Instant::now();
        while pause.elapsed() < std::time::Duration::from_millis(500) {
            // SAFETY: a null status is allowed.
            match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
                -1 => return, // no child left
                0 => std::thread::sleep(std::time::Duration::from_millis(20)),
                _ => {}
            }
        }
        if signal == "-KILL" {
            return;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    /// Set in the process [`helper`] starts: how it is to treat its child.
    const HELPER: &str = "XTASK_TEST_CHILDREN_HELPER";

    /// Not a test of its own: run again by the others as a process with a child that
    /// ignores hang-ups (as rclone does), whose pid it prints.
    #[test]
    fn helper_process() {
        let Ok(how) = std::env::var(HELPER) else {
            return;
        };
        let mut c = Command::new("sh");
        c.args(["-c", "trap '' HUP; echo ready; exec sleep 60"]);
        c.stdout(Stdio::piped());
        if how == "tied" {
            c.tied();
        } else {
            stop_with_us();
        }
        let mut child = c.spawn().unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        println!("child={}", child.id());
        let _ = child.wait();
        std::thread::sleep(Duration::from_secs(60));
    }

    struct Helper {
        process: Child,
        child: i32,
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
            // SAFETY: a signal to the `sleep` this test started.
            unsafe { libc::kill(self.child, libc::SIGKILL) };
        }
    }

    fn helper(how: &str) -> Helper {
        let mut process = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "children::tests::helper_process", "--nocapture"])
            .env(HELPER, how)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let child = BufReader::new(process.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|l| l.split_once("child=")?.1.trim().parse().ok())
            .expect("the helper names its child");
        Helper { process, child }
    }

    fn gone(pid: i32) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            // A zombie waiting for its new parent has ended as well.
            let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit(')').next().unwrap().trim().starts_with('Z'));
            // SAFETY: signal 0 only checks that the process exists.
            if zombie || unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_tied_child_ends_when_its_parent_is_killed() {
        let mut h = helper("tied");
        h.process.kill().unwrap(); // SIGKILL: no handler, no Drop
        assert!(gone(h.child), "the child outlived its parent");
    }

    #[test]
    fn a_hang_up_ends_the_children_too() {
        let mut h = helper("handled");
        // SAFETY: a signal to the helper this test started.
        unsafe { libc::kill(h.process.id() as i32, libc::SIGHUP) };
        assert!(gone(h.child), "the child outlived the hang-up");
        let status = h.process.wait().unwrap();
        assert_eq!(status.code(), Some(128 + libc::SIGHUP), "{status}");
    }
}
