//! A server stopped inside a process that goes on (the Android app restarts its server
//! that way) is freed: its database and library go, and nothing of it stays open,
//! however many servers come after it. Each later server gets its own refused
//! processor logins. One whose library is in a cloud folder is freed too.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine;
use bunko_core::Config;
use bunko_core::config::LibraryBackend;
use bunko_remote::fake::FakeBackend;
use bunko_server::admin::OcrAdmin;
use bunko_server::app::{ServeOptions, Services, assemble, serve_router};

const CYCLES: usize = 5;

/// How long a stopped server may take to finish closing (work it had started, such as
/// a first OCR walk, may still hold its database for a moment).
const SETTLE: Duration = Duration::from_secs(10);

fn config(base: std::path::PathBuf) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.server.host = "127.0.0.1".into();
    // The network port starts closed and is opened on a listener the test bound itself
    // (port zero), so no other test can take the port in between.
    c.server.port = 0;
    c.admin.in_app = true;
    c.server.serve_readers = false;
    c.update.check = false;
    c.update.auto = false;
    c.ocr.local_processing = false;
    c.ocr.autobench = false;
    c.catalog.enrich_community = false;
    c
}

/// Takes samples until one is `done`. Once `give_up` says so, `Err` with the last one.
fn wait_for<S>(
    mut sample: impl FnMut() -> S,
    done: impl Fn(&S) -> bool,
    mut give_up: impl FnMut() -> bool,
) -> Result<S, S> {
    loop {
        let s = sample();
        if done(&s) {
            return Ok(s);
        }
        if give_up() {
            return Err(s);
        }
        std::thread::yield_now();
    }
}

fn deadline(after: Duration) -> impl FnMut() -> bool {
    let until = Instant::now() + after;
    move || Instant::now() >= until
}

/// A `GET` with the credentials of an account that does not exist: its status line.
fn refused_get(port: u16, path: &str, user: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let auth = base64::engine::general_purpose::STANDARD.encode(format!("{user}:wrong"));
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic {auth}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out.lines().next().unwrap_or_default().to_string()
}

/// One scan of a descriptor folder: what each entry links to, sorted. A failed entry
/// or link read fails the whole scan, since a scan with a gap could equal the idle one.
fn scan(
    entries: impl IntoIterator<Item = std::io::Result<PathBuf>>,
    link: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> std::io::Result<Vec<String>> {
    let mut open = Vec::new();
    for entry in entries {
        open.push(link(&entry?)?.display().to_string());
    }
    open.sort();
    Ok(open)
}

/// What this process has open, one entry per descriptor.
#[cfg(target_os = "linux")]
fn open_now() -> std::io::Result<Vec<String>> {
    let entries = bunko_store::fs::read_dir("/proc/self/fd")?.map(|e| e.map(|e| e.path()));
    scan(entries, |p| bunko_store::fs::read_link(p))
}

/// What `now` has open beyond `then`, and what of `then` it lacks.
#[cfg(target_os = "linux")]
fn difference(now: &[String], then: &[String]) -> (Vec<String>, Vec<String>) {
    let mut extra = now.to_vec();
    let mut missing = Vec::new();
    for d in then {
        match extra.iter().position(|e| e == d) {
            Some(i) => {
                extra.remove(i);
            }
            None => missing.push(d.clone()),
        }
    }
    (extra, missing)
}

/// What must be gone once a server has stopped, and the refused logins its admin
/// panel listed while it ran.
struct Stopped {
    db: Weak<bunko_db::Database>,
    library: Weak<bunko_server::library::LibraryRuntime>,
    refused: Vec<serde_json::Value>,
}

/// What every server sets up once per process (the stop signal's handlers), set up
/// before the idle descriptors are taken, on a runtime of its own that is dropped.
fn warm_up() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::select! {
            biased;
            _ = bunko_server::serve::shutdown_signal() => {}
            _ = std::future::ready(()) => {}
        }
    });
}

