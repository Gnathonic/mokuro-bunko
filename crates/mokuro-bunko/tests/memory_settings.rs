//! The server's memory settings (`src/memory.rs`), in a test binary of their own: they
//! are process-wide (resident memory, the thread count, SQLite's allocator), and the
//! crate's unit tests allocate and open databases beside each other in theirs. This
//! binary has the server's global allocator (mimalloc) and only these tests, which take a
//! lock, so nothing else allocates while one measures.

#![cfg(target_os = "linux")]

#[global_allocator]
static GLOBAL: memory::Allocator = memory::Allocator;

#[path = "../src/memory.rs"]
#[allow(dead_code)] // the server's other uses of the module are not exercised here
mod memory;

use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

static ALONE: Mutex<()> = Mutex::new(());

const MIB: i64 = 1 << 20;

fn rss_anon() -> i64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kib: i64 = status
        .lines()
        .find_map(|l| l.strip_prefix("RssAnon:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap();
    kib * 1024
}

fn pool_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter(|t| {
            std::fs::read_to_string(t.path().join("comm")).is_ok_and(|c| c.trim() == "bunko")
        })
        .count()
}

/// What one heavy request's blocking work allocates (the root listing, the catalog page:
/// 2-8 MiB): a folder listing's worth of small strings, buffers of the sizes a page grows
/// through, all touched, then freed; plus a result that leaves the thread and is freed on
/// a worker.
fn request_like_work() -> Vec<u8> {
    let mut keep = 0u64;
    let names: Vec<String> = (0..4000)
        .map(|i| format!("Series {i:05} v{i:03}.cbz"))
        .collect();
    keep += names.iter().map(|n| n.len() as u64).sum::<u64>();
    drop(names);
    for kib in [96usize, 160, 224, 320, 448, 640, 1024] {
        let v = vec![1u8; kib * 1024];
        keep += u64::from(v[kib * 512]);
    }
    vec![keep as u8; 64 * 1024]
}

/// Run `work` on `n` blocking threads at once (all of them busy together, so the pool
/// really grows to `n`), the way request work goes there.
fn on_threads(rt: &tokio::runtime::Runtime, n: usize, work: fn() -> Vec<u8>) {
    let barrier = Arc::new(Barrier::new(n));
    rt.block_on(async {
        let tasks: Vec<_> = (0..n)
            .map(|_| {
                let barrier = barrier.clone();
                bunko_core::mem::spawn_blocking(move || {
                    barrier.wait();
                    work()
                })
            })
            .collect();
        for t in tasks {
            drop(t.await.unwrap());
        }
    });
}

#[test]
fn blocking_request_work_gives_its_memory_back() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    memory::configure_server();
    let rt = memory::request_runtime(2).unwrap();
    // Grow the pool and let every thread make its heap (stacks, metadata) first.
    on_threads(&rt, 48, Vec::new);
    std::thread::sleep(memory::RELEASE_EVERY * 2);
    memory::collect_now();
    let before = rss_anon();
    on_threads(&rt, 48, request_like_work);
    std::thread::sleep(memory::RELEASE_EVERY * 2);
    // The next piece of work on each thread, however small, hands back what the previous
    // one left (its result, freed on another thread after the release), as a trickle
    // would.
    on_threads(&rt, 48, Vec::new);
    memory::collect_now();
    let kept = rss_anon() - before;
    eprintln!("48 idle blocking threads hold {} KiB", kept / 1024);
    // Without the release, 48 threads that kept their pages held 69-77 MiB here
    // (transparent huge pages off, as in the server).
    assert!(
        kept < 12 * MIB,
        "48 idle blocking threads still hold {} MiB after request-like work",
        kept / MIB
    );
}

#[test]
fn cheap_work_on_the_pool_runs_no_release_and_large_work_does() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    memory::configure_server();
    // One blocking thread, so every task lands on the same heap.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let run = |work: fn() -> usize| {
        rt.block_on(async { bunko_core::mem::spawn_blocking(work).await })
            .unwrap();
        std::thread::sleep(memory::RELEASE_EVERY * 2);
    };
    // A status poll's worth: a few small strings and a short list.
    fn cheap() -> usize {
        let v: Vec<String> = (0..50).map(|i| format!("volume {i}")).collect();
        v.iter().map(String::len).sum()
    }
    fn large() -> usize {
        let v = vec![1u8; 4 * memory::RELEASE_AFTER];
        v[v.len() / 2] as usize
    }
    run(large); // the thread's first allocations
    let before = memory::releases();
    for _ in 0..20 {
        run(cheap);
    }
    assert_eq!(memory::releases(), before, "cheap work ran a release");
    run(large);
    assert_eq!(memory::releases(), before + 1, "large work ran no release");
    // A thread that waited before its work (a trickle) gives everything back after even
    // a small piece: it will most likely wait again.
    std::thread::sleep(memory::QUIET_BEFORE * 2);
    run(cheap);
    assert_eq!(
        memory::releases(),
        before + 2,
        "small work after a wait ran no release"
    );
}

#[test]
fn many_small_pieces_of_work_end_in_a_release() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    memory::configure_server();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    // A series page's worth each: well under RELEASE_AFTER, on a thread that never waits.
    fn medium() -> usize {
        let v = vec![1u8; 256 * 1024];
        v[v.len() / 2] as usize
    }
    rt.block_on(async {
        bunko_core::mem::spawn_blocking(medium).await.unwrap();
        std::thread::sleep(memory::RELEASE_EVERY * 2);
        let before = memory::releases();
        let pieces = 2 * memory::RELEASE_AFTER_TOTAL / (256 * 1024);
        for _ in 0..pieces {
            bunko_core::mem::spawn_blocking(medium).await.unwrap();
        }
        assert!(
            memory::releases() > before,
            "{pieces} pieces of 256 KiB ran no release"
        );
    });
}

