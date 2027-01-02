//! A processor whose OCR backend installs in the background (`ServeOptions::install`):
//! it registers at once as not available (reason `installing`, with the progress), gives
//! back any work offered meanwhile, tells the library how far the install is, and when
//! the install is done registers again and takes work. A failed install makes it
//! available again with what it has.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bunko_processor::config::{LibrarySettings, ProcessorSettings, TlsVerify};
use bunko_processor::worker::in_process::{InProcessSpawner, serving_link};
use bunko_processor::{
    BenchConfig, FakeConfig, FakePipeline, ProcessorConfig, ServeOptions, remote, serve,
};
use bunko_proto::{Availability, Event, OcrInstall, Op, RegisterRequest};
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::{Notify, watch};

#[derive(Default)]
struct Lib {
    /// `register:<reason or ->`, `socket`, `<event>`, `availability:<paused>:<reason>:<stage>:<percent>`.
    log: Vec<String>,
    registrations: Vec<Option<Availability>>,
    logins: usize,
    /// The install is done by the login of this number.
    done_at_login: Option<(usize, watch::Sender<Option<OcrInstall>>)>,
}

type Shared = Arc<(Mutex<Lib>, Notify)>;

fn push(lib: &Shared, entry: String) {
    lib.0.lock().log.push(entry);
    lib.1.notify_waiters();
}

async fn token(State(lib): State<Shared>) -> Response {
    {
        let mut l = lib.0.lock();
        l.logins += 1;
        let login = l.logins;
        if let Some((_, tx)) = l.done_at_login.take_if(|(at, _)| *at == login) {
            tx.send_replace(done());
        }
    }
    axum::Json(json!({"token": "t", "token_type": "Bearer"})).into_response()
}

async fn register(State(lib): State<Shared>, body: Bytes) -> Response {
    let request: RegisterRequest = serde_json::from_slice(&body).unwrap();
    let reason = request
        .availability
        .as_ref()
        .and_then(|a| a.reason.clone())
        .unwrap_or_else(|| "-".into());
    lib.0
        .lock()
        .registrations
        .push(request.availability.clone());
    push(&lib, format!("register:{reason}"));
    axum::Json(json!({
        "protocol": 3, "processor_id": "p1", "socket": "/_processor/p1/socket",
        "results": "/_processor/p1/results/{sid}/{claim}", "archives": "/mokuro-reader/",
        "version": env!("CARGO_PKG_VERSION"),
        "engines": [{"engine": "hayai-nova", "precision": "auto-accuracy"}],
    }))
    .into_response()
}

async fn socket(State(lib): State<Shared>, upgrade: WebSocketUpgrade) -> Response {
    push(&lib, "socket".into());
    upgrade.on_upgrade(move |ws| drive(ws, lib))
}

/// Offer a session at once (as a library that missed the `availability` would).
async fn drive(mut ws: WebSocket, lib: Shared) {
    let open = Op::OpenSession {
        sid: format!("s{}", lib.0.lock().registrations.len()),
        generation: common::row("fake"),
    };
    ws.send(Message::Text(serde_json::to_string(&open).unwrap().into()))
        .await
        .unwrap();
    while let Some(Ok(message)) = ws.recv().await {
        let Message::Text(text) = message else {
            continue;
        };
        let event: Event = serde_json::from_str(text.as_str()).unwrap();
        let entry = match &event {
            Event::Ping | Event::Stats { .. } => continue,
            Event::Availability(a) => format!(
                "availability:{}:{}:{}:{}",
                a.paused,
                a.reason.as_deref().unwrap_or("-"),
                a.install.as_ref().map(|i| i.stage.as_str()).unwrap_or("-"),
                a.install
                    .as_ref()
                    .and_then(|i| i.percent)
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".into())
            ),
            other => {
                let name = serde_json::to_value(other).unwrap()["event"]
                    .as_str()
                    .unwrap()
                    .to_string();
                match other.sid() {
                    Some(sid) => format!("{name}:{sid}"),
                    None => name,
                }
            }
        };
        push(&lib, entry);
    }
}

async fn library() -> (String, Shared) {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();
    let lib: Shared = Arc::new((Mutex::new(Lib::default()), Notify::new()));
    let app = Router::new()
        .route("/login/api/token", post(token))
        .route("/_processor/register", post(register))
        .route("/_processor/{pid}/socket", get(socket))
        .with_state(lib.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), lib)
}

fn options(url: &str, storage: &std::path::Path) -> ServeOptions {
    let config = ProcessorConfig {
        library: LibrarySettings {
            url: url.into(),
            username: "gpu".into(),
            password: "pw".into(),
            tls_verify: TlsVerify::Yes,
        },
        processor: ProcessorSettings {
            name: "tower".into(),
            public_name: None,
            max_sessions: 1,
            storage: storage.to_path_buf(),
            archive_memory_mb: 0,
            worker_memory_mb: None,
            auto_update: false,
        },
        update: Default::default(),
    };
    let fake = FakePipeline::new(FakeConfig {
        load_delay: Duration::from_millis(20),
        ..Default::default()
    });
    let mut o = ServeOptions::new(config, Arc::new(fake));
    o.backoff_start = Duration::from_millis(100);
    o
}