/// One server as the Android app runs it: its own runtime, built, served until its
/// library services started and it answered one refused processor login (`user`),
/// stopped and dropped.
fn one_server(config: Config, user: &str) -> Stopped {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let opts = ServeOptions::default();
    let services = {
        let _in = runtime.enter();
        Services::new(config, None, &opts).unwrap()
    };
    let db = Arc::downgrade(&services.db);
    let library = Arc::downgrade(&services.library);
    let refused = runtime.block_on(async {
        let router = assemble(&services, &opts);
        let serve = async { serve_router(&services, router).await.unwrap() };
        let drive = async {
            let core = &services.core;
            let until = Instant::now() + Duration::from_secs(30);
            while !core.network.waiting() {
                assert!(Instant::now() < until, "the server did not start");
                tokio::task::yield_now().await;
            }
            let listener = core.bind_network().await.unwrap();
            let listener = listener.expect("a server waits for its port");
            let port = listener.local_addr().unwrap().port();
            core.open_network(Some(listener));
            let user = user.to_string();
            let status = bunko_core::mem::spawn_blocking(move || {
                refused_get(port, "/_processor/jobs", &user)
            })
            .await
            .unwrap();
            assert!(status.contains(" 401 "), "{status}");
            // A cloud library starts once its first sync and adoption are over.
            while !services.library.is_started() {
                assert!(Instant::now() < until, "the library did not start");
                tokio::task::yield_now().await;
            }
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
    Stopped {
        db,
        library,
        refused,
    }
}

/// Waits (up to [`SETTLE`]) until the database and library of stopped `server` are
/// dropped. Fails naming what is still held.
fn wait_dropped(server: &str, s: &Stopped) {
    let held = wait_for(
        || (s.db.strong_count(), s.library.strong_count()),
        |&(db, library)| db == 0 && library == 0,
        deadline(SETTLE),
    );
    if let Err((db, library)) = held {
        panic!(
            "{server} still held {SETTLE:?} after its stop: its database by {db} references, its library by {library}"
        );
    }
}

/// Waits (up to [`SETTLE`]) for a complete scan finding exactly the `idle` descriptors.
/// Fails naming what `server` left open, or the last scan's error.
#[cfg(target_os = "linux")]
fn wait_closed(server: &str, idle: &[String]) {
    let idle_now = |open: &std::io::Result<Vec<String>>| matches!(open, Ok(o) if o == idle);
    match wait_for(open_now, idle_now, deadline(SETTLE)) {
        Ok(_) => {}
        Err(Ok(open)) => {
            let (extra, missing) = difference(&open, idle);
            panic!("{server}: {SETTLE:?} after its stop, still open {extra:?}, closed {missing:?}")
        }
        Err(Err(e)) => panic!("{server}: no complete descriptor scan in {SETTLE:?}: {e}"),
    }
}

#[test]
fn a_stopped_server_is_freed_and_the_next_one_hears_its_own_refusals() {
    warm_up();
    #[cfg(target_os = "linux")]
    let idle = open_now().expect("a complete scan of the idle descriptors");
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let mut refused = Vec::new();
    for n in 1..=CYCLES {
        let user = format!("ghost{n}");
        let stopped = one_server(config(base.clone()), &user);
        wait_dropped(&format!("server {n}"), &stopped);
        #[cfg(target_os = "linux")]
        wait_closed(&format!("server {n}"), &idle);
        let names: Vec<String> = stopped
            .refused
            .iter()
            .map(|f| f["username"].as_str().unwrap_or_default().to_string())
            .collect();
        refused.push(names);
    }
    // Each server lists the processor login it refused itself, and only that one.
    let expected: Vec<Vec<String>> = (1..=CYCLES).map(|n| vec![format!("ghost{n}")]).collect();
    assert_eq!(refused, expected, "refused logins each server listed");

    // The same for a cloud library, whose store holds the library and the OCR control.
    // Here and not in a test of its own: the descriptors above are the whole process's.
    let base = dir.path().join("cloud");
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put("mokuro-reader/Series/Vol 1.cbz", b"zip");
    bunko_server::storage::testing::register(&base, fake);
    let mut cloud = config(base);
    cloud.storage.library.backend = LibraryBackend::GDrive;
    wait_dropped("the cloud server", &one_server(cloud, "ghost"));
}

/// The wait above ends on what it waits for, not on two equal readings, and only a
/// state that never clears runs out its time.
#[test]
fn the_wait_ends_on_the_settled_state_only() {
    let idle = vec!["pipe".to_string(), "socket".to_string()];
    let mut extra = idle.clone();
    extra.push("anon_inode:[eventfd]".into());
    // Two equal readings with an eventfd still open, then the idle ones.
    let mut samples = vec![extra.clone(), extra.clone(), idle.clone()].into_iter();
    let mut tries = 0;
    let got = wait_for(
        || samples.next().unwrap(),
        |s| *s == idle,
        || {
            tries += 1;
            tries > 10
        },
    );
    assert_eq!(got, Ok(idle.clone()));
    // A last reference dropped late.
    let mut counts = [2usize, 1, 1, 0].into_iter();
    let mut tries = 0;
    let got = wait_for(
        || counts.next().unwrap(),
        |&c| c == 0,
        || {
            tries += 1;
            tries > 10
        },
    );
    assert_eq!(got, Ok(0));
    // A descriptor that stays open: the wait runs out and fails with it.
    let mut tries = 0;
    let got = wait_for(
        || extra.clone(),
        |s| *s == idle,
        || {
            tries += 1;
            tries > 10
        },
    );
    assert_eq!(got, Err(extra.clone()));
    assert_eq!(tries, 11);
}

/// A descriptor scan with a gap never counts as the idle one: an entry that failed to
/// read, or a link that failed to read, fails the scan, and the wait goes on; errors
/// that never stop run the wait out with the error.
#[test]
fn an_incomplete_scan_never_matches_the_idle_one() {
    let idle = vec!["pipe".to_string(), "socket".to_string()];
    let fd = |n: &str| Ok(PathBuf::from(n));
    let link = |p: &Path| match p.to_str() {
        Some("3") => Ok(PathBuf::from("pipe")),
        Some("4") => Ok(PathBuf::from("socket")),
        _ => Err(std::io::Error::other("the descriptor closed")),
    };
    let broken = || Err(std::io::Error::other("the folder could not be read"));
    let scans = [
        // Every idle entry, and an error where a third one was.
        vec![fd("3"), fd("4"), broken()],
        // Every idle entry, and one whose link failed to read.
        vec![fd("3"), fd("4"), fd("5")],
        // Complete.
        vec![fd("3"), fd("4")],
    ];
    let mut scans = scans.into_iter();
    let mut taken = 0;
    let got = wait_for(
        || {
            taken += 1;
            scan(scans.next().unwrap(), link)
        },
        |s| matches!(s, Ok(o) if *o == idle),
        || false,
    );
    assert_eq!(got.unwrap().unwrap(), idle);
    assert_eq!(taken, 3, "only the complete scan ends the wait");
    // Errors that never stop.
    let mut tries = 0;
    let got = wait_for(
        || scan(vec![fd("3"), fd("4"), broken()], link),
        |s| matches!(s, Ok(o) if *o == idle),
        || {
            tries += 1;
            tries > 10
        },
    );
    assert!(matches!(got, Err(Err(_))), "{got:?}");
}
