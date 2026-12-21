//! What xtask starts ends with it, on Linux. Every party of a run is stopped by its `Drop`,
//! which a signal that ends xtask never runs; `rclone serve` ignores a hang-up as well, so
//! a closed terminal used to leave it serving for good.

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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    /// Set in the process [`helper`] starts.
    const HELPER: &str = "XTASK_TEST_CHILDREN_HELPER";

    /// Not a test of its own: run again by the other as a process with a child that
    /// ignores hang-ups (as rclone does), whose pid it prints.
    #[test]
    fn helper_process() {
        if std::env::var_os(HELPER).is_none() {
            return;
        }
        let mut c = Command::new("sh");
        c.args(["-c", "trap '' HUP; echo ready; exec sleep 60"]);
        c.stdout(Stdio::piped());
        let mut child = c.tied().spawn().unwrap();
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

    fn helper() -> Helper {
        let mut process = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "children::tests::helper_process", "--nocapture"])
            .env(HELPER, "1")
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

    #[test]
    fn a_tied_child_ends_when_its_parent_is_killed_or_hung_up() {
        // Neither runs a `Drop`, and the child itself ignores the hang-up.
        for signal in [libc::SIGKILL, libc::SIGHUP] {
            let h = helper();
            // SAFETY: a signal to the helper this test started and has not reaped.
            unsafe { libc::kill(h.process.id() as i32, signal) };
            assert!(gone(h.child), "the child outlived its parent: {signal}");
        }
    }
}
