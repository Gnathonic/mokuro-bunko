//! `processor serve` runs its OCR in a worker process of its own (`mokuro-bunko
//! ocr-worker`), as a server does: the processor itself runs no OCR thread, a worker
//! that has had its share is replaced between two volumes on the same connection,
//! and one that dies mid-volume costs a reconnect, not the volume.
//!
//! The worker runs `bunko-processor`'s `FakePipeline` (`MOKURO_TEST_OCR_WORKER`, testing
//! build only): no models, no GPU.

#![cfg(all(feature = "testing", feature = "ocr"))]

mod common;
use common::{Env, Running, wait_gone};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PASSWORD: &str = "password123";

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

/// A library server that reads nothing itself, and a `processor serve` working for it.
struct Rig {
    // Dropped in this order: the processor (its workers go with it) before the server.
    processor: Running,
    server: Running,
    series: PathBuf,
    hold: PathBuf,
    /// Last: the folder both run in.
    _env: Env,
}

impl Rig {
    /// `volumes` in the library from the start; `set` on the processor's environment.
    fn start(volumes: &[&str], set: &[(&str, &str)]) -> Rig {
        Rig::start_with(volumes, set, PASSWORD)
    }

    /// [`Self::start`], with `password` in the processor's configuration file.
    fn start_with(volumes: &[&str], set: &[(&str, &str)], password: &str) -> Rig {
        let env = Env::new();
        env.write_config(
            "server:\n  host: \"127.0.0.1\"\n  port: 0\n\
             update:\n  check: false\n\
             ocr:\n  local_processing: false\n  autobench: false\n  poll_interval: 1\n\
             registration:\n  mode: disabled\n",
        );
        for (name, role) in [("admin", "admin"), ("tower", "processor")] {
            env.cmd()
                .args(["admin", "add-user", name, "--role", role])
                .args(["--password", PASSWORD])
                .assert()
                .success();
        }
        let series = env.storage().join("library").join("Series A");
        std::fs::create_dir_all(&series).unwrap();
        for v in volumes {
            std::fs::write(series.join(format!("{v}.cbz")), cbz(2)).unwrap();
        }
        let mut cmd = env.std_cmd();
        cmd.arg("serve").env("MOKURO_CONTROL", "off");
        let (server, port) = common::serve(cmd, env.root().join("serve.log"));
        let config = env.root().join("processor.yaml");
        let storage = env.root().join("processor");
        std::fs::write(
            &config,
            format!(
                "library:\n  url: http://127.0.0.1:{port}\n  username: tower\n  password: {password}\n\
                 processor:\n  name: tower\n  storage: {}\n  auto_update: false\n",
                storage.display()
            ),
        )
        .unwrap();
        let hold = env.root().join("release-the-volumes");
        let fake = serde_json::json!({"hold_file": hold, "page_delay_ms": 5});
        let mut cmd = env.std_cmd();
        cmd.args(["processor", "serve", "--config"])
            .arg(&config)
            .env("MOKURO_CONTROL", "off")
            .env("MOKURO_OCR_AUTO_INSTALL", "false")
            .env("MOKURO_MODELS_DOWNLOAD", "0")
            .env("MOKURO_TEST_OCR_WORKER", fake.to_string())
            .envs(set.iter().copied());
        let processor = Running::spawn(cmd, env.root().join("processor.log"));
        Rig {
            processor,
            server,
            series,
            hold,
            _env: env,
        }
    }

