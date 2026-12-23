//! The GPU runtimes' settings are in the environment from the start of a process that runs
//! OCR, before a backend pack's library starts, whenever that is; the user's own values
//! stay; a process kept to the CPU sets none. A pack that notes what it sees stands in for
//! a real one. (Linux, where nothing else may set them: `gpu_env.rs`, whose own test needs
//! no pack. On a CPU that runs no pack these have nothing to see.)
#![cfg(all(feature = "ocr", target_os = "linux"))]

mod common;
mod support_ocr;

use common::{Env, Running};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VARS: [&str; 4] = [
    "MIOPEN_FIND_MODE",
    "GPU_PINNED_MIN_XFER_SIZE",
    "ROCPROFILER_REGISTER_ENABLED",
    "TORCH_CUDNN_V8_API_LRU_CACHE_LIMIT",
];
const DEFAULTS: [&str; 4] = ["FAST", "1000000", "0", "2000"];

const NONE: [&str; 4] = ["-"; 4];

/// Whether a pack can be opened here at all.
fn packs_run_here() -> bool {
    let runs = bunko_ocr::models::cpu_runs_packs();
    if !runs {
        eprintln!("skipping: no pack is opened on this CPU");
    }
    runs
}

/// What the pack noted: at its start and at a `bt_devices`, always the same values. A pack
/// kept to the CPU sees none of the defaults, and any other sees them all.
fn noted(out: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(out).ok()?;
    let mut calls = text.lines().map(|l| l.split_once('\t').unwrap());
    let (first, seen) = calls.next()?;
    let cpu_only = first == "init-cpu";
    assert!(cpu_only || first == "init", "{text}");
    let (second, _) = calls.next()?;
    assert_eq!(second, "devices", "{text}");
    for line in text.lines() {
        assert!(line.ends_with(seen), "it changed: {text}");
    }
    let seen: Vec<String> = seen.split('\t').map(str::to_string).collect();
    assert_eq!(cpu_only, seen == NONE, "{text}");
    Some(seen)
}

/// The settings a pack sees in an OCR worker with the backend `backend` and `own` in its
/// environment.
fn in_a_worker(backend: &str, own: &[(&str, &str)]) -> Option<Vec<String>> {
    let env = Env::new();
    let settings = serde_json::json!({"storage": env.storage(), "backend": backend, "jobs": 1});
    let results = env.root().join("results").display().to_string();
    let args = ["ocr-worker", "--results", &results, "--settings"];
    in_a_command(&env, &[&args[..], &[&settings.to_string()]].concat(), own)
}

/// The settings a pack sees in the command `args`.
fn in_a_command(env: &Env, args: &[&str], own: &[(&str, &str)]) -> Option<Vec<String>> {
    if !packs_run_here() {
        return None;
    }
    let (pack, out) = (env.root().join("pack"), env.root().join("noted"));
    std::fs::create_dir_all(&pack).unwrap();
    if !support_ocr::fake_pack_noting_env(&pack, &VARS) {
        return None;
    }
    let run = env
        .std_cmd()
        .args(args)
        .env("MOKURO_TORCH_PACK", &pack)
        .env("MOKURO_MODELS_DOWNLOAD", "0")
        .env("FIXTURE_ENV_OUT", &out)
        .envs(own.iter().copied())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let seen = noted(&out);
    Some(seen.unwrap_or_else(|| panic!("the pack never opened:\n{}", common::stderr(&run))))
}

#[test]
fn a_worker_sets_what_the_user_did_not() {
    let Some(seen) = in_a_worker("auto", &[]) else {
        return;
    };
    assert_eq!(seen, DEFAULTS);
    // An empty value is no value.
    let own = [
        ("MIOPEN_FIND_MODE", "NORMAL"),
        ("GPU_PINNED_MIN_XFER_SIZE", ""),
        ("ROCPROFILER_REGISTER_ENABLED", "1"),
        ("TORCH_CUDNN_V8_API_LRU_CACHE_LIMIT", "77"),
    ];
    let seen = in_a_worker("auto", &own).unwrap();
    assert_eq!(seen, ["NORMAL", "1000000", "1", "77"]);
}

#[test]
fn a_worker_kept_to_the_cpu_sets_nothing() {
    if let Some(seen) = in_a_worker("cpu", &[]) {
        assert_eq!(seen, NONE);
    }
}

