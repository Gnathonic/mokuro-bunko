//! The server's memory settings (`src/memory.rs`) against what a parked blocking thread
//! keeps, measured in a test binary of its own: resident memory and the thread count are
//! process-wide, and the crate's unit tests allocate beside each other in theirs. This
//! binary has the server's global allocator (mimalloc) and only these tests, which take a
//! lock, so nothing else allocates while one measures.

#![cfg(target_os = "linux")]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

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

/// What one request's blocking work allocates: a folder listing's worth of small strings,
/// buffers of the sizes a catalog page or a read buffer grows through, all touched, then
/// freed; plus a result that leaves the thread and is freed on a worker.
fn request_like_work() -> Vec<u8> {
    let mut keep = 0u64;
    let names: Vec<String> = (0..4000)
        .map(|i| format!("Series {i:05} v{i:03}.cbz"))
        .collect();
    keep += names.iter().map(|n| n.len() as u64).sum::<u64>();
    drop(names);
    for kib in [96usize, 160, 224, 320, 448] {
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
    // A release is rate-limited per thread: the next piece of work on each thread gives
    // back what the previous one left, as a trickle of requests would.
    on_threads(&rt, 48, Vec::new);
    memory::collect_now();
    let kept = rss_anon() - before;
    eprintln!("48 idle blocking threads hold {} KiB", kept / 1024);
    // Without the release, 48 threads that kept their pages held 51-54 MiB here
    // (transparent huge pages off, as in the server).
    assert!(
        kept < 12 * MIB,
        "48 idle blocking threads still hold {} MiB after request-like work",
        kept / MIB
    );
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
