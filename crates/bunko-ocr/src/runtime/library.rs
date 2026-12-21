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
//! * Windows: it is written once to `%LOCALAPPDATA%\mokuro-bunko\onnxruntime\` (the
//!   portable zip: `data\runtime\onnxruntime\`, through `MOKURO_RUNTIME_CACHE`), named by
//!   version and digest; once it is loaded, copies of other versions not written for a
//!   month are deleted. Before every load the file is opened with writes and deletion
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

    /// The copies of other versions in the cache folder `dir` last written over a month
    /// before `now`, and temporary copies over a day old that a stopped process left.
    /// `current` is this version's file name. Only names this program writes, and a
    /// finished copy only when its bytes have the digest in its name: a changed one
    /// stays. By age, so that two installed versions used in turn do not write theirs
    /// again at every start.
    #[cfg(any(test, windows))]
    fn old_copies(
        dir: &std::path::Path,
        current: &str,
        now: std::time::SystemTime,
    ) -> Vec<std::path::PathBuf> {
        const DAY: u64 = 24 * 3600;
        // As this program prints a number below `end`: no sign, no leading zero.
        let number = |s: &str, end: u64| {
            s.parse::<u64>()
                .is_ok_and(|n| n < end && n.to_string() == s)
        };
        // The digest in `onnxruntime-<x.y.z>-<16 hex digits>.dll`.
        let library = |n: &str| {
            let n = n.strip_prefix("onnxruntime-")?.strip_suffix(".dll")?;
            let (version, digest) = n.rsplit_once('-')?;
            (version.split('.').count() == 3
                && version.split('.').all(|n| number(n, 1 << 32))
                && digest.len() == 16
                && digest
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| digest.to_string())
        };
        // `.<library>.<pid>.<nanoseconds>`
        let temporary = |n: &str| {
            let mut parts = n.rsplitn(3, '.');
            let (nanos, pid) = (parts.next(), parts.next());
            nanos.is_some_and(|n| number(n, 1_000_000_000))
                && pid.is_some_and(|n| number(n, 1 << 32))
                && parts
                    .next()
                    .and_then(|n| n.strip_prefix('.'))
                    .is_some_and(|n| library(n).is_some())
        };
        let mut out: Vec<_> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let digest = library(&name).filter(|_| name != current);
                let days = if digest.is_some() {
                    30
                } else if temporary(&name) {
                    1
                } else {
                    return false;
                };
                e.metadata().is_ok_and(|m| {
                    m.is_file()
                        && m.modified().is_ok_and(|t| {
                            now.duration_since(t)
                                .is_ok_and(|d| d.as_secs() >= days * DAY)
                        })
                }) && digest.is_none_or(|digest| {
                    std::fs::read(e.path()).is_ok_and(|b| sha256(&b).starts_with(&digest))
                })
            })
            .map(|e| e.path())
            .collect();
        out.sort();
        out
    }

    #[cfg(any(test, windows))]
    fn sha256(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    #[cfg(any(test, windows))]
    fn digest_matches(bytes: &[u8]) -> bool {
        sha256(bytes) == SHA256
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

        use super::{LIB, SHA256, VERSION, digest_matches, old_copies};

        /// The C++ runtime DLLs the library imports. They ship beside the program (the
        /// release zip) or come with Microsoft's Visual C++ Redistributable (System32).
        pub(super) const VC_RUNTIME: [&str; 4] = [
            "MSVCP140.dll",
            "MSVCP140_1.dll",
            "VCRUNTIME140.dll",
            "VCRUNTIME140_1.dll",
        ];

        pub(in super::super) fn load() -> Result<(), String> {
            let dir = cache_dir()
                .ok_or("neither MOKURO_RUNTIME_CACHE nor LOCALAPPDATA is set to a full path")?;
            // Held, with writes and deletion shared to nobody, until the library is loaded.
            let (path, held) = cache_file_in(&dir)?;
            restricted_load(&path)?;
            ort::init_from(&path).map(drop).map_err(|e| e.to_string())?;
            drop(held);
            tracing::debug!(path = %path.display(), "ONNX Runtime {VERSION} loaded");
            sweep(&dir, std::time::SystemTime::now());
            Ok(())
        }

        /// Delete the [`old_copies`] in the cache folder `dir`, unless it or the folder
        /// it is in is a link: both are held open meanwhile, so neither can be replaced
        /// under it. A copy another process runs with cannot be deleted: Windows refuses.
        pub(super) fn sweep(dir: &Path, now: std::time::SystemTime) {
            let Some(_parent) = dir.parent().and_then(real_folder) else {
                return;
            };
            let Some(_dir) = real_folder(dir) else {
                return;
            };
            for old in old_copies(dir, &file_name(), now) {
                let _ = std::fs::remove_file(old);
            }
        }

        /// The folder at `path`, open and not to be renamed or deleted while it is; none
        /// when that is a link (a junction, a symbolic link).
        fn real_folder(path: &Path) -> Option<File> {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
                FILE_SHARE_WRITE,
            };
            let f = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .ok()?;
            // Of the link itself, which is no folder.
            f.metadata().is_ok_and(|m| m.is_dir()).then_some(f)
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

        /// The library's folder: `onnxruntime` in `MOKURO_RUNTIME_CACHE` (the portable
        /// launcher sets it: nothing is written outside its folder), else in
        /// `%LOCALAPPDATA%\mokuro-bunko`; when that is a full path.
        fn cache_dir() -> Option<PathBuf> {
            cache_dir_from(
                std::env::var_os("MOKURO_RUNTIME_CACHE"),
                std::env::var_os("LOCALAPPDATA"),
            )
        }

        pub(super) fn cache_dir_from(
            cache: Option<std::ffi::OsString>,
            local: Option<std::ffi::OsString>,
        ) -> Option<PathBuf> {
            let base = match cache.filter(|v| !v.is_empty()) {
                Some(dir) => PathBuf::from(dir),
                None => PathBuf::from(local?).join("mokuro-bunko"),
            };
            base.is_absolute().then(|| base.join("onnxruntime"))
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

        /// Another version's copy goes after a month, a stopped write's after a day; this
        /// version's never, and neither does anything else in the folder: a copy that was
        /// changed, a name this program does not write.
        #[test]
        fn old_copies_are_found_by_name_digest_and_age() {
            let dir = tempfile::tempdir().unwrap();
            let digest = &sha256(b"x")[..16];
            let current = format!("onnxruntime-1.28.0-{digest}.dll");
            let old = format!("onnxruntime-1.27.0-{digest}.dll");
            let temp = format!(".{current}.1234.5678");
            for n in [
                &current,
                &old,
                &temp,
                "onnxruntime-1.26.0-aaaaaaaaaaaaaaaa.dll",
                "onnxruntime-mine.dll",
                &format!("onnxruntime-1-backup-{digest}.dll"),
                &format!("onnxruntime-1.27-{digest}.dll"),
                &format!("onnxruntime-1.027.0-{digest}.dll"),
                &format!("onnxruntime-1.27.0-{}.dll", digest.to_uppercase()),
                &format!(".{current}.1234.1000000000"),
                &format!(".{current}.4294967296.5678"),
                &format!(".{current}.01234.5678"),
                &format!(".{current}.5678"),
                "onnxruntime.dll",
                "notes.1.2",
            ] {
                std::fs::write(dir.path().join(n), b"x").unwrap();
            }
            std::fs::create_dir(dir.path().join(format!(".{current}.1.1"))).unwrap();
            let after = |days: u64| {
                let now = std::time::SystemTime::now()
                    + std::time::Duration::from_secs(days * 24 * 3600 + 60);
                old_copies(dir.path(), &current, now)
            };
            let (old, temp) = (dir.path().join(old), dir.path().join(temp));
            assert!(after(0).is_empty());
            assert_eq!(after(1), std::slice::from_ref(&temp));
            assert_eq!(after(29), std::slice::from_ref(&temp));
            assert_eq!(after(30), [temp, old]);
        }

        /// Windows: a cache folder that is a link, or is in one, is left alone, whatever
        /// the files behind it are called; the same files in a real one go.
        #[cfg(windows)]
        #[test]
        fn a_linked_cache_folder_is_not_swept() {
            let d = tempfile::tempdir().unwrap();
            let name = format!("onnxruntime-1.27.0-{}.dll", &sha256(b"x")[..16]);
            let real = d.path().join("real").join("onnxruntime");
            std::fs::create_dir_all(&real).unwrap();
            std::fs::write(real.join(&name), b"x").unwrap();
            let junction = |link: &std::path::Path, to: &std::path::Path| {
                let out = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .args([link, to])
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
            };
            let later =
                std::time::SystemTime::now() + std::time::Duration::from_secs(40 * 24 * 3600);
            let linked = d.path().join("linked");
            std::fs::create_dir(&linked).unwrap();
            junction(&linked.join("onnxruntime"), &real);
            windows::sweep(&linked.join("onnxruntime"), later);
            junction(&d.path().join("parent"), &d.path().join("real"));
            windows::sweep(&d.path().join("parent").join("onnxruntime"), later);
            assert!(real.join(&name).is_file());
            windows::sweep(&real, later);
            assert!(!real.join(&name).exists());
        }

        /// Windows: the names written are the names swept, and the portable launcher's
        /// folder comes before the user's.
        #[cfg(windows)]
        #[test]
        fn the_cache_folder_and_its_names() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(windows::file_name()), LIB).unwrap();
            let later =
                std::time::SystemTime::now() + std::time::Duration::from_secs(40 * 24 * 3600);
            assert_eq!(old_copies(dir.path(), "another", later).len(), 1);
            assert!(old_copies(dir.path(), &windows::file_name(), later).is_empty());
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
            assert_eq!(from(Some("relative"), user), None);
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
