//! `doctor` — row format, retuned checks, exit codes.

mod common;
use common::{Env, stdout};

#[test]
fn healthy_storage_passes_core_checks() {
    let env = Env::new();
    env.write_config("server:\n  port: 0\n");
    let out = env.cmd().arg("doctor").output().unwrap();
    let s = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{s}");
    assert!(
        s.starts_with(&format!(
            "mokuro-bunko {} - environment diagnostics\n\n",
            env!("CARGO_PKG_VERSION")
        )),
        "{s}"
    );
    assert!(
        s.contains(&format!(
            " PASS  Config: {} - storage: {}\n",
            env.config_path().display(),
            env.storage().display()
        )),
        "{s}"
    );
    assert!(s.contains(" PASS  Port: 0 available on 127.0.0.1\n"), "{s}");
    assert!(s.contains(" PASS  Failed volumes: none recorded\n"), "{s}");
    assert!(s.contains("Disk space: "), "{s}");
    if cfg!(feature = "ocr") {
        assert!(s.contains(" PASS  Build: full ("), "{s}");
        assert!(
            s.contains(" WARN  Models: ") && s.contains(" files not downloaded yet ("),
            "{s}"
        );
        assert!(
            s.contains("        -> Run: mokuro-bunko models download"),
            "{s}"
        );
    } else {
        assert!(
            s.contains(" WARN  Build: lite (") && s.contains("OCR runs only on remote processors"),
            "{s}"
        );
    }
    assert!(
        s.trim_end().ends_with("warning(s) - see WARN lines above."),
        "{s}"
    );
    assert!(env.storage().join("library").is_dir());
    assert!(!env.storage().join("library").join("thumbnails").exists());
    assert!(!env.storage().join(".mokuro-doctor-probe").exists());
}

/// What looks moved aside is listed with its size, as something that may be that and no
/// more, says what to check first, and stays.
#[test]
fn analytics_files_moved_aside_are_listed() {
    let env = Env::new();
    env.write_config("server:\n  port: 0\n");
    std::fs::create_dir_all(env.storage()).unwrap();
    let main = env.storage().join("analytics.sqlite.broken-1700000000-1");
    let wal = env
        .storage()
        .join("analytics.sqlite.broken-1700000000-1-wal");
    // Not made by a server, one of them with a name it never gives (`-01`): the words
    // must hold for these too, and for a `-wal`, which may be fine by itself.
    let mine = env.storage().join("analytics.sqlite.broken-1");
    let odd = env.storage().join("analytics.sqlite.broken-1700000000-01");
    let other = env.storage().join("analytics.sqlite.broken-1700000000.txt");
    let files = [
        (&main, 3 << 20),
        (&wal, 5 << 10),
        (&mine, 7),
        (&odd, 8),
        (&other, 9),
    ];
    for (f, size) in files {
        std::fs::write(f, vec![7u8; size]).unwrap();
    }
    let out = env.cmd().arg("doctor").output().unwrap();
    let s = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{s}");
    for (f, size) in &files[..4] {
        let size = bunko_server::storage::human_bytes(*size as u64);
        let start = format!(" INFO  Possibly moved aside: {} ({size}): ", f.display());
        let line = s.lines().find(|l| l.contains(&start));
        let line = line.unwrap_or_else(|| panic!("{start}\n{s}"));
        for said in [
            "its name resembles an analytics database that was moved aside, or a part of one",
            "does not know what it is",
            "check the main file and its -wal and -shm together before you delete",
            "addresses",
        ] {
            assert!(line.contains(said), "{line}");
        }
        for claimed in ["not used", "could not read", "the server moved"] {
            assert!(!line.contains(claimed), "{line}");
        }
    }
    assert_eq!(s.matches("oved aside: ").count(), 4, "{s}");
    for (f, size) in files {
        assert_eq!(std::fs::read(f).unwrap(), vec![7u8; size]);
    }
}

