//! How much memory an OCR worker holds, and how much it may hold before its host
//! replaces it (`Recycle` in [`super::host`]).
//!
//! What counts is what the system cannot take back from the process: a model file mapped
//! into it is a gigabyte the kernel drops when it needs the room. And it counts wherever
//! it is: memory that never came back is paged out first, so what is resident hides it.
//!
//! * Linux: `RssAnon + RssShmem + VmSwap` of `/proc/<pid>/status` (`VmRSS` on a kernel
//!   that does not split it);
//! * macOS: the physical footprint (`proc_pid_rusage`; compressed memory counts);
//! * Windows: the private bytes (its commit charge, Task Manager's "commit size"). Those
//!   hold what a CUDA process has on the card as well, so the default limit is higher
//!   there ([`LIMIT_FLOOR_MB`], [`LIMIT_CEILING_MB`]);
//! * elsewhere: not read, and only the number of sessions replaces a worker.

/// The least a worker may hold by default, in MB: a full set of GPU engines peaks at 4
/// to 5 GB, a processor of a small machine runs with less. On Windows the card's memory
/// counts too, some 7 GB with those engines however little memory the machine has.
pub const LIMIT_FLOOR_MB: u64 = if cfg!(windows) { 10 * 1024 } else { 3 * 1024 };
/// The most a worker may hold by default, in MB, however large the machine: past twice
/// the usual peak, more is only what was never freed.
pub const LIMIT_CEILING_MB: u64 = if cfg!(windows) { 16 * 1024 } else { 12 * 1024 };

/// The least a setting may say but for 0: no OCR runs in less, and a number this small
/// was meant as gigabytes.
pub const LIMIT_MIN_MB: u64 = 1024;

/// The default limit on a machine with `total` bytes of memory: half of it, between
/// [`LIMIT_FLOOR_MB`] and [`LIMIT_CEILING_MB`] (8 GB on a 16 GB machine, 10 on Windows;
/// the same where the total is not known).
pub fn default_limit_mb(total: Option<u64>) -> u64 {
    let total = total.map_or(16 * 1024, |b| b >> 20);
    (total / 2).clamp(LIMIT_FLOOR_MB, LIMIT_CEILING_MB)
}

/// The memory limit in bytes a setting in MB means here: none given is the default for
/// this machine, 0 is no limit.
pub fn limit_bytes(setting_mb: Option<u64>) -> u64 {
    setting_mb.unwrap_or_else(|| default_limit_mb(total())) << 20
}

/// What process `pid` holds, in bytes (None: not known here).
pub fn held(pid: u32) -> Option<u64> {
    platform::held(pid)
}

/// This machine's memory in bytes, or its container's limit when that is lower.
pub fn total() -> Option<u64> {
    let host = platform::total();
    match (host, crate::spool::cgroup_limit()) {
        (Some(host), Some(limit)) => Some(host.min(limit)),
        (host, limit) => host.or(limit),
    }
}

