//! Where ONNX Runtime comes from.
//!
//! On x86_64 Windows and Linux the program carries Microsoft's official ONNX Runtime
//! library inside itself (build.rs) and loads it the first time anything asks for ONNX
//! Runtime ([`ensure`]). ort-sys's static build for these targets is compiled for
//! AVX2-class CPUs, and its C++ static initialisers run before `main`, so a program linked
//! with it does not even print `--version` on an older CPU. Microsoft's build is compiled
//! for baseline x86-64 and chooses its fast kernels from CPUID at run time.
//!
//! * Linux: the library goes into an anonymous memory file (`memfd_create`) and is opened
//!   from there, so nothing is written to disk. Where the kernel refuses executable memory
//!   files, it falls back to the cache file below.
//! * Windows: it is written once to `%LOCALAPPDATA%\mokuro-bunko\onnxruntime\`, named by
//!   version and digest, and checked against that digest before every load. Its C++
//!   runtime DLLs come from beside the program, as the program's own do.
//!
//! Every other target links ort-sys's static build, and [`ensure`] has nothing to do.
//!
//! Every way into `ort` in this workspace calls [`ensure`] first (the session builder,
//! the device catalog, `bunko_engines::runtime`): with the library not loaded yet, `ort`
//! would look for a system copy by its bare name (Windows has an older one in System32)
//! and panic.

use crate::error::{Error, Result};

/// The ONNX Runtime version this build runs (e.g. `1.28.0`).
pub fn version() -> String {
    #[cfg(bunko_ort_embedded)]
    {
        env!("BUNKO_ORT_VERSION").to_string()
    }
    #[cfg(not(bunko_ort_embedded))]
    {
        // SAFETY: `OrtGetApiBase` is ONNX Runtime's C entry point (statically linked by
        // ort-sys here); the returned struct and string are static.
        unsafe {
            let base = ort::sys::OrtGetApiBase();
            if base.is_null() {
                return "unknown".into();
            }
            let s = ((*base).GetVersionString)();
            if s.is_null() {
                return "unknown".into();
            }
            std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned()
        }
    }
}

/// Whether ONNX Runtime is carried inside the program (rather than linked statically).
pub const EMBEDDED: bool = cfg!(bunko_ort_embedded);

/// Load ONNX Runtime once. Safe to call from any thread, any number of times; a failure
/// is remembered and returned again (as [`Error::Invalid`]) without a second try.
pub fn ensure() -> Result<()> {
    #[cfg(bunko_ort_embedded)]
    {
        static LOADED: std::sync::OnceLock<std::result::Result<(), String>> =
            std::sync::OnceLock::new();
        LOADED.get_or_init(embedded::load).clone().map_err(|e| {
            Error::Invalid(format!(
                "ONNX Runtime {} could not be loaded: {e}",
                version()
            ))
        })
    }
    #[cfg(not(bunko_ort_embedded))]
    {
        let _ = Error::Invalid;
        Ok(())
    }
}

#[cfg(bunko_ort_embedded)]
mod embedded {
    use std::path::{Path, PathBuf};

    use sha2::{Digest, Sha256};

    /// The library, as build.rs left it.
    #[cfg(windows)]
    static LIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/onnxruntime/onnxruntime.dll"));
    #[cfg(not(windows))]
    static LIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/onnxruntime/libonnxruntime.so"));
    const SHA256: &str = env!("BUNKO_ORT_SHA256");
    const VERSION: &str = env!("BUNKO_ORT_VERSION");

    pub(super) fn load() -> Result<(), String> {
        let path = place()?;
        ort::init_from(&path).map(drop).map_err(|e| e.to_string())?;
        tracing::debug!(path = %path.display(), "ONNX Runtime {VERSION} loaded");
        Ok(())
    }

    /// A path the library can be opened from.
    fn place() -> Result<PathBuf, String> {
        #[cfg(target_os = "linux")]
        match memfd() {
            Ok(p) => return Ok(p),
            Err(e) => tracing::debug!("ONNX Runtime: no memory file ({e}); using the cache folder"),
        }
        cache_file()
    }

    /// Linux: an anonymous memory file holding the library, as `/proc/self/fd/<n>`. The
    /// descriptor stays open for the life of the process (the loader maps it once; the
    /// path must stay valid until then, and a few dozen bytes of kernel state are cheap).
    #[cfg(target_os = "linux")]
    fn memfd() -> Result<PathBuf, String> {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        const MFD_EXEC: libc::c_uint = 0x10;
        let name = c"onnxruntime";
        // MFD_EXEC (Linux 6.3+) says plainly that the file will be mapped executable;
        // older kernels refuse the flag, so try without it then.
        // SAFETY: `name` is a NUL-terminated string; the flags are plain integers.
        let mut fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | MFD_EXEC) };
        if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            // SAFETY: as above.
            fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        }
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: `fd` is a fresh descriptor this function owns.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(LIB).map_err(|e| e.to_string())?;
        let path = PathBuf::from(format!("/proc/self/fd/{fd}"));
        if !path.exists() {
            return Err("/proc is not mounted".into());
        }
        // Kept open: see the doc comment.
        std::mem::forget(file);
        Ok(path)
    }

    /// The library in the user's cache folder, written there when missing or not what it
    /// should be, and checked against its digest before it is used.
    fn cache_file() -> Result<PathBuf, String> {
        cache_file_in(&cache_dir())
    }

    fn cache_file_in(dir: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = if cfg!(windows) {
            format!("onnxruntime-{VERSION}-{}.dll", &SHA256[..16])
        } else {
            format!("libonnxruntime-{VERSION}-{}.so", &SHA256[..16])
        };
        let path = dir.join(&name);
        if matches(&path) {
            return Ok(path);
        }
        let tmp = dir.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&tmp, LIB).map_err(|e| format!("{}: {e}", tmp.display()))?;
        match std::fs::rename(&tmp, &path) {
            Ok(()) if matches(&path) => Ok(path),
            // Another process holds a bad copy open (Windows), or replaced it meanwhile:
            // this process uses its own copy.
            _ if tmp.exists() && matches(&tmp) => Ok(tmp),
            _ => Err(format!("{} could not be written", path.display())),
        }
    }

    fn matches(path: &Path) -> bool {
        std::fs::read(path).is_ok_and(|b| {
            let d = Sha256::digest(&b);
            hex::encode(d) == SHA256
        })
    }

    fn cache_dir() -> PathBuf {
        let var = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let base = if cfg!(windows) {
            var("LOCALAPPDATA")
        } else {
            var("XDG_CACHE_HOME").or_else(|| var("HOME").map(|h| h.join(".cache")))
        };
        base.unwrap_or_else(std::env::temp_dir)
            .join("mokuro-bunko")
            .join("onnxruntime")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The library carried inside is the one build.rs checked.
        #[test]
        fn carried_library_matches_its_digest() {
            assert_eq!(hex::encode(Sha256::digest(LIB)), SHA256);
        }

        /// The cache file is written once, reused while it matches, and rewritten when it
        /// does not.
        #[test]
        fn cache_file_is_checked_and_repaired() {
            let dir = tempfile::tempdir().unwrap();
            let p = cache_file_in(dir.path()).unwrap();
            assert!(p.starts_with(dir.path()));
            assert!(matches(&p));
            std::fs::write(&p, b"not a library").unwrap();
            assert!(!matches(&p));
            assert_eq!(cache_file_in(dir.path()).unwrap(), p);
            assert!(matches(&p));
        }
    }
}
