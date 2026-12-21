//! This server's OCR runs in a worker process of its own (`mokuro-bunko ocr-worker`),
//! never in the server: while a volume is read the worker is a child of the server and
//! the server itself runs no OCR thread and maps no OCR backend; the worker exits when
//! it has had no work for a while and a new one starts for the next volume; turning OCR
//! on this machine off ends it; it never outlives the server; and a worker that dies
//! mid-volume costs that volume, not the server.
//!
//! The worker runs `bunko-processor`'s `FakePipeline` (`MOKURO_TEST_OCR_WORKER`, testing
//! build only): no models, no GPU, and each volume waits for a hold file.

#![cfg(all(feature = "testing", feature = "ocr"))]

mod common;
use common::Env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

/// A child process killed when the test ends, pass or fail.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A volume of `pages` small images.
fn cbz(pages: usize) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut out);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..pages {
            w.start_file(format!("{:03}.jpg", i + 1), opts).unwrap();
            w.write_all(&[i as u8; 64]).unwrap();
        }
        w.finish().unwrap();
    }
    out.into_inner()
}

const PASSWORD: &str = "password123";

/// One server with local OCR on over a made-up library, its worker faked. It binds a
/// port of the system's choosing (read from its log). Dropped, it kills the server and
/// waits for its workers to be gone before its temp dir goes.
struct Server {
    child: Running,
    port: u16,
    log: PathBuf,
    hold: PathBuf,
    series: PathBuf,
    env: Env,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.0.kill();
        let _ = self.child.0.wait();
        // A worker the kernel ends with its server may write for a moment more.
        for pid in self.workers() {
            wait_gone(pid, Duration::from_secs(5));
        }
    }
}

impl Server {
    /// `volumes`: put in the library before the server starts. `idle_ms`: the worker's
    /// idle exit (None: the built-in minute).
    fn start(volumes: &[&str], idle_ms: Option<u64>) -> Server {
        Server::start_with(volumes, idle_ms, |_| {})
    }

    /// [`Server::start`], with `prepare` run on the storage before the server starts.
    fn start_with(
        volumes: &[&str],
        idle_ms: Option<u64>,
        prepare: impl FnOnce(&std::path::Path),
    ) -> Server {
        let env = Env::new();
        env.write_config(
            "server:\n  host: \"127.0.0.1\"\n  port: 0\n\
             update:\n  check: false\n\
             ocr:\n  local_processing: true\n  backend: cpu\n  autobench: false\n  poll_interval: 1\n\
             registration:\n  mode: disabled\n",
        );
        env.cmd()
            .args(["admin", "add-user", "admin", "--role", "admin"])
            .args(["--password", PASSWORD])
            .assert()
            .success();
        let series = env.storage().join("library").join("Series A");
        std::fs::create_dir_all(&series).unwrap();
        for v in volumes {
            std::fs::write(series.join(format!("{v}.cbz")), cbz(2)).unwrap();
        }
        prepare(&env.storage());
        let hold = env.root().join("release-the-volumes");
        let fake = serde_json::json!({"hold_file": hold, "page_delay_ms": 5});
        let log = env.root().join("serve.log");
        let out = std::fs::File::create(&log).unwrap();
        let mut cmd = env.std_cmd();
        cmd.arg("serve")
            .env("MOKURO_OCR_AUTO_INSTALL", "false")
            .env("MOKURO_MODELS_DOWNLOAD", "0")
            .env("MOKURO_TEST_OCR_WORKER", fake.to_string())
            .env("MOKURO_TEST_CORE_PATTERN", "core.%p")
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .stdin(Stdio::null());
        if let Some(ms) = idle_ms {
            cmd.env("MOKURO_TEST_OCR_WORKER_IDLE_MS", ms.to_string());
        }
        #[cfg(target_os = "linux")]
        allow_core_files(&mut cmd);
        let child = Running(cmd.spawn().unwrap());
        let mut s = Server {
            child,
            port: 0,
            log,
            hold,
            series,
            env,
        };
        s.port = s.wait(60, "the server's port", |s| {
            let marker = "Starting mokuro-bunko server on http://127.0.0.1:";
            let log = s.log();
            let at = log.find(marker)? + marker.len();
            let digits: String = log[at..].chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        });
        s
    }

