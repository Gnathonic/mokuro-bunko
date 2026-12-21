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
//! - [`release_blocking_thread`]: work on the blocking pool (through
//!   [`bunko_core::mem::spawn_blocking`]) ends with a collect of its own thread's heap,
//!   forced after work that allocated [`RELEASE_AFTER`] or more, non-forced after
//!   smaller work, each at most once per [`RELEASE_EVERY`] per thread (see there for
//!   why). A forced collect after every piece of work made the next requests fault back
//!   in what it returned: 2.5 page faults per request on status polls and small queries
//!   against 0.03 without a release, about 4% more CPU. A longer limit did not make it
//!   cheaper (1 s: the same CPU, twice the memory under load), nor did a non-forced
//!   collect whenever other work was running (up to 375 MiB under load). The metadata
//!   thread, which outlives every pass, releases after each piece of work the same way.
//!   The runtimes' few async worker threads do not (but inside `block_in_place`, measured
//!   from the closure's start): a release when they park cost throughput for 3 MiB.
//! - [`purge_periodically`]: what an exiting or releasing thread returned is purged on
//!   the next allocation anywhere; an idle server makes none, so the background runtime
//!   purges every [`PURGE_EVERY`].
//! - SQLite allocates through mimalloc too ([`sqlite_on_mimalloc`]), its page cache in a
//!   region of its own ([`sqlite_page_cache_region`]). With the C
//!   library's `malloc` its 8-10 MiB of caches in use held 25-28 MiB of the static musl
//!   build's memory at a trickle and idle (musl keeps the groups it frees; `malloc_trim`
//!   and `mallopt` do nothing there), and glibc, whose arenas spread over the blocking
//!   threads, kept freed space resident beside them. What is left in the C heap (cover
//!   thumbnails' libwebp, a zstd archive) is trimmed with it on glibc
//!   ([`trim_c_heap`], at most [`C_ARENAS`] arenas).
//! - Transparent huge pages are off for the server process ([`disable_thp`]): with THP
//!   `always`, every 2 MiB region a heap touches is backed by a whole huge page, which
//!   doubled the server's resident memory for no measurable gain.

use mimalloc::MiMalloc;
use rusqlite::ffi;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The shortest time between two releases on one blocking thread.
pub const RELEASE_EVERY: Duration = Duration::from_millis(50);

/// How long a blocking thread must have waited since its previous work for the forced
/// release after the next, however small ([`release_blocking_thread`]).
pub const QUIET_BEFORE: Duration = Duration::from_millis(500);

/// What a blocking thread may allocate in pieces of work too small for a forced release
/// (each under [`RELEASE_AFTER`], none after a wait) before the next one is forced
/// anyway ([`release_blocking_thread`]).
pub const RELEASE_AFTER_TOTAL: usize = 32 << 20;

/// What a piece of work on a blocking thread must have allocated for the forced release
/// after it ([`release_blocking_thread`]).
pub const RELEASE_AFTER: usize = 2 << 20;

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
    fn mi_malloc(size: usize) -> *mut c_void;
    fn mi_realloc(p: *mut c_void, size: usize) -> *mut c_void;
    fn mi_free(p: *mut c_void);
    fn mi_usable_size(p: *const c_void) -> usize;
    fn mi_good_size(size: usize) -> usize;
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
    // Before SQLite starts (its first connection): it refuses both afterwards.
    if !sqlite_on_mimalloc() {
        tracing::warn!("SQLite keeps the C library's allocator: it had started already");
    } else if !sqlite_page_cache_region() {
        tracing::warn!("SQLite's page cache has no region of its own");
    }
    bunko_core::mem::set_work_start(begin_blocking_work);
    bunko_core::mem::set_thread_release(release_blocking_thread);
    bunko_core::mem::set_heap_live(heap_live);
}

/// Make SQLite allocate through mimalloc (`SQLITE_CONFIG_MALLOC`), so that what it frees
/// goes back with the rest of a thread's heap. SQLite takes this only before it starts
/// (its first connection): `false` when it had started, and SQLite stays on `malloc`.
pub fn sqlite_on_mimalloc() -> bool {
    // SAFETY: SQLITE_CONFIG_MALLOC takes one pointer to a `sqlite3_mem_methods` that
    // must stay valid for as long as SQLite runs (a static). SQLite accepts the call
    // only while it is not initialized and refuses it otherwise (SQLITE_MISUSE).
    let rc = unsafe {
        ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_MALLOC,
            &SQLITE_ON_MIMALLOC.0 as *const ffi::sqlite3_mem_methods,
        )
    };
    rc == ffi::SQLITE_OK
}

