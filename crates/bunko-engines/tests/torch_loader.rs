//! The backend-pack loader without libtorch: missing packs, bad `pack.json`, a library
//! with the wrong ABI or missing entry points. Fixture libraries are compiled with
//! `rustc` at test time (skipped, with a note, when no `rustc` is on the PATH).
#![cfg(feature = "torch")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use bunko_engines::torch::{Pack, PackLoadError, discover};
use bunko_torch::abi::{
    BT_ABI_VERSION, DetectOut, DeviceEntry, LiveObjects, PACK_JSON, library_file_name,
};

#[path = "../../bunko-torch/tests/support/heap.rs"]
mod heap;

fn manifest(abi: u32, os: &str) -> serde_json::Value {
    serde_json::json!({
        "format": 1,
        "name": "torch-cpu-2.13.0",
        "variant": "cpu",
        "torch": "2.13.0",
        "abi": abi,
        "os": os,
        "arch": std::env::consts::ARCH,
        "target": "x86_64-unknown-linux-gnu",
        "library": library_file_name(),
        "lib_dir": "lib",
        "files": [],
        "requires": {}
    })
}

fn pack_dir(root: &Path, m: &serde_json::Value) -> PathBuf {
    let d = root.join("torch-cpu-2.13.0");
    std::fs::create_dir_all(d.join("lib")).unwrap();
    std::fs::write(d.join(PACK_JSON), m.to_string()).unwrap();
    d
}

/// Compiles `src` into the pack's library; false when there is no rustc.
fn fixture_library(dir: &Path, src: &str) -> bool {
    let rs = dir.join("fixture.rs");
    std::fs::write(&rs, src).unwrap();
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    match Command::new(rustc)
        .args(["--edition", "2024", "--crate-type", "cdylib", "-o"])
        .arg(dir.join(library_file_name()))
        .arg(&rs)
        .status()
    {
        Ok(s) if s.success() => true,
        Ok(s) => panic!("rustc failed: {s}"),
        Err(e) => {
            eprintln!("skipping: no rustc ({e})");
            false
        }
    }
}

#[test]
fn missing_pack() {
    let tmp = tempfile::tempdir().unwrap();
    let err = Pack::open(&tmp.path().join("nothing"), true).unwrap_err();
    assert!(matches!(err, PackLoadError::NotFound(_)), "{err}");
    assert!(discover(tmp.path()).is_empty());
    // a directory without pack.json is not a pack
    std::fs::create_dir_all(tmp.path().join("torch-cpu-2.13.0/lib")).unwrap();
    assert!(discover(tmp.path()).is_empty());
}

#[test]
fn bad_pack_json() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path().join("p");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(PACK_JSON), "{ not json").unwrap();
    let err = Pack::open(&d, true).unwrap_err();
    assert!(matches!(err, PackLoadError::Manifest { .. }), "{err}");

    let d = pack_dir(
        tmp.path(),
        &manifest(BT_ABI_VERSION + 1, std::env::consts::OS),
    );
    let err = Pack::open(&d, true).unwrap_err().to_string();
    assert!(err.contains("ABI"), "{err}");

    let d = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, "plan9"));
    let err = Pack::open(&d, true).unwrap_err().to_string();
    assert!(err.contains("plan9"), "{err}");

    // A pack of a release older than OLDEST_PACK_RELEASE is refused, before its ABI.
    let mut m = manifest(BT_ABI_VERSION + 1, std::env::consts::OS);
    m["bunko_version"] = "0.6.9".into();
    let d = pack_dir(tmp.path(), &m);
    let err = Pack::open(&d, true).unwrap_err().to_string();
    assert!(
        err.contains(&format!(
            "the backend pack is from mokuro-bunko 0.6.9, this is {}",
            bunko_engines::torch::loader::RELEASE
        )),
        "{err}"
    );
    // This release's pack, and one of the oldest release that builds the same pack (or
    // a development pack without one), get past it.
    for v in [
        bunko_engines::torch::loader::RELEASE,
        bunko_engines::torch::abi::OLDEST_PACK_RELEASE,
    ] {
        m["bunko_version"] = v.into();
        let d = pack_dir(tmp.path(), &m);
        let err = Pack::open(&d, true).unwrap_err().to_string();
        assert!(err.contains("ABI"), "{v}: {err}");
    }

    let mut m = manifest(BT_ABI_VERSION, std::env::consts::OS);
    m["library"] = "../../escape.so".into();
    let d = pack_dir(tmp.path(), &m);
    let err = Pack::open(&d, true).unwrap_err().to_string();
    assert!(err.contains("unsafe path"), "{err}");

    // a good manifest whose library is missing, or not a library
    let d = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    let err = Pack::open(&d, true).unwrap_err();
    assert!(matches!(err, PackLoadError::Library { .. }), "{err}");
    std::fs::write(d.join(library_file_name()), b"not a shared object").unwrap();
    let err = Pack::open(&d, true).unwrap_err();
    assert!(matches!(err, PackLoadError::Library { .. }), "{err}");
}