    fn pid(&self) -> u32 {
        self.child.0.id()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Wait (up to `secs`) for `f` to answer, failing with the server's log; at once
    /// when the server has exited.
    fn wait<T>(&mut self, secs: u64, what: &str, mut f: impl FnMut(&Server) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(v) = f(self) {
                return v;
            }
            if let Some(status) = self.child.0.try_wait().unwrap() {
                panic!(
                    "the server exited ({status}) while waiting for {what}\n--- server log\n{}",
                    self.log()
                );
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}\n--- server log\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The pids of the workers started so far, in order (from the server's log).
    fn workers(&self) -> Vec<u32> {
        let marker = "This server's OCR worker started (pid ";
        self.log()
            .match_indices(marker)
            .filter_map(|(i, _)| {
                let rest = &self.log()[i + marker.len()..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .collect()
    }

    /// Wait for a worker that is not one of `seen` to start: its pid.
    fn new_worker(&mut self, secs: u64, seen: &[u32]) -> u32 {
        self.wait(secs, "a new OCR worker", |s| {
            s.workers().into_iter().find(|p| !seen.contains(p))
        })
    }

    /// Add a volume while the server runs (written aside, then renamed in).
    fn add_volume(&self, name: &str) {
        let part = self.env.root().join(format!("{name}.part"));
        std::fs::write(&part, cbz(2)).unwrap();
        std::fs::rename(&part, self.series.join(format!("{name}.cbz"))).unwrap();
    }

    fn sidecar(&self, name: &str) -> PathBuf {
        self.series.join(format!("{name}.mokuro"))
    }

    fn release(&self) {
        std::fs::write(&self.hold, b"go").unwrap();
    }

    fn http(&self, method: &str, path: &str, body: Option<&str>) -> Option<(u16, String)> {
        http(self.port, method, path, body)
    }
}

/// A plain HTTP/1.1 request as the admin: (status, body).
fn http(port: u16, method: &str, path: &str, body: Option<&str>) -> Option<(u16, String)> {
    let mut conn = TcpStream::connect(("127.0.0.1", port)).ok()?;
    conn.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    let body = body.unwrap_or("");
    let auth = base64(format!("admin:{PASSWORD}").as_bytes());
    let kind = if body.is_empty() {
        String::new()
    } else {
        "Content-Type: application/json\r\n".to_string()
    };
    write!(
        conn,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic {auth}\r\n{kind}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut text = String::new();
    conn.read_to_string(&mut text).ok()?;
    let status = text.split(' ').nth(1)?.parse().ok()?;
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_string())?;
    Some((status, body))
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

// --- processes -----------------------------------------------------------------------------

/// The process is running (not gone, not a zombie).
fn alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat_field(&stat, 0).is_some_and(|state| state != "Z" && state != "X"),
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

/// Kill a process outright (SIGKILL, TerminateProcess).
fn kill(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: sends a signal; no memory is involved.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };
        // SAFETY: a handle opened here, closed here.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }
}

/// The `n`-th field of `/proc/<pid>/stat` after `(comm)` (0: the state).
#[cfg(target_os = "linux")]
fn stat_field(stat: &str, n: usize) -> Option<String> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(n).map(str::to_string)
}

#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat_field(&stat, 1)?.parse().ok()
}

/// Start `cmd` with core files allowed, whatever this test run's own limit is.
#[cfg(target_os = "linux")]
fn allow_core_files(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: getrlimit and setrlimit on a local between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            let mut l: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_CORE, &mut l);
            l.rlim_cur = l.rlim_max;
            libc::setrlimit(libc::RLIMIT_CORE, &l);
            Ok(())
        });
    }
}

/// The soft limit on a process's core file, as `/proc/<pid>/limits` shows it.
#[cfg(target_os = "linux")]
fn core_limit(pid: u32) -> String {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = limits
        .lines()
        .find_map(|l| l.strip_prefix("Max core file size"))
        .unwrap();
    line.split_whitespace().next().unwrap().to_string()
}

/// Whether this kernel has transparent huge pages at all.
#[cfg(target_os = "linux")]
fn thp_supported() -> bool {
    std::path::Path::new("/sys/kernel/mm/transparent_hugepage/enabled").exists()
}

/// Whether transparent huge pages may back a process's memory (`THP_enabled` in its
/// status; None on a kernel that does not show it, before 5.0).
#[cfg(target_os = "linux")]
fn thp_enabled(pid: u32) -> Option<bool> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("THP_enabled:"))
        .map(|v| v.trim() == "1")
}

