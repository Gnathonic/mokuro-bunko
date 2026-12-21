//! Starting the library server or the processor from the pages: this executable,
//! detached (its own process group / no console), so it keeps running when the `gui`
//! command exits. Its stdout and stderr go to a file in its logs directory.

use bunko_control::console;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// An instance [`spawn_detached_env`] started.
pub struct Started {
    pub pid: u32,
    pub output: StartOutput,
}

/// Start `exe args...` in the background, with the extra environment variables `envs`
/// and `log` as its console file.
pub fn spawn_detached_env(
    exe: &Path,
    args: &[String],
    log: &Path,
    envs: &[(&str, &str)],
) -> std::io::Result<Started> {
    let log = std::path::absolute(log)?;
    let out = console::open(&log)?;
    // After the rotation that was due, before it can say anything.
    let output = StartOutput::from_here(&log);
    let err = out.try_clone()?;
    let mut cmd = Command::new(exe);
    // Its output goes to a file that a page may show, never to a terminal: no colour
    // codes (the console log honours NO_COLOR).
    cmd.args(args)
        .env("NO_COLOR", "1")
        .env(console::CONSOLE_LOG_ENV, &log)
        // A tray marks the setup app it started as its own (it stops it on Quit); what
        // the setup app starts is not the tray's child.
        .env_remove(bunko_control::types::MANAGED_ENV)
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()?;
    let pid = child.id();
    // Reap it when it exits while we are still running (no zombie).
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(Started { pid, output })
}

/// The URL that reaches the library server on this machine.
pub fn local_server_url(config: &bunko_core::Config) -> String {
    let scheme = if config.ssl.enabled { "https" } else { "http" };
    let host = match config.server.host.as_str() {
        "0.0.0.0" | "" | "::" => "127.0.0.1".to_string(),
        h if h.contains(':') => format!("[{h}]"),
        h => h.to_string(),
    };
    format!("{scheme}://{host}:{}", config.server.port)
}

/// `GET <url>/api/health` answers 2xx (our own certificate is not checked).
pub async fn healthy(url: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .danger_accept_invalid_certs(true)
        .no_proxy()
        .build()
    else {
        return false;
    };
    client
        .get(format!("{url}/api/health"))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// Whether a process with this pid is alive (best effort; true when it cannot tell).
/// On Windows an exited process whose handle is still held can be opened: its exit
/// code decides.
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 only checks for existence and permission.
        let alive = unsafe { libc::kill(pid, 0) == 0 };
        alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain Win32 calls on a handle this function owns and closes.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return std::io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_ACCESS_DENIED as i32);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok == 0 || code == STILL_ACTIVE as u32
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// The last `n` lines of a text file (bounded read from the end).
pub fn tail_file(path: &Path, n: usize) -> std::io::Result<String> {
    tail_after(&mut std::fs::File::open(path)?, 0, n)
}

/// [`tail_file`] of what follows the first `skip` bytes only.
fn tail_after(f: &mut std::fs::File, skip: u64, n: usize) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    const MAX: u64 = 512 * 1024;
    let len = f.metadata()?.len();
    let start = skip.max(len.saturating_sub(MAX));
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(MAX).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > skip && !lines.is_empty() {
        lines.remove(0); // a partial first line
    }
    let from = lines.len().saturating_sub(n);
    Ok(lines[from..].join("\n"))
}

/// What an instance says from its start on, in its console file and in its own log
/// (`server.log` beside it): what both held before is another run's.
pub struct StartOutput {
    console: Marked,
    log: Marked,
}

impl StartOutput {
    fn from_here(console: &Path) -> StartOutput {
        StartOutput {
            console: Marked::at_the_end_of(console),
            log: Marked::at_the_end_of(&console.with_file_name(crate::logging::SERVER_LOG_NAME)),
        }
    }

    /// The last `n` lines of its console file, or, when it said nothing there (only
    /// warnings and crashes go there), of its own log. Empty when it said nothing.
    pub fn tail(&mut self, n: usize) -> String {
        let said = self.console.tail(n);
        if !said.trim().is_empty() {
            return said;
        }
        self.log.tail(n)
    }
}

/// A place in a file that is appended to and may be renamed for a new one.
struct Marked {
    path: PathBuf,
    /// The file and its length then. The handle goes with it when it is renamed.
    before: Option<(std::fs::File, u64)>,
}

impl Marked {
    fn at_the_end_of(path: &Path) -> Marked {
        let before = std::fs::File::open(path)
            .and_then(|f| f.metadata().map(|meta| (f, meta.len())))
            .ok();
        Marked {
            path: path.to_path_buf(),
            before,
        }
    }

