//! `serve` on a full disk: a real process whose 4 KB writes (the start's write test) fail
//! with "No space left on device", while an empty file can still be made, as on ext4.
//! Linux only: the error comes from a seccomp filter, which needs no rights and no mount.

#![cfg(target_os = "linux")]

mod common;
use common::Env;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;

/// Every `write` of exactly 4096 bytes in `cmd`'s process fails with `ENOSPC`, and every
/// `pwrite64` of as many (a page of the database), unless there is room for the `database`.
fn no_room_for_4096_bytes(cmd: &mut std::process::Command, database: bool) {
    let page = if database {
        libc::SYS_write
    } else {
        libc::SYS_pwrite64
    };
    const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const IF_EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    let op = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    // `struct seccomp_data`: the call's number at 0, the low half of its third argument
    // at 16 + 2 * 8.
    let third = 32 + if cfg!(target_endian = "big") { 4 } else { 0 };
    let mut filter = [
        op(LOAD, 0, 0, 0),
        op(IF_EQUAL, 1, 0, libc::SYS_write as u32),
        op(IF_EQUAL, 0, 3, page as u32),
        op(LOAD, 0, 0, third),
        op(IF_EQUAL, 0, 1, 4096),
        op(RETURN, 0, 0, libc::SECCOMP_RET_ERRNO | libc::ENOSPC as u32),
        op(RETURN, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: between fork and exec only two `prctl` calls, on memory the closure owns.
    unsafe {
        cmd.pre_exec(move || {
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_mut_ptr(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &raw const program,
                ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// `serve` with the config `extra`, on a full disk.
fn serve(env: &Env, extra: &str, database: bool) -> std::process::Command {
    env.write_config(&format!(
        "server:\n  host: 127.0.0.1\n  port: 0\nocr:\n  local_processing: false\nupdate:\n  check: false\n  auto: false\n{extra}"
    ));
    let mut cmd = env.std_cmd();
    cmd.arg("serve");
    no_room_for_4096_bytes(&mut cmd, database);
    cmd
}

fn ends(server: &mut common::Running) -> std::process::ExitStatus {
    let end = std::time::Instant::now() + common::SERVE_START;
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            return status;
        }
        assert!(std::time::Instant::now() < end, "it still runs");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `cmd` ends with one line that names the storage folder and says that the disk is full.
fn says_why_it_does_not_start(env: &Env, cmd: std::process::Command) {
    let mut server = common::Running::spawn(cmd, env.root().join("console.log"));
    assert_eq!(ends(&mut server).code(), Some(1));
    let log = server.log();
    let said: Vec<&str> = log.lines().filter(|l| l.starts_with("Error: ")).collect();
    let folder = env.storage().display().to_string();
    assert_eq!(said.len(), 1, "{log}");
    assert!(said[0].contains("can't start"), "{log}");
    assert!(said[0].contains(&format!("{folder} is full")), "{log}");
}

#[test]
fn without_room_for_the_database_serve_says_why_it_ends() {
    for not_even_a_file in [false, true] {
        let env = Env::new();
        let cmd = serve(&env, "", false);
        if not_even_a_file {
            // As on XFS: SQLite can't open its file, and doesn't say why.
            std::fs::create_dir_all(env.storage().join("mokuro.db")).unwrap();
        }
        says_why_it_does_not_start(&env, cmd);
    }
}

/// The desktop app's server has no other pages than those its control channel serves.
#[test]
fn a_desktop_server_without_its_control_channel_says_why_it_ends() {
    let env = Env::new();
    let cmd = serve(&env, "admin:\n  in_app: true\n", true);
    // Its file cannot be written.
    std::fs::create_dir_all(env.storage().join(".control.json/x")).unwrap();
    says_why_it_does_not_start(&env, cmd);
}

/// The start goes on, and the server's log says once that the disk is full and where.
/// Its page says that it is full, from the first request on.
#[test]
fn serve_starts_without_room_and_its_log_says_so() {
    let env = Env::new();
    let cmd = serve(&env, "", true);
    let (_server, port) = common::serve(cmd, env.root().join("console.log"));
    let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    conn.write_all(b"GET / HTTP/1.0\r\nHost: 127.0.0.1\r\nAccept: text/html\r\n\r\n")
        .unwrap();
    let mut page = String::new();
    conn.read_to_string(&mut page).unwrap();
    assert!(page.contains(" 503 "), "{page}");
    assert!(page.contains("The server's disk is full"), "{page}");
    let log = std::fs::read_to_string(env.storage().join("logs/server.log")).unwrap();
    let said: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("The disk is full"))
        .collect();
    assert_eq!(said.len(), 1, "{log}");
    assert!(said[0].contains(" WARN "), "{}", said[0]);
    let said_full = log.lines().filter(|l| l.contains(" is full ("));
    assert_eq!(
        said_full.filter(|l| l.contains("ERROR")).count(),
        1,
        "{log}"
    );
    for folder in ["base", "library", "inbox", "users"] {
        let folder = format!("(storage.{folder}_path)");
        assert!(said[0].contains(&folder), "{}", said[0]);
    }
    let left: Vec<_> = std::fs::read_dir(env.storage())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".mokuro-write-test"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// `cmd` as the desktop app starts it, with a console log on the full disk: no line goes in.
fn with_a_full_console(mut cmd: std::process::Command, root: &std::path::Path) -> common::Running {
    let full = || {
        let file = std::fs::OpenOptions::new().write(true).open("/dev/full");
        file.unwrap()
    };
    let child = cmd
        .env("MOKURO_CONSOLE_LOG", "/dev/full")
        .stdin(std::process::Stdio::null())
        .stdout(full())
        .stderr(full())
        .spawn()
        .unwrap();
    common::Running {
        child,
        log: root.join("storage/logs/server.log"),
    }
}

/// What nobody can read any more stops no start.
#[test]
fn serve_starts_when_its_console_log_takes_no_line() {
    for verbose in [false, true] {
        let env = Env::new();
        let mut cmd = serve(&env, "", true);
        if verbose {
            cmd.env("MOKURO_LOG", "debug");
        }
        let server = with_a_full_console(cmd, env.root());
        common::wait_until_it_serves(server);
    }
}

/// It ends with its own exit code, not in a panic over the line that says why: the console
/// log takes none, and `server.log` neither.
#[test]
fn a_start_that_fails_ends_as_such_when_no_log_takes_a_line() {
    let env = Env::new();
    let cmd = serve(&env, "", false);
    let logs = env.storage().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::os::unix::fs::symlink("/dev/full", logs.join("server.log")).unwrap();
    let mut server = with_a_full_console(cmd, env.root());
    // A failed test prints its log, and reading /dev/full never ends.
    server.log = env.root().join("none.log");
    assert_eq!(ends(&mut server).code(), Some(1));
}
