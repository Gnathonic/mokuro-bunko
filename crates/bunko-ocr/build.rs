//! Microsoft's official ONNX Runtime, carried inside the program on x86_64 Windows and
//! Linux (`runtime::library`).
//!
//! The static ONNX Runtime ort-sys downloads for these targets is compiled for AVX2-class
//! CPUs throughout (BMI2 and AVX in its C++ static initialisers), so a program linking it
//! dies before `main` on older x86-64 CPUs. Microsoft's own build is compiled for the
//! baseline and picks its fast kernels (MLAS) from CPUID at run time. This script fetches
//! that build's archive from the ONNX Runtime GitHub release, checks it against the digest
//! pinned below, and leaves the library (plus its licence and notice files) in
//! `$OUT_DIR/onnxruntime/`, where `runtime::library` takes it with `include_bytes!`.
//! `xtask dist` takes the notice files from there for THIRD-PARTY-LICENSES.md.
//!
//! The archive is kept in a cache folder (`$BUNKO_ORT_CACHE`, else
//! `<user cache>/mokuro-bunko/build/onnxruntime`), so it is downloaded once per machine.
//! An offline build puts the archive there by hand; it is checked all the same.
//!
//! Other targets (macOS, Android, wasm) keep ort-sys's static build: nothing happens
//! here. The `cfg` must match the `load-dynamic` target section of Cargo.toml.

use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The ONNX Runtime version ort 2.0.0-rc.13 is written against (its C API 24 and up).
const VERSION: &str = "1.28.0";

/// One target's archive: its name on the release, its digest, the library inside it and
/// that library's own digest (checked again by the program before every load).
struct Dist {
    archive: &'static str,
    archive_sha256: &'static str,
    lib: &'static str,
    lib_sha256: &'static str,
}

const LINUX_X64: Dist = Dist {
    archive: "onnxruntime-linux-x64-1.28.0.tgz",
    archive_sha256: "a3e1b79d7bb1bf09696ce675f49e4064e6c81f6202b8225624fff0e93f8d6407",
    lib: "lib/libonnxruntime.so.1.28.0",
    lib_sha256: "1461ef7cc3d9e49982591721683cc3e3a55580aeca9a5254e7aac47b75ee4bab",
};

const WINDOWS_X64: Dist = Dist {
    archive: "onnxruntime-win-x64-1.28.0.zip",
    archive_sha256: "abef733dacbe2f571547a7150b479b5cb9cc0df22f96c24983a42cadb1b4f8bc",
    lib: "lib/onnxruntime.dll",
    lib_sha256: "18370c375f07357fa5874344a9d9ac17e6b6fe1eb18b1dd209d79483b4470257",
};

/// The licence and notice files shipped with the library (THIRD-PARTY-LICENSES.md).
const NOTICES: &[&str] = &["LICENSE", "ThirdPartyNotices.txt"];

fn main() {
    println!("cargo:rustc-check-cfg=cfg(bunko_ort_embedded)");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=BUNKO_ORT_CACHE");
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let dist = match (
        env("CARGO_CFG_TARGET_ARCH").as_str(),
        env("CARGO_CFG_TARGET_OS").as_str(),
        env("CARGO_CFG_TARGET_ENV").as_str(),
    ) {
        ("x86_64", "linux", "gnu") => LINUX_X64,
        ("x86_64", "windows", "msvc") => WINDOWS_X64,
        _ => return,
    };
    let out = PathBuf::from(env("OUT_DIR")).join("onnxruntime");
    if let Err(e) = prepare(&dist, &out) {
        panic!(
            "bunko-ocr: could not prepare ONNX Runtime {VERSION} ({}): {e}",
            dist.archive
        );
    }
    println!("cargo:rustc-cfg=bunko_ort_embedded");
}

