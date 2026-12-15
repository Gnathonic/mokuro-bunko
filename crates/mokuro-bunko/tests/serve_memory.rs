//! The lite server's memory budget (ARCHITECTURE.md §4) end to end: a real `serve`
//! process over a synthetic library of 1,100 one-volume series and 20 series of 50
//! volumes, 64 clients at once for 20 s on a mix of everything, then 64 clients for 30 s
//! on series pages and listings only (work under the release's 2 MiB that a busy thread
//! only collects without forcing), then 10 requests a second for 30 s. Its anonymous
//! resident memory (RssAnon, sampled every 200 ms from the start of the load) must stay
//! at most 256 MiB, and be at most 64 MiB at the end of the trickle.
//!
//! What it does not cover: file-backed memory (VmRSS adds the mapped binary), an idle
//! server after the trickle, throughput, and the static musl build (it runs the
//! `mokuro-bunko` cargo built for the host). The second test covers the cold first
//! metadata pass over realistically large (~32 MiB) sidecars.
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
/// Series of many volumes, and how many each (the medium burst reads them).
const LONG_SERIES: usize = 20;
const LONG_VOLUMES: usize = 50;

/// A made-up library: `SERIES` folders of one volume each and `LONG_SERIES` folders of
/// `LONG_VOLUMES` (each volume a stored zip of a few tiny pages and a small sidecar).
fn make_library(library: &Path) {
    for s in 0..SERIES {
        write_volume(library, &format!("Sample Series {s:04}"), 1, s, s);
    }
    for s in 0..LONG_SERIES {
        for v in 1..=LONG_VOLUMES {
            let series = SERIES + s;
            write_volume(
                library,
                &format!("Long Series {s:02}"),
                v,
                series,
                series * 100 + v,
            );
        }
    }
}

/// Volume `v` of `series`; `title` and `volume` make its uuids.
fn write_volume(library: &Path, series: &str, v: usize, title: usize, volume: usize) {
    let page = vec![0xffu8; 2048];
    {
        let dir = library.join(series);
        std::fs::create_dir_all(&dir).unwrap();
        let stem = format!("{series} v{v:02}");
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
            r#"{{"version":"0.2.2","title":"{series}","title_uuid":"00000000-0000-4000-8000-{title:012}","volume":"{stem}","volume_uuid":"00000000-0000-4000-9000-{volume:012}","pages":[{}]}}"#,
            pages.join(",")
        );
        std::fs::write(dir.join(format!("{stem}.mokuro")), sidecar).unwrap();
    }
}

/// One request of the medium burst: a long series' listing, catalog page, Depth 0
/// answer or `series.json`.
fn medium(port: u16, n: u64) -> u16 {
    let series = format!("Long%20Series%20{:02}", (n / 4) % LONG_SERIES as u64);
    match n % 4 {
        0 => request(
            port,
            "PROPFIND",
            &format!("/mokuro-reader/{series}/"),
            "Depth: 1\r\n",
        ),
        1 => request(
            port,
            "GET",
            &format!("/catalog/api/series?name={series}"),
            "",
        ),
        2 => request(
            port,
            "PROPFIND",
            &format!("/mokuro-reader/{series}/"),
            "Depth: 0\r\n",
        ),
        _ => request(
            port,
            "GET",
            &format!("/mokuro-reader/{series}/series.json"),
            "",
        ),
    }
}

