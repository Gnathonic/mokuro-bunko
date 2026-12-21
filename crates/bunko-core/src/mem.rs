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
//!
//! The server's crates (`bunko-dav`, `bunko-server`, `bunko-store`, `bunko-remote`,
//! `mokuro-bunko`) hand work to the blocking pool only through [`spawn_blocking`] and
//! [`block_in_place`] (feature `tokio`): their `clippy.toml` forbids tokio's own, so no
//! new request path can miss the release. Background work goes through it as well; there
//! the release only shortens how long a thread keeps what it freed.

use std::sync::OnceLock;

static RELEASE: OnceLock<fn()> = OnceLock::new();
static START: OnceLock<fn()> = OnceLock::new();
static HEAP_LIVE: OnceLock<fn() -> u64> = OnceLock::new();

/// Register what [`release_thread_cache`] does (once, by the binary that owns the global
/// allocator). Later calls are ignored.
pub fn set_thread_release(release: fn()) {
    let _ = RELEASE.set(release);
}

/// Register what runs as a piece of work inside [`released`] starts (once, by the binary
/// that registers the release: it measures the work from there). Later calls are ignored.
pub fn set_work_start(start: fn()) {
    let _ = START.set(start);
}

/// Register what counts the bytes allocated and not yet freed (once, by the binary that
/// owns the global allocator). Later calls are ignored.
pub fn set_heap_live(live: fn() -> u64) {
    let _ = HEAP_LIVE.set(live);
}

/// The bytes the process has allocated and not yet freed (`None`: nothing counts them).
pub fn heap_live() -> Option<u64> {
    HEAP_LIVE.get().map(|live| live())
}

/// Give back what this thread's allocator cache holds and no longer uses (nothing
/// without a registered release).
pub fn release_thread_cache() {
    if let Some(release) = RELEASE.get() {
        release();
    }
}

/// Run `f` between the registered start ([`set_work_start`]) and
/// [`release_thread_cache`], the release also when `f` panics. Wrap the closures of
/// request work handed to `spawn_blocking` in it.
pub fn released<T>(f: impl FnOnce() -> T) -> T {
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            release_thread_cache();
        }
    }
    if let Some(start) = START.get() {
        start();
    }
    let _release = Release;
    f()
}

/// `tokio::task::spawn_blocking(f)`, with `f` run inside [`released`]. Must be called
/// from within a tokio runtime, as tokio's own.
#[cfg(feature = "tokio")]
pub fn spawn_blocking<F, T>(f: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || released(f))
}

/// `tokio::task::block_in_place(f)`, with `f` run inside [`released`] (on this worker
/// thread, which `block_in_place` turns into a blocking one for the call).
#[cfg(feature = "tokio")]
pub fn block_in_place<F, T>(f: F) -> T
where
    F: FnOnce() -> T,
{
    tokio::task::block_in_place(move || released(f))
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