    /// The last `n` lines written since.
    fn tail(&mut self, n: usize) -> String {
        let Some((before, mark)) = &mut self.before else {
            return tail_file(&self.path, n).unwrap_or_default();
        };
        let mut said = tail_after(before, *mark, n).unwrap_or_default();
        // The marked file was renamed when a new one is in its place: that one starts
        // empty, and is a long way behind (a file is renamed for its length).
        let here = |f: &std::fs::File| f.metadata().map_or(0, |meta| meta.len());
        let was = here(before);
        if let Ok(mut now) = std::fs::File::open(&self.path)
            && here(&now) < was
        {
            let newer = tail_after(&mut now, 0, n).unwrap_or_default();
            if !said.is_empty() && !newer.is_empty() {
                said.push('\n');
            }
            said.push_str(&newer);
        }
        let lines: Vec<&str> = said.lines().collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }
}

/// `<logs>/<name>` for a started instance's own output.
pub fn stdout_log(storage: &Path, name: &str) -> PathBuf {
    storage.join("logs").join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An exited child reads as dead even while its handle is still held (Windows).
    #[test]
    fn an_exited_child_is_not_alive() {
        assert!(pid_alive(std::process::id()));
        let mut child = if cfg!(windows) {
            Command::new("cmd").args(["/c", "exit 3"]).spawn().unwrap()
        } else {
            Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap()
        };
        let pid = child.id();
        assert_eq!(child.wait().unwrap().code(), Some(3));
        assert!(!pid_alive(pid));
    }

    /// Regression: a processor started from the setup page logged with colour codes,
    /// and the page showed its log tail with them.
    #[cfg(unix)]
    #[test]
    fn a_detached_child_logs_without_colour() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("child.log");
        let args = [
            "-c".to_string(),
            "printf 'NO_COLOR=%s.' \"$NO_COLOR\"".to_string(),
        ];
        spawn_detached_env(Path::new("sh"), &args, &log, &[]).unwrap();
        // Wait for its whole line (a loaded machine may start it late).
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut out = String::new();
        while std::time::Instant::now() < deadline {
            out = std::fs::read_to_string(&log).unwrap_or_default();
            if out.ends_with('.') {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(out, "NO_COLOR=1.");
    }

    /// The page shows what this start said, wherever it said it, and nothing older.
    #[test]
    fn the_output_of_a_start_is_its_own() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let console = dir.path().join("serve-console.log");
        let log = dir.path().join("server.log");
        let say = |path: &Path, text: &str| {
            let mut file = console::append(path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        // Nothing there yet.
        let mut first = StartOutput::from_here(&console);
        assert_eq!(first.tail(5), "");
        say(&log, "an old line\n");
        assert_eq!(first.tail(5), "an old line");
        say(&console, "an old crash\n");
        assert_eq!(first.tail(5), "an old crash");

        // It says nothing at all: not what others said before it.
        let mut start = StartOutput::from_here(&console);
        assert_eq!(start.tail(5), "");
        say(&log, "a\nb\n");
        assert_eq!(start.tail(5), "a\nb");
        assert_eq!(start.tail(1), "b");
        say(&console, "Port in use\n");
        assert_eq!(start.tail(5), "Port in use");

        // Its log was rotated meanwhile, with its only words in the file that went.
        let mut start = StartOutput::from_here(&console);
        say(&log, "its last words\n");
        std::fs::rename(&log, dir.path().join("server.log.1")).unwrap();
        assert_eq!(start.tail(5), "its last words");
        say(&log, "more\n");
        assert_eq!(start.tail(5), "its last words\nmore");
        assert_eq!(start.tail(1), "more");
    }

    /// A long console file is moved away before the start is marked: neither its lines
    /// nor their backup show up as this start's.
    #[cfg(unix)]
    #[test]
    fn a_start_that_says_nothing_shows_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let console = dir.path().join("serve-console.log");
        std::fs::write(&console, vec![b'\n'; console::MAX_BYTES as usize + 1]).unwrap();
        std::fs::write(dir.path().join("server.log"), "yesterday\n").unwrap();
        let started = |script: &str| {
            let args = ["-c".to_string(), script.to_string()];
            let started = spawn_detached_env(Path::new("sh"), &args, &console, &[]).unwrap();
            let end = std::time::Instant::now() + Duration::from_secs(20);
            while pid_alive(started.pid) {
                assert!(std::time::Instant::now() < end, "it did not end");
                std::thread::sleep(Duration::from_millis(5));
            }
            started
        };
        assert_eq!(started("exit 1").output.tail(30), "");
        assert!(console::backup_of(&console).exists());
        assert_eq!(started("echo no port >&2").output.tail(30), "no port");
        assert_eq!(started("exit 1").output.tail(30), "");
    }

    #[test]
    fn tails() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.log");
        std::fs::write(&p, "1\n2\n3\n4\n").unwrap();
        assert_eq!(tail_file(&p, 2).unwrap(), "3\n4");
        assert_eq!(tail_file(&p, 10).unwrap(), "1\n2\n3\n4");
    }

    #[test]
    fn local_urls() {
        let mut c = bunko_core::Config::default();
        c.server.port = 9000;
        assert_eq!(local_server_url(&c), "http://127.0.0.1:9000");
        c.ssl.enabled = true;
        c.server.host = "::1".into();
        assert_eq!(local_server_url(&c), "https://[::1]:9000");
    }
}