/// Give SQLite's page cache one region of its own (`SQLITE_CONFIG_PAGECACHE`), the size of
/// the main database's page-cache budget (`bunko_db::DbOptions::cache_size_kib`, 8 MiB).
/// Cached pages otherwise came from the heap of whichever blocking thread read them and
/// stayed for as long as they were cached, holding parts of many threads' pages: 20 MiB
/// more at a trickle and idle after a 5 min burst.
///
/// The whole region is resident from the first connection on: SQLite links its slots
/// into a free list then, writing into every one. With a region, SQLite treats the page
/// caches of all databases in the process (the main one, analytics, a cloud library's
/// index) as one group: once fewer than 10 slots are free, a cache reuses its own least
/// recently used pages instead of growing, so together they cache at most what the
/// region holds (measured: no difference on catalog and listing requests with analytics
/// on). Pages that do not fit a slot (a database with a larger page size) come from
/// SQLite's allocator. `false` when SQLite had started.
pub fn sqlite_page_cache_region() -> bool {
    let mut header: c_int = 0;
    // SAFETY: SQLITE_CONFIG_PCACHE_HDRSZ writes one int through the pointer, which
    // points at a local; SQLite answers it at any time.
    let rc =
        unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_PCACHE_HDRSZ, &mut header as *mut c_int) };
    if rc != ffi::SQLITE_OK {
        return false;
    }
    // Slots of whole u64s, so that every slot starts 8-byte aligned.
    let slot_words = (SQLITE_PAGE_SIZE + usize::try_from(header).unwrap_or(0)).div_ceil(8);
    let budget = bunko_db::DbOptions::default().cache_size_kib as usize * 1024;
    let slots = (budget / (slot_words * 8)).max(1);
    let (Ok(slot_size), Ok(count)) = (c_int::try_from(slot_words * 8), c_int::try_from(slots))
    else {
        return false;
    };
    // Never freed: SQLite uses it for as long as the process runs.
    let region: &'static mut [u64] = Box::leak(vec![0u64; slot_words * slots].into_boxed_slice());
    // SAFETY: SQLITE_CONFIG_PAGECACHE takes an 8-byte-aligned buffer (a `[u64]` is) of
    // `count` slots of `slot_size` bytes (a multiple of 8) that stays valid while SQLite
    // runs (leaked). SQLite refuses the call once it has started.
    let rc = unsafe {
        ffi::sqlite3_config(
            ffi::SQLITE_CONFIG_PAGECACHE,
            region.as_mut_ptr() as *mut c_void,
            slot_size,
            count,
        )
    };
    rc == ffi::SQLITE_OK
}

/// The page size of the server's databases (SQLite's default).
const SQLITE_PAGE_SIZE: usize = 4096;

/// The allocator SQLite uses after [`sqlite_on_mimalloc`].
struct MemMethods(ffi::sqlite3_mem_methods);

// SAFETY: the table holds function pointers and a null `pAppData`; nothing in it is
// written after it is built, so threads may share it.
unsafe impl Sync for MemMethods {}

static SQLITE_ON_MIMALLOC: MemMethods = MemMethods(ffi::sqlite3_mem_methods {
    xMalloc: Some(sqlite_malloc),
    xFree: Some(sqlite_free),
    xRealloc: Some(sqlite_realloc),
    xSize: Some(sqlite_size),
    xRoundup: Some(sqlite_roundup),
    xInit: Some(sqlite_init),
    xShutdown: Some(sqlite_shutdown),
    pAppData: std::ptr::null_mut(),
});

// SQLite asks for at most 0x7fffff00 bytes (never 0, never negative), frees and resizes
// only what these returned, and needs 8-byte alignment (mimalloc gives 16). A size it
// is told is at least what it asked for, capped to its `int`.

