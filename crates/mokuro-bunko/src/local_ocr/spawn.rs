//! Starting the OCR worker process (`mokuro-bunko ocr-worker`) so that it never outlives
//! the server:
//!
//! * Each child gets an OS thread of its own that starts it, waits for it and kills it
//!   when told. On Linux the child asks for `SIGKILL` when its parent dies
//!   (`PR_SET_PDEATHSIG`), which the kernel ties to the *thread* that forked it: a tokio
//!   worker thread may retire while the child runs, this thread lives exactly as long.
//!   The child also exits before it runs anything when the server died while it was
//!   forked (its parent is not the server), and later when its parent changes or its
//!   input ends (`cmd::ocr_worker`), which is what covers macOS.
//! * On Windows the child is put in a job object that kills it when its last handle
//!   closes: this thread's when the child has exited, the system's when the server dies.
//!   It is started without a console window (so a console's Ctrl+C, like a terminal's
//!   on Unix, where it gets a process group of its own, reaches only the server).
//! * On Linux the program is `/proc/self/exe`: the worker runs this very build even
//!   after an update replaced the file (its `hello` says the version either way).
//!
//! Its standard error is the worker's log, logged here ([`super::worker_log`]).

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use bunko_processor::worker::{ExitInfo, Spawn, Spawned};
use bunko_update::tools::Windowless;
use futures_util::future::BoxFuture;
use tokio::sync::oneshot;

use super::state::WorkerState;
use super::worker_log::{self, LastWords};

/// How often the wait thread looks at its child.
const POLL: Duration = Duration::from_millis(100);

/// What the server or the processor may be given in its environment that no worker needs:
/// the account's password (a processor's worker gets it over its input), and a server's
/// own secrets. A worker's environment can be read by whoever may look at the process,
/// and everything it starts inherits it.
const SECRETS: [&str; 4] = [
    bunko_processor::config::PASSWORD_ENV,
    "MOKURO_ADMIN_PASSWORD",
    "MOKURO_SECRETS_KEY",
    "MOKURO_DYNDNS_TOKEN",
];

/// The command line of the worker.
#[derive(Debug, Clone)]
pub struct WorkerCommand {
    pub program: PathBuf,
    /// What the worker sees as its `argv[0]` (Unix).
    #[cfg_attr(not(unix), allow(dead_code))]
    pub arg0: Option<OsString>,
    pub args: Vec<OsString>,
}

impl WorkerCommand {
    /// This executable (`/proc/self/exe` on Linux), with `args`.
    pub fn this_exe(args: Vec<OsString>) -> WorkerCommand {
        let exe = bunko_update::current_exe()
            .or_else(|_| std::env::current_exe())
            .unwrap_or_else(|_| PathBuf::from("mokuro-bunko"));
        let proc_exe = PathBuf::from("/proc/self/exe");
        let program = if cfg!(target_os = "linux") && proc_exe.exists() {
            proc_exe
        } else {
            exe.clone()
        };
        WorkerCommand {
            program,
            arg0: Some(
                std::env::args_os()
                    .next()
                    .unwrap_or_else(|| exe.into_os_string()),
            ),
            args,
        }
    }

