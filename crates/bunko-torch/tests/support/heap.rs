//! What the C heap has handed out, for the leak tests (also of `bunko-engines`).

/// Bytes the C heap has handed out; None where it cannot be read (only glibc is).
///
/// `mallinfo2` is looked up at run time: glibc before 2.33 (the image the packs are built
/// in has 2.28) lacks it, and a plain call would not even link there. The older `mallinfo`
/// has 32-bit counters: past 4 GiB they start again, so None from 2 GiB of heap on.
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
        // A counter that has wrapped need not show it, so the memory the process has mapped
        // for data has to be under the limit as well.
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let data_kb: i64 = status
            .lines()
            .find_map(|l| l.strip_prefix("RssAnon:"))?
            .trim_end_matches("kB")
            .trim()
            .parse()
            .ok()?;
        let fits = data_kb < 2 << 20 && i.used_bytes >= 0 && i.mapped_bytes >= 0;
        fits.then_some(i64::from(i.used_bytes) + i64::from(i.mapped_bytes))
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    None
}
