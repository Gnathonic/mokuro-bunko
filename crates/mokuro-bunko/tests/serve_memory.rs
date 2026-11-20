//! The lite server's memory budget (ARCHITECTURE.md §4) end to end: a real `serve`
//! process over a synthetic library of 1,100 one-volume series, 64 clients at once for
//! 20 s, then 10 requests a second for 30 s. Its anonymous resident memory (RssAnon,
//! sampled every 200 ms from the start of the load) must stay at most 256 MiB, and be at
//! most 64 MiB at the end of the trickle.
//!
//! What it does not cover: the first metadata pass (sampling starts after it, and these
//! sidecars are small: the cold pass over large sidecars peaks above 256 MiB, ARCHITECTURE
//! §4), file-backed memory (VmRSS adds the mapped binary), an idle server after the
//! trickle, throughput, and the static musl build (it runs the `mokuro-bunko` cargo
//! built for the host).
//!
//! Resident memory depends on the machine (THP, core count, page cache), so this is
//! opt-in: `cargo test -p mokuro-bunko --test serve_memory -- --ignored`. Linux only
//! (it reads `/proc`). The deterministic guards are in `tests/memory_settings.rs`.

#![cfg(target_os = "linux")]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const MIB: i64 = 1 << 20;
const SERIES: usize = 1100;

/// A made-up library: `SERIES` folders of one volume each (a stored zip of a few tiny
/// pages, a small sidecar), plus a few large volumes in one folder.
fn make_library(library: &Path) {
    let page = vec![0xffu8; 2048];
    for s in 0..SERIES {
        let series = format!("Sample Series {s:04}");
        let dir = library.join(&series);
        std::fs::create_dir_all(&dir).unwrap();
        let stem = format!("{series} v01");
        let mut zip =
            zip::ZipWriter::new(std::fs::File::create(dir.join(format!("{stem}.cbz"))).unwrap());
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for p in 0..8 {
            zip.start_file(format!("p{p:03}.jpg"), stored).unwrap();
            zip.write_all(&page).unwrap();
        }
        zip.finish().unwrap();
        let pages: Vec<String> = (0..8)
            .map(|p| {
                format!(
                    r#"{{"version":"0.2.2","img_width":1600,"img_height":2400,"img_path":"p{p:03}.jpg","blocks":[{{"box":[1,2,30,300],"vertical":true,"font_size":20.0,"lines_coords":[],"lines":["{}"]}}]}}"#,
                    "あ".repeat(200)
                )
            })
            .collect();
        let sidecar = format!(
            r#"{{"version":"0.2.2","title":"{series}","title_uuid":"00000000-0000-4000-8000-{s:012}","volume":"{stem}","volume_uuid":"00000000-0000-4000-9000-{s:012}","pages":[{}]}}"#,
            pages.join(",")
        );
        std::fs::write(dir.join(format!("{stem}.mokuro")), sidecar).unwrap();
    }
}

/// One HTTP/1.1 request on a fresh connection; the status code (0 on any error).
fn request(port: u16, method: &str, path: &str, extra: &str) -> u16 {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return 0;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}Content-Length: 0\r\n\r\n"
    );
    if s.write_all(head.as_bytes()).is_err() {
        return 0;
    }
    let mut body = Vec::new();
    let _ = s.read_to_end(&mut body);
    std::str::from_utf8(&body[..body.len().min(16)])
        .ok()
        .and_then(|t| t.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

/// One request of the mix, picked by `n`.
fn one(port: u16, n: u64) -> u16 {
    let s = (n.wrapping_mul(2_654_435_761) % SERIES as u64) as usize;
    let series = format!("Sample%20Series%20{s:04}");
    match n % 6 {
        0 => request(port, "PROPFIND", "/mokuro-reader/", "Depth: 1\r\n"),
        1 => request(port, "GET", "/catalog/api/library", ""),
        2 => request(
            port,
            "PROPFIND",
            &format!("/mokuro-reader/{series}/"),
            "Depth: 1\r\n",
        ),
        3 => request(
            port,
            "GET",
            &format!("/mokuro-reader/{series}/{series}%20v01.mokuro"),
            "",
        ),
        4 => request(
            port,
            "GET",
            &format!("/mokuro-reader/{series}/{series}%20v01.cbz"),
            "Range: bytes=0-8191\r\n",
        ),
        _ => request(
            port,
            "GET",
            &format!("/mokuro-reader/{series}/series.json"),
            "",
        ),
    }
}

fn rss_anon(pid: u32) -> i64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|l| l.strip_prefix("RssAnon:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<i64>().ok())
        .map_or(0, |kib| kib * 1024)
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "resident memory of a real server; run with --ignored on Linux"]
fn a_loaded_then_trickled_server_stays_within_its_memory_budget() {
    let env = common::Env::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    env.write_config(&format!(
        "server:\n  host: 127.0.0.1\n  port: {port}\nregistration:\n  allow_anonymous_browse: true\n  allow_anonymous_download: true\ncatalog:\n  enabled: true\nupdate:\n  check: false\n  auto: false\n"
    ));
    make_library(&env.storage().join("library"));
    env.cmd()
        .args([
            "admin",
            "add-user",
            "admin0",
            "--role",
            "admin",
            "--password",
            "pw-admin0-123",
        ])
        .assert()
        .success();
    let mut child = env
        .std_cmd()
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let _server = Server(child);
    let (passed_tx, passed) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("full pass done") {
                let _ = passed_tx.send(());
            }
        }
    });
    passed
        .recv_timeout(Duration::from_secs(300))
        .expect("the first metadata pass finishes");
    std::thread::sleep(Duration::from_secs(5));

    let peak = Arc::new(AtomicI64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(rss_anon(pid), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(200));
            }
        })
    };

    // 64 clients for 20 s.
    let failures = Arc::new(AtomicU64::new(0));
    let until = Instant::now() + Duration::from_secs(20);
    let clients: Vec<_> = (0..64u64)
        .map(|c| {
            let failures = failures.clone();
            std::thread::spawn(move || {
                let mut n = c * 1_000_003;
                while Instant::now() < until {
                    let code = one(port, n);
                    if !(200..300).contains(&code) && failures.fetch_add(1, Ordering::Relaxed) < 5 {
                        eprintln!("request kind {} answered {code}", n % 6);
                    }
                    n += 1;
                }
            })
        })
        .collect();
    for c in clients {
        c.join().unwrap();
    }
    let after_load = rss_anon(pid);

    // Then 10 requests a second for 30 s.
    let start = Instant::now();
    for n in 0..300u64 {
        let code = one(port, n * 7);
        if !(200..300).contains(&code) {
            failures.fetch_add(1, Ordering::Relaxed);
        }
        let next = start + Duration::from_millis(100 * (n + 1));
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    let trickle = rss_anon(pid);
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let peak = peak.load(Ordering::Relaxed);
    eprintln!(
        "RssAnon: peak {} MiB, right after load {} MiB, trickle {} MiB; failed requests {}",
        peak / MIB,
        after_load / MIB,
        trickle / MIB,
        failures.load(Ordering::Relaxed)
    );
    assert_eq!(
        failures.load(Ordering::Relaxed),
        0,
        "every request answered 2xx"
    );
    assert!(
        peak <= 256 * MIB,
        "peak RssAnon {} MiB > 256 MiB",
        peak / MIB
    );
    assert!(
        trickle <= 64 * MIB,
        "RssAnon under a trickle {} MiB > 64 MiB",
        trickle / MIB
    );
}