#[test]
fn abi_mismatch_and_missing_symbols() {
    let tmp = tempfile::tempdir().unwrap();
    let d = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    let wrong = "#[unsafe(no_mangle)] pub extern \"C\" fn bt_abi_version() -> u32 { 999 }\n";
    if !fixture_library(&d, wrong) {
        return;
    }
    match Pack::open(&d, true) {
        Err(PackLoadError::Abi { found, wanted, .. }) => {
            assert_eq!((found, wanted), (999, BT_ABI_VERSION));
        }
        other => panic!("expected an ABI mismatch, got {other:?}"),
    }

    // The right ABI version but no other entry point. A fresh directory: a library
    // path that was loaded once stays loaded in this process.
    let tmp2 = tempfile::tempdir().unwrap();
    let d = pack_dir(tmp2.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    let partial = format!(
        "#[unsafe(no_mangle)] pub extern \"C\" fn bt_abi_version() -> u32 {{ {BT_ABI_VERSION} }}\n"
    );
    assert!(fixture_library(&d, &partial));
    match Pack::open(&d, true) {
        Err(PackLoadError::Symbol { symbol, .. }) => assert_eq!(symbol, "bt_init"),
        other => panic!("expected a missing symbol, got {other:?}"),
    }
}

/// Every ABI-1 entry point after `bt_abi_version`: `bt_init` succeeds, `bt_devices`
/// reports a CPU, `bt_load` hands out a static handle, `bt_info` describes it, `bt_read`
/// reads nothing, and `bt_free_str` frees what the others handed out.
const ABI1_BODY: &str = r##"
use std::ffi::{c_char, c_void, CString};

static HANDLE: u8 = 0;

fn give(out: *mut *mut c_char, s: &str) {
    unsafe { *out = CString::new(s).unwrap().into_raw() }
}

#[unsafe(no_mangle)] pub extern "C" fn bt_init(_cfg: *const c_char, _e: *mut *mut c_char) -> i32 { 0 }

#[unsafe(no_mangle)] pub extern "C" fn bt_devices(out: *mut *mut c_char, _e: *mut *mut c_char) -> i32 {
    give(out, r#"{"abi":1,"torch":"2.13.0","devices":[{"id":"cpu","kind":"cpu","name":"cpu","arch":"x86_64","formats":["fp32"]}]}"#);
    0
}

#[unsafe(no_mangle)] pub extern "C" fn bt_load(_engine: *const c_char, _dir: *const c_char, _prec: *const c_char, _dev: *const c_char, _opts: *const c_char, _e: *mut *mut c_char) -> *mut c_void {
    &HANDLE as *const u8 as *mut c_void
}

#[unsafe(no_mangle)] pub extern "C" fn bt_info(_h: *mut c_void, out: *mut *mut c_char, _e: *mut *mut c_char) -> i32 {
    give(out, r#"{"engine":"nar-small","precision":"fp32","device":"cpu","batch":64,"load_seconds":0.0,"torch":"2.13.0"}"#);
    0
}

#[unsafe(no_mangle)] pub extern "C" fn bt_read(_h: *mut c_void, _c: *const u8, _n: usize, _caps: *const u32, out: *mut *mut c_char, _e: *mut *mut c_char) -> i32 {
    give(out, "[]");
    0
}

#[unsafe(no_mangle)] pub extern "C" fn bt_free(_h: *mut c_void) {}

#[unsafe(no_mangle)] pub unsafe extern "C" fn bt_free_str(p: *mut c_char) {
    if !p.is_null() {
        drop(unsafe { CString::from_raw(p) });
    }
}
"##;

/// A library source exporting every ABI-1 entry point, `bt_abi_version` first, then
/// `extra`.
fn abi1_fixture(extra: &str) -> String {
    let mut src = format!(
        "#[unsafe(no_mangle)] pub extern \"C\" fn bt_abi_version() -> u32 {{ {BT_ABI_VERSION} }}\n"
    );
    src.push_str(ABI1_BODY);
    src.push_str(extra);
    src.push('\n');
    src
}

/// `bt_read_chars` answering `count` (a Rust expression over `n`, the number of crops)
/// entries of `{"text":"ab","chars":null}`.
fn read_chars_fixture(count: &str) -> String {
    let extra = r##"
#[unsafe(no_mangle)] pub unsafe extern "C" fn bt_read_chars(_h: *mut std::ffi::c_void, _c: *const u8, n: usize, out: *mut *mut std::ffi::c_char, _e: *mut *mut std::ffi::c_char) -> i32 {
    let one = r#"{"text":"ab","chars":null}"#;
    let v = vec![one; COUNT].join(",");
    unsafe { *out = std::ffi::CString::new(format!("[{v}]")).unwrap().into_raw() };
    let _ = n;
    0
}
"##;
    abi1_fixture(&extra.replace("COUNT", count))
}

#[test]
fn a_pack_without_bt_read_chars_reads_no_chars() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    let src = abi1_fixture("");
    assert!(src.contains(&format!(
        "fn bt_abi_version() -> u32 {{ {BT_ABI_VERSION} }}"
    )));
    if !fixture_library(&dir, &src) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    assert!(!pack.reads_chars());
    let h = pack
        .load("nar-small", tmp.path(), "fp32", "cpu", &Default::default())
        .unwrap();
    // The rest of ABI 1 still works on such a pack.
    assert_eq!(h.info().unwrap().batch, 64);
    let e = h.read_chars(&[(&[0u8; 3], 1, 1)]).unwrap_err();
    assert!(e.contains("predates GPU text-box reading"), "{e}");
}

/// A pack that counts its live objects, and one from before that.
#[test]
fn a_pack_says_what_it_holds_when_it_can() {
    let counting = r##"
#[unsafe(no_mangle)] pub unsafe extern "C" fn bt_live_objects(out: *mut *mut std::ffi::c_char, _e: *mut *mut std::ffi::c_char) -> i32 {
    unsafe { *out = std::ffi::CString::new(r#"{"engines":1,"packages":3,"weight_handles":445}"#).unwrap().into_raw() };
    0
}
"##;
    // (libtorch failed half way through a bind: how many handles there are is not known.)
    let unknown = counting.replace("445", "null");
    for (extra, want) in [
        ("", None),
        (counting, Some((1, 3, Some(445)))),
        (&unknown, Some((1, 3, None))),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
        if !fixture_library(&dir, &abi1_fixture(extra)) {
            return;
        }
        let pack = Pack::open(&dir, true).unwrap();
        let got = pack.live_objects().map(|r| r.unwrap());
        assert_eq!(got.map(|l| (l.engines, l.packages, l.weight_handles)), want);
    }
}

/// Entry points that note the thread they run on, `bt_load` and `bt_read` in place of the
/// plain ones. A `bt_read` of two crops and a `bt_detect_blocks` of two canvases wait for
/// each other: each runs while the other does.
const THREADS_BODY: &str = r##"
use std::sync::{Barrier, Mutex};
static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
static BOTH: Barrier = Barrier::new(2);

fn note(call: &str) {
    LOG.lock().unwrap().push(format!("{call} {:?}", std::thread::current().id()));
}

/// The notes so far, which it forgets.
#[unsafe(no_mangle)] pub extern "C" fn fixture_threads(out: *mut *mut c_char) {
    give(out, &std::mem::take(&mut *LOG.lock().unwrap()).join("\n"));
}