unsafe extern "C" fn sqlite_malloc(n: c_int) -> *mut c_void {
    count(usize::try_from(n).unwrap_or(0));
    // SAFETY: mi_malloc takes any size and returns null when out of memory, as SQLite
    // expects of xMalloc; mi_usable_size takes what it returned (0 for null).
    unsafe {
        let p = mi_malloc(usize::try_from(n).unwrap_or(0));
        grew(mi_usable_size(p));
        p
    }
}

unsafe extern "C" fn sqlite_free(p: *mut c_void) {
    // SAFETY: SQLite frees only pointers sqlite_malloc or sqlite_realloc returned.
    unsafe {
        shrank(mi_usable_size(p));
        mi_free(p)
    }
}

unsafe extern "C" fn sqlite_realloc(p: *mut c_void, n: c_int) -> *mut c_void {
    // What it adds, as Rust's realloc counts. SAFETY: `p` came from sqlite_malloc or
    // sqlite_realloc and is still allocated (SQLite never resizes a null pointer).
    let old = unsafe { mi_usable_size(p) };
    count(usize::try_from(n).unwrap_or(0).saturating_sub(old));
    // SAFETY: `p` came from sqlite_malloc or sqlite_realloc; on failure mi_realloc
    // returns null and leaves `p` valid, as SQLite expects of xRealloc.
    unsafe {
        let new = mi_realloc(p, usize::try_from(n).unwrap_or(0));
        if !new.is_null() {
            grew(mi_usable_size(new));
            shrank(old);
        }
        new
    }
}

unsafe extern "C" fn sqlite_size(p: *mut c_void) -> c_int {
    // SAFETY: `p` came from sqlite_malloc or sqlite_realloc and is still allocated.
    let size = unsafe { mi_usable_size(p) };
    c_int::try_from(size).unwrap_or(c_int::MAX)
}

unsafe extern "C" fn sqlite_roundup(n: c_int) -> c_int {
    // SAFETY: mi_good_size only computes a size.
    let size = unsafe { mi_good_size(usize::try_from(n).unwrap_or(0)) };
    c_int::try_from(size).unwrap_or(c_int::MAX)
}

unsafe extern "C" fn sqlite_init(_: *mut c_void) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn sqlite_shutdown(_: *mut c_void) {}

/// The release `bunko_core::mem::released` runs after each piece of work on a blocking
/// thread:
///
/// - [`collect_now`] after work that allocated at least [`RELEASE_AFTER`] from its start
///   (counted by [`Allocator`]: a folder listing, the catalog's library page, a parsed
///   sidecar), and after any work that started at least [`QUIET_BEFORE`] after the
///   thread's previous work ended (a trickle: the thread will most likely wait again;
///   [`begin_blocking_work`] takes both measures as the work starts), and once the
///   thread has allocated [`RELEASE_AFTER_TOTAL`] since its last forced one (many series
///   pages and listings under load, each too small: without it a burst of them held
///   210-250 MiB). The thread's
///   pages and what the arenas hold go back to the system. At most once per
///   [`RELEASE_EVERY`] on this thread;
/// - otherwise (small work on a busy thread: a status poll, a token check, a small
///   query under load) `mi_collect(false)`, also at most once per [`RELEASE_EVERY`]:
///   the thread's empty pages go back to the shared arena, where the next request on
///   any thread reuses them, and to the system with the next purge
///   ([`purge_periodically`]). The forced collect after such work returned every
///   arena's freed pages to the system, which the next requests faulted back in: 2.5
///   page faults per request on a mix of status polls and small queries, against 0.03
///   without a release. A non-forced collect frees a retired page only after 16 of
///   them, so a thread that serves only a trickle of small requests after a burst
///   needs the forced one.
pub fn release_blocking_thread() {
    thread_local! {
        static LAST_FORCED: Cell<Option<Instant>> = const { Cell::new(None) };
        static LAST_OWN: Cell<Option<Instant>> = const { Cell::new(None) };
        static ALLOCATED_AT_FORCED: Cell<usize> = const { Cell::new(0) };
    }
    let allocated = allocated_by_this_thread();
    let by_this_work = allocated.wrapping_sub(WORK_STARTED_AT.get());
    let since_forced = allocated.wrapping_sub(ALLOCATED_AT_FORCED.get());
    LAST_END.set(Some(Instant::now()));
    if by_this_work >= RELEASE_AFTER || WAITED.get() || since_forced >= RELEASE_AFTER_TOTAL {
        if due(&LAST_FORCED, RELEASE_EVERY) {
            ALLOCATED_AT_FORCED.set(allocated);
            collect_now();
            RELEASES.fetch_add(1, Ordering::Relaxed);
        }
    } else if due(&LAST_OWN, RELEASE_EVERY) {
        // SAFETY: as in `collect_now`.
        unsafe { mi_collect(false) }
    }
}