/// Regression (upgrade test): with `ocr.local_processing` off, the full build's doctor
/// told the owner to run `install-ocr` and download models: at most an INFO line.
#[cfg(feature = "ocr")]
#[test]
fn local_processing_off_needs_no_ocr_install() {
    let env = Env::new();
    env.write_config("server:\n  port: 0\nocr:\n  local_processing: false\n");
    let out = env.cmd().arg("doctor").output().unwrap();
    let s = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{s}");
    assert!(
        s.contains(" INFO  Local OCR: not used (ocr.local_processing is off)"),
        "{s}"
    );
    for gone in ["OCR backend:", "Models:", "install-ocr", "models download"] {
        assert!(!s.contains(gone), "{gone}: {s}");
    }
}

#[test]
fn missing_config_uses_defaults() {
    let env = Env::new();
    let s = stdout(&env.cmd().arg("doctor").output().unwrap());
    assert!(
        s.contains(&format!(
            "{} (not found; using defaults) - storage: {}",
            env.config_path().display(),
            env.data_dir().display()
        )),
        "{s}"
    );
}

#[test]
fn bad_config_fails() {
    let env = Env::new();
    std::fs::write(env.config_path(), "server:\n  port: 99999\n").unwrap();
    let out = env.cmd().arg("doctor").output().unwrap();
    let s = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{s}");
    assert!(
        s.contains(&format!(" FAIL  Config: {}: ", env.config_path().display())),
        "{s}"
    );
    assert!(
        s.contains("        -> Fix or delete the config file, then re-run 'mokuro-bunko setup'."),
        "{s}"
    );
    assert!(!s.contains("Disk space"), "storage checks are skipped: {s}");
    assert!(
        s.trim_end()
            .ends_with("1 problem(s) found - see FAIL lines above."),
        "{s}"
    );
}

#[test]
fn unwritable_storage_fails() {
    let env = Env::new();
    let blocker = env.root().join("file");
    std::fs::write(&blocker, "x").unwrap();
    std::fs::write(
        env.config_path(),
        format!("storage:\n  base_path: {}\n", blocker.join("sub").display()),
    )
    .unwrap();
    let out = env.cmd().arg("doctor").output().unwrap();
    let s = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{s}");
    assert!(
        s.contains(" FAIL  Storage: ") && s.contains("is not writable"),
        "{s}"
    );
    assert!(
        s.contains("-> Point storage.base_path at a writable directory."),
        "{s}"
    );
}

#[test]
fn failures_and_busy_port_warn() {
    let env = Env::new();
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    env.write_config(&format!("server:\n  port: {port}\n"));
    std::fs::create_dir_all(env.storage()).unwrap();
    std::fs::write(
        env.storage().join(".ocr-failures.json"),
        r#"{"s/v1.cbz": {"error": "x"}}"#,
    )
    .unwrap();
    let out = env.cmd().arg("doctor").output().unwrap();
    let s = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{s}");
    assert!(
        s.contains(&format!(
            " WARN  Port: {port} is in use on 127.0.0.1 - is the server already running?"
        )),
        "{s}"
    );
    assert!(
        s.contains(" WARN  Failed volumes: 1 volume(s) failing OCR (see the Queue page)"),
        "{s}"
    );
    assert!(
        s.contains(&format!(
            "        -> Full per-volume logs: {}",
            env.storage().join("logs").join("ocr").display()
        )),
        "{s}"
    );
}

/// A `~/.local` this user cannot write (the owner's Mac had it owned by root): doctor
/// names the folder in the way and gives the one-line chown.
#[cfg(unix)]
#[test]
fn unwritable_storage_parent_names_the_fix() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let local = env.root().join(".local");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(
        env.config_path(),
        format!(
            "storage:\n  base_path: {}\n",
            local.join("share/mokuro-bunko").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o555)).unwrap();
    // root writes anyway: nothing to report then.
    let probe = std::fs::write(local.join("probe"), "x").is_ok();
    let out = env.cmd().arg("doctor").output().unwrap();
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o755)).unwrap();
    if probe {
        return;
    }
    let s = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{s}");
    assert!(
        s.contains(" FAIL  Storage: ") && s.contains("~/.local isn't writable by you"),
        "{s}"
    );
    assert!(s.contains("sudo chown -R \"$USER\" ~/.local"), "{s}");
}