/// A processor's worker is given no backend: it and its start go by the environment.
#[test]
fn a_worker_without_a_backend_goes_by_the_environment() {
    if let Some(seen) = in_a_worker("", &[("MOKURO_OCR_BACKEND", "cpu")]) {
        assert_eq!(seen, NONE);
        assert_eq!(in_a_worker("", &[]).unwrap(), DEFAULTS);
    }
}

/// The tools for a processor go by its preference, not by the library's beside it.
#[test]
fn a_processors_tools_go_by_its_own_preference() {
    let env = Env::new();
    env.write_config("ocr:\n  backend: cpu\n");
    let list = ["models", "list", "--processor"];
    let Some(seen) = in_a_command(&env, &list, &[]) else {
        return;
    };
    assert_eq!(seen, DEFAULTS);
    let env = Env::new();
    env.write_config("ocr:\n  backend: auto\n");
    let own = [("MOKURO_OCR_BACKEND", "cpu")];
    let seen = in_a_command(&env, &["doctor", "--processor"], &own);
    assert_eq!(seen.unwrap(), NONE);
}

/// `processor serve` can open its pack long after its start, with its threads running:
/// here the pack comes while an installation runs, and is opened when the processor
/// registers again after that.
#[test]
fn a_processor_has_them_when_its_pack_comes_later() {
    if !packs_run_here() {
        return;
    }
    let env = Env::new();
    env.write_config(
        "server:\n  host: 127.0.0.1\n  port: 0\nupdate:\n  check: false\nocr:\n  local_processing: false\n",
    );
    for (name, role) in [("admin", "admin"), ("gpu", "processor")] {
        env.cmd()
            .args(["admin", "add-user", name, "--role", role])
            .args(["--password", "proc-pass-123"])
            .assert()
            .success();
    }
    let mut cmd = env.std_cmd();
    cmd.arg("serve").env("MOKURO_CONTROL", "off");
    let (_library, port) = common::serve(cmd, env.root().join("serve.log"));
    let link = Link::to(port);
    // The release the installation asks: it has no answer yet.
    let release = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = env.root().join("processor.yaml");
    let yaml = format!(
        "library:\n  url: http://127.0.0.1:{}\n  username: gpu\n  password: proc-pass-123\nprocessor:\n  name: p\n  storage: {}\n",
        link.port,
        env.root().join("processor").display()
    );
    std::fs::write(&config, yaml).unwrap();
    let (pack, out) = (env.root().join("pack"), env.root().join("noted"));
    std::fs::create_dir_all(&pack).unwrap();
    let mut cmd = env.std_cmd();
    cmd.args(["processor", "serve", "--config"])
        .arg(&config)
        .env("MOKURO_OCR_AUTO_INSTALL", "true")
        .env(
            "MOKURO_BACKEND_MANIFEST",
            format!("http://{}/release.json", release.local_addr().unwrap()),
        )
        .env("MOKURO_MODELS_DOWNLOAD", "0")
        .env("MOKURO_CONTROL", "off")
        .env("MOKURO_TORCH_PACK", &pack)
        .env("FIXTURE_ENV_OUT", &out);
    let processor = Running::spawn(cmd, env.root().join("processor.log"));
    let wait_for = |what: &str| {
        let end = Instant::now() + Duration::from_secs(30);
        while !processor.log().contains(what) {
            assert!(Instant::now() < end, "no {what:?}\n{}", processor.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for("backend pack not usable");
    wait_for("Connected to");
    assert_eq!(noted(&out), None);
    if !support_ocr::fake_pack_noting_env(&pack, &VARS) {
        return;
    }
    // Refused: a failure the installation does not try again at once.
    std::thread::spawn(move || {
        for mut c in release.incoming().map_while(Result::ok) {
            let _ = c.read(&mut [0; 4096]);
            let _ = c.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    wait_for("OCR install failed");
    link.cut();
    wait_for("libtorch backend rocm7.1");
    assert_eq!(noted(&out).unwrap(), DEFAULTS);
}

/// The processor's way to its library, which the test can cut.
struct Link {
    port: u16,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl Link {
    fn to(server: u16) -> Link {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let open: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let kept = open.clone();
        std::thread::spawn(move || {
            for a in listener.incoming().map_while(Result::ok) {
                let b = TcpStream::connect(("127.0.0.1", server)).unwrap();
                kept.lock().unwrap().push(a.try_clone().unwrap());
                for (mut from, mut to) in [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)]
                {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Link { port, open }
    }

    fn cut(&self) {
        for c in self.open.lock().unwrap().drain(..) {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}