    /// Wait for `f` to answer (well inside nextest's 60 s; `Running` prints the logs
    /// when this fails).
    fn wait<T>(&mut self, what: &str, mut f: impl FnMut(&Rig) -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(v) = f(self) {
                return v;
            }
            let exited = [&mut self.server, &mut self.processor]
                .into_iter()
                .find_map(|c| c.child.try_wait().unwrap());
            assert!(
                exited.is_none() && start.elapsed() < Duration::from_secs(40),
                "no {what} ({exited:?} after {:?})",
                start.elapsed()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The pids of the workers started so far, in order (from the processor's log).
    fn workers(&self) -> Vec<u32> {
        let marker = "This processor's OCR worker started (pid ";
        let log = self.processor.log();
        log.match_indices(marker)
            .filter_map(|(i, _)| {
                let rest = &log[i + marker.len()..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .collect()
    }

    fn sidecars(&self) -> usize {
        std::fs::read_dir(&self.series)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "mokuro"))
            .count()
    }

    fn release(&self) {
        std::fs::write(&self.hold, b"go").unwrap();
    }

    /// Times the processor's log says `what`.
    fn said(&self, what: &str) -> usize {
        self.processor.log().matches(what).count()
    }
}

#[test]
fn a_processor_reads_in_workers_replaced_between_volumes() {
    let volumes = ["Vol 1", "Vol 2", "Vol 3", "Vol 4"];
    // Past one session each: every worker is replaced after the volume it has.
    let mut rig = Rig::start(&volumes, &[("MOKURO_TEST_OCR_WORKER_SESSIONS", "1")]);
    let worker = rig.wait("volume held in a worker", |r| {
        r.processor
            .log()
            .contains(": opening ")
            .then(|| r.workers().last().copied())
            .flatten()
    });
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{worker}/stat")).unwrap();
        let parent = stat[stat.rfind(')').unwrap() + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        assert_eq!(parent, Some(rig.processor.child.id()));
        // The account is on no command line.
        let command = std::fs::read(format!("/proc/{worker}/cmdline")).unwrap();
        assert!(!String::from_utf8_lossy(&command).contains(PASSWORD));
        let threads: Vec<String> =
            std::fs::read_dir(format!("/proc/{}/task", rig.processor.child.id()))
                .unwrap()
                .flatten()
                .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
                .filter(|name| name.starts_with("ocr-"))
                .collect();
        assert!(threads.is_empty(), "OCR in the processor: {threads:?}");
    }
    let _ = worker;
    rig.release();
    rig.wait("sidecar of every volume", |r| {
        (r.sidecars() == volumes.len()).then_some(())
    });
    assert!(rig.workers().len() >= 2, "{:?}", rig.workers());
    // The library saw one processor that stayed, and each volume once.
    assert_eq!(rig.said("Connected to "), 1);
    assert_eq!(rig.said("Disconnected ("), 0);
    for v in volumes {
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(rig.series.join(format!("{v}.mokuro"))).unwrap())
                .unwrap();
        assert_eq!(v["pages"].as_array().unwrap().len(), 2);
    }
    assert!(!rig.processor.log().contains(PASSWORD));
}

/// The password may come in the processor's environment. The worker gets it over its
/// input: not in an environment of its own, which others may read and which whatever it
/// starts inherits. Nor any other secret this program takes there.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_inherits_no_secret_of_the_processors_environment() {
    let secrets = [
        ("MOKURO_PROCESSOR_PASSWORD", PASSWORD),
        ("MOKURO_ADMIN_PASSWORD", "a-secret-1"),
        ("MOKURO_SECRETS_KEY", "a-secret-2"),
        ("MOKURO_DYNDNS_TOKEN", "a-secret-3"),
    ];
    // (The password in the file is wrong: it is the environment's that logs in.)
    let mut rig = Rig::start_with(&["Vol 1"], &secrets, "not-the-password");
    let worker = rig.wait("volume held in a worker", |r| {
        r.processor
            .log()
            .contains(": opening ")
            .then(|| r.workers().last().copied())
            .flatten()
    });
    let environment = |pid: u32| {
        String::from_utf8_lossy(&std::fs::read(format!("/proc/{pid}/environ")).unwrap())
            .into_owned()
    };
    let (processor, worker) = (environment(rig.processor.child.id()), environment(worker));
    assert!(processor.contains(PASSWORD));
    assert!(
        worker.contains("MOKURO_CONTROL=off"),
        "the rest is inherited"
    );
    for (name, value) in secrets {
        assert!(!worker.contains(name) && !worker.contains(value), "{name}");
    }
    rig.release();
    rig.wait("sidecar", |r| (r.sidecars() == 1).then_some(()));
}

#[test]
fn a_processor_whose_worker_dies_comes_back_and_reads_the_volume() {
    let mut rig = Rig::start(&["Vol 1"], &[]);
    let worker = rig.wait("volume held in a worker", |r| {
        r.processor
            .log()
            .contains(": opening ")
            .then(|| r.workers().last().copied())
            .flatten()
    });
    end(worker);
    rig.wait("reconnect", |r| {
        (r.said("Connected to ") >= 2 && r.workers().len() >= 2).then_some(())
    });
    rig.release();
    rig.wait("sidecar", |r| (r.sidecars() == 1).then_some(()));
}

/// A processor killed outright (nothing of it runs to stop its worker) leaves no worker
/// behind, as a server does not.
#[test]
fn the_worker_never_outlives_the_processor() {
    let mut rig = Rig::start(&["Vol 1"], &[]);
    let worker = rig.wait("volume held in a worker", |r| {
        r.processor
            .log()
            .contains(": opening ")
            .then(|| r.workers().last().copied())
            .flatten()
    });
    // SIGKILL (TerminateProcess on Windows).
    rig.processor.child.kill().unwrap();
    rig.processor.child.wait().unwrap();
    assert!(
        wait_gone(worker, Duration::from_secs(5)),
        "the worker {worker} outlived its processor\n{}",
        rig.processor.log()
    );
}

/// End a worker of the test's own, outright.
fn end(pid: u32) {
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
