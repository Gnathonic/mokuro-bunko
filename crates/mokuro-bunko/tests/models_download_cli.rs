//! `models download` fetches what the enabled generations need, keeps going past a
//! failed file, and reports every failure at the end with a non-zero exit.
#![cfg(feature = "ocr")]

mod common;
use common::{Env, stdout};

#[test]
fn hayai_only_config_fetches_no_paddle_files_and_fails_late() {
    let env = Env::new();
    env.write_config(
        "ocr:\n  generations:\n    - {id: g-1, name: hayai-nova, engine: hayai-nova, primary: true, enabled: true}\n",
    );
    // Offline and empty: every file fails, nothing is downloaded.
    let out = env
        .cmd()
        .env("MOKURO_MODELS_DOWNLOAD", "0")
        .args(["models", "download"])
        .output()
        .unwrap();
    let text = stdout(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("hayai-nova/tokenizer"), "{text}");
    assert!(text.contains("ppocr-manga/det-v0.3"), "{text}");
    assert!(
        !text.contains("paddle-manga"),
        "a hayai-only config fetches no paddle file:\n{text}"
    );
    // Past the failed files, the compiled packages are still attempted (and fail: no
    // backend pack here), and every failure is counted at the end.
    assert!(text.contains("compiled packages: FAILED"), "{text}");
    let err = common::stderr(&out);
    assert!(err.contains("item(s) could not be fetched"), "{err}");
}

#[test]
fn ppocr_only_config_needs_no_backend() {
    let env = Env::new();
    env.write_config(
        "ocr:\n  generations:\n    - {id: g-1, name: ppocr-manga, engine: ppocr-manga, primary: true, enabled: true}\n",
    );
    let out = env
        .cmd()
        .env("MOKURO_MODELS_DOWNLOAD", "0")
        .args(["models", "download"])
        .output()
        .unwrap();
    let text = stdout(&out);
    assert!(
        !text.contains("hayai-nova") && !text.contains("compiled packages"),
        "{text}"
    );
}

/// A nar-small row reads on the CPU without a backend pack: no "compiled packages"
/// failure, only its own files (offline here, so they fail, late and counted).
#[cfg(feature = "nc-models")]
#[test]
fn a_text_box_config_needs_no_backend() {
    let env = Env::new();
    env.write_config(
        "ocr:\n  generations:\n    - {id: g-1, name: nar-small, engine: nar-small, primary: true, enabled: true}\n",
    );
    let out = env
        .cmd()
        .env("MOKURO_MODELS_DOWNLOAD", "0")
        .args(["models", "download"])
        .output()
        .unwrap();
    let text = stdout(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("nar-small/graph-r16"), "{text}");
    assert!(!text.contains("compiled packages"), "{text}");
    assert!(!text.contains("hayai-nova"), "{text}");
    // The row's CPU route is fetched (and fails: offline, nothing here).
    assert!(text.contains("nar-small      FAILED"), "{text}");
}

/// A forced-fp16 nar-small row on a CPU-only machine: fp16 is GPU-only, and the library
/// never sends that row here, so its refusal is a note, not a failed item. With every
/// file present (an override folder, downloads off) the download succeeds.
#[cfg(feature = "nc-models")]
#[test]
fn a_row_this_machine_cannot_run_is_not_a_failure() {
    let env = Env::new();
    env.write_config(
        "ocr:\n  backend: cpu\n  generations:\n    - {id: g-1, name: ppocr-manga, engine: ppocr-manga, primary: true, enabled: true}\n    - {id: g-2, name: nar-small, engine: nar-small, enabled: true, precision: fp16}\n",
    );
    // Every file of both engines, present (empty: an override file is used as it is).
    let models = env.root().join("models-override");
    for file in bunko_ocr::models::Manifest::builtin().files {
        if file.engine == "ppocr-manga" || file.engine == "nar-small" {
            let path = models.join(&file.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"").unwrap();
        }
    }
    let out = env
        .cmd()
        .env("MOKURO_MODELS_DOWNLOAD", "0")
        .env("MOKURO_MODELS_DIR", &models)
        .args(["models", "download"])
        .output()
        .unwrap();
    let text = stdout(&out);
    let err = common::stderr(&out);
    assert!(out.status.success(), "{text}\n{err}");
    assert!(
        text.contains("nar-small      skipped: this machine does not run that row"),
        "{text}"
    );
    assert!(!text.contains("FAILED"), "{text}");
}

/// `models prune`: the dry run and the real run speak of the same files and bytes, what
/// is not a release's stays and is listed with its size until it is named, `doctor`
/// counts it, and a server does the same when it starts.
#[test]
fn prune_deletes_a_release_s_file_and_lists_the_owner_s() {
    let env = Env::new();
    env.write_config(
        "server:\n  host: 127.0.0.1\n  port: 0\nupdate:\n  check: false\nocr:\n  local_processing: false\n",
    );
    let models = env.storage().join("models");
    let dir = models.join("vulkan").join("paddle-manga").join("webgpu");
    std::fs::create_dir_all(&dir).unwrap();
    // The smallest model file a release dropped, as it was.
    let old = dir.join("paddle-manga_webgpu_vision.json");
    let put = || {
        std::fs::create_dir_all(&dir).unwrap();
        let text = "{\"layers\": 27, \"whole_max\": 1024, \"chunk\": 512}\n";
        std::fs::write(&old, text).unwrap();
    };
    put();
    let mine = models.join("vulkan").join("notes.txt");
    std::fs::write(&mine, "mine").unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd()
            .args(["models", "prune"])
            .args(args)
            .output()
            .unwrap();
        (out.status.success(), stdout(&out))
    };

    let (ok, dry) = run(&["--dry-run"]);
    assert!(ok, "{dry}");
    let line = format!("would delete {} (48 B)", old.display());
    assert!(
        dry.contains(&line) && dry.contains("To free: 48 B"),
        "{dry}"
    );
    assert!(dry.contains(&format!("{} (4 B)", mine.display())), "{dry}");
    assert!(old.is_file());
    let (ok, real) = run(&[]);
    assert!(ok, "{real}");
    assert!(
        real.contains(&format!("deleted {}", old.display())),
        "{real}"
    );
    assert!(real.contains("Freed: 48 B"), "{real}");
    assert!(!dir.exists() && mine.is_file());

    let doctor = stdout(&env.cmd().arg("doctor").output().unwrap());
    assert!(
        doctor.contains("Left over") && doctor.contains("(4 B)"),
        "{doctor}"
    );

    // At a start, off its way.
    put();
    let log = env.root().join("serve.log");
    let mut cmd = env.std_cmd();
    cmd.arg("serve");
    let (running, _) = common::serve(cmd, log);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while old.exists() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!old.exists(), "{}", running.log());
    drop(running);
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");

    // Only what it lists, by its name.
    let other = env.root().join("other.txt");
    std::fs::write(&other, "x").unwrap();
    let (ok, text) = run(&["--delete", other.to_str().unwrap()]);
    assert!(!ok && text.contains("was not deleted"), "{text}");
    assert!(other.is_file());
    let (ok, text) = run(&["--delete", mine.to_str().unwrap()]);
    assert!(ok && text.contains("(4 B)"), "{text}");
    assert!(!mine.exists());
}
