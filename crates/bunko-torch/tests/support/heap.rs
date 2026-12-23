//! What the C heap has handed out, for the leak tests (also of `bunko-engines`).

/// Bytes the C heap has handed out; None where it cannot be read (only glibc is).
///
/// `mallinfo2` is looked up at run time: glibc before 2.33 (the image the packs are built
/// in has 2.28) lacks it, and a plain call would not even link there. The older `mallinfo`
/// has 32-bit counters, which start again at 4 GiB: None unless they cannot have ([`narrow`]).
pub fn heap_in_use() -> Option<i64> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        /// `struct mallinfo2`, and with `T = c_int` `struct mallinfo`.
        #[repr(C)]
        struct Info<T> {
            arena: T,
            blocks: [T; 2],
            mapped_blocks: T,
            mapped_bytes: T,
            fast: [T; 2],
            used_bytes: T,
            free: [T; 2],
        }
        // SAFETY: a lookup among the libraries already loaded.
        let new = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo2".as_ptr()) };
        if !new.is_null() {
            // SAFETY: glibc's `struct mallinfo2 mallinfo2(void)`; it reads counters.
            let i = unsafe {
                std::mem::transmute::<*mut libc::c_void, extern "C" fn() -> Info<usize>>(new)()
            };
            return Some((i.used_bytes + i.mapped_bytes) as i64);
        }
        // SAFETY: as above.
        let old = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo".as_ptr()) };
        if old.is_null() {
            return None;
        }
        // SAFETY: glibc's `struct mallinfo mallinfo(void)`; it reads counters.
        let i = unsafe {
            std::mem::transmute::<*mut libc::c_void, extern "C" fn() -> Info<libc::c_int>>(old)()
        };
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        narrow(i.used_bytes, i.mapped_bytes, &status)
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    None
}

/// The two counters of the old `mallinfo` together. A counter that has wrapped need not show
/// it, so None unless everything this process has mapped for its data (`VmData` in its
/// `status`, resident or not) is under 4 GiB. Then they hold what they say, as unsigned
/// numbers.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn narrow(used: i32, mapped: i32, status: &str) -> Option<i64> {
    let data_kb: u64 = status
        .lines()
        .find_map(|l| l.strip_prefix("VmData:"))?
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    (data_kb < 4 << 20).then_some(i64::from(used as u32) + i64::from(mapped as u32))
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
#[test]
fn a_counter_that_may_have_wrapped_is_no_reading() {
    let status = |data_kb: u64| format!("VmData:\t{data_kb:>8} kB\nRssAnon:\t    1024 kB\n");
    assert_eq!(narrow(1000, 24, &status(1 << 20)), Some(1024));
    // Past 2 GiB the counter reads as a negative number.
    let three_gib = (3u32 << 30) as i32;
    assert!(three_gib < 0);
    assert_eq!(narrow(0, three_gib, &status(7 << 19)), Some(3 << 30));
    // 4 GiB and 4 KiB mapped, hardly any of it touched: the counter says 4096.
    assert_eq!(narrow(1000, 4096, &status((4 << 20) + 4)), None);
    assert_eq!(narrow(1000, 24, &status(4 << 20)), None);
    assert_eq!(narrow(1000, 24, "RssAnon: 1 kB\n"), None);
}