/// The server's OCR threads: the session runners, their volumes and stats, a
/// benchmark's (the scheduler's own `ocr-scheduler` and `ocr-helper` are no OCR).
#[cfg(target_os = "linux")]
fn ocr_threads(pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
    {
        let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        let comm = comm.trim();
        if comm.starts_with("ocr-") && comm != "ocr-scheduler" && comm != "ocr-helper" {
            out.push(comm.to_string());
        }
    }
    out
}

/// What the server maps of an OCR backend (the libtorch pack, the Vulkan pack, anything
/// under the storage's packs).
#[cfg(target_os = "linux")]
fn backend_maps(pid: u32) -> Vec<String> {
    std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .unwrap()
        .lines()
        .filter(|l| {
            l.contains("libbunko_torch")
                || l.contains("libtorch")
                || l.contains("vulkan-")
                || l.contains("/backends/torch-")
        })
        .map(str::to_string)
        .collect()
}

/// A libtorch pack for this release and platform in `<storage>/backends`, as the lookup
/// reads it (nothing in it loads): what a removal takes out, on every system.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn plain_torch_pack(storage: &std::path::Path) -> PathBuf {
    let dir = storage.join("backends").join("torch-cpu-2.13.0");
    let lib = dir.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(lib.join("libbunko_torch.so"), b"not a library").unwrap();
    write_pack_json(&dir);
    dir
}

fn write_pack_json(dir: &std::path::Path) {
    let manifest = serde_json::json!({
        "format": bunko_update::backend::PACK_FORMAT,
        "name": "torch-cpu-2.13.0",
        "variant": "cpu",
        "torch": "2.13.0",
        "target": bunko_update::TARGET,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "abi": 1,
        "library": "lib/libbunko_torch.so",
        "bunko_version": bunko_core::VERSION,
        "lib_dir": "lib",
        "files": [],
    });
    std::fs::write(
        dir.join(bunko_update::backend::PACK_JSON),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let backends = dir.parent().unwrap();
    assert!(
        bunko_update::backend::installed(backends)
            .iter()
            .any(|(p, _)| p == dir),
        "the fake pack reads as installed"
    );
}

/// A libtorch pack for this release and platform in `<storage>/backends` whose CPU half
/// (`libc10.so`, which the loader maps first and never unloads) is a real, empty shared
/// object: a process that opens the pack maps it, though the pack itself does not load.
#[cfg(target_os = "linux")]
fn fake_torch_pack(storage: &std::path::Path) -> PathBuf {
    let dir = storage.join("backends").join("torch-cpu-2.13.0");
    let lib = dir.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let source = dir.join("empty.c");
    std::fs::write(&source, "int bunko_test_pack_marker(void) { return 1; }\n").unwrap();
    let built = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(lib.join("libc10.so"))
        .arg(&source)
        .status()
        .expect("cc runs (the Rust toolchain links with it)");
    assert!(built.success(), "cc could not build the fake libc10.so");
    // Not a library: opening the pack fails right after its CPU half is mapped.
    std::fs::write(lib.join("libbunko_torch.so"), b"not a library").unwrap();
    write_pack_json(&dir);
    dir
}

/// The test's pack: on Linux one whose CPU half maps (so `/proc/<pid>/maps` shows a
/// process that opened it), elsewhere one that only reads as installed.
fn test_pack(storage: &std::path::Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        fake_torch_pack(storage)
    }
    #[cfg(not(target_os = "linux"))]
    {
        plain_torch_pack(storage)
    }
}

fn wait_gone(pid: u32, within: Duration) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !alive(pid)
}

/// A session of the worker opened (its log line, passed on into the server's log).
fn session_opened(s: &Server) -> Option<()> {
    s.log()
        .lines()
        .any(|l| l.contains("bunko_processor::session") && l.contains(": opening "))
        .then_some(())
}

// --- the tests -----------------------------------------------------------------------------