/// What `bunko_core::mem::released` runs as a piece of work starts: the thread's count
/// and whether it waited at least [`QUIET_BEFORE`] since its previous work ended, so
/// that [`release_blocking_thread`] judges this work alone (on a worker thread that
/// `block_in_place` lends, not what it allocated for async work before; not its own
/// running time). Work nested in other work starts the count again.
pub fn begin_blocking_work() {
    let now = Instant::now();
    WAITED.set(
        LAST_END
            .get()
            .is_none_or(|end| now.duration_since(end) >= QUIET_BEFORE),
    );
    WORK_STARTED_AT.set(allocated_by_this_thread());
}

thread_local! {
    static LAST_END: Cell<Option<Instant>> = const { Cell::new(None) };
    static WAITED: Cell<bool> = const { Cell::new(true) };
    static WORK_STARTED_AT: Cell<usize> = const { Cell::new(0) };
}

/// Whether `every` has passed since `last` (and if so, `last` is now).
fn due(last: &'static std::thread::LocalKey<Cell<Option<Instant>>>, every: Duration) -> bool {
    let now = Instant::now();
    last.with(|last| {
        let due = last.get().is_none_or(|at| now.duration_since(at) >= every);
        if due {
            last.set(Some(now));
        }
        due
    })
}

/// How many forced releases [`release_blocking_thread`] has run in this process.
#[allow(dead_code)] // read by tests/memory_settings.rs
pub fn releases() -> u64 {
    RELEASES.load(Ordering::Relaxed)
}

static RELEASES: AtomicU64 = AtomicU64::new(0);

/// The server's global allocator (`main.rs`): mimalloc, adding the size of each allocation
/// on a thread to that thread's count (one thread-local add), so that
/// [`release_blocking_thread`] can tell work that built large transient memory from work
/// that did not. Status polls, token checks and small queries allocate a few KiB; a
/// release after them gave nothing back and cost the page faults of what it returned.
pub struct Allocator;

thread_local! {
    // const and without Drop: no lazy initialisation, so an allocation may touch it.
    // This relies on native thread-local storage, which every shipped target has.
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

#[inline]
fn count(bytes: usize) {
    let _ = ALLOCATED.try_with(|a| a.set(a.get().wrapping_add(bytes)));
}

/// Bytes this thread has allocated so far (wrapping).
pub fn allocated_by_this_thread() -> usize {
    ALLOCATED.try_with(Cell::get).unwrap_or(0)
}

/// The bytes allocated and not yet freed, in parts, so that threads do not wait on one
/// another's cache line: each thread adds to and takes from one of them, and a part goes
/// below zero when its threads free what others allocated. Only the sum means anything.
/// Exact, not gathered per thread and added up now and then: a thread that ends would
/// take what it had gathered with it, and a server starts and ends threads all day.
static LIVE: [Live; 16] = [const { Live(AtomicI64::new(0)) }; 16];

#[repr(align(128))]
struct Live(AtomicI64);

fn live_part() -> &'static AtomicI64 {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        // const and without Drop, as ALLOCATED.
        static PART: Cell<usize> = const { Cell::new(usize::MAX) };
    }
    let part = PART
        .try_with(|p| {
            if p.get() == usize::MAX {
                p.set(NEXT.fetch_add(1, Ordering::Relaxed) % LIVE.len());
            }
            p.get()
        })
        .unwrap_or(0);
    &LIVE[part].0
}

#[inline]
fn grew(bytes: usize) {
    live_part().fetch_add(bytes as i64, Ordering::Relaxed);
}

#[inline]
fn shrank(bytes: usize) {
    live_part().fetch_sub(bytes as i64, Ordering::Relaxed);
}