async fn wait_for(lib: &Shared, secs: u64, done: impl Fn(&[String]) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let notified = lib.1.notified();
        if done(&lib.0.lock().log) {
            return;
        }
        if tokio::time::timeout_at(deadline, async {
            tokio::select! {
                _ = notified => {},
                _ = tokio::time::sleep(Duration::from_millis(50)) => {},
            }
        })
        .await
        .is_err()
        {
            panic!("timed out; log so far: {:?}", lib.0.lock().log);
        }
    }
}

fn running(stage: &str, percent: Option<u32>) -> Option<OcrInstall> {
    Some(OcrInstall {
        state: OcrInstall::RUNNING.into(),
        stage: stage.into(),
        percent,
        variant: Some("cpu".into()),
        ..OcrInstall::default()
    })
}

fn done() -> Option<OcrInstall> {
    Some(OcrInstall {
        state: OcrInstall::DONE.into(),
        stage: "done".into(),
        ..OcrInstall::default()
    })
}

fn has(log: &[String], entry: &str) -> bool {
    log.iter().any(|e| e == entry)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registers_at_once_takes_no_work_while_installing_then_registers_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (tx, rx) = watch::channel(running("downloading", Some(3)));
    let mut o = options(&url, dir.path());
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));

    // Registered at once, as not available, with the install's progress.
    wait_for(&lib, 10, |l| has(l, "register:installing")).await;
    let first = lib.0.lock().registrations[0].clone().unwrap();
    assert!(first.paused && first.is_installing());
    assert_eq!(first.install.as_ref().unwrap().percent, Some(3));
    // The session offered meanwhile is not opened (it exits without `ready`).
    wait_for(&lib, 10, |l| has(l, "exit:s1")).await;
    assert!(!lib.0.lock().log.iter().any(|e| e.starts_with("ready")));

    // Progress reaches the library (a new stage at once).
    tx.send_replace(running("models", Some(50)));
    wait_for(&lib, 10, |l| {
        has(l, "availability:true:installing:models:50")
    })
    .await;

    // Done: it registers again, available, and takes the session it is offered.
    tx.send_replace(Some(OcrInstall {
        state: OcrInstall::DONE.into(),
        stage: "done".into(),
        ..OcrInstall::default()
    }));
    wait_for(&lib, 10, |l| has(l, "register:-") && has(l, "ready:s2")).await;
    let log = lib.0.lock().log.clone();
    let again = log.iter().position(|e| e == "register:-").unwrap();
    let exit = log.iter().position(|e| e == "exit:s1").unwrap();
    assert!(exit < again, "{log:?}");
    assert_eq!(lib.0.lock().registrations[1], None);
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_install_makes_it_available_with_what_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (tx, rx) = watch::channel(running("downloading", None));
    let mut o = options(&url, dir.path());
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| {
        has(l, "register:installing") && has(l, "exit:s1")
    })
    .await;
    tx.send_replace(Some(OcrInstall {
        state: OcrInstall::FAILED.into(),
        stage: "failed".into(),
        message: Some("the download failed".into()),
        ..OcrInstall::default()
    }));
    // Available again on the same connection (no new registration).
    wait_for(&lib, 10, |l| has(l, "availability:false:-:-:-")).await;
    assert_eq!(
        lib.0
            .lock()
            .log
            .iter()
            .filter(|e| e.starts_with("register"))
            .count(),
        1
    );
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

fn failed() -> Option<OcrInstall> {
    Some(OcrInstall {
        state: OcrInstall::FAILED.into(),
        stage: "failed".into(),
        message: Some("the download failed".into()),
        ..OcrInstall::default()
    })
}

fn registrations(lib: &Shared) -> usize {
    lib.0
        .lock()
        .log
        .iter()
        .filter(|e| e.starts_with("register"))
        .count()
}

/// The install failed part-way, then a retry found nothing left to do (the failure
/// clears): the processor registers again, so models that arrived since show up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_that_clears_registers_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (tx, rx) = watch::channel(running("downloading", None));
    let mut o = options(&url, dir.path());
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| {
        has(l, "register:installing") && has(l, "exit:s1")
    })
    .await;
    tx.send_replace(failed());
    wait_for(&lib, 10, |l| has(l, "availability:false:-:-:-")).await;
    assert_eq!(registrations(&lib), 1);
    tx.send_replace(None);
    wait_for(&lib, 10, |l| has(l, "register:-")).await;
    assert_eq!(registrations(&lib), 2);
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