#[test]
fn a_held_volume_runs_in_a_worker_child_not_in_the_server() {
    let mut s = Server::start(&["Vol 1"], None);
    let worker = s.new_worker(60, &[]);
    s.wait(60, "the worker's session", session_opened);
    // Held mid-volume.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!s.sidecar("Vol 1").exists(), "{}", s.log());
    assert!(alive(worker), "the worker {worker} runs\n{}", s.log());
    #[cfg(target_os = "linux")]
    {
        assert_eq!(parent_of(worker), Some(s.pid()), "a child of the server");
        let threads = ocr_threads(s.pid());
        assert!(threads.is_empty(), "OCR threads in the server: {threads:?}");
        let maps = backend_maps(s.pid());
        assert!(maps.is_empty(), "the server maps an OCR backend: {maps:?}");
        // A crash in either leaves no core file beside the library (core_dumps.rs).
        for pid in [s.pid(), worker] {
            assert_eq!(core_limit(pid), "0", "process {pid}");
        }
        // The server turns transparent huge pages off for itself (memory.rs), a setting
        // its children inherit across exec; the worker turns them back on. (A kernel
        // without THP shows both off.)
        if let (true, Some(server)) = (thp_supported(), thp_enabled(s.pid())) {
            assert!(!server, "the server's transparent huge pages are off");
            assert_eq!(
                thp_enabled(worker),
                Some(true),
                "the worker's transparent huge pages are back on"
            );
        }
    }
    // The worker's own lines reach the server's log.
    assert!(
        s.log().contains("mokuro_bunko::cmd::ocr_worker"),
        "{}",
        s.log()
    );
    s.release();
    let sidecar = s.sidecar("Vol 1");
    s.wait(60, "the sidecar", |_| sidecar.exists().then_some(()));
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    assert_eq!(v["volume"], "Vol 1");
    assert_eq!(v["pages"].as_array().unwrap().len(), 2);
}

#[test]
fn an_idle_worker_exits_and_the_next_volume_starts_another() {
    let mut s = Server::start(&[], Some(500));
    // The first worker starts with the server (what this machine can run), then has
    // nothing to do.
    let first = s.new_worker(60, &[]);
    assert!(
        wait_gone(first, Duration::from_secs(5)),
        "the idle worker {first} exits\n{}",
        s.log()
    );
    s.wait(10, "the idle exit's line", |s| {
        s.log()
            .contains("This server's OCR worker stopped: idle")
            .then_some(())
    });
    s.release();
    s.add_volume("Vol 2");
    let second = s.new_worker(60, &[first]);
    assert_ne!(first, second);
    let sidecar = s.sidecar("Vol 2");
    s.wait(60, "the sidecar", |_| sidecar.exists().then_some(()));
}