#[test]
fn a_release_measures_only_its_own_work() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    memory::configure_server();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    fn cheap() -> usize {
        let v: Vec<String> = (0..50).map(|i| format!("volume {i}")).collect();
        v.iter().map(String::len).sum()
    }
    // Long small work right after other work: it ran, it did not wait.
    fn slow() -> usize {
        std::thread::sleep(memory::QUIET_BEFORE + memory::QUIET_BEFORE / 2);
        cheap()
    }
    rt.block_on(async {
        bunko_core::mem::spawn_blocking(cheap).await.unwrap();
        let before = memory::releases();
        bunko_core::mem::spawn_blocking(slow).await.unwrap();
        assert_eq!(memory::releases(), before, "long work counted as a wait");
    });
    // block_in_place borrows an async worker thread: what that thread allocated for
    // async work before is not the closure's.
    rt.block_on(async {
        tokio::spawn(async {
            bunko_core::mem::block_in_place(cheap);
            // Past the rate limit, well short of a wait.
            std::thread::sleep(memory::RELEASE_EVERY * 2);
            let big = vec![1u8; 4 * memory::RELEASE_AFTER];
            drop(std::hint::black_box(big));
            let before = memory::releases();
            bunko_core::mem::block_in_place(cheap);
            assert_eq!(
                memory::releases(),
                before,
                "the async work's allocations counted as the closure's"
            );
        })
        .await
        .unwrap();
    });
}

#[test]
fn sqlite_allocates_through_mimalloc_and_caches_pages_in_its_region() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    // Before this process's first connection, as in `serve`.
    memory::configure_server();
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (randomblob(200000));")
        .unwrap();
    let len: i64 = conn
        .query_row("SELECT length(x) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(len, 200_000);
    // Its cached pages sit in the region set aside for them, not on the heap.
    let (mut used, mut highwater) = (0i64, 0i64);
    // SAFETY: sqlite3_status64 writes two integers through pointers to locals.
    let rc = unsafe {
        rusqlite::ffi::sqlite3_status64(
            rusqlite::ffi::SQLITE_STATUS_PAGECACHE_USED,
            &mut used,
            &mut highwater,
            0,
        )
    };
    assert_eq!(rc, rusqlite::ffi::SQLITE_OK);
    assert!(used > 0, "no page in SQLite's page-cache region");
    drop(conn);
    unsafe extern "C" {
        fn mi_is_in_heap_region(p: *const std::ffi::c_void) -> bool;
    }
    // SAFETY: sqlite3_malloc and sqlite3_free are SQLite's own allocator entry points;
    // mi_is_in_heap_region only compares the address with mimalloc's arenas.
    unsafe {
        let p = rusqlite::ffi::sqlite3_malloc(64 * 1024);
        assert!(!p.is_null());
        let ours = mi_is_in_heap_region(p);
        rusqlite::ffi::sqlite3_free(p);
        assert!(ours, "SQLite allocates outside mimalloc's heap");
    }
}

#[test]
fn a_trickle_does_not_keep_the_whole_blocking_pool_alive() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let rt = memory::request_runtime(2).unwrap();
    on_threads(&rt, 64, Vec::new);
    let grown = pool_threads();
    assert!(grown >= 64, "the pool grew to {grown} threads");
    // 8 tasks a second: with tokio's 10 s keep-alive all 64 threads stay (each is woken
    // every 8 s, longest-idle first).
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut left = usize::MAX;
    while Instant::now() < deadline {
        rt.block_on(async { bunko_core::mem::spawn_blocking(|| ()).await })
            .unwrap();
        std::thread::sleep(Duration::from_millis(125));
        left = pool_threads();
        if left <= 24 {
            break;
        }
    }
    eprintln!("{left} of {grown} threads alive after the trickle");
    assert!(
        left <= 24,
        "{left} threads of the request runtime still alive under a trickle"
    );
}

/// What is allocated is counted until it is freed, also by another thread, by threads
/// that end and by SQLite: a long run's growth is what the server holds on to.
#[test]
fn the_live_heap_is_what_was_allocated_and_not_freed() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    memory::configure_server();
    let live = || i64::try_from(bunko_core::mem::heap_live().unwrap()).unwrap();
    // This process's first thread and first connection leave their own things behind.
    let churn = || {
        for _ in 0..200 {
            let made = std::thread::spawn(|| {
                let mut v: Vec<Vec<u8>> = (0..50).map(|i| vec![1u8; 100 * i + 1]).collect();
                v.iter_mut().for_each(|v| v.resize(3 * v.len(), 2));
                v
            });
            drop(made.join().unwrap());
        }
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (randomblob(3000000));")
            .unwrap();
    };
    churn();
    let before = live();
    churn();
    let kept = live() - before;
    assert!(kept.abs() < 64 * 1024, "{kept} bytes left by finished work");
    let held = vec![1u8; 20 * MIB as usize];
    let grown = live() - before;
    assert!((20 * MIB..21 * MIB).contains(&grown), "{grown}");
    drop(held);
    let kept = live() - before;
    assert!(kept.abs() < 64 * 1024, "{kept} bytes left by freed memory");
}