/// Regression: the same failure and clear, sent back to back. A watch channel keeps
/// only the latest value, so the session can see the install go from running straight
/// to none without ever seeing the failure. It still registers again (this made
/// `a_failure_that_clears_registers_again` flaky).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_cleared_before_the_session_looks_registers_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (tx, rx) = watch::channel(running("downloading", None));
    let mut o = options(&url, dir.path());
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| {
        has(l, "register:installing") && has(l, "exit:s1")
    })
    .await;
    tx.send_replace(failed());
    tx.send_replace(None);
    wait_for(&lib, 10, |l| has(l, "register:-")).await;
    assert_eq!(registrations(&lib), 2);
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

/// A retry after a failure (or an install started from the dashboard after the
/// registration) that finishes: the processor registers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_that_finishes_later_registers_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (tx, rx) = watch::channel(failed());
    let mut o = options(&url, dir.path());
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| has(l, "register:-")).await;
    tx.send_replace(running("models", Some(10)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(registrations(&lib), 1);
    tx.send_replace(Some(OcrInstall {
        state: OcrInstall::DONE.into(),
        stage: "done".into(),
        ..OcrInstall::default()
    }));
    wait_for(&lib, 10, |l| {
        l.iter().filter(|e| e.starts_with("register")).count() == 2
    })
    .await;
    // Once: the new connection does not take the old "done" for another install.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(registrations(&lib), 2);
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

/// The install ends while the worker the processor registers with is starting: that
/// worker runs what was there before, so the processor registers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_that_ends_while_the_worker_starts_registers_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (tx, rx) = watch::channel(running("models", Some(90)));
    let config = options(&url, dir.path()).config;
    let pipeline = Arc::new(FakePipeline::new(FakeConfig::default()));
    let (work, storage) = (remote::work_dir(&config), config.processor.storage.clone());
    let spawner = InProcessSpawner::new(move |_| {
        tx.send_replace(Some(OcrInstall {
            state: OcrInstall::DONE.into(),
            stage: "done".into(),
            ..OcrInstall::default()
        }));
        Ok(serving_link(
            pipeline.clone(),
            work.clone(),
            BenchConfig::default(),
            Some(remote::remote_options(storage.clone(), 0, 2)),
        ))
    });
    let mut o = ServeOptions::with_workers(config, spawner);
    o.backoff_start = Duration::from_millis(100);
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| {
        l.iter().filter(|e| e.starts_with("register")).count() == 2
    })
    .await;
    let log = lib.0.lock().log.clone();
    assert!(has(&log, "register:installing"), "{log:?}");
    assert_eq!(lib.0.lock().registrations[1], None, "{log:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(registrations(&lib), 2);
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

/// No worker started while the install ran, then one did, and the install ends after that
/// connection and before the next login, when nothing watches it. The worker that waits
/// for the registration runs what was there before: another registers after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_that_ends_between_two_connections_registers_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (tx, rx) = watch::channel(running("models", Some(90)));
    lib.0.lock().done_at_login = Some((2, tx));
    let config = options(&url, dir.path()).config;
    let pipeline = Arc::new(FakePipeline::new(FakeConfig::default()));
    let (work, storage) = (remote::work_dir(&config), config.processor.storage.clone());
    let mut tried = false;
    let spawner = InProcessSpawner::new(move |_| {
        if !std::mem::replace(&mut tried, true) {
            return Err(std::io::Error::other("no such driver"));
        }
        Ok(serving_link(
            pipeline.clone(),
            work.clone(),
            BenchConfig::default(),
            Some(remote::remote_options(storage.clone(), 0, 2)),
        ))
    });
    let mut o = ServeOptions::with_workers(config, spawner.clone());
    o.backoff_start = Duration::from_millis(100);
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| has(l, "register:-")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = lib.0.lock().log.clone();
    let registered: Vec<&String> = log.iter().filter(|e| e.starts_with("register")).collect();
    // Without a worker, with the one started before the install ended, and with its own.
    assert_eq!(
        registered,
        ["register:installing", "register:installing", "register:-"],
        "{log:?}"
    );
    assert_eq!(spawner.spawned(), 2, "a worker started after the install");
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

/// The library names its engines at registration: kept in the storage, and the binary's
/// hook (which fetches missing models) runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_library_engines_are_kept_and_announced() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let mut o = options(&url, dir.path());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    o.on_engines = Some(Arc::new(move || {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| has(l, "register:-")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while calls.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "hook not called");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let wants = bunko_processor::wants::read(dir.path()).unwrap();
    assert_eq!(wants.len(), 1);
    assert_eq!(wants[0].engine, "hayai-nova");
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}

/// No install: nothing changes (no availability at registration).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_an_install_it_registers_available() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library().await;
    let (_tx, rx) = watch::channel(None);
    let mut o = options(&url, dir.path());
    o.install = Some(rx);
    let stop = o.shutdown.clone();
    let task = tokio::spawn(serve(o));
    wait_for(&lib, 10, |l| has(l, "register:-") && has(l, "ready:s1")).await;
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(20), task).await;
}
