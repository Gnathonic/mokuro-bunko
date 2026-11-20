//! Memory a request's blocking work leaves behind on its thread (ARCHITECTURE.md §4).
//!
//! The server's allocator (mimalloc, chosen by the binary) keeps what a thread frees in
//! that thread's own heap, for the thread to reuse. A thread of the request runtime's
//! blocking pool that built a listing, a catalog page or a file's read buffer then parks
//! with those megabytes, and with up to 64 such threads parked the server holds hundreds
//! of MiB it no longer uses. Only the thread itself can hand its heap back, so request
//! work on the blocking pool runs inside [`released`], which calls the release the binary
//! registered with [`set_thread_release`] when the work ends.
//!
//! Without a registered release (tests, tools, another allocator) nothing happens.

use std::sync::OnceLock;

static RELEASE: OnceLock<fn()> = OnceLock::new();

/// Register what [`release_thread_cache`] does (once, by the binary that owns the global
/// allocator). Later calls are ignored.
pub fn set_thread_release(release: fn()) {
    let _ = RELEASE.set(release);
}

/// Give back what this thread's allocator cache holds and no longer uses (nothing
/// without a registered release).
pub fn release_thread_cache() {
    if let Some(release) = RELEASE.get() {
        release();
    }
}

/// Run `f`, then [`release_thread_cache`], also when `f` panics. Wrap the closures of
/// request work handed to `spawn_blocking` in it.
pub fn released<T>(f: impl FnOnce() -> T) -> T {
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            release_thread_cache();
        }
    }
    let _release = Release;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static CALLS: AtomicUsize = AtomicUsize::new(0);

    fn count() {
        CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn released_runs_the_registered_release_after_the_work_and_on_panic() {
        set_thread_release(count);
        let before = CALLS.load(Ordering::SeqCst);
        assert_eq!(released(|| 7), 7);
        assert_eq!(CALLS.load(Ordering::SeqCst), before + 1);
        let r = std::panic::catch_unwind(|| released(|| panic!("boom")));
        assert!(r.is_err());
        assert_eq!(CALLS.load(Ordering::SeqCst), before + 2);
    }
}