#[unsafe(no_mangle)] pub extern "C" fn bt_load(_engine: *const c_char, _dir: *const c_char, _prec: *const c_char, _dev: *const c_char, _opts: *const c_char, _e: *mut *mut c_char) -> *mut c_void {
    note("load");
    &HANDLE as *const u8 as *mut c_void
}

#[unsafe(no_mangle)] pub extern "C" fn bt_read(_h: *mut c_void, _c: *const u8, n: usize, _caps: *const u32, out: *mut *mut c_char, _e: *mut *mut c_char) -> i32 {
    note("read");
    if n == 2 {
        BOTH.wait();
    }
    give(out, &format!("[{}]", vec![r#""ab""#; n].join(",")));
    0
}

#[unsafe(no_mangle)] pub extern "C" fn bt_read_chars(_h: *mut c_void, _c: *const u8, _n: usize, out: *mut *mut c_char, _e: *mut *mut c_char) -> i32 {
    note("read_chars");
    give(out, r#"[{"text":"ab","chars":null}]"#);
    0
}

#[unsafe(no_mangle)] pub extern "C" fn bt_detect_blocks(_h: *mut c_void, _c: *const u8, n: usize, _min: f32, out: *mut *mut c_char, _e: *mut *mut c_char) -> i32 {
    note("detect_blocks");
    if n == 2 {
        BOTH.wait();
    }
    give(out, &format!("[{}]", vec![r#"{"n":0,"cand":[]}"#; n].join(",")));
    0
}
"##;

/// Runs the test `name` of this binary again in a process of its own, started as `how` sets
/// it up: true in that process, false here once it has passed. Killed after `limit`; without
/// one it takes the time it needs (and removes its temporary folders).
fn in_child_as(name: &str, limit: Option<Duration>, how: impl FnOnce(&mut Command)) -> bool {
    const CHILD: &str = "BUNKO_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "--include-ignored", "--nocapture", name])
        .env(CHILD, "1");
    how(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if limit.is_some_and(|l| start.elapsed() > l) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name}: the process does not end");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{name}: {status}");
    false
}

/// Starts a process with the GPU settings the program has, those set here kept.
fn as_the_program(cmd: &mut Command) {
    cmd.envs(bunko_torch::abi::missing_gpu_env());
}

/// A real pack is measured as the program runs it, whatever shell the test is started from:
/// one without the settings, one with a value of its own.
#[cfg(target_os = "linux")]
#[test]
fn a_measurement_has_the_programs_settings() {
    use bunko_torch::abi::{GPU_PINNED_MIN_XFER, GPU_PINNED_MIN_XFER_VAR as VAR, gpu_env};
    const NAME: &str = "a_measurement_has_the_programs_settings";
    const EXPECTED: &str = "BUNKO_TEST_EXPECTED";
    let Some(expected) = std::env::var_os(EXPECTED) else {
        for (own, expected) in [(None, GPU_PINNED_MIN_XFER), (Some("5"), "5")] {
            let mut shell = Command::new(std::env::current_exe().unwrap());
            shell.args(["--exact", NAME]).env(EXPECTED, expected);
            match own {
                Some(v) => shell.env(VAR, v),
                None => shell.env_remove(VAR),
            };
            let out = shell.output().unwrap();
            assert!(out.status.success(), "{own:?}: {out:?}");
        }
        return;
    };
    if !in_child_as(NAME, Some(Duration::from_secs(30)), as_the_program) {
        return;
    }
    assert_eq!(std::env::var_os(VAR), Some(expected));
    for variant in ["rocm7.1", "cu130"] {
        assert!(gpu_env(variant).iter().all(|(_, v)| v.is_some()));
    }
}

/// Every call that runs a model goes to a thread that outlives its caller (a CUDA pack on a
/// GPU here; Windows does it for any pack): sessions one after another, each on threads of
/// its own, all reach the pack on one thread; a call beside a running one gets a second;
/// and those threads do not keep the process from ending.
///
/// The fixture is built before the process of the test starts, so that its half minute is
/// the test's own.
#[test]
fn a_packs_calls_run_on_lasting_threads() {
    const PACK: &str = "BUNKO_TEST_PACK";
    let Some(dir) = std::env::var_os(PACK).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = manifest(BT_ABI_VERSION, std::env::consts::OS);
        m["variant"] = "cu130".into();
        let dir = pack_dir(tmp.path(), &m);
        // The plain fixture without the two functions this one brings.
        let plain: String = abi1_fixture("")
            .split("#[unsafe(no_mangle)] ")
            .filter(|f| !f.contains("fn bt_load(") && !f.contains("fn bt_read("))
            .collect::<Vec<_>>()
            .join("#[unsafe(no_mangle)] ");
        if fixture_library(&dir, &(plain + THREADS_BODY)) {
            let name = "a_packs_calls_run_on_lasting_threads";
            // False here; in a process of the test, which has its pack, never reached.
            let child = in_child_as(name, Some(Duration::from_secs(30)), |c| {
                c.env(PACK, &dir);
            });
            assert!(!child, "a process of the test without its pack");
        }
        return;
    };
    let pack = Pack::open(&dir, true).unwrap();
    let noted = || -> Vec<(String, String)> {
        type Notes = unsafe extern "C" fn(*mut *mut std::ffi::c_char);
        let notes = pack.optional_symbol(b"fixture_threads\0").unwrap();
        let mut out = std::ptr::null_mut();
        // SAFETY: the fixture's signature; the string is leaked, as this process ends soon.
        let text = unsafe {
            std::mem::transmute::<*const std::ffi::c_void, Notes>(notes)(&mut out);
            std::ffi::CStr::from_ptr(out).to_str().unwrap()
        };
        let line = |l: &str| {
            l.split_once(' ')
                .map(|(c, t)| (c.into(), t.into()))
                .unwrap()
        };
        text.lines().map(line).collect()
    };
    let load = || {
        pack.load(
            "nar-small",
            &dir,
            "fp32",
            "gpu:0",
            &Default::default(),
        )
        .unwrap()
    };
    let px = [0u8; 3];
    let one = [(&px[..], 1, 1)];
    // A session's stages: a thread for each, gone after its call.
    fn stage<R: Send>(call: impl FnOnce() -> R + Send) -> R {
        std::thread::scope(|s| s.spawn(call).join().unwrap())
    }
    for _ in 0..5 {
        let h = stage(load);
        stage(|| h.read(&one, None).unwrap());
        stage(|| h.read_chars(&one).unwrap());
        stage(|| h.detect_blocks(&one, 0.5).unwrap());
    }
    let calls = noted();
    assert_eq!(calls.len(), 20);
    for (call, thread) in &calls {
        assert_eq!(thread, &calls[0].1, "{call} ran on a thread of its own");
    }

    // A read and a detection, each of which waits for the other.
    let h = load();
    let two = [one[0], one[0]];
    std::thread::scope(|s| {
        s.spawn(|| h.read(&two, None).unwrap());
        s.spawn(|| h.detect_blocks(&two, 0.5).unwrap());
    });
    let threads: std::collections::HashSet<String> = noted().into_iter().map(|c| c.1).collect();
    assert_eq!(threads.len(), 2);
}

#[test]
fn bt_read_chars_results_come_back_per_crop() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    if !fixture_library(&dir, &read_chars_fixture("n")) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    assert!(pack.reads_chars());
    let h = pack
        .load("nar-small", tmp.path(), "fp32", "cpu", &Default::default())
        .unwrap();
    let px = [0u8; 3];
    let r = h.read_chars(&[(&px, 1, 1), (&px, 1, 1)]).unwrap();
    assert_eq!(
        r.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
        ["ab", "ab"]
    );
    assert!(r.iter().all(|c| c.chars.is_none()));
}

#[test]
fn a_wrong_result_count_is_an_error() {
    // The fixture answers one entry whatever n is (Review Focus 3).
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    if !fixture_library(&dir, &read_chars_fixture("1")) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    assert!(pack.reads_chars());
    let h = pack
        .load("nar-small", tmp.path(), "fp32", "cpu", &Default::default())
        .unwrap();
    let px = [0u8; 3];
    let e = h.read_chars(&[(&px, 1, 1), (&px, 1, 1)]).unwrap_err();
    assert!(e.contains("1 results for 2 crops"), "{e}");
}

#[test]
fn a_crop_whose_bytes_do_not_match_its_size_is_refused() {
    // Both reads hand the crops' raw pointers to the pack, which reads width*height*3
    // bytes of each: a shorter (or longer) slice is refused before the call.
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    if !fixture_library(&dir, &read_chars_fixture("n")) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    let h = pack
        .load("nar-small", tmp.path(), "fp32", "cpu", &Default::default())
        .unwrap();
    let px = [0u8; 3];
    let short = [0u8; 2];
    let e = h.read_chars(&[(&px, 1, 1), (&short, 1, 1)]).unwrap_err();
    assert!(e.contains("crop 1 has 2 bytes for 1x1"), "{e}");
    let e = h.read(&[(&short, 1, 1)], None).unwrap_err();
    assert!(e.contains("crop 0 has 2 bytes for 1x1"), "{e}");
    let e = h.read_chars(&[(&px, 1, 2)]).unwrap_err();
    assert!(e.contains("crop 0 has 3 bytes for 1x2"), "{e}");
    // An empty crop (no width or no height) reads no bytes: it passes, as before.
    let r = h.read_chars(&[(&[], 0, 7), (&px, 1, 1)]).unwrap();
    assert_eq!(r.len(), 2);
}

/// `bt_detect_blocks` answering `count` (a Rust expression over `n`, the number of
/// canvases) entries of `{"n":10,"cand":[[1,2,3,4,0.5]]}`.
fn detect_blocks_fixture(count: &str) -> String {
    let extra = r##"
#[unsafe(no_mangle)] pub unsafe extern "C" fn bt_detect_blocks(_h: *mut std::ffi::c_void, _c: *const u8, n: usize, _min_score: f32, out: *mut *mut std::ffi::c_char, _e: *mut *mut std::ffi::c_char) -> i32 {
    let one = r#"{"n":10,"cand":[[1,2,3,4,0.5]]}"#;
    let v = vec![one; COUNT].join(",");
    unsafe { *out = std::ffi::CString::new(format!("[{v}]")).unwrap().into_raw() };
    let _ = n;
    0
}
"##;
    abi1_fixture(&extra.replace("COUNT", count))
}

