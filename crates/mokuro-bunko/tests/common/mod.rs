//! Shared harness: every test gets its own HOME / XDG dirs / config path in a temp dir and
//! a cleared environment, so nothing of the developer's machine leaks in or out.

#![allow(dead_code)]

use assert_cmd::Command;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub struct Env {
    pub dir: tempfile::TempDir,
}

impl Env {
    pub fn new() -> Env {
        Env {
            dir: tempfile::tempdir().expect("tempdir"),
        }
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The config file every command uses (via `MOKURO_CONFIG`).
    pub fn config_path(&self) -> PathBuf {
        self.root().join("config.yaml")
    }

    /// The storage dir the tests point `storage.base_path` at.
    pub fn storage(&self) -> PathBuf {
        self.root().join("storage")
    }

    /// `XDG_DATA_HOME/mokuro-bunko`, on Windows `%LOCALAPPDATA%\mokuro-bunko` (default
    /// storage and auto-cert dir).
    pub fn data_dir(&self) -> PathBuf {
        self.root().join("data").join("mokuro-bunko")
    }

    pub fn cmd(&self) -> Command {
        Command::from_std(self.std_cmd())
    }

    /// The same, as a `std::process::Command` (for a process the test starts and stops).
    pub fn std_cmd(&self) -> std::process::Command {
        let mut c = std::process::Command::new(assert_cmd::cargo::cargo_bin("mokuro-bunko"));
        c.env_clear()
            .env("HOME", self.root())
            .env("XDG_CONFIG_HOME", self.root().join("xdg-config"))
            .env("XDG_DATA_HOME", self.root().join("data"))
            .env("MOKURO_CONFIG", self.config_path())
            .env("NO_COLOR", "1")
            // No test process may update itself (or look for an update to install): it
            // counts as a package-managed install, which never self-updates whatever
            // the config says. A test about install kinds sets its own value later.
            .env("MOKURO_INSTALL_KIND", "test-harness")
            .current_dir(self.root());
        if cfg!(windows) {
            // Windows' counterparts of HOME and XDG_DATA_HOME, and SYSTEMROOT, without
            // which Winsock and other system DLLs fail to initialise.
            c.env("USERPROFILE", self.root())
                .env("LOCALAPPDATA", self.root().join("data"));
            if let Some(root) = std::env::var_os("SYSTEMROOT") {
                c.env("SYSTEMROOT", root);
            }
        }
        c
    }

    /// Write a config file with storage under the temp dir plus `extra` YAML.
    pub fn write_config(&self, extra: &str) {
        let text = format!(
            "storage:\n  base_path: {}\n{extra}",
            self.storage().display()
        );
        std::fs::write(self.config_path(), text).expect("write config");
    }

    pub fn config_yaml(&self) -> serde_json::Value {
        let text = std::fs::read_to_string(self.config_path()).expect("read config");
        serde_yaml_ng::from_str(&text).expect("yaml")
    }
}

/// A process the test started, its stdout and stderr in `log`: killed when the test
/// ends, pass or fail, and its log printed when the test failed.
pub struct Running {
    pub child: std::process::Child,
    pub log: PathBuf,
}

impl Running {
    pub fn spawn(mut cmd: std::process::Command, log: PathBuf) -> Running {
        let out = std::fs::File::create(&log).expect("create the log");
        let child = cmd
            .stdout(out.try_clone().expect("the log"))
            .stderr(out)
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn");
        Running { child, log }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("--- {}\n{}", self.log.display(), self.log());
        }
    }
}

/// How long [`serve`] waits for a server to answer: well inside nextest's 60 s, so a
/// start that fails says so (with the log) before the runner cuts the test off.
pub const SERVE_START: Duration = Duration::from_secs(30);

/// Start `serve` (`cmd`, with `server.port: 0` and `server.host: 127.0.0.1` in its
/// config), its console in `log`, and wait until it answers `/api/health` on the port
/// it bound, read from its log. Port 0 because a port picked by the test and released
/// before the server binds it can be taken in between (another test's listener, or an
/// outgoing connection's source port): the server then exits with "Address already in
/// use". Fails at once, with the log, when the server exits.
pub fn serve(cmd: std::process::Command, log: PathBuf) -> (Running, u16) {
    wait_until_it_serves(Running::spawn(cmd, log))
}

/// [`serve`] for a process that is started already; its port is in [`Running::log`].
pub fn wait_until_it_serves(mut server: Running) -> (Running, u16) {
    let end = Instant::now() + SERVE_START;
    let mut port = None;
    loop {
        if let Some(status) = server.child.try_wait().expect("try_wait") {
            panic!("serve exited ({status}) before it answered");
        }
        port = port.or_else(|| bound_port(&server.log()));
        if let Some(p) = port
            && health(p)
        {
            return (server, p);
        }
        assert!(
            Instant::now() < end,
            "serve did not answer /api/health within {SERVE_START:?} (bound port: {port:?})"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The port in serve's "Starting mokuro-bunko server on http://127.0.0.1:<port>".
pub fn bound_port(log: &str) -> Option<u16> {
    let marker = "Starting mokuro-bunko server on http://127.0.0.1:";
    let at = log.find(marker)? + marker.len();
    let digits: String = log[at..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// `GET /api/health` answers 200.
fn health(port: u16) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.write_all(b"GET /api/health HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n");
    let mut answer = String::new();
    let _ = s.read_to_string(&mut answer);
    answer.starts_with("HTTP/1.1 200") || answer.starts_with("HTTP/1.0 200")
}

pub fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The process is running (not gone, not a zombie).
pub fn alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat[stat.rfind(')').map_or(0, |i| i + 1)..]
                .split_whitespace()
                .next()
                .is_some_and(|state| state != "Z" && state != "X"),
            Err(_) => false,
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: a handle opened here, closed here; the exit code is written into a
        // local.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }
}

/// Whether `pid` is gone within `within`.
pub fn wait_gone(pid: u32, within: Duration) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !alive(pid)
}