/// The library and notices in `out`, from the cached (or freshly downloaded) archive.
fn prepare(dist: &Dist, out: &Path) -> Result<(), String> {
    let bytes = cached_archive(dist)?;
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let root = dist
        .archive
        .strip_suffix(".tgz")
        .or_else(|| dist.archive.strip_suffix(".zip"))
        .expect("archive name");
    let mut wanted: Vec<(String, PathBuf)> = vec![(
        format!("{root}/{}", dist.lib),
        out.join(lib_file_name(dist)),
    )];
    for n in NOTICES {
        wanted.push((format!("{root}/{n}"), out.join(n)));
    }
    let mut found = 0;
    let mut take = |name: &str, data: &mut dyn Read| -> Result<(), String> {
        if let Some((_, dest)) = wanted.iter().find(|(n, _)| n == name) {
            let mut buf = Vec::new();
            data.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            std::fs::write(dest, buf).map_err(|e| format!("{}: {e}", dest.display()))?;
            found += 1;
        }
        Ok(())
    };
    if dist.archive.ends_with(".tgz") {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        for entry in tar.entries().map_err(|e| e.to_string())? {
            let mut entry = entry.map_err(|e| e.to_string())?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let name = entry
                .path()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned();
            take(&name, &mut entry)?;
        }
    } else {
        let mut zip =
            zip::ZipArchive::new(std::io::Cursor::new(&bytes[..])).map_err(|e| e.to_string())?;
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
            if !f.is_file() {
                continue;
            }
            let name = f.name().map_err(|e| e.to_string())?.into_owned();
            take(&name, &mut f)?;
        }
    }
    if found != wanted.len() {
        return Err(format!(
            "the archive lacks some of {:?}",
            wanted.iter().map(|(n, _)| n).collect::<Vec<_>>()
        ));
    }
    let lib = out.join(lib_file_name(dist));
    let got = sha256(&std::fs::read(&lib).map_err(|e| e.to_string())?);
    if got != dist.lib_sha256 {
        return Err(format!(
            "{} has sha256 {got}, expected {}",
            dist.lib, dist.lib_sha256
        ));
    }
    // The program checks the library it writes out against this digest before each load.
    println!("cargo:rustc-env=BUNKO_ORT_SHA256={got}");
    println!("cargo:rustc-env=BUNKO_ORT_VERSION={VERSION}");
    Ok(())
}

fn lib_file_name(dist: &Dist) -> &'static str {
    if dist.lib.ends_with(".dll") {
        "onnxruntime.dll"
    } else {
        "libonnxruntime.so"
    }
}

/// The archive's bytes, verified, from the cache folder; downloaded there first when
/// missing. The bytes returned are the ones that were checked (the file is not read a
/// second time).
fn cached_archive(dist: &Dist) -> Result<Vec<u8>, String> {
    let dir = match std::env::var_os("BUNKO_ORT_CACHE").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => user_cache()
            .ok_or("no cache folder (set BUNKO_ORT_CACHE)")?
            .join("mokuro-bunko/build/onnxruntime"),
    };
    let path = dir.join(dist.archive);
    println!("cargo:rerun-if-changed={}", path.display());
    if let Ok(bytes) = std::fs::read(&path) {
        if sha256(&bytes) == dist.archive_sha256 {
            return Ok(bytes);
        }
        println!(
            "cargo:warning=cached {} does not match its digest; downloading it again",
            path.display()
        );
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let url = format!(
        "https://github.com/microsoft/onnxruntime/releases/download/v{VERSION}/{}",
        dist.archive
    );
    let bytes = download(&url)?;
    let got = sha256(&bytes);
    if got != dist.archive_sha256 {
        return Err(format!(
            "{url} has sha256 {got}, expected {}",
            dist.archive_sha256
        ));
    }
    let tmp = dir.join(format!(".{}.{}", dist.archive, std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(bytes)
}

/// [`download_once`], tried up to four times: GitHub's release downloads answer with an
/// occasional 5xx or a dropped connection.
fn download(url: &str) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for wait in [0, 2, 5, 10] {
        if wait > 0 {
            println!("cargo:warning=bunko-ocr: {last}; trying again in {wait} s");
            std::thread::sleep(std::time::Duration::from_secs(wait));
        }
        match download_once(url) {
            Ok(bytes) => return Ok(bytes),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn download_once(url: &str) -> Result<Vec<u8>, String> {
    let resp = ureq::get(url).call().map_err(|e| format!("{url}: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_body()
        .into_with_config()
        .limit(256 * 1024 * 1024)
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{url}: {e}"))?;
    Ok(bytes)
}

fn user_cache() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Caches"))
    } else {
        var("XDG_CACHE_HOME").or_else(|| var("HOME").map(|h| h.join(".cache")))
    }
}

fn sha256(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    d.iter().map(|b| format!("{b:02x}")).collect()
}