#[test]
fn a_pack_without_bt_detect_blocks_detects_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    if !fixture_library(&dir, &abi1_fixture("")) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    assert!(!pack.detects_blocks());
    let h = pack
        .load(
            "animetext-blocks",
            tmp.path(),
            "fp32",
            "cpu",
            &Default::default(),
        )
        .unwrap();
    let canvas = vec![114u8; 32 * 32 * 3];
    let e = h.detect_blocks(&[(&canvas, 32, 32)], 0.3).unwrap_err();
    assert_eq!(e, "the OCR backend pack predates GPU block detection");
}

#[test]
fn bt_detect_blocks_results_come_back_per_canvas() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    if !fixture_library(&dir, &detect_blocks_fixture("n")) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    assert!(pack.detects_blocks());
    // A pack with the detector need not read text boxes (each symbol is probed alone).
    assert!(!pack.reads_chars());
    let h = pack
        .load(
            "animetext-blocks",
            tmp.path(),
            "fp32",
            "cpu",
            &Default::default(),
        )
        .unwrap();
    let canvas = vec![114u8; 32 * 64 * 3];
    let r = h
        .detect_blocks(&[(&canvas, 64, 32), (&canvas, 32, 64)], 0.3)
        .unwrap();
    let one = DetectOut {
        n: 10,
        cand: vec![[1.0, 2.0, 3.0, 4.0, 0.5]],
    };
    assert_eq!(r, [one.clone(), one]);
}