    fn build(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .windowless();
        for name in SECRETS {
            cmd.env_remove(name);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            if let Some(arg0) = &self.arg0 {
                cmd.arg0(arg0);
            }
            // A process group of its own: a terminal's Ctrl+C stops the server, which
            // tells its worker to leave, instead of killing the worker mid-volume.
            cmd.process_group(0);
            let server = std::process::id();
            // SAFETY: only async-signal-safe calls (prctl, getppid, _exit) between fork
            // and exec, touching no memory of the parent's.
            unsafe {
                cmd.pre_exec(move || {
                    #[cfg(target_os = "linux")]
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    // The server died before the line above: nobody would kill this one.
                    if libc::getppid() as u32 != server {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
        }
        cmd
    }
}

/// Starts real worker processes for the host.
pub struct ProcessSpawner {
    command: WorkerCommand,
    state: Arc<WorkerState>,
}

impl ProcessSpawner {
    pub fn new(command: WorkerCommand, state: Arc<WorkerState>) -> ProcessSpawner {
        ProcessSpawner { command, state }
    }
}

/// What the wait thread hands back once the child runs.
struct Started {
    pid: u32,
    stdin: std::process::ChildStdin,
    stdout: std::process::ChildStdout,
    stderr: std::process::ChildStderr,
}

impl Spawn for ProcessSpawner {
    fn spawn(&self) -> BoxFuture<'static, io::Result<Spawned>> {
        let cmd = self.command.build();
        let state = self.state.clone();
        Box::pin(async move {
            let (started_tx, started_rx) = oneshot::channel();
            let (exit_tx, exit_rx) = oneshot::channel();
            // Sending (or dropping the sender: whoever held the child is gone) kills it.
            let (kill_tx, kill_rx) = std::sync::mpsc::channel::<()>();
            std::thread::Builder::new()
                .name("bunko-worker".into())
                .spawn(move || wait_thread(cmd, state, started_tx, exit_tx, kill_rx))?;
            let started = started_rx
                .await
                .map_err(|_| io::Error::other("the OCR worker's wait thread ended"))??;
            // Any error from here on drops `kill_tx`: the thread kills the child.
            let stdin = tokio::process::ChildStdin::from_std(started.stdin)?;
            let stdout = tokio::process::ChildStdout::from_std(started.stdout)?;
            let stderr = tokio::process::ChildStderr::from_std(started.stderr)?;
            let last = LastWords::default();
            tokio::spawn(worker_log::pump(stderr, last.clone()));
            let spawned = Spawned {
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                pid: Some(started.pid),
                exit: Box::pin(async move { exit_rx.await.unwrap_or_default() }),
                kill: Box::new(move || {
                    let _ = kill_tx.send(());
                }),
                last_words: Box::new(move || last.lock().clone()),
            };
            Ok(spawned)
        })
    }
}

/// Start the child, hand its pipes over, then wait for it (killing it when told) and
/// say how it ended. The thread ends with the child.
fn wait_thread(
    mut cmd: Command,
    state: Arc<WorkerState>,
    started: oneshot::Sender<io::Result<Started>>,
    exit: oneshot::Sender<ExitInfo>,
    kill: Receiver<()>,
) {
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = started.send(Err(e));
            return;
        }
    };
    let pid = child.id();
    state.spawned(pid);
    #[cfg(windows)]
    let _job = match job::Job::containing(&child) {
        Ok(job) => Some(job),
        Err(e) => {
            tracing::warn!(
                "the OCR worker (pid {pid}) could not be tied to this server ({e}): it may outlive a server that is killed"
            );
            None
        }
    };
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut killed = false;
    match pipes {
        (Some(stdin), Some(stdout), Some(stderr)) => {
            let handed = started.send(Ok(Started {
                pid,
                stdin,
                stdout,
                stderr,
            }));
            if handed.is_err() {
                // Nobody waits for it any more.
                kill_all(&mut child);
                killed = true;
            }
        }
        _ => {
            let _ = started.send(Err(io::Error::other("the OCR worker has no pipes")));
            kill_all(&mut child);
            killed = true;
        }
    }
    let status = wait(&mut child, &kill, killed);
    state.exited(pid);
    let _ = exit.send(exit_info(status));
}

fn wait(child: &mut Child, kill: &Receiver<()>, killed: bool) -> Option<ExitStatus> {
    wait_with(child, kill, killed, kill_all)
}

/// [`wait`], ending the child with `end` (a test's stands in for [`kill_all`]).
fn wait_with(
    child: &mut Child,
    kill: &Receiver<()>,
    mut killed: bool,
    end: impl Fn(&mut Child),
) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            // Something else reaped it (ECHILD): its pid, and the group it led, may
            // be another process's by now, so nothing is signalled. Its end is unknown.
            Err(e) => {
                tracing::warn!(
                    "could not wait for the OCR worker (pid {}): {e}; it was not signalled",
                    child.id()
                );
                return None;
            }
        }
        if killed {
            std::thread::sleep(POLL);
            continue;
        }
        match kill.recv_timeout(POLL) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                end(child);
                killed = true;
            }
        }
    }
}

/// Kill the worker and whatever it started: on Unix it leads a process group of its
/// own (`process_group(0)`), which is killed whole, so a tool it ran (`nvidia-smi`, a
/// shell) does not outlive it. Windows: its job object ends those when this thread's
/// handle to it closes.
fn kill_all(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        // Never 0 or 1 (kill(0) is this process's own group, kill(-1) everything):
        // a spawned child's pid is neither.
        if pid > 1 {
            // SAFETY: kill(2) on the group the child leads. It is not reaped yet (only
            // this thread reaps it, and it has not seen it exit; once a wait fails, as
            // when something else reaped it, nothing here signals it), so its pid, which
            // is the group's id, is still its own.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
}

fn exit_info(status: Option<ExitStatus>) -> ExitInfo {
    let Some(status) = status else {
        return ExitInfo::default();
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ExitInfo::signal(signal);
        }
    }
    ExitInfo {
        code: status.code(),
        signal: None,
    }
}

