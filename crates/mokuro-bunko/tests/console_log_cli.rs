//! The console of `serve` when it is a file its starter names (`MOKURO_CONSOLE_LOG`, as
//! the tray and the setup pages do), and when it is only "not a terminal" (Docker,
//! systemd).

mod common;
use common::Env;
use std::path::Path;
use std::time::{Duration, Instant};

const STARTED: &str = "Starting mokuro-bunko server on";

fn env() -> Env {
    let env = Env::new();
    env.write_config(&format!(
        "server:\n  host: {}\n  port: 0\nocr:\n  local_processing: false\nupdate:\n  check: false\n  auto: false\n",
        std::net::Ipv4Addr::LOCALHOST
    ));
    env
}

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let end = Instant::now() + common::SERVE_START;
    while !cond() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
}

/// Started into a file, for each of what its file log can be: that file gets warnings
/// only (it was a second copy of the whole log), or everything while there is no other.
/// The server never moves nor cuts it, whatever its length.
#[test]
fn a_named_console_file_gets_what_the_log_does_not_have() {
    for log_works in [true, false] {
        let env = env();
        let console = env.root().join("serve-console.log");
        let before = vec![b'\n'; 5 * 1024 * 1024];
        std::fs::write(&console, &before).unwrap();
        let log = env.storage().join("logs/server.log");
        if !log_works {
            std::fs::create_dir_all(&log).unwrap();
        }
        let out = std::fs::OpenOptions::new()
            .append(true)
            .open(&console)
            .unwrap();
        let mut cmd = env.std_cmd();
        cmd.arg("serve")
            .env("MOKURO_CONSOLE_LOG", &console)
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .stdin(std::process::Stdio::null());
        let (its_log, other) = if log_works {
            (log, &console)
        } else {
            (console.clone(), &log)
        };
        let server = common::Running {
            child: cmd.spawn().unwrap(),
            log: its_log,
        };
        wait_for("the server did not start", || {
            server.log().contains(STARTED)
        });
        assert!(server.log().contains(" INFO "));
        let other = read(other);
        assert!(!other.contains(" INFO "), "{other}");
        assert!(read(&console).as_bytes().starts_with(&before));
        assert!(!env.root().join("serve-console.log.1").exists());
    }
}

/// Not a terminal, but nobody named a file: the whole log, as `docker logs` and the
/// journal show it.
#[test]
fn an_unnamed_console_keeps_the_whole_log() {
    let env = env();
    let mut cmd = env.std_cmd();
    cmd.arg("serve");
    let server = common::Running::spawn(cmd, env.root().join("console.log"));
    wait_for("no start line", || server.log().contains(STARTED));
    assert!(server.log().contains(" INFO "));
}