#[test]
fn a_wrong_detect_blocks_count_is_an_error() {
    // The fixture answers one entry whatever n is: results against the wrong pages.
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    if !fixture_library(&dir, &detect_blocks_fixture("1")) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    let h = pack
        .load(
            "animetext-blocks",
            tmp.path(),
            "fp32",
            "cpu",
            &Default::default(),
        )
        .unwrap();
    let canvas = vec![114u8; 32 * 32 * 3];
    let e = h
        .detect_blocks(&[(&canvas, 32, 32), (&canvas, 32, 32)], 0.3)
        .unwrap_err();
    assert_eq!(e, "bt_detect_blocks returned 1 results for 2 canvases");
}

#[test]
fn a_canvas_whose_bytes_do_not_match_its_size_is_refused() {
    // The pack reads width*height*3 bytes of each canvas, as of a crop: a shorter slice
    // is refused before the call.
    let tmp = tempfile::tempdir().unwrap();
    let dir = pack_dir(tmp.path(), &manifest(BT_ABI_VERSION, std::env::consts::OS));
    if !fixture_library(&dir, &detect_blocks_fixture("n")) {
        return;
    }
    let pack = Pack::open(&dir, true).unwrap();
    let h = pack
        .load(
            "animetext-blocks",
            tmp.path(),
            "fp32",
            "cpu",
            &Default::default(),
        )
        .unwrap();
    let canvas = vec![114u8; 32 * 32 * 3];
    let e = h
        .detect_blocks(&[(&canvas, 32, 32), (&canvas[1..], 32, 32)], 0.3)
        .unwrap_err();
    assert_eq!(e, "canvas 1 has 3071 bytes for 32x32");
}

/// A real pack (`MOKURO_TORCH_PACK`) with fake libtorch libraries first on
/// `LD_LIBRARY_PATH`: the loader must bind the pack's own. Run with
/// `MOKURO_TORCH_PACK=<pack> cargo test -p bunko-engines --test torch_loader -- --ignored`.
#[test]
#[ignore = "needs a real backend pack in MOKURO_TORCH_PACK"]
#[cfg(target_os = "linux")]
fn real_pack_ignores_conflicting_libtorch() {
    let Some(pack) = std::env::var_os("MOKURO_TORCH_PACK") else {
        eprintln!("skipping: MOKURO_TORCH_PACK is not set");
        return;
    };
    let pack = PathBuf::from(pack);
    if std::env::var_os("BT_CONFLICT_CHILD").is_some() {
        let p = Pack::open(&pack, true).expect("pack opens");
        let report = p.devices().expect("devices");
        assert_eq!(report.devices[0].id, "cpu");
        assert!(
            p.foreign_libraries().is_empty(),
            "{:?}",
            p.foreign_libraries()
        );
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let lib = std::fs::canonicalize(pack.join("lib")).unwrap();
        let ours = maps
            .lines()
            .filter(|l| l.contains("/libtorch_cpu.so"))
            .all(|l| l.contains(&*lib.to_string_lossy()));
        assert!(ours, "libtorch_cpu.so not from the pack");
        return;
    }
    // Fake libtorch, libtorch_cpu, libc10 (empty libraries with the real sonames).
    let tmp = tempfile::tempdir().unwrap();
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let src = tmp.path().join("fake.rs");
    std::fs::write(
        &src,
        "#[unsafe(no_mangle)] pub extern \"C\" fn fake_torch() {}\n",
    )
    .unwrap();
    for name in ["libtorch.so", "libtorch_cpu.so", "libc10.so"] {
        let ok = Command::new(&rustc)
            .args(["--edition", "2024", "--crate-type", "cdylib"])
            .arg(format!("-Clink-arg=-Wl,-soname,{name}"))
            .arg("-o")
            .arg(tmp.path().join(name))
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("skipping: cannot build fake libraries");
            return;
        }
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "real_pack_ignores_conflicting_libtorch",
            "--ignored",
            "--nocapture",
        ])
        .env("BT_CONFLICT_CHILD", "1")
        .env("LD_LIBRARY_PATH", tmp.path())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

/// hayai-nova's self-test goldens read through `p` on `device` at patch budget `budget`:
/// (what was read, the goldens' texts). The goldens are libtorch fp32 on the CPU at
/// patch budget 512 (`vulkan_check golden`).
fn read_goldens(
    p: &bunko_engines::EnginePipeline,
    device: &str,
    budget: u32,
) -> Result<(Vec<String>, Vec<String>), String> {
    use base64::Engine as _;
    let golden = p
        .store()
        .ensure_vulkan_golden("hayai-nova")
        .map_err(|e| e.to_string())?;
    let g = bunko_engines::vulkan::Golden::load(&golden)?;
    let crops: Vec<bunko_vlm::CropSet> = g
        .crops
        .iter()
        .map(|c| {
            let b = base64::engine::general_purpose::STANDARD
                .decode(&c.rgb)
                .unwrap();
            bunko_vlm::CropSet::one(
                bunko_vlm::Rgb::from_raw(c.width as usize, c.height as usize, b).unwrap(),
            )
        })
        .collect();
    let rec = p.recognizer_for("hayai-nova", bunko_vlm::Precision::Fp32, device, budget)?;
    let got = rec.read(&crops, None).map_err(|e| e.to_string())?;
    Ok((got, g.crops.iter().map(|c| c.text.clone()).collect()))
}