#[cfg(windows)]
mod job {
    //! A job object that kills its processes when its last handle closes.

    use std::io;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    pub struct Job(HANDLE);

    // SAFETY: a job handle is a kernel handle, usable from any thread.
    unsafe impl Send for Job {}

    impl Job {
        /// A new job holding `child` (and whatever it starts).
        pub fn containing(child: &std::process::Child) -> io::Result<Job> {
            // SAFETY: the handle is checked before use and owned by `Job` (closed on
            // drop); the limit structure is a plain C struct, zeroed then filled, and
            // passed with its own size; `child`'s handle is valid while it is borrowed.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let job = Job(handle);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if set == 0 {
                    return Err(io::Error::last_os_error());
                }
                if AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(job)
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by `containing` and is closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_info_of_a_status() {
        assert_eq!(exit_info(None), ExitInfo::default());
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                exit_info(Some(ExitStatus::from_raw(9))),
                ExitInfo::signal(9)
            );
            assert_eq!(
                exit_info(Some(ExitStatus::from_raw(3 << 8))),
                ExitInfo::code(3)
            );
        }
    }

    /// A worker something else reaped (here the test itself, with `waitpid`): its pid
    /// may be another process's now, so nothing is signalled, and its end is unknown.
    /// Only the test's own child is reaped; the stand-in kill only counts.
    #[cfg(unix)]
    #[test]
    fn a_worker_reaped_elsewhere_is_never_signalled() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let mut status = 0;
        // SAFETY: waitpid(2) on the child this test just spawned.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        let (_tx, kill) = std::sync::mpsc::channel();
        let ends = std::sync::atomic::AtomicUsize::new(0);
        let exit = wait_with(&mut child, &kill, false, |_| {
            ends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        assert_eq!(exit, None);
        assert_eq!(
            ends.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a reaped worker's pid was signalled"
        );
    }

    /// A real process through the spawner: its output, its end, a kill.
    #[cfg(unix)]
    #[tokio::test]
    async fn spawns_reads_and_kills_a_process() {
        use tokio::io::AsyncReadExt;
        let state = Arc::new(WorkerState::new());
        let sh = |script: &str| WorkerCommand {
            program: PathBuf::from("/bin/sh"),
            arg0: None,
            args: vec!["-c".into(), script.into()],
        };
        let spawner =
            ProcessSpawner::new(sh("echo hello; echo ' WARN a::b: last' >&2"), state.clone());
        let mut spawned = spawner.spawn().await.unwrap();
        let pid = spawned.pid.unwrap();
        let mut out = String::new();
        spawned.stdout.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "hello\n");
        assert_eq!(spawned.exit.await, ExitInfo::code(0));
        assert_eq!(state.running(), None);
        // The log line is in by the time stderr is drained.
        for _ in 0..50 {
            if (spawned.last_words)().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!((spawned.last_words)().as_deref(), Some("last"));
        assert!(pid > 0);

        let spawner = ProcessSpawner::new(sh("sleep 30"), state.clone());
        let spawned = spawner.spawn().await.unwrap();
        assert_eq!(state.running(), spawned.pid);
        (spawned.kill)();
        let exit = tokio::time::timeout(Duration::from_secs(5), spawned.exit)
            .await
            .unwrap();
        assert_eq!(exit, ExitInfo::signal(libc::SIGKILL));
        assert_eq!(state.running(), None);

        // What it started goes with it (it leads a process group of its own).
        let spawner = ProcessSpawner::new(sh("sleep 30 & echo $!; wait"), state.clone());
        let spawned = spawner.spawn().await.unwrap();
        let mut out = tokio::io::BufReader::new(spawned.stdout);
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut out, &mut line)
            .await
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        (spawned.kill)();
        tokio::time::timeout(Duration::from_secs(5), spawned.exit)
            .await
            .unwrap();
        let running = || {
            std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                .ok()
                .and_then(|stat| stat.rsplit(')').next().map(|r| r.trim().to_string()))
                .is_some_and(|rest| !rest.starts_with('Z'))
        };
        for _ in 0..100 {
            if !running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!running(), "its child {grandchild} outlived it");

        // Dropped without a kill: nobody holds it, so it is killed.
        let spawned = spawner.spawn().await.unwrap();
        let pid = spawned.pid.unwrap();
        drop(spawned);
        let mut gone = false;
        for _ in 0..50 {
            if state.running() != Some(pid) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone);
    }
}