/// `clients` clients sending `mix` requests for `secs` seconds; failures counted.
fn burst(port: u16, clients: u64, secs: u64, mix: fn(u16, u64) -> u16, failures: &Arc<AtomicU64>) {
    let until = Instant::now() + Duration::from_secs(secs);
    let threads: Vec<_> = (0..clients)
        .map(|c| {
            let failures = failures.clone();
            std::thread::spawn(move || {
                let mut n = c * 1_000_003;
                while Instant::now() < until {
                    let code = mix(port, n);
                    if !(200..300).contains(&code) && failures.fetch_add(1, Ordering::Relaxed) < 5 {
                        eprintln!("request {n} answered {code}");
                    }
                    n += 1;
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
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
    // Port 0: the server binds a free port and says which (a port picked here and
    // released could be taken before the server binds it).
    env.write_config(
        "server:\n  host: 127.0.0.1\n  port: 0\nregistration:\n  allow_anonymous_browse: true\n  allow_anonymous_download: true\ncatalog:\n  enabled: true\nupdate:\n  check: false\n  auto: false\n",
    );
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
    let (port_tx, bound) = mpsc::channel();
    let (passed_tx, passed) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(port) = common::bound_port(&line) {
                let _ = port_tx.send(port);
            } else if line.contains("full pass done") {
                let _ = passed_tx.send(());
            }
        }
    });
    let port = bound
        .recv_timeout(Duration::from_secs(60))
        .expect("the server binds its port");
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

    // 64 clients for 20 s, then 64 clients on series pages and listings for 30 s.
    let failures = Arc::new(AtomicU64::new(0));
    burst(port, 64, 20, one, &failures);
    let after_load = rss_anon(pid);
    let peak_load = peak.swap(0, Ordering::Relaxed);
    burst(port, 64, 30, medium, &failures);
    let after_medium = rss_anon(pid);
    let peak_medium = peak.load(Ordering::Relaxed);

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
    let peak = peak.load(Ordering::Relaxed).max(peak_load);
    eprintln!(
        "RssAnon: peak {} MiB (full mix {}, medium burst {}), right after load {} MiB, after the medium burst {} MiB, trickle {} MiB; failed requests {}",
        peak / MIB,
        peak_load / MIB,
        peak_medium / MIB,
        after_load / MIB,
        after_medium / MIB,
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

/// Dimensions of a dense sidecar written by [`write_dense_volume`].
#[derive(Clone, Copy)]
struct DenseShape {
    pages: usize,
    blocks: usize,
    lines: usize,
}

/// Write a volume with a realistic dense `.mokuro` sidecar (`shape.pages` pages,
/// `shape.blocks` per page, `shape.lines` per block with `lines_coords` polygons):
/// 350 x 100 x 10 is ~32 MiB of JSON whose parsed tree held ~340 MiB before streaming
/// compile.
fn write_dense_volume(
    library: &Path,
    series: &str,
    v: usize,
    title: usize,
    volume: usize,
    shape: DenseShape,
) {
    let dir = library.join(series);
    std::fs::create_dir_all(&dir).unwrap();
    let stem = format!("{series} v{v:02}");
    let mut zip =
        zip::ZipWriter::new(std::fs::File::create(dir.join(format!("{stem}.cbz"))).unwrap());
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let page_bytes = [0xffu8; 64];
    for p in 0..shape.pages {
        zip.start_file(format!("p{p:03}.jpg"), stored).unwrap();
        zip.write_all(&page_bytes).unwrap();
    }
    zip.finish().unwrap();

    let line_coord = "[[100,200],[130,200],[130,450],[100,450]]";
    let coords = std::iter::repeat_n(line_coord, shape.lines)
        .collect::<Vec<_>>()
        .join(",");
    let line_text = "\"吾輩は猫である名前はまだ無い\"";
    let line_list = std::iter::repeat_n(line_text, shape.lines)
        .collect::<Vec<_>>()
        .join(",");
    let one_block = format!(
        r#"{{"box":[95,195,250,460],"vertical":true,"font_size":22.5,"lines_coords":[{coords}],"lines":[{line_list}]}}"#
    );
    let block_list = std::iter::repeat_n(one_block.as_str(), shape.blocks)
        .collect::<Vec<_>>()
        .join(",");

    let mut out =
        std::io::BufWriter::new(std::fs::File::create(dir.join(format!("{stem}.mokuro"))).unwrap());
    write!(
        out,
        r#"{{"version":"0.2.2","title":"{series}","title_uuid":"00000000-0000-4000-8000-{title:012}","volume":"{stem}","volume_uuid":"00000000-0000-4000-9000-{volume:012}","pages":["#
    )
    .unwrap();
    for p in 0..shape.pages {
        if p > 0 {
            out.write_all(b",").unwrap();
        }
        write!(
            out,
            r#"{{"version":"0.2.2","img_width":1600,"img_height":2400,"img_path":"p{p:03}.jpg","blocks":[{block_list}]}}"#
        )
        .unwrap();
    }
    out.write_all(b"]}").unwrap();
    out.flush().unwrap();
}

#[test]
#[ignore = "resident memory of a real server during a cold pass over large sidecars; run with --ignored on Linux"]
fn cold_first_metadata_pass_stays_within_its_memory_budget() {
    let env = common::Env::new();
    // Port 0: the server binds a free port and says which (a port picked here and
    // released could be taken before the server binds it).
    env.write_config(
        "server:\n  host: 127.0.0.1\n  port: 0\nregistration:\n  allow_anonymous_browse: true\n  allow_anonymous_download: true\ncatalog:\n  enabled: true\nupdate:\n  check: false\n  auto: false\n",
    );
    let library = env.storage().join("library");
    for s in 0..20 {
        write_volume(&library, &format!("Sample Series {s:02}"), 1, s, s);
    }
    // Three ~32 MiB dense sidecars across two series: before streaming compile, a single
    // one of these peaked at > 340 MiB RssAnon during the first metadata pass.
    let shape = DenseShape {
        pages: 350,
        blocks: 100,
        lines: 10,
    };
    write_dense_volume(&library, "Large Series 01", 1, 1001, 1001, shape);
    write_dense_volume(&library, "Large Series 01", 2, 1001, 1002, shape);
    write_dense_volume(&library, "Large Series 02", 1, 1002, 1003, shape);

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

    let peak = Arc::new(AtomicI64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(rss_anon(pid), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };

    let (fired_tx, fired) = mpsc::channel();
    let (done_tx, done) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("full pass fired") {
                let _ = fired_tx.send(Instant::now());
            } else if line.contains("full pass done") {
                let _ = done_tx.send(Instant::now());
            }
        }
    });

    let started = fired
        .recv_timeout(Duration::from_secs(60))
        .expect("the first metadata pass starts");
    let finished = done
        .recv_timeout(Duration::from_secs(180))
        .expect("the first metadata pass finishes");
    let after_pass = rss_anon(pid);
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();

    let peak = peak.load(Ordering::Relaxed);
    eprintln!(
        "cold pass: peak RssAnon {} MiB, after pass {} MiB, elapsed {:.2} s",
        peak / MIB,
        after_pass / MIB,
        finished.duration_since(started).as_secs_f64()
    );
    assert!(
        peak <= 256 * MIB,
        "cold pass peak RssAnon {} MiB > 256 MiB",
        peak / MIB
    );
    assert!(
        after_pass <= 64 * MIB,
        "after-pass RssAnon {} MiB > 64 MiB",
        after_pass / MIB
    );

    let series_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(library.join("Large Series 01/series.json")).unwrap(),
    )
    .unwrap();
    let volumes = series_json["volumes"].as_array().unwrap();
    assert_eq!(volumes.len(), 2);
    assert_eq!(volumes[0]["page_count"], 350);
    assert_eq!(volumes[0]["matched_page_count"], 350);
    assert_eq!(volumes[0]["character_count"], 350 * 100 * 10 * 14);
}