/// 512 reads the goldens exactly; 384 and 256 (offered in the settings) load into the
/// same 512-patch graphs and read every crop.
fn budgets_read(p: &bunko_engines::EnginePipeline, device: &str) {
    let (got, want) = read_goldens(p, device, 512).unwrap();
    assert_eq!(got, want, "512 reads the goldens");
    eprintln!("512: {}/{} crops read the goldens", want.len(), want.len());
    for budget in [384, 256] {
        let (got, want) = read_goldens(p, device, budget).unwrap();
        assert_eq!(got.len(), want.len());
        let empty = got.iter().filter(|t| t.is_empty()).count();
        let same = got.iter().zip(&want).filter(|(a, b)| a == b).count();
        eprintln!(
            "{budget}: {same}/{} crops as at 512, {empty} empty",
            want.len()
        );
        for (a, b) in got.iter().zip(&want).filter(|(a, b)| a != b) {
            eprintln!("  {budget}: {a:?} (512: {b:?})");
        }
        assert!(
            empty * 10 <= want.len(),
            "{budget}: {empty} crops read nothing"
        );
    }
}

/// hayai-nova on a real libtorch pack at the settings' patch budgets. Run with
/// `MOKURO_TORCH_PACK=<pack> MOKURO_MODELS_ROOT=<models dir> [MOKURO_TEST_DEVICE=gpu:0]
/// cargo test -p bunko-engines --test torch_loader -- --ignored --exact
/// real_pack_reads_hayai_nova_at_every_patch_budget --nocapture` (the models download
/// into the directory when they are not there).
#[test]
#[ignore = "needs a real backend pack in MOKURO_TORCH_PACK and a models directory"]
fn real_pack_reads_hayai_nova_at_every_patch_budget() {
    let (Some(_), Some(models)) = (
        std::env::var_os("MOKURO_TORCH_PACK"),
        std::env::var_os("MOKURO_MODELS_ROOT"),
    ) else {
        eprintln!("skipping: MOKURO_TORCH_PACK or MOKURO_MODELS_ROOT is not set");
        return;
    };
    let device = std::env::var("MOKURO_TEST_DEVICE").unwrap_or_else(|_| "cpu".into());
    let p = bunko_engines::EnginePipeline::new(bunko_engines::EngineConfig::new(
        PathBuf::from(models),
        bunko_engines::Backend::Auto,
    ));
    budgets_read(&p, &device);
}

/// The package of `engine` in the models directory `models` for the device `d` of a pack's
/// report, as the pipeline picks it: a whole one, for the best target the device runs, in
/// the first of `precisions` it computes in. (Its precision, its directory.)
fn package_for<'a>(
    models: &Path,
    engine: &str,
    d: &DeviceEntry,
    precisions: &[&'a str],
) -> Option<(&'a str, PathBuf)> {
    let store =
        bunko_engines::EngineConfig::new(models.to_path_buf(), bunko_engines::Backend::Auto)
            .store();
    precisions
        .iter()
        .filter(|p| d.formats.iter().any(|f| f == *p))
        .find_map(|p| {
            let targets = bunko_ocr::models::torch_targets(&d.kind, &d.arch, &d.isa, p);
            let found = store.locate_torch_package(engine, p, &targets)?;
            Some((*p, found.dir))
        })
}

/// A device's package among those of others: neither the name of the folder above nor
/// another architecture's package counts, nor one that lacks a graph.
#[test]
fn a_package_is_picked_for_the_device_of_the_report() {
    let name = "a_package_is_picked_for_the_device_of_the_report";
    // Packages of the developer's own would go first.
    let without = |c: &mut Command| {
        c.env_remove(bunko_ocr::models::TORCH_MODELS_DIR_ENV);
    };
    if !in_child_as(name, Some(Duration::from_secs(30)), without) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let models = tmp.path().join("test-cpu-rocm-models");
    let os = std::env::consts::OS;
    let put = |precision: &str, target: &str, graphs: &[&str]| {
        let rel = format!("torch/hayai-nova/{precision}/{os}-{target}");
        let dir = models.join(rel);
        std::fs::create_dir_all(&dir).unwrap();
        for w in ["weights-vision.safetensors", "weights-decoder.safetensors"] {
            std::fs::write(dir.parent().unwrap().join(w), "").unwrap();
        }
        for g in graphs {
            std::fs::write(dir.join(format!("{g}.pt2")), "").unwrap();
        }
        dir
    };
    let whole = ["vision", "prefill", "step"];
    put("fp32", "rocm-gfx1100", &whole);
    put("fp32", "cpu-x86_64-v3", &whole);
    put("bf16", "cuda-sm_80", &whole[..2]);
    let older = put("bf16", "cuda-sm_75", &whole);
    let mine = put("fp32", "rocm-gfx1030", &whole);
    let device = |kind: &str, arch: &str, formats: &[&str]| DeviceEntry {
        kind: kind.into(),
        arch: arch.into(),
        formats: formats.iter().map(|f| f.to_string()).collect(),
        ..Default::default()
    };
    let pick = |d| package_for(&models, "hayai-nova", &d, &["bf16", "fp32"]);
    let all = ["fp32", "fp16", "bf16"];
    assert_eq!(pick(device("rocm", "gfx1030", &all)), Some(("fp32", mine)));
    assert_eq!(pick(device("cuda", "sm_86", &all)), Some(("bf16", older)));
    assert_eq!(pick(device("cuda", "sm_86", &["fp32"])), None);
    assert_eq!(pick(device("rocm", "gfx1201", &all)), None);
}

/// Every file and folder under `dir`, with its size and time of change.
fn tree(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            if m.is_dir() {
                todo.push(e.path());
            }
            out.push((e.path(), m.len(), m.modified().unwrap()));
        }
    }
    out.sort();
    out
}

