//! Starting the library server or the processor from the pages: this executable,
//! detached (its own process group / no console), so it keeps running when the `gui`
//! command exits. Its stdout and stderr go to a file in its logs directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Start `exe args...` in the background, with the extra environment variables
/// `envs`; returns its pid.
pub fn spawn_detached_env(
    exe: &Path,
    args: &[String],
    log: &Path,
    envs: &[(&str, &str)],
) -> std::io::Result<u32> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    let err = out.try_clone()?;
    let mut cmd = Command::new(exe);
    // Its output goes to a file that a page may show, never to a terminal: no colour
    // codes (the console log honours NO_COLOR).
    cmd.args(args)
        .env("NO_COLOR", "1")
        .env(bunko_control::types::CONSOLE_LOG_ENV, log)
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
    Ok(pid)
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
    use std::io::{Read, Seek, SeekFrom};
    const MAX: u64 = 512 * 1024;
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(MAX);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0); // a partial first line
    }
    let from = lines.len().saturating_sub(n);
    Ok(lines[from..].join("\n"))
}

/// What a page shows of a start that did not come up: the last `n` lines of its console
/// file (what was said before its log was open, a crash), then of the `server.log` beside
/// it (the rest). Each under its name, as recent lines: both files are appended to, so
/// some may be an earlier run's.
pub fn tail_start(console: &Path, n: usize) -> String {
    [
        console,
        &console.with_file_name(crate::logging::SERVER_LOG_NAME),
    ]
    .into_iter()
    .filter_map(|path| {
        let text = tail_file(path, n).ok().filter(|text| !text.is_empty())?;
        let name = path.file_name()?.to_string_lossy();
        Some(format!("--- recent lines of {name} ---\n{text}"))
    })
    .collect::<Vec<_>>()
    .join("\n")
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

    /// A start's own log lines are no longer in its console file: the page shows both, and
    /// says which is which. An earlier run's lines do not read as this start's.
    #[test]
    fn the_page_shows_the_console_and_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let console = dir.path().join("serve-console.log");
        assert_eq!(tail_start(&console, 2), "");
        std::fs::write(dir.path().join("server.log"), "a\nb\nc\n").unwrap();
        let log = "--- recent lines of server.log ---\nb\nc";
        assert_eq!(tail_start(&console, 2), log);
        std::fs::write(&console, "Port in use\n").unwrap();
        assert_eq!(
            tail_start(&console, 2),
            format!("--- recent lines of serve-console.log ---\nPort in use\n{log}")
        );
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
