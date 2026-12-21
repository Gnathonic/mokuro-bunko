//! A server stopped inside a process that goes on (the Android app restarts its server
//! that way) is freed: its database closes and nothing of it stays open, however many
//! servers come after it. Each later server gets its own refused processor logins.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_server::admin::OcrAdmin;
use bunko_server::app::{ServeOptions, Services, assemble, serve_router};

const CYCLES: usize = 5;

fn config(base: std::path::PathBuf, port: u16) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.server.host = "127.0.0.1".into();
    c.server.port = port;
    c.update.check = false;
    c.update.auto = false;
    c.ocr.local_processing = false;
    c.ocr.autobench = false;
    c.catalog.enrich_community = false;
    c
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// A `GET` with the credentials of an account that does not exist: its status line.
fn refused_get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    // `ghost:wrong`
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic Z2hvc3Q6d3Jvbmc=\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out.lines().next().unwrap_or_default().to_string()
}

/// What this process has open, one entry per descriptor (empty for one that closed
/// while it was being read).
#[cfg(target_os = "linux")]
fn open_now() -> Vec<String> {
    bunko_store::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .map(|e| {
            bunko_store::fs::read_link(e.path())
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        })
        .collect()
}

/// Descriptors this process has open once the stopped server has finished closing. A
/// thread of it may still be closing its runtime or its files when `shutdown_timeout`
/// returns, so this reads until two readings agree with no runtime open and nothing
/// half-closed (up to a deadline), then counts.
#[cfg(target_os = "linux")]
fn open_descriptors() -> usize {
    let until = Instant::now() + Duration::from_secs(5);
    let mut last = open_now();
    loop {
        let open = open_now();
        let settled = open == last
            && !open
                .iter()
                .any(|d| d.is_empty() || d == "anon_inode:[eventpoll]");
        if settled || Instant::now() >= until {
            return open.len();
        }
        last = open;
        std::thread::yield_now();
    }
}

/// One server as the Android app runs it: its own runtime, built, served until it
/// accepts connections, stopped and dropped. Returns what must be gone afterwards, and
/// the refused logins its admin panel listed while it ran.
fn one_server(base: &std::path::Path) -> (Weak<bunko_db::Database>, Vec<serde_json::Value>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let port = free_port();
    let opts = ServeOptions::default();
    let services = {
        let _in = runtime.enter();
        Services::new(config(base.to_path_buf(), port), None, &opts).unwrap()
    };
    let db = Arc::downgrade(&services.db);
    let refused = runtime.block_on(async {
        let router = assemble(&services, &opts);
        let serve = async { serve_router(&services, router).await.unwrap() };
        let drive = async {
            let until = Instant::now() + Duration::from_secs(30);
            while TcpStream::connect(("127.0.0.1", port)).is_err() {
                assert!(Instant::now() < until, "the server did not listen");
                tokio::task::yield_now().await;
            }
            let status =
                bunko_core::mem::spawn_blocking(move || refused_get(port, "/_processor/jobs"))
                    .await
                    .unwrap();
            assert!(status.contains(" 401 "), "{status}");
            let (ocr, config) = (services.ocr.clone(), services.core.config.read().clone());
            let listed = bunko_core::mem::spawn_blocking(move || ocr.processors(&config))
                .await
                .unwrap();
            services.stop.cancel();
            listed["failed_logins"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        };
        tokio::join!(serve, drive).1
    });
    drop(services);
    runtime.shutdown_timeout(Duration::from_secs(5));
    (db, refused)
}

#[test]
fn a_stopped_server_is_freed_and_the_next_one_hears_its_own_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let mut kept = Vec::new();
    let mut refused = Vec::new();
    #[cfg(target_os = "linux")]
    let mut open = Vec::new();
    for _ in 0..CYCLES {
        let (db, listed) = one_server(&base);
        kept.push(db.upgrade().is_some());
        refused.push(listed.len());
        #[cfg(target_os = "linux")]
        open.push(open_descriptors());
    }
    #[cfg(target_os = "linux")]
    eprintln!("open descriptors after each stop: {open:?}");
    eprintln!("database held after its stop: {kept:?}; refused logins listed: {refused:?}");
    // Each server's database is closed once it is dropped.
    assert_eq!(
        kept, [false; CYCLES],
        "databases still held after their stop"
    );
    // Each server lists the processor login it refused itself, the first and every later one.
    assert_eq!(refused, [1; CYCLES], "refused logins each server listed");
    // Nothing of a stopped server stays open.
    #[cfg(target_os = "linux")]
    assert_eq!(
        open[CYCLES - 1],
        open[1],
        "open descriptors after each stop: {open:?}"
    );
}