/// A `<key>: <n> kB` line of a `/proc` file, in bytes.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
fn proc_kb(text: &str, key: &str) -> Option<u64> {
    let rest = text
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

/// What a `/proc/<pid>/status` text says the process holds.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
fn held_of_status(status: &str) -> Option<u64> {
    let swap = proc_kb(status, "VmSwap").unwrap_or(0);
    let resident = match (proc_kb(status, "RssAnon"), proc_kb(status, "RssShmem")) {
        (Some(anon), shmem) => anon + shmem.unwrap_or(0),
        (None, _) => proc_kb(status, "VmRSS")?,
    };
    Some(resident + swap)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod platform {
    pub fn held(pid: u32) -> Option<u64> {
        super::held_of_status(&std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
    }

    pub fn total() -> Option<u64> {
        super::proc_kb(&std::fs::read_to_string("/proc/meminfo").ok()?, "MemTotal")
    }
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    pub fn held(pid: u32) -> Option<u64> {
        // SAFETY: the handle is checked, used here only and closed once; the counters are
        // a zeroed struct of this frame, passed with its own size.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid);
            if process.is_null() {
                return None;
            }
            let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            // (The call takes either struct, told apart by the size.)
            let read = K32GetProcessMemoryInfo(process, (&raw mut pmc).cast(), pmc.cb) != 0;
            CloseHandle(process);
            read.then_some(pmc.PrivateUsage as u64)
        }
    }

    pub fn total() -> Option<u64> {
        // SAFETY: a zeroed struct of this frame with its size set, as the call requires.
        unsafe {
            let mut mem: MEMORYSTATUSEX = std::mem::zeroed();
            mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            (GlobalMemoryStatusEx(&mut mem) != 0).then_some(mem.ullTotalPhys)
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    pub fn held(pid: u32) -> Option<u64> {
        // SAFETY: the buffer is a zeroed struct of this frame of the flavor asked for
        // (the call takes a pointer to it, whatever its declared type says).
        unsafe {
            let mut info: libc::rusage_info_v0 = std::mem::zeroed();
            let read = libc::proc_pid_rusage(
                pid as libc::c_int,
                libc::RUSAGE_INFO_V0,
                (&mut info as *mut libc::rusage_info_v0).cast(),
            );
            (read == 0).then_some(info.ri_phys_footprint)
        }
    }

    pub fn total() -> Option<u64> {
        let mut total: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: the out-parameters are of this frame, passed with their true size; the
        // name is a NUL-terminated literal.
        let read = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&mut total as *mut u64).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (read == 0).then_some(total)
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
mod platform {
    pub fn held(_pid: u32) -> Option<u64> {
        None
    }

    pub fn total() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn the_default_limit_is_half_the_memory_between_its_bounds() {
        let limits = if cfg!(windows) {
            [(2, 10), (4, 10), (8, 10), (16, 10), (24, 12), (128, 16)]
        } else {
            [(2, 3), (4, 3), (8, 4), (16, 8), (24, 12), (128, 12)]
        };
        for (total_gb, limit_gb) in limits {
            assert_eq!(
                default_limit_mb(Some(total_gb * GB)),
                limit_gb * 1024,
                "{total_gb} GB"
            );
        }
        assert_eq!(default_limit_mb(None), default_limit_mb(Some(16 * GB)));
        assert_eq!(limit_bytes(Some(5000)), 5000 << 20);
        assert_eq!(limit_bytes(Some(0)), 0, "0 is no limit");
    }

    /// Mapped files do not count and what was swapped out does: swapping hides nothing.
    #[test]
    fn a_process_holds_its_private_shared_and_swapped_memory() {
        let status = "Name:\tbunko-ocr\nVmHWM:\t 9000 kB\nVmRSS:\t 6000 kB\n\
                      RssAnon:\t 3000 kB\nRssFile:\t 1000 kB\nRssShmem:\t 2000 kB\n\
                      VmSwap:\t 500 kB\n";
        assert_eq!(held_of_status(status), Some(5500 * 1024));
        assert_eq!(
            held_of_status("VmRSS:\t 6000 kB\nVmSwap:\t 0 kB\n"),
            Some(6000 * 1024)
        );
        assert_eq!(held_of_status("Name:\tzombie\n"), None);
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    ))]
    #[test]
    fn this_process_and_this_machine_can_be_read() {
        // Written to: allocated for good.
        let block = std::hint::black_box(vec![1u8; 64 << 20]);
        let held = held(std::process::id()).expect("this process's memory");
        assert!(held >= 64 << 20, "{held}");
        let total = total().expect("this machine's memory");
        assert!(total > held, "{total} against {held}");
        drop(block);
    }

    /// Paging hides no growth: what the system took out of this process's working set
    /// still counts.
    #[cfg(windows)]
    #[test]
    fn what_was_paged_out_still_counts() {
        use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let block = std::hint::black_box(vec![1u8; 256 << 20]);
        // SAFETY: this process's own pseudo handle; it only trims the working set.
        let emptied = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) } != 0;
        let held = held(std::process::id()).expect("this process's memory");
        assert!(emptied && held >= 256 << 20, "{emptied} {held}");
        drop(block);
    }
}
