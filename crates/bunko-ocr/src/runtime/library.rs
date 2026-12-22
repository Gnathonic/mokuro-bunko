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
//!   through `/proc/self/fd`, so nothing is written to disk. There is no other way: where
//!   the kernel refuses the memory file, its executable mapping or `/proc`, the error says
//!   which, and OCR with ONNX models is unavailable on that system.
//! * Windows: it is written once to `%LOCALAPPDATA%\mokuro-bunko\onnxruntime\` (or, when
//!   `MOKURO_RUNTIME_CACHE` names a folder, to `onnxruntime\` in that), named by
//!   version and digest. Before every load the file is opened with writes and deletion
//!   shared to nobody, checked against that digest through that handle, and held so until
//!   it is loaded. It is loaded first with `LoadLibraryExW`, its dependencies (the C++
//!   runtime DLLs) searched for only beside the program and in System32, and stays
//!   loaded; `ort` then gets the same path.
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
                "ONNX Runtime {} could not be loaded: {e}. OCR with ONNX models is \
                 unavailable on this system",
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
    /// The library, as build.rs left it.
    #[cfg(windows)]
    static LIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/onnxruntime/onnxruntime.dll"));
    #[cfg(not(windows))]
    static LIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/onnxruntime/libonnxruntime.so"));
    #[cfg(any(test, windows))]
    const SHA256: &str = env!("BUNKO_ORT_SHA256");
    const VERSION: &str = env!("BUNKO_ORT_VERSION");

    #[cfg(target_os = "linux")]
    pub(super) use linux::load;
    #[cfg(windows)]
    pub(super) use windows::load;

    #[cfg(any(test, windows))]
    fn digest_matches(bytes: &[u8]) -> bool {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes)) == SHA256
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use std::path::{Path, PathBuf};

        use super::{LIB, VERSION};

        pub(in super::super) fn load() -> Result<(), String> {
            let path = in_memory(Path::new("/proc/self/fd"))?;
            ort::init_from(&path).map(drop).map_err(|e| e.to_string())?;
            tracing::debug!(path = %path.display(), "ONNX Runtime {VERSION} loaded");
            Ok(())
        }

        /// An anonymous memory file holding the library, as `<fd_dir>/<n>` (`fd_dir` is
        /// `/proc/self/fd`). The descriptor stays open for the life of the process (the
        /// loader maps it once; the path must stay valid until then, and a few dozen bytes
        /// of kernel state are cheap).
        pub(super) fn in_memory(fd_dir: &Path) -> Result<PathBuf, String> {
            use std::io::Write;
            use std::os::fd::{FromRawFd, IntoRawFd};
            if !fd_dir.is_dir() {
                return Err(format!(
                    "{} is missing (/proc is not mounted), and the library is loaded \
                     through it",
                    fd_dir.display()
                ));
            }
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
                return Err(format!(
                    "the kernel refused a memory file for it (memfd_create: {})",
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: `fd` is a fresh descriptor this function owns.
            let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
            file.write_all(LIB)
                .map_err(|e| format!("writing the memory file: {e}"))?;
            // Kept open: see the doc comment.
            Ok(fd_dir.join(file.into_raw_fd().to_string()))
        }
    }

    #[cfg(windows)]
    mod windows {
        use std::fs::File;
        use std::io::Read;
        use std::path::{Path, PathBuf};

        use super::{LIB, SHA256, VERSION, digest_matches};

        /// The C++ runtime DLLs the library imports. They ship beside the program (the
        /// release zip) or come with Microsoft's Visual C++ Redistributable (System32).
        pub(super) const VC_RUNTIME: [&str; 4] = [
            "MSVCP140.dll",
            "MSVCP140_1.dll",
            "VCRUNTIME140.dll",
            "VCRUNTIME140_1.dll",
        ];

        pub(in super::super) fn load() -> Result<(), String> {
            let dir = cache_dir()?;
            // Held, with writes and deletion shared to nobody, until the library is loaded.
            let (path, held) = cache_file_in(&dir)?;
            restricted_load(&path)?;
            ort::init_from(&path).map(drop).map_err(|e| e.to_string())?;
            drop(held);
            tracing::debug!(path = %path.display(), "ONNX Runtime {VERSION} loaded");
            Ok(())
        }

        pub(super) fn file_name() -> String {
            format!("onnxruntime-{VERSION}-{}.dll", &SHA256[..16])
        }

        /// The library's file in `dir`, written there when missing or not what it should be,
        /// and the handle its bytes were checked through (see [`held`]).
        pub(super) fn cache_file_in(dir: &Path) -> Result<(PathBuf, File), String> {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = dir.join(file_name());
            if let Some(f) = held(&path) {
                return Ok((path, f));
            }
            let tmp = Temp(dir.join(format!(
                ".{}.{}.{}",
                file_name(),
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos())
            )));
            {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp.0)
                    .map_err(|e| format!("{}: {e}", tmp.0.display()))?;
                f.write_all(LIB)
                    .map_err(|e| format!("{}: {e}", tmp.0.display()))?;
            }
            let renamed = std::fs::rename(&tmp.0, &path);
            drop(tmp);
            match (renamed, held(&path)) {
                // Written, or another process wrote it first (its copy checks out).
                (_, Some(f)) => Ok((path, f)),
                (Err(e), None) => Err(format!("{} could not be replaced: {e}", path.display())),
                (Ok(()), None) => Err(format!(
                    "{} does not hold the library after it was written",
                    path.display()
                )),
            }
        }

        /// The file at `path`, opened with writes and deletion shared to nobody, when its
        /// bytes (read through that handle) match the digest.
        pub(super) fn held(path: &Path) -> Option<File> {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(path)
                .ok()?;
            let mut bytes = Vec::with_capacity(LIB.len());
            f.read_to_end(&mut bytes).ok()?;
            digest_matches(&bytes).then_some(f)
        }

        /// A temporary file, removed when dropped (renamed away, it is already gone).
        struct Temp(PathBuf);

        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        /// Load the library with its dependencies searched for only beside the program and
        /// in System32, and keep it loaded for the life of the process.
        pub(super) fn restricted_load(path: &Path) -> Result<(), String> {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::System::LibraryLoader::{
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
            };
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: `wide` is a NUL-terminated path; the module is never freed.
            let module = unsafe {
                LoadLibraryExW(
                    wide.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if !module.is_null() {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            let mut msg = format!("{}: Windows error {err}", path.display());
            // ERROR_MOD_NOT_FOUND: a dependency is missing.
            if err.raw_os_error() == Some(126) {
                let missing = missing(&VC_RUNTIME);
                if !missing.is_empty() {
                    msg.push_str(&format!(
                        "; {} not found beside the program or in System32 (they come in \
                         the program's zip, or with Microsoft's Visual C++ Redistributable)",
                        missing.join(", ")
                    ));
                }
            }
            Err(msg)
        }

        /// Which of `names` cannot be loaded from beside the program or System32.
        pub(super) fn missing<'a>(names: &[&'a str]) -> Vec<&'a str> {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Foundation::FreeLibrary;
            use windows_sys::Win32::System::LibraryLoader::{
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
            };
            names
                .iter()
                .copied()
                .filter(|n| {
                    let wide: Vec<u16> = std::ffi::OsStr::new(n)
                        .encode_wide()
                        .chain(Some(0))
                        .collect();
                    // SAFETY: `wide` is a NUL-terminated name; a loaded module is freed.
                    unsafe {
                        let m = LoadLibraryExW(
                            wide.as_ptr(),
                            std::ptr::null_mut(),
                            LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                        );
                        if m.is_null() {
                            true
                        } else {
                            FreeLibrary(m);
                            false
                        }
                    }
                })
                .collect()
        }

        /// `onnxruntime` in `MOKURO_RUNTIME_CACHE` (a portable copy sets it to a folder of
        /// its own), else in `%LOCALAPPDATA%\mokuro-bunko`. Err: the one used is no full
        /// path (named).
        fn cache_dir() -> Result<PathBuf, String> {
            cache_dir_from(
                std::env::var_os("MOKURO_RUNTIME_CACHE"),
                std::env::var_os("LOCALAPPDATA"),
            )
        }

        pub(super) fn cache_dir_from(
            cache: Option<std::ffi::OsString>,
            local: Option<std::ffi::OsString>,
        ) -> Result<PathBuf, String> {
            let (base, from) = match cache.filter(|v| !v.is_empty()) {
                Some(dir) => (PathBuf::from(dir), "MOKURO_RUNTIME_CACHE"),
                None => (
                    PathBuf::from(local.unwrap_or_default()).join("mokuro-bunko"),
                    "LOCALAPPDATA",
                ),
            };
            if base.is_absolute() {
                Ok(base.join("onnxruntime"))
            } else {
                Err(format!("{from} is not set to a full path"))
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The library carried inside is the one build.rs checked.
        #[test]
        fn carried_library_matches_its_digest() {
            assert!(digest_matches(LIB));
        }

        /// Windows: the folder that was asked for comes before the user's, and an error
        /// names the setting that is wrong.
        #[cfg(windows)]
        #[test]
        fn the_cache_folder_can_be_chosen() {
            let from = |cache: Option<&str>, local: Option<&str>| {
                windows::cache_dir_from(cache.map(Into::into), local.map(Into::into))
            };
            let user = Some(r"C:\u\local");
            assert_eq!(
                from(None, user).unwrap(),
                std::path::Path::new(r"C:\u\local\mokuro-bunko\onnxruntime")
            );
            assert_eq!(
                from(Some(r"D:\b\data\runtime"), user).unwrap(),
                std::path::Path::new(r"D:\b\data\runtime\onnxruntime")
            );
            assert_eq!(from(Some(""), user), from(None, user));
            let wrong = |name: &str| -> Result<std::path::PathBuf, String> {
                Err(format!("{name} is not set to a full path"))
            };
            assert_eq!(from(Some("relative"), user), wrong("MOKURO_RUNTIME_CACHE"));
            assert_eq!(from(None, Some("relative")), wrong("LOCALAPPDATA"));
            assert_eq!(from(Some(""), None), wrong("LOCALAPPDATA"));
        }

        /// Linux: the memory file holds the library; without /proc the error says that
        /// /proc is needed (there is no disk fallback).
        #[cfg(target_os = "linux")]
        #[test]
        fn the_library_is_placed_in_memory_and_proc_is_required() {
            let p = linux::in_memory(std::path::Path::new("/proc/self/fd")).unwrap();
            assert!(p.starts_with("/proc/self/fd"));
            assert!(digest_matches(&std::fs::read(&p).unwrap()));
            let dir = tempfile::tempdir().unwrap();
            let err = linux::in_memory(&dir.path().join("no-proc")).unwrap_err();
            assert!(err.contains("/proc is not mounted"), "{err}");
        }

        /// Windows: written once, reused while it matches, rewritten when it does not;
        /// no temporary copies are left behind.
        #[cfg(windows)]
        #[test]
        fn cache_file_is_checked_and_repaired() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(windows::file_name());
            let (p, held) = windows::cache_file_in(dir.path()).unwrap();
            assert_eq!(p, file);
            drop(held);
            std::fs::write(&file, b"not a library").unwrap();
            let (_, held) = windows::cache_file_in(dir.path()).unwrap();
            drop(held);
            assert!(digest_matches(&std::fs::read(&file).unwrap()));
            let names: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, [std::ffi::OsString::from(windows::file_name())]);
        }

        /// Windows (I1): from the check until the load, the file cannot be written,
        /// deleted or renamed over.
        #[cfg(windows)]
        #[test]
        fn the_checked_file_cannot_change_until_it_is_loaded() {
            let dir = tempfile::tempdir().unwrap();
            let (p, held) = windows::cache_file_in(dir.path()).unwrap();
            assert!(std::fs::OpenOptions::new().write(true).open(&p).is_err());
            assert!(std::fs::remove_file(&p).is_err());
            let other = dir.path().join("other.dll");
            std::fs::write(&other, b"x").unwrap();
            assert!(std::fs::rename(&other, &p).is_err());
            drop(held);
            std::fs::remove_file(&p).unwrap();
        }

        /// Windows (M2): a failed replacement removes its temporary copy and reports the
        /// error, instead of loading the copy and leaving it behind.
        #[cfg(windows)]
        #[test]
        fn a_failed_replacement_leaves_no_temporary_copy() {
            use std::os::windows::fs::OpenOptionsExt;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(windows::file_name());
            std::fs::write(&file, b"not a library").unwrap();
            // Another process holding the bad copy open, deletion not shared: the rename
            // over it fails.
            let _busy = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
                .open(&file)
                .unwrap();
            let err = windows::cache_file_in(dir.path()).unwrap_err();
            assert!(err.contains("could not be replaced"), "{err}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }

        /// Windows (I2): a failed load carries the Windows code and text, and the C++
        /// runtime check names only what is missing.
        #[cfg(windows)]
        #[test]
        fn a_failed_load_names_its_cause() {
            let dir = tempfile::tempdir().unwrap();
            let bad = dir.path().join("bad.dll");
            std::fs::write(&bad, b"not a library").unwrap();
            let err = windows::restricted_load(&bad).unwrap_err();
            assert!(err.contains("os error 193"), "{err}");
            assert_eq!(
                windows::missing(&["kernel32.dll", "bunko-no-such-runtime.dll"]),
                ["bunko-no-such-runtime.dll"]
            );
        }
    }
}
