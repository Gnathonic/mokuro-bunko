//! The server process's memory settings (ARCHITECTURE.md §4, "Memory budget").
//!
//! mimalloc (the global allocator, `main.rs`) keeps what a thread frees in that thread's
//! heap: an emptied page stays "retired" until the same thread has made thousands more
//! allocations, and a block another thread frees waits in its page until the owner
//! allocates again. The request runtime's blocking pool has up to 64 threads, and a
//! light steady trickle of requests keeps every one of them alive (tokio wakes the
//! longest-idle thread first, so each is woken well within its keep-alive). Each then
//! held the megabytes its last listings, catalog pages and read buffers had used: about
//! 0.5 GiB under load and 0.3 GiB at a trickle on a 10k-volume library. These settings
//! close that (with the request runtime's 2 s keep-alive, [`request_runtime`]):
//!
//! - [`release_blocking_thread`]: request work on the blocking pool ends with
//!   `mi_collect(true)` on its own thread (through [`bunko_core::mem::released`]), which
//!   frees the thread's empty and retired pages and purges what the heaps have returned.
//!   At most once per [`RELEASE_EVERY`] per thread: under load a thread runs a task
//!   every few hundred microseconds, and a release after every task cost about a tenth
//!   of the throughput.
//! - [`purge_periodically`]: what an exiting or releasing thread returned is purged on
//!   the next allocation anywhere; an idle server makes none, so the background runtime
//!   purges every [`PURGE_EVERY`]. On glibc it also trims the C heap (`malloc_trim`):
//!   SQLite allocates there, from whichever blocking thread runs a query, so its pages
//!   spread over one glibc arena per thread and freed space stayed resident (about
//!   20 MiB more than SQLite's own caches after a busy spell); [`limit_c_arenas`] keeps
//!   that to two arenas.
//! - Transparent huge pages are off for the server process ([`disable_thp`]): with THP
//!   `always`, every 2 MiB region a heap touches is backed by a whole huge page, which
//!   doubled the server's resident memory for no measurable gain.

use std::time::{Duration, Instant};

/// The shortest time between two releases on one blocking thread.
pub const RELEASE_EVERY: Duration = Duration::from_millis(50);

/// How often the background runtime purges memory the heaps have given back.
pub const PURGE_EVERY: Duration = Duration::from_secs(5);

/// How long an idle thread of the request runtime's blocking pool waits for work before
/// it exits (tokio's default is 10 s). The pool wakes its longest-idle thread first, so a
/// trickle of requests keeps about `tasks per second x keep-alive` threads alive; every
/// one of them is a stack and a heap of its own.
pub const REQUEST_BLOCKING_KEEP_ALIVE: Duration = Duration::from_secs(2);

/// The runtime requests are served on: `threads` workers and at most 64 blocking threads
/// (ARCHITECTURE.md §3), idle blocking threads exiting after
/// [`REQUEST_BLOCKING_KEEP_ALIVE`].
pub fn request_runtime(threads: usize) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .max_blocking_threads(64)
        .thread_keep_alive(REQUEST_BLOCKING_KEEP_ALIVE)
        .thread_name("bunko")
        .enable_all()
        .build()
}

// The global allocator's own API (libmimalloc-sys links it into every build).
unsafe extern "C" {
    fn mi_collect(force: bool);
}

/// Free this thread's unused heap pages and purge the freed memory (`mi_collect(true)`).
pub fn collect_now() {
    // SAFETY: `mi_collect` only works on the calling thread's own heap and the shared
    // arenas, which mimalloc locks; it has no preconditions.
    unsafe { mi_collect(true) }
}

/// Set the server process up as the module docs say. Call once, early in `serve`,
/// before the runtimes start their threads.
pub fn configure_server() {
    disable_thp();
    limit_c_arenas();
    bunko_core::mem::set_thread_release(release_blocking_thread);
}

/// The release `bunko_core::mem::released` runs after request work on a blocking
/// thread: [`collect_now`], unless this thread did so less than [`RELEASE_EVERY`] ago.
pub fn release_blocking_thread() {
    thread_local! {
        static LAST: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    }
    let now = Instant::now();
    let due = LAST.with(|last| {
        let due = last
            .get()
            .is_none_or(|at| now.duration_since(at) >= RELEASE_EVERY);
        if due {
            last.set(Some(now));
        }
        due
    });
    if due {
        collect_now();
    }
}

/// Purge every [`PURGE_EVERY`], for ever (spawn it on the background runtime).
pub async fn purge_periodically() {
    let mut tick = tokio::time::interval(PURGE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        collect_now();
        trim_c_heap();
    }
}

/// At most [`C_ARENAS`] glibc arenas (glibc only; nothing with another C library).
///
/// glibc gives each thread that meets contention an arena of its own, up to eight per
/// core: SQLite's allocations (the only C heap user) spread over one arena per blocking
/// thread, and the space freed in each stayed resident beside the pages in use. Two
/// arenas kept the C heap within a few MiB of SQLite's own caches.
pub fn limit_c_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallopt takes plain integers; glibc applies M_ARENA_MAX to arenas it
        // creates from now on.
        let _ = unsafe { libc::mallopt(libc::M_ARENA_MAX, C_ARENAS) };
    }
}

/// How many glibc arenas the server process may use ([`limit_c_arenas`]).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const C_ARENAS: libc::c_int = 2;

/// Return the free pages of every glibc arena to the system (`malloc_trim(0)`; nothing
/// with another C library).
pub fn trim_c_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim takes the arena locks itself and has no preconditions.
        let _ = unsafe { libc::malloc_trim(0) };
    }
}

/// Turn transparent huge pages off for this process (Linux; nothing elsewhere).
///
/// The setting is inherited by child processes, across `exec` too: a child that wants
/// huge pages (an OCR worker with large tensor buffers) calls
/// [`restore_transparent_huge_pages`] first thing.
pub fn disable_thp() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: PR_SET_THP_DISABLE takes plain integer arguments and touches no memory
        // of ours.
        let rc = unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) };
        if rc != 0 {
            tracing::debug!(
                "transparent huge pages stay on: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// Undo [`disable_thp`] for this process (Linux; nothing elsewhere). `main` calls it for
/// every command but `serve`: such a process may be a child the server started (its OCR
/// worker, `install-ocr --probe`, `update prefetch`), which inherited the setting.
pub fn restore_transparent_huge_pages() {
    #[cfg(target_os = "linux")]
    if thp_disabled() {
        // SAFETY: as in `disable_thp`.
        let _ = unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 0, 0, 0, 0) };
    }
}

/// Whether transparent huge pages are off for this process (Linux; `false` elsewhere).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn thp_disabled() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: as in `disable_thp`.
        (unsafe { libc::prctl(libc::PR_GET_THP_DISABLE, 0, 0, 0, 0) }) == 1
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}
