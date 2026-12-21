//! Starting the library server or the processor from the pages: this executable,
//! detached (its own process group / no console), so it keeps running when the `gui`
//! command exits. Its stdout and stderr go to a file in its logs directory.

use bunko_control::console;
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
    let log = std::path::absolute(log)?;
    let out = console::open(&log)?;
    let err = out.try_clone()?;
    let mut cmd = Command::new(exe);
    // Its output goes to a file that a page may show, never to a terminal: no colour
    // codes (the console log honours NO_COLOR).
    cmd.args(args)
        .env("NO_COLOR", "1")
        // An instance keeps the file short itself: this process may be gone long before.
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
    tail_bytes(path, n, u64::MAX)
}

/// [`tail_file`] of the last `bytes` bytes only.
fn tail_bytes(path: &Path, n: usize, bytes: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    const MAX: u64 = 512 * 1024;
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(bytes.min(MAX));
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && bytes > MAX && !lines.is_empty() {
        lines.remove(0); // a partial first line
    }
    let from = lines.len().saturating_sub(n);
    Ok(lines[from..].join("\n"))
}

/// What to show of an instance that did not come up: the last `n` lines its console file
/// `log` got since it was `mark` bytes long, or, when it said nothing there (only
/// warnings and crashes go there), those of its own log beside it.
pub fn start_output(log: &Path, mark: u64, n: usize) -> String {
    let len = file_len(log);
    // Shorter than before: it was started afresh.
    let new = if len < mark { len } else { len - mark };
    let said = tail_bytes(log, n, new).unwrap_or_default();
    if !said.trim().is_empty() {
        return said;
    }
    tail_file(&log.with_file_name(crate::logging::SERVER_LOG_NAME), n).unwrap_or_default()
}

/// The length of the file at `path` (0 when there is none).
pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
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

    const FLOOD_LIMIT: u64 = 256 * 1024;

    /// Not a test of its own: the child [`a_detached_childs_console_file_stays_short`]
    /// starts (this executable again). It prints 10 MiB to its stdout as an instance
    /// that never stops talking would, keeping its console file short like one.
    #[test]
    fn flood_child() {
        use std::io::Write;
        let Some(done) = std::env::var_os("BUNKO_TEST_FLOOD_DONE") else {
            return;
        };
        let console = console::from_env().unwrap();
        crate::logging::keep_short(console.clone(), FLOOD_LIMIT, Duration::from_millis(5));
        // Past the test harness's capture: the real stdout.
        let mut out = std::io::stdout();
        let line = [b'x'; 1024];
        let end = std::time::Instant::now() + Duration::from_secs(40);
        for _ in 0..160 {
            for _ in 0..64 {
                out.write_all(&line).unwrap();
            }
            out.flush().unwrap();
            // The minute between two looks at a real instance's file.
            while file_len(&console) > FLOOD_LIMIT && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        out.write_all(b"\nthe last line\n").unwrap();
        out.flush().unwrap();
        std::fs::write(done, b"").unwrap();
        std::process::exit(1);
    }

    /// Detached, with nobody left to look after it: the file it prints to stays short,
    /// and what it printed last is there.
    #[test]
    fn a_detached_childs_console_file_stays_short() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("logs/serve-console.log");
        let done = dir.path().join("done");
        let args = ["--exact", "--nocapture", "gui::spawn::tests::flood_child"].map(String::from);
        let done_s = done.display().to_string();
        let envs = [("BUNKO_TEST_FLOOD_DONE", done_s.as_str())];
        spawn_detached_env(&std::env::current_exe().unwrap(), &args, &log, &envs).unwrap();
        let backup = console::backup_of(&log);
        let mut largest = 0;
        let end = std::time::Instant::now() + Duration::from_secs(50);
        while !done.exists() {
            assert!(std::time::Instant::now() < end, "the child did not finish");
            largest = largest.max(file_len(&log)).max(file_len(&backup));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            largest <= FLOOD_LIMIT + 65 * 1024,
            "a file reached {largest} bytes"
        );
        assert!(file_len(&backup) > 0);
        assert!(
            [&log, &backup].iter().any(|p| {
                String::from_utf8_lossy(&std::fs::read(p).unwrap()).contains("the last line")
            }),
            "its last line is gone"
        );
    }

    #[test]
    fn the_output_of_a_failed_start_is_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("serve-console.log");
        assert_eq!(start_output(&log, 0, 5), "");
        std::fs::write(&log, "an old crash\n").unwrap();
        std::fs::write(dir.path().join("server.log"), "a\nb\n").unwrap();
        let mark = file_len(&log);
        // It said nothing there: its own log does.
        assert_eq!(start_output(&log, mark, 1), "b");
        std::fs::write(&log, "an old crash\nPort in use\n").unwrap();
        assert_eq!(start_output(&log, mark, 5), "Port in use");
        // The file was started afresh meanwhile.
        assert_eq!(start_output(&log, 9999, 5), "an old crash\nPort in use");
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