/// The bytes the process has allocated and not yet freed, by Rust and by SQLite (once it
/// uses this allocator). What other C libraries allocate and what mimalloc keeps for
/// reuse is not in it. While threads allocate it is off by what they do as it is read.
pub fn heap_live() -> u64 {
    let sum: i64 = LIVE.iter().map(|l| l.0.load(Ordering::Relaxed)).sum();
    u64::try_from(sum).unwrap_or(0)
}

// SAFETY: every method forwards to mimalloc's GlobalAlloc with the same arguments and
// returns what it returns; the counts touch only thread-local integers and atomics.
unsafe impl GlobalAlloc for Allocator {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: the caller's contract for `alloc` is mimalloc's.
        let p = unsafe { MiMalloc.alloc(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: as in `alloc`.
        let p = unsafe { MiMalloc.alloc_zeroed(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        shrank(layout.size());
        // SAFETY: `ptr` came from this allocator, that is from mimalloc.
        unsafe { MiMalloc.dealloc(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size.saturating_sub(layout.size()));
        // SAFETY: as in `dealloc`; the caller's contract for `realloc` is mimalloc's.
        let p = unsafe { MiMalloc.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            grew(new_size);
            shrank(layout.size());
        }
        p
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
/// core, and the space freed in each stays resident beside the pages in use. SQLite
/// allocates through mimalloc ([`sqlite_on_mimalloc`]); what is left on the C heap
/// (libwebp for cover thumbnails, zstd) stays in two arenas.
pub fn limit_c_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallopt takes plain integers; glibc applies M_ARENA_MAX to arenas it
        // creates from now on.
        let _ = unsafe { libc::mallopt(libc::M_ARENA_MAX, C_ARENAS) };
    }
}

/// How many glibc arenas the server process may use ([`limit_c_arenas`]).
pub const C_ARENAS: i32 = 2;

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

/// In `serve`'s environment, inherited by every process it starts: `serve` turned
/// transparent huge pages off, not whoever started it.
pub const THP_OFF_BY_SERVE: &str = "MOKURO_THP_OFF_BY_SERVE";

/// For `serve`, from `main` while the process has one thread: mark the children it will
/// start ([`THP_OFF_BY_SERVE`]), unless huge pages were off already (its parent's choice,
/// which its children then keep too).
pub fn mark_children_for_thp() {
    if cfg!(target_os = "linux") && !thp_disabled() {
        // SAFETY: called from `main` before any other thread exists, so nothing reads
        // or writes the environment at the same time.
        unsafe { std::env::set_var(THP_OFF_BY_SERVE, "1") };
    }
}

/// For every other command, from `main` while the process has one thread: a child of
/// `serve` ([`THP_OFF_BY_SERVE`]) turns huge pages back on and drops the mark, so that
/// what it starts in turn is not taken for `serve`'s.
pub fn restore_thp_if_serve_turned_it_off() {
    if std::env::var_os(THP_OFF_BY_SERVE).is_some() {
        restore_transparent_huge_pages();
        // SAFETY: as in `mark_children_for_thp`.
        unsafe { std::env::remove_var(THP_OFF_BY_SERVE) };
    }
}

/// Undo [`disable_thp`] for this process (Linux; nothing elsewhere): for a process
/// `serve` started ([`restore_thp_if_serve_turned_it_off`]).
pub fn restore_transparent_huge_pages() {
    #[cfg(target_os = "linux")]
    if thp_disabled() {
        // SAFETY: as in `disable_thp`.
        let _ = unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 0, 0, 0, 0) };
    }
}

/// Whether transparent huge pages are off for this process (Linux; `false` elsewhere).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_realloc_counts_only_the_growth() {
        // SAFETY: the hooks pair as SQLite pairs them: one malloc, one realloc of what it
        // returned, one free of what that returned.
        unsafe {
            let p = sqlite_malloc(1000);
            assert!(!p.is_null());
            let old = mi_usable_size(p);
            let before = allocated_by_this_thread();
            let q = sqlite_realloc(p, 5000);
            let counted = allocated_by_this_thread().wrapping_sub(before);
            sqlite_free(q);
            assert_eq!(counted, 5000 - old, "a realloc counts what it adds");
        }
    }
}
