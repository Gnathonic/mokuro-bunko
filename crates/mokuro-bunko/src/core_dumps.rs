//! Core dumps of this process and what it starts (the OCR worker, which runs the GPU
//! libraries). Where the kernel's core pattern is a file name, a native crash writes a
//! file as large as the process into its working folder: the storage, for the shipped
//! service files. Nothing removes those. `serve` and `processor serve` turn them off;
//! children inherit it.
//!
//! A pattern that hands the core to a program (`|…`, `@…`: systemd-coredump, apport) is
//! left alone: those keep a bounded store, and honour the limit this would set.

/// Keeps core files: any value but empty, `0` or `false`.
const KEEP_VAR: &str = "MOKURO_CORE_DUMPS";

/// Turn core files off for this process and its children, unless `MOKURO_CORE_DUMPS`
/// asks for them or a program collects them.
#[cfg(target_os = "linux")]
pub fn limit() {
    #[cfg(feature = "testing")]
    let test = std::env::var("MOKURO_TEST_CORE_PATTERN").ok();
    #[cfg(not(feature = "testing"))]
    let test: Option<String> = None;
    let Some(pattern) =
        test.or_else(|| std::fs::read_to_string("/proc/sys/kernel/core_pattern").ok())
    else {
        return;
    };
    if turn_off(&pattern, std::env::var(KEEP_VAR).ok().as_deref())
        && let Err(e) = set_soft_limit_to_zero()
    {
        tracing::debug!("cannot turn core dumps off: {e}");
    }
}

#[cfg(not(target_os = "linux"))]
pub fn limit() {}

#[cfg(target_os = "linux")]
fn turn_off(pattern: &str, keep: Option<&str>) -> bool {
    let keep =
        keep.is_some_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false"));
    !keep && !pattern.starts_with(['|', '@'])
}

/// The soft limit only, so that a child may still raise its own.
#[cfg(target_os = "linux")]
fn set_soft_limit_to_zero() -> std::io::Result<()> {
    // SAFETY: both calls get a valid pointer to a local.
    unsafe {
        let mut l: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_CORE, &mut l) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        l.rlim_cur = 0;
        if libc::setrlimit(libc::RLIMIT_CORE, &l) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn only_plain_core_files_are_turned_off() {
        for plain in ["core\n", "core.%p\n", "/var/crash/core.%e.%p\n"] {
            assert!(turn_off(plain, None), "{plain}");
            assert!(turn_off(plain, Some("0")));
            assert!(!turn_off(plain, Some("1")));
        }
        for collected in [
            "|/usr/lib/systemd/systemd-coredump %P %u\n",
            "@/run/cores\n",
        ] {
            assert!(!turn_off(collected, None), "{collected}");
        }
    }
}