/// hayai-nova loaded and freed 130 times on a real libtorch pack leaves nothing behind: no
/// live object in the pack (one that counts them: from 0.8.0-beta.4 on), and a C heap whose
/// low points stay level (glibc only; elsewhere it says that it did not check). The low
/// points, because on an AMD card the heap climbs until the pack replaces its copy stream
/// (every 50 loads or so) and then falls back. The models directory is only read. In a
/// process of its own with the program's GPU settings. By hand:
/// `MOKURO_TORCH_PACK=<pack> MOKURO_MODELS_ROOT=<models dir> [MOKURO_TEST_DEVICE=gpu:0]
/// cargo test -p bunko-engines --test torch_loader -- --ignored --exact
/// real_pack_loads_leave_nothing_behind --nocapture`.
#[test]
#[ignore = "needs a real backend pack in MOKURO_TORCH_PACK and hayai-nova's models"]
fn real_pack_loads_leave_nothing_behind() {
    let (Some(pack), Some(models)) = (
        std::env::var_os("MOKURO_TORCH_PACK"),
        std::env::var_os("MOKURO_MODELS_ROOT"),
    ) else {
        eprintln!("skipping: MOKURO_TORCH_PACK or MOKURO_MODELS_ROOT is not set");
        return;
    };
    let name = "real_pack_loads_leave_nothing_behind";
    if !in_child_as(name, None, as_the_program) {
        return;
    }
    let missing = bunko_torch::abi::missing_gpu_env();
    assert!(missing.is_empty(), "not as the program runs: {missing:?}");
    let models = PathBuf::from(models);
    let device = std::env::var("MOKURO_TEST_DEVICE").unwrap_or_else(|_| "cpu".into());
    let pack = Pack::open(&PathBuf::from(pack), device == "cpu").unwrap_or_else(|e| panic!("{e}"));
    let report = pack.devices().unwrap();
    let entry = report.devices.iter().find(|d| d.id == device);
    let entry = entry.unwrap_or_else(|| panic!("no {device} in {report:?}"));
    let (precision, package) = package_for(&models, "hayai-nova", entry, &["bf16", "fp32"])
        .unwrap_or_else(|| panic!("no hayai-nova package for {entry:?}"));
    println!("{}", package.display());

    let before = tree(&models);
    // Zipped graphs are unpacked here, not beside the models.
    let cache = tempfile::tempdir().unwrap();
    let file = |n: &str| Some(models.join(n).to_string_lossy().into_owned());
    let opts = bunko_torch::abi::LoadOptions {
        tokenizer: file("hayai-nova_tokenizer.json").unwrap(),
        pos_table: file("hayai-nova_pos_table.npy"),
        embeddings: file("hayai-nova_token_embeddings.npy"),
        cache_dir: Some(cache.path().to_string_lossy().into_owned()),
        ..Default::default()
    };
    let live = || pack.live_objects().expect("the pack counts").unwrap();
    let nothing = LiveObjects {
        weight_handles: Some(0),
        ..Default::default()
    };
    // The lowest reading of loads 11 to 70, and of loads 71 to 130.
    let mut low = [None::<i64>; 2];
    for n in 1..=130 {
        let h = pack
            .load("hayai-nova", &package, precision, &device, &opts)
            .unwrap();
        let held = live();
        assert_eq!(held.engines, 1);
        assert!(
            held.packages > 0 && held.weight_handles > Some(0),
            "{held:?}"
        );
        drop(h);
        assert_eq!(live(), nothing, "after load {n}");
        if let Some(now) = heap::heap_in_use().filter(|_| n > 10) {
            let half = &mut low[(n - 11) / 60];
            *half = Some(half.map_or(now, |low| low.min(now)));
        }
    }
    // A load that fails once its graphs are there writes nothing to the models either.
    let bad = bunko_torch::abi::LoadOptions {
        tokenizer: file("no-tokenizer.json").unwrap(),
        ..opts
    };
    let failed = pack.load("hayai-nova", &package, precision, &device, &bad);
    assert!(failed.is_err());
    assert_eq!(live(), nothing, "after a load that failed");
    assert!(before == tree(&models), "the models directory was changed");
    let [Some(first), Some(second)] = low else {
        println!("the C heap cannot be read here: not checked");
        return;
    };
    let per_load = (second - first) / 60;
    println!("{per_load} bytes a load over loads 11 to 130");
    assert!(per_load <= 4096, "{per_load} bytes a load");
}

/// The same on a Vulkan pack (ncnn). Run with
/// `MOKURO_VULKAN_PACK=<pack> MOKURO_MODELS_ROOT=<models dir> MOKURO_BACKENDS_DIR=<scratch>
/// [MOKURO_TEST_DEVICE=gpu:0] cargo test -p bunko-engines --test torch_loader -- --ignored
/// --exact vulkan_pack_reads_hayai_nova_at_every_patch_budget --nocapture`.
#[test]
#[ignore = "needs a real Vulkan pack in MOKURO_VULKAN_PACK and a models directory"]
fn vulkan_pack_reads_hayai_nova_at_every_patch_budget() {
    let (Some(_), Some(models)) = (
        std::env::var_os("MOKURO_VULKAN_PACK"),
        std::env::var_os("MOKURO_MODELS_ROOT"),
    ) else {
        eprintln!("skipping: MOKURO_VULKAN_PACK or MOKURO_MODELS_ROOT is not set");
        return;
    };
    let device = std::env::var("MOKURO_TEST_DEVICE").unwrap_or_else(|_| "gpu:0".into());
    let cfg =
        bunko_engines::EngineConfig::new(PathBuf::from(models), bunko_engines::Backend::Vulkan);
    budgets_read(&bunko_engines::EnginePipeline::new(cfg), &device);
}