#[test]
fn turning_ocr_on_this_machine_off_ends_the_worker() {
    let mut s = Server::start(&[], None);
    let worker = s.new_worker(60, &[]);
    s.wait(60, "the server to answer", |s| {
        s.http("GET", "/api/health", None)
            .filter(|(c, _)| *c == 200)
    });
    let (code, body) = s
        .http(
            "PUT",
            "/_admin/api/machine/ocr",
            Some(r#"{"local_processing": false}"#),
        )
        .expect("an answer");
    assert_eq!(code, 200, "{body}");
    assert!(
        wait_gone(worker, Duration::from_secs(15)),
        "the worker {worker} ends\n{}",
        s.log()
    );
    // And no new one starts.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(s.workers(), vec![worker], "{}", s.log());
}

#[test]
fn the_worker_never_outlives_the_server() {
    let mut s = Server::start(&["Vol 1"], None);
    let worker = s.new_worker(60, &[]);
    s.wait(60, "the worker's session", session_opened);
    // SIGKILL (TerminateProcess on Windows): nothing of the server runs to stop it.
    s.child.0.kill().unwrap();
    s.child.0.wait().unwrap();
    assert!(
        wait_gone(worker, Duration::from_secs(5)),
        "the worker {worker} outlived its server\n{}",
        s.log()
    );
}

#[test]
fn a_worker_killed_mid_volume_is_a_crash_and_the_server_goes_on() {
    let mut s = Server::start(&["Vol 1"], None);
    let worker = s.new_worker(60, &[]);
    s.wait(60, "the worker's session", session_opened);
    std::thread::sleep(Duration::from_millis(500));
    kill(worker);
    s.wait(15, "the crash line", |s| {
        s.log()
            .contains("This server's OCR worker stopped unexpectedly")
            .then_some(())
    });
    assert!(alive(s.pid()), "the server runs on\n{}", s.log());
    let (code, _) = s.http("GET", "/api/health", None).expect("an answer");
    assert_eq!(code, 200);
    // The next volume gets a new worker and completes.
    s.release();
    s.add_volume("Vol 2");
    let next = s.new_worker(60, &[worker]);
    assert_ne!(next, worker);
    let sidecar = s.sidecar("Vol 2");
    s.wait(90, "the next volume's sidecar", |_| {
        sidecar.exists().then_some(())
    });
}

/// The admin panel's This server overview opens no OCR backend in the server, whether
/// this server's OCR worker runs or not (it used to open the libtorch and Vulkan packs
/// on every request while OCR on this machine was on). What only an open backend knows
/// (what the recognizers run on) comes from the worker's last start (`as_of`), and the
/// pack it opened is in use only while it runs. (The fake worker reports the pack as
/// opened, and the recognizers on a "Fake CPU".)
#[test]
fn the_admin_overview_opens_no_backend_in_the_server() {
    let mut s = Server::start_with(&["Vol 1"], Some(500), |storage| {
        test_pack(storage);
    });
    s.new_worker(60, &[]);
    s.wait(60, "the worker's session", session_opened);
    // The first worker may have left when idle before the volume was claimed: the one
    // holding it is the last one started.
    let worker = *s.workers().last().unwrap();
    assert!(alive(worker), "{}", s.log());
    let overview = |s: &mut Server| -> serde_json::Value {
        let (code, body) = s.wait(30, "the overview", |s| {
            s.http("GET", "/_admin/api/machine", None)
        });
        assert_eq!(code, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };

    let recognizer = |v: &serde_json::Value| -> serde_json::Value {
        v["models"]["engines"]
            .as_array()
            .unwrap_or_else(|| panic!("no engines: {v:#}"))
            .iter()
            .find(|e| e["engine"] == "hayai-nova")
            .cloned()
            .unwrap_or_else(|| panic!("no hayai-nova: {v:#}"))
    };

    // A worker runs (it holds the volume).
    let running = overview(&mut s);
    assert!(running["as_of"].is_number(), "{running:#}");
    assert_eq!(running["worker_running"], true, "{running:#}");
    let hayai = recognizer(&running);
    assert_eq!(hayai["used"], true, "{hayai:#}");
    assert_eq!(hayai["packages"][0]["label"], "Fake CPU", "{hayai:#}");
    assert_eq!(
        running["backend"]["loaded"]["name"], "torch-cpu-2.13.0",
        "{running:#}"
    );
    let packs = running["packs"].as_array().unwrap();
    assert_eq!(packs.len(), 1, "{running:#}");
    assert_eq!(packs[0]["in_use"], true, "{running:#}");
    #[cfg(target_os = "linux")]
    {
        let maps = backend_maps(s.pid());
        assert!(
            maps.is_empty(),
            "the overview opened a pack in the server: {maps:?}"
        );
    }

    // No worker runs.
    s.release();
    let sidecar = s.sidecar("Vol 1");
    s.wait(60, "the sidecar", |_| sidecar.exists().then_some(()));
    assert!(
        wait_gone(worker, Duration::from_secs(10)),
        "the idle worker {worker} exits\n{}",
        s.log()
    );
    // The server sees the exit once it has reaped the process (a moment after).
    let idle = s.wait(10, "the overview without a worker", |s| {
        let (code, body) = s.http("GET", "/_admin/api/machine", None)?;
        let v: serde_json::Value = serde_json::from_str(&body).ok()?;
        (code == 200 && v["worker_running"] == false).then_some(v)
    });
    assert!(idle["as_of"].is_number(), "{idle:#}");
    assert!(idle["backend"]["loaded"].is_null(), "{idle:#}");
    assert_eq!(recognizer(&idle)["packages"][0]["label"], "Fake CPU");
    assert_eq!(idle["packs"][0]["in_use"], false, "{idle:#}");
    #[cfg(target_os = "linux")]
    {
        let maps = backend_maps(s.pid());
        assert!(
            maps.is_empty(),
            "the overview opened a pack in the server: {maps:?}"
        );
    }
    assert_eq!(
        s.workers().last(),
        Some(&worker),
        "the overview woke no worker"
    );
}

/// Removing the OCR backend while this server's worker reads a volume: OCR on this
/// machine is turned off first, the volume goes back to the queue, the worker is gone
/// before anything is deleted, and then the pack goes at once (no removal put off to
/// the next start, on any system).
#[test]
fn removing_the_backend_ends_the_worker_first_then_removes_the_pack() {
    let mut s = Server::start_with(&["Vol 1"], None, |storage| {
        test_pack(storage);
    });
    s.new_worker(60, &[]);
    s.wait(60, "the worker's session", session_opened);
    let worker = *s.workers().last().unwrap();
    assert!(alive(worker), "{}", s.log());
    let (code, body) = s
        .http("POST", "/_admin/api/machine/remove", Some("{}"))
        .expect("an answer");
    assert_eq!(code, 200, "{body}\n{}", s.log());
    assert!(
        !alive(worker),
        "the worker {worker} is gone once the removal answers"
    );
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["local_turned_off"], true, "{v:#}");
    assert_eq!(v["returned"], 1, "{v:#}");
    assert!(v.get("deferred").is_none(), "{v:#}");
    assert_eq!(
        v["removed"],
        serde_json::json!(["torch-cpu-2.13.0"]),
        "{v:#}"
    );
    assert!(
        bunko_update::backend::installed(&s.env.storage().join("backends")).is_empty(),
        "the pack is gone"
    );
    assert!(
        !s.env.storage().join("backends/torch-cpu-2.13.0").exists(),
        "nothing of it is left"
    );
    // OCR on this machine stays off: no worker starts again.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(s.workers().last(), Some(&worker), "{}", s.log());
}

/// The server stopped gracefully (SIGTERM, as a service manager or `docker stop` stops
/// it) while its worker reads a volume: the worker is told to leave and is gone, the
/// server exits cleanly, and nothing of either is left running.
#[cfg(unix)]
#[test]
fn a_graceful_stop_ends_the_worker_and_the_server_cleanly() {
    let mut s = Server::start(&["Vol 1"], None);
    s.new_worker(60, &[]);
    s.wait(60, "the worker's session", session_opened);
    let worker = *s.workers().last().unwrap();
    assert!(alive(worker), "{}", s.log());
    // SAFETY: sends a signal; no memory is involved.
    unsafe {
        libc::kill(s.pid() as libc::pid_t, libc::SIGTERM);
    }
    let end = Instant::now() + Duration::from_secs(40);
    let status = loop {
        if let Some(status) = s.child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < end,
            "the server did not stop within 40 s\n{}",
            s.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        status.success(),
        "the server exited with {status}\n{}",
        s.log()
    );
    assert!(
        wait_gone(worker, Duration::from_secs(5)),
        "the worker {worker} outlived the graceful stop\n{}",
        s.log()
    );
    for pid in s.workers() {
        assert!(!alive(pid), "worker {pid} still runs\n{}", s.log());
    }
    // It was told to leave, not killed for its silence.
    assert!(!s.log().contains("stopped unexpectedly"), "{}", s.log());
}

/// Only a mark from `serve` turns huge pages back on: a worker started with them off by
/// some other parent (a wrapper, a service unit) keeps them off.
#[cfg(target_os = "linux")]
#[test]
fn huge_pages_come_back_only_in_a_child_of_serve() {
    use std::os::unix::process::CommandExt;
    if !thp_supported() {
        return;
    }
    for marked in [false, true] {
        let env = Env::new();
        let mut cmd = env.std_cmd();
        cmd.args(["ocr-worker", "--fake", "{}", "--results"])
            .arg(env.root().join("results"))
            .env_remove("MOKURO_THP_OFF_BY_SERVE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if marked {
            cmd.env("MOKURO_THP_OFF_BY_SERVE", "1");
        }
        // SAFETY: prctl is async-signal-safe and touches no memory of ours; nothing else
        // runs between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
                Ok(())
            });
        }
        let worker = Running(cmd.spawn().unwrap());
        let pid = worker.0.id();
        // Past `main` once its runtime has started threads.
        let end = Instant::now() + Duration::from_secs(30);
        while threads_of(pid) < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(threads_of(pid) >= 2, "the worker {pid} started");
        assert_eq!(
            thp_enabled(pid),
            Some(marked),
            "huge pages {} with the mark {marked}",
            if marked { "back on" } else { "still off" }
        );
    }
}

#[cfg(target_os = "linux")]
fn threads_of(pid: u32) -> usize {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}