/// charspot-small through a real pack's `bt_load` and `bt_read_chars` against the
/// authors' ONNX model on the CPU: every crop of `MOKURO_CHARSPOT_PARITY_EXPECTED`
/// (`tools/textbox_export/charspot_reference.py`'s rows, crops in
/// `MOKURO_CHARSPOT_PARITY_CROPS`) must read the same text and characters, every box
/// coordinate within 0.5 px. Also: an empty crop reads `""` with no characters, and a
/// crop's text is its characters joined. The variables are this test's own:
/// `MOKURO_TORCH_PACK`, `MOKURO_CHARSPOT_TORCH_PACKAGE` (the dir holding `dense.pt2` and
/// `tail.pt2`), `MOKURO_CHARSPOT_WEIGHTS` (the authors' `model.safetensors`),
/// `MOKURO_CHARSPOT_VOCAB`, and optionally `MOKURO_TEST_DEVICE` (default `gpu:0`) and
/// `MOKURO_CHARSPOT_MAX_BATCH` (the canvas batch cap). Run it alone:
/// `cargo test -p bunko-engines --features torch --release --test torch_loader -- --ignored --exact real_pack_reads_charspot_small --nocapture`.
#[test]
#[ignore = "needs a real backend pack, a charspot-small package, its weights and crops (env vars)"]
fn real_pack_reads_charspot_small() {
    let var =
        |k: &str| PathBuf::from(std::env::var_os(k).unwrap_or_else(|| panic!("{k} is not set")));
    let pack_dir = var("MOKURO_TORCH_PACK");
    let package = var("MOKURO_CHARSPOT_TORCH_PACKAGE");
    let crops = var("MOKURO_CHARSPOT_PARITY_CROPS");
    let device = std::env::var("MOKURO_TEST_DEVICE").unwrap_or_else(|_| "gpu:0".into());
    let max_batch = std::env::var("MOKURO_CHARSPOT_MAX_BATCH")
        .ok()
        .map(|v| v.parse::<u32>().expect("MOKURO_CHARSPOT_MAX_BATCH"));
    let expected = std::fs::read_to_string(var("MOKURO_CHARSPOT_PARITY_EXPECTED")).unwrap();
    let rows: Vec<serde_json::Value> = expected
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!rows.is_empty(), "no expected rows");

    let pack = Pack::open(&pack_dir, false).unwrap_or_else(|e| panic!("{e}"));
    assert!(pack.reads_chars(), "the pack has no bt_read_chars");
    let cache = tempfile::tempdir().unwrap();
    let opts = bunko_torch::abi::LoadOptions {
        tokenizer: var("MOKURO_CHARSPOT_VOCAB").to_string_lossy().into_owned(),
        weights: Some(vec![
            var("MOKURO_CHARSPOT_WEIGHTS")
                .to_string_lossy()
                .into_owned(),
        ]),
        cache_dir: Some(cache.path().to_string_lossy().into_owned()),
        max_batch,
        threads: 8,
        ..Default::default()
    };
    let h = pack
        .load("charspot-small", &package, "fp32", &device, &opts)
        .unwrap_or_else(|e| panic!("{e}"));
    let info = h.info().unwrap();
    eprintln!("{info:?}");
    assert!(info.batch >= 1 && info.weights > 0, "{info:?}");

    // An empty crop between two real ones keeps its place and reads nothing.
    let img = |file: &str| {
        image::open(crops.join(file))
            .unwrap_or_else(|e| panic!("{file}: {e}"))
            .to_rgb8()
    };
    let file = |r: &serde_json::Value| r["file"].as_str().unwrap().to_string();
    let (a, b) = (img(&file(&rows[0])), img(&file(&rows[rows.len() - 1])));
    let r = h
        .read_chars(&[
            (a.as_raw(), a.width(), a.height()),
            (&[], 0, 7),
            (b.as_raw(), b.width(), b.height()),
        ])
        .unwrap();
    assert_eq!(r.len(), 3);
    assert_eq!(
        (r[1].text.as_str(), r[1].chars.as_deref()),
        ("", Some(&[][..]))
    );
    assert_eq!(r[0].text, rows[0]["text"].as_str().unwrap());

    let (mut same, mut differ, mut worst) = (0usize, Vec::new(), 0f64);
    let t0 = std::time::Instant::now();
    for chunk in rows.chunks(64) {
        let images: Vec<_> = chunk.iter().map(|r| img(&file(r))).collect();
        let raw: Vec<(&[u8], u32, u32)> = images
            .iter()
            .map(|i| (i.as_raw().as_slice(), i.width(), i.height()))
            .collect();
        let got = h.read_chars(&raw).unwrap();
        assert_eq!(got.len(), chunk.len(), "one result per crop");
        for (want, read) in chunk.iter().zip(&got) {
            let chars = read.chars.as_ref().expect("charspot answers characters");
            let joined: String = chars.iter().map(|c| c.0.as_str()).collect();
            assert_eq!(
                read.text,
                joined,
                "{}: text is the characters joined",
                file(want)
            );
            let wc = want["chars"].as_array().unwrap();
            let mut ok = read.text == want["text"].as_str().unwrap() && chars.len() == wc.len();
            if ok {
                for (c, w) in chars.iter().zip(wc) {
                    ok &= c.0 == w[0].as_str().unwrap();
                    for (g, k) in [c.1, c.2, c.3, c.4].into_iter().zip(1..5) {
                        let d = (f64::from(g) - w[k].as_f64().unwrap()).abs();
                        worst = worst.max(d);
                        ok &= d <= 0.5;
                    }
                }
            }
            if ok {
                same += 1;
            } else {
                differ.push(format!(
                    "{}: {:?} ({} chars) != {:?} ({} chars)",
                    file(want),
                    read.text,
                    chars.len(),
                    want["text"],
                    wc.len()
                ));
            }
        }
    }
    eprintln!(
        "charspot-small on {device} (batch {}): {same} of {} crops the same, largest box move {worst:.2e} px, {:.1}s",
        info.batch,
        rows.len(),
        t0.elapsed().as_secs_f64()
    );
    assert!(
        differ.is_empty(),
        "{same} of {} the same; {} differ: {differ:#?}",
        rows.len(),
        differ.len()
    );
}
