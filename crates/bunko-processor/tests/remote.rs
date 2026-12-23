//! `serve` end to end against a minimal fake library: token → register → socket →
//! open_session → volume (archive GET) → result PUT → volume_done → close → exit.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use bunko_processor::config::{LibrarySettings, ProcessorSettings, TlsVerify};
use bunko_processor::worker::host::WorkerEnd;
use bunko_processor::worker::in_process::{InProcessSpawner, serving_link};
use bunko_processor::worker::wire::{FromWorker, Hello, ToWorker, WORKER_PROTOCOL, write_frame};
use bunko_processor::{
    BenchConfig, FakeConfig, FakePipeline, ProcessorConfig, ServeError, ServeExit, ServeOptions,
    remote, serve,
};
use bunko_proto::{Availability, Event, Op, RegisterRequest, VersionMismatch, VolumeOp};
use common::script::{SOON, next_child_within, scripted};
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::json;
use sha2::Digest;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    RoundTrip,
    /// Close the first socket at the first page of the first volume.
    DropOnFirstPage,
    /// Two sessions one after the other on the same archive (a library taking work by
    /// volume): the first claim says `keep_archive: keep`, the second names the ETag
    /// `second_etag` and, unless `let_go`, the archive among those the processor still
    /// runs (`kept_archives`).
    TwoClaims {
        keep: bool,
        second_etag: &'static str,
        let_go: bool,
    },
    /// One session handed `v1`; the test ends it.
    OneVolume,
    /// As the real one schedules ([`schedule`]): `v1` to `v<n>`, two in hand at a time.
    Backlog(u32),
}

struct Lib {
    mode: Mode,
    archive: Vec<u8>,
    token_ok: bool,
    upload_status: u16,
    /// Everything that happened, in order: `token`, `register`, `socket`,
    /// `upload:<claim>`, `<socket n>:<event>[:<claim>]`.
    log: Vec<String>,
    events: Vec<(u32, Event)>,
    registers: Vec<RegisterRequest>,
    uploads: HashMap<String, (String, String, Vec<u8>)>,
    sockets: u32,
    /// Archive GETs answered.
    gets: u32,
    /// Archive GETs are refused (401) while its first socket is open.
    refuse_first: bool,
    /// The library opens the second session only once this has a permit.
    second: Option<Arc<Semaphore>>,
    /// The archive GET with this number (from 1) is never answered.
    stalled_get: Option<u32>,
    /// Ends the socket that is open.
    cut: CancellationToken,
    /// [`Mode::Backlog`]: volumes nobody has.
    queue: VecDeque<String>,
    /// [`Mode::Backlog`]: a session is closed as this archive GET arrives, whatever it
    /// has in hand.
    close_at_get: Option<u32>,
    /// [`Mode::Backlog`]: as the first pause arrives, a volume and a session with one
    /// more are on their way.
    crosses: bool,
    /// [`Mode::Backlog`]: volumes a session ended with that its runner had.
    blamed: Vec<String>,
    /// The release the library is of, if another: a processor that follows it updates.
    version: Option<String>,
}

type Shared = Arc<(Mutex<Lib>, Notify)>;

const TOKEN: &str = "tok-1";

fn bearer_ok(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {TOKEN}"))
}

async fn token(State(lib): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let mut l = lib.0.lock();
    l.log.push("token".into());
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    if !l.token_ok
        || basic != "Basic Z3B1OnB3"
        || request["kind"] != "processor"
        || request["label"] != "tower"
    {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "Invalid credentials"})),
        )
            .into_response();
    }
    axum::Json(json!({"token": TOKEN, "token_type": "Bearer", "kind": "processor", "user": {"username": "gpu", "role": "processor"}}))
        .into_response()
}

async fn register(State(lib): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    if !bearer_ok(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "Authentication required"})),
        )
            .into_response();
    }
    let request: RegisterRequest = serde_json::from_slice(&body).unwrap();
    if request.protocol != 3 {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": format!("this server speaks protocol 3, not {}", request.protocol), "protocols": [3], "version": "0.7.0-test"})),
        )
            .into_response();
    }
    let mut l = lib.0.lock();
    l.log.push("register".into());
    l.registers.push(request);
    let pid = format!("p{}", l.registers.len());
    let ours = env!("CARGO_PKG_VERSION");
    let mismatch = l
        .version
        .as_ref()
        .and_then(|v| VersionMismatch::between(v, ours));
    axum::Json(json!({
        "version_mismatch": mismatch,
        "protocol": 3,
        "processor_id": pid,
        "socket": format!("/_processor/{pid}/socket"),
        "results": format!("/_processor/{pid}/results/{{sid}}/{{claim}}"),
        "archives": "/mokuro-reader/",
        "version": "0.7.0-test",
    }))
    .into_response()
}

async fn archive(
    State(lib): State<Shared>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !bearer_ok(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if lib.0.lock().refuse_first {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if path != "Series A/Vol 1.cbz" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (body, stalled) = {
        let mut l = lib.0.lock();
        l.gets += 1;
        (l.archive.clone(), l.stalled_get == Some(l.gets))
    };
    lib.1.notify_waiters();
    if stalled {
        std::future::pending::<()>().await;
    }
    (
        [(header::ETAG, "\"a1\""), (header::ACCEPT_RANGES, "bytes")],
        body,
    )
        .into_response()
}

async fn result(
    State(lib): State<Shared>,
    Path((_pid, _sid, claim)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !bearer_ok(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let name = headers
        .get("x-mokuro-sidecar-name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let sha = headers
        .get("x-mokuro-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mut l = lib.0.lock();
    l.log.push(format!("upload:{claim}"));
    l.uploads.insert(claim, (name, sha, body.to_vec()));
    StatusCode::from_u16(l.upload_status)
        .unwrap()
        .into_response()
}

async fn socket(
    State(lib): State<Shared>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !bearer_ok(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let n = {
        let mut l = lib.0.lock();
        l.sockets += 1;
        l.log.push("socket".into());
        l.sockets
    };
    upgrade.on_upgrade(move |ws| drive(ws, lib, n))
}

fn op(op: &Op) -> Message {
    Message::Text(serde_json::to_string(op).unwrap().into())
}

const ARCHIVE: &str = "/mokuro-reader/Series A/Vol 1.cbz";

fn volume() -> Op {
    volume_of("s1", "v1", "\"a1\"", false, None)
}

fn volume_of(
    sid: &str,
    claim: &str,
    etag: &str,
    keep_archive: bool,
    kept_archives: Option<Vec<String>>,
) -> Op {
    Op::Volume(VolumeOp {
        sid: sid.into(),
        claim: claim.into(),
        archive: ARCHIVE.into(),
        sidecar_name: "Vol 1.mokuro".into(),
        title: "Series A".into(),
        volume_title: "Vol 1".into(),
        title_uuid: Some("tu".into()),
        volume_uuid: Some("vu".into()),
        size: None,
        etag: Some(etag.into()),
        keep_archive,
        kept_archives,
    })
}

/// The library's side of one socket.
async fn drive(mut ws: WebSocket, lib: Shared, n: u32) {
    let mode = lib.0.lock().mode;
    if matches!(mode, Mode::Backlog(_)) {
        return schedule(ws, lib, n).await;
    }
    if n == 1 {
        ws.send(op(&Op::OpenSession {
            sid: "s1".into(),
            generation: common::row("fake"),
        }))
        .await
        .unwrap();
    }
    let cut = lib.0.lock().cut.clone();
    while let Some(Some(Ok(message))) = cut.run_until_cancelled(ws.recv()).await {
        let Message::Text(text) = message else {
            continue;
        };
        let event: Event = serde_json::from_str(text.as_str()).unwrap();
        let name = serde_json::to_value(&event).unwrap()["event"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let mut l = lib.0.lock();
            l.log.push(match event.claim() {
                Some(c) => format!("{n}:{name}:{c}"),
                None => format!("{n}:{name}"),
            });
            l.events.push((n, event.clone()));
        }
        lib.1.notify_waiters();
        if n != 1 {
            continue;
        }
        if let Mode::TwoClaims {
            keep,
            second_etag,
            let_go,
        } = mode
        {
            let held = || Some(vec![ARCHIVE.to_string()]);
            match &event {
                Event::Ready { sid, .. } if sid == "s1" => {
                    ws.send(op(&volume_of("s1", "v1", "\"a1\"", keep, held())))
                        .await
                        .unwrap();
                }
                Event::Ready { sid, .. } => {
                    let named = if let_go { Some(Vec::new()) } else { held() };
                    ws.send(op(&volume_of(sid, "v2", second_etag, false, named)))
                        .await
                        .unwrap();
                }
                Event::VolumeDone { sid, .. } | Event::VolumeFailed { sid, .. } => {
                    ws.send(op(&Op::CloseSession { sid: sid.clone() }))
                        .await
                        .unwrap();
                }
                Event::Exit { sid, .. } if sid == "s1" => {
                    let second = lib.0.lock().second.clone();
                    if let Some(second) = second {
                        second.acquire().await.unwrap().forget();
                    }
                    ws.send(op(&Op::OpenSession {
                        sid: "s2".into(),
                        generation: common::row("fake"),
                    }))
                    .await
                    .unwrap();
                }
                _ => {}
            }
            continue;
        }
        match (&event, mode) {
            (Event::Ready { .. }, _) => ws.send(op(&volume())).await.unwrap(),
            (Event::Page { .. }, Mode::DropOnFirstPage) => return,
            (Event::VolumeDone { .. } | Event::VolumeFailed { .. }, Mode::RoundTrip) => {
                ws.send(op(&Op::CloseSession { sid: "s1".into() }))
                    .await
                    .unwrap();
            }
            _ => {}
        }
    }
}

/// The library's side of a socket for [`Mode::Backlog`], as the real one schedules: it
/// alone knows where every volume is, hands a session two at a time, and closes one that
/// has none in hand once nothing is left or the processor takes no work. Of an
/// `availability` it reads only whether it does: a release that does not know the reason
/// (0.8.0-beta.3 and older) does no more.
async fn schedule(mut ws: WebSocket, lib: Shared, n: u32) {
    let cut = lib.0.lock().cut.clone();
    let mut paused = {
        let l = lib.0.lock();
        let told = l.registers.last().and_then(|r| r.availability.clone());
        told.is_some_and(|a| a.paused)
    };
    // The open sessions, oldest first: their volumes, and whether they were closed.
    let mut open: Vec<(String, Vec<String>, bool)> = Vec::new();
    let mut opened = 0;
    loop {
        let mut ops = Vec::new();
        {
            let mut l = lib.0.lock();
            let left = !l.queue.is_empty();
            let close_now = l.close_at_get.is_some_and(|n| l.gets >= n);
            if open.iter().all(|(_, _, closed)| *closed) && open.len() < 2 && !paused && left {
                opened += 1;
                let sid = format!("s{n}{opened}");
                ops.push(Op::OpenSession {
                    sid: sid.clone(),
                    generation: common::row("fake"),
                });
                open.push((sid, Vec::new(), false));
            }
            for (sid, held, closed) in open.iter_mut().filter(|(_, _, closed)| !closed) {
                while !paused && held.len() < 2 && !close_now {
                    let Some(claim) = l.queue.pop_front() else {
                        break;
                    };
                    ops.push(volume_of(sid, &claim, "\"a1\"", false, None));
                    held.push(claim);
                }
                if held.is_empty() || close_now {
                    ops.push(Op::CloseSession { sid: sid.clone() });
                    *closed = true;
                }
            }
            if close_now {
                l.close_at_get = None;
            }
        }
        for o in &ops {
            ws.send(op(o)).await.unwrap();
        }
        let news = lib.1.notified();
        let message = tokio::select! {
            message = ws.recv() => message,
            _ = news => continue,
            _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
            _ = cut.cancelled() => None,
        };
        let Some(Ok(message)) = message else {
            // Gone: what it had is nobody's again.
            let mut l = lib.0.lock();
            for claim in open.into_iter().flat_map(|(_, held, _)| held).rev() {
                l.queue.push_front(claim);
            }
            return;
        };
        let Message::Text(text) = message else {
            continue;
        };
        let event: Event = serde_json::from_str(text.as_str()).unwrap();
        let mut crossing = Vec::new();
        {
            let mut l = lib.0.lock();
            let name = serde_json::to_value(&event).unwrap()["event"].clone();
            l.log.push(match event.claim() {
                Some(c) => format!("{}:{c}", name.as_str().unwrap()),
                None => name.as_str().unwrap().to_string(),
            });
            l.events.push((n, event.clone()));
            match &event {
                Event::Availability(a) => {
                    if a.paused && std::mem::take(&mut l.crosses) {
                        let claims: Vec<String> = l.queue.drain(..2).collect();
                        let sid = open[0].0.clone();
                        crossing.push(volume_of(&sid, &claims[0], "\"a1\"", false, None));
                        open[0].1.push(claims[0].clone());
                        crossing.push(Op::OpenSession {
                            sid: "late".into(),
                            generation: common::row("fake"),
                        });
                        crossing.push(volume_of("late", &claims[1], "\"a1\"", false, None));
                        open.push(("late".into(), vec![claims[1].clone()], false));
                    }
                    paused = a.paused;
                }
                Event::VolumeDone { id, .. } | Event::VolumeFailed { id, .. } => {
                    open.iter_mut()
                        .for_each(|(_, held, _)| held.retain(|c| c != id));
                }
                Event::Released { claims } => {
                    for (_, held, _) in &mut open {
                        let back = held.extract_if(.., |c| claims.contains(c));
                        l.queue.extend(back);
                    }
                }
                Event::Exit {
                    sid, unfinished, ..
                } => {
                    if let Some(at) = open.iter().position(|(s, _, _)| s == sid) {
                        let (_, held, _) = open.remove(at);
                        let (had, back): (Vec<_>, Vec<_>) = held
                            .into_iter()
                            .partition(|c| unfinished.as_ref().is_none_or(|had| had.contains(c)));
                        l.blamed.extend(had);
                        l.queue.extend(back);
                    }
                }
                _ => {}
            }
        }
        for o in &crossing {
            ws.send(op(o)).await.unwrap();
        }
        lib.1.notify_waiters();
    }
}

async fn library(mode: Mode, token_ok: bool, upload_status: u16) -> (String, Shared) {
    let lib: Shared = Arc::new((
        Mutex::new(Lib {
            mode,
            archive: common::volume(3, 10_000),
            token_ok,
            upload_status,
            log: Vec::new(),
            events: Vec::new(),
            registers: Vec::new(),
            uploads: HashMap::new(),
            sockets: 0,
            gets: 0,
            refuse_first: false,
            second: None,
            stalled_get: None,
            cut: CancellationToken::new(),
            queue: match mode {
                Mode::Backlog(n) => (1..=n).map(|n| format!("v{n}")).collect(),
                _ => VecDeque::new(),
            },
            close_at_get: None,
            crosses: false,
            blamed: Vec::new(),
            version: None,
        }),
        Notify::new(),
    ));
    let app = Router::new()
        .route("/login/api/token", post(token))
        .route("/_processor/register", post(register))
        .route("/_processor/{pid}/socket", get(socket))
        .route("/_processor/{pid}/results/{sid}/{claim}", put(result))
        .route("/mokuro-reader/{*path}", get(archive))
        .with_state(lib.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/"), lib)
}

fn config(url: &str, storage: &std::path::Path) -> ProcessorConfig {
    ProcessorConfig {
        library: LibrarySettings {
            url: url.trim_end_matches('/').into(),
            username: "gpu".into(),
            password: "pw".into(),
            tls_verify: TlsVerify::Yes,
        },
        processor: ProcessorSettings {
            name: "tower".into(),
            public_name: Some("the big box".into()),
            max_sessions: 2,
            storage: storage.to_path_buf(),
            archive_memory_mb: 0,
            worker_memory_mb: None,
            auto_update: false,
        },
        update: Default::default(),
    }
}

/// Wait until `done(lib)` holds.
async fn wait_for(lib: &Shared, secs: u64, done: impl Fn(&Lib) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let notified = lib.1.notified();
        if done(&lib.0.lock()) {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn register_socket_volume_upload_done_close_exit() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::RoundTrip, true, 200).await;
    let fake = FakePipeline::new(FakeConfig {
        load_delay: Duration::from_millis(50),
        ..Default::default()
    });
    let mut options = ServeOptions::new(config(&url, dir.path()), Arc::new(fake.clone()));
    options.backoff_start = Duration::from_millis(100);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));

    wait_for(&lib, 15, |l| l.log.iter().any(|e| e == "1:exit")).await;
    let (log, events, registers, uploads) = {
        let l = lib.0.lock();
        (
            l.log.clone(),
            l.events.clone(),
            l.registers.clone(),
            l.uploads.clone(),
        )
    };
    let flow: Vec<&str> = log
        .iter()
        .filter(|e| {
            !e.starts_with("1:page") && !e.starts_with("1:stats") && !e.starts_with("upload")
        })
        .map(String::as_str)
        .collect();
    assert_eq!(
        flow,
        [
            "token",
            "register",
            "socket",
            "1:ready",
            "1:fetch:v1",
            "1:volume_started:v1",
            "1:volume_done:v1",
            "1:exit"
        ]
    );
    let at = |name: &str| log.iter().position(|e| e == name).unwrap();
    assert!(
        at("upload:v1") < at("1:volume_done:v1"),
        "the sidecar is uploaded BEFORE volume_done: {log:?}"
    );

    let request = &registers[0];
    assert_eq!(request.protocol, 3);
    assert_eq!(request.name.as_deref(), Some("tower"));
    assert_eq!(request.public_name.as_deref(), Some("the big box"));
    assert_eq!(request.max_sessions, 2);
    assert_eq!(request.catalog.engines, ["fake"]);
    assert_eq!(
        request.catalog.engine_revisions,
        [("fake".to_string(), 1)].into(),
        "each listed engine's revision is announced"
    );
    assert_eq!(request.host.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        request.host.bench_modes,
        [bunko_proto::BENCH_QUICK],
        "it says it runs the quick first estimate"
    );

    let archive = lib.0.lock().archive.clone();
    let (name, sha, body) = &uploads["v1"];
    assert_eq!(
        name, "Vol%201.mokuro",
        "the header carries the percent-encoded name"
    );
    assert_eq!(*sha, hex::encode(sha2::Sha256::digest(body)));
    let sidecar: serde_json::Value = serde_json::from_slice(body).unwrap();
    assert_eq!(sidecar["pages"].as_array().unwrap().len(), 3);
    assert_eq!(sidecar["title"], "Series A");
    assert_eq!(sidecar["ocr_engine"]["revision"], 1);
    for (_, event) in &events {
        match event {
            Event::Fetch { state, detail, .. } => {
                assert_eq!(state, "ready");
                assert_eq!(
                    detail["crc32"],
                    format!("{:08x}", crc32fast::hash(&archive))
                );
                assert_eq!(detail["placement"], "disk");
                assert_eq!(detail["members"], 3);
            }
            Event::VolumeDone {
                sidecar_sha256,
                pages,
                ..
            } => {
                assert_eq!(sidecar_sha256.as_deref(), Some(sha.as_str()));
                assert_eq!(*pages, 3);
            }
            Event::Exit { returncode, .. } => assert_eq!(*returncode, Some(0)),
            _ => {}
        }
    }
    // Workspaces and spooled archives are gone once the claim is over.
    let work = dir.path().join(".processing/work");
    assert!(!work.join("s1").exists());
    assert_eq!(
        std::fs::read_dir(dir.path().join(".processing/archives"))
            .unwrap()
            .count(),
        0
    );
    let status = bunko_processor::status::read_status(dir.path());
    assert_eq!(status["state"], "connected");

    shutdown.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended, Ok(bunko_processor::ServeExit::Stopped));
    assert_eq!(
        bunko_processor::status::read_status(dir.path())["state"],
        "stopped"
    );
    assert_eq!(fake.opened(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_upload_turns_volume_done_into_volume_failed() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::RoundTrip, true, 400).await;
    let mut options = ServeOptions::new(
        config(&url, dir.path()),
        Arc::new(FakePipeline::new(FakeConfig::default())),
    );
    options.backoff_start = Duration::from_millis(100);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    wait_for(&lib, 15, |l| l.log.iter().any(|e| e == "1:exit")).await;
    let events = lib.0.lock().events.clone();
    let failed = events.iter().find_map(|(_, e)| match e {
        Event::VolumeFailed { error, .. } => Some(error.clone()),
        _ => None,
    });
    assert_eq!(
        failed.as_deref(),
        Some("the finished sidecar could not be sent from the processor")
    );
    assert!(
        !events
            .iter()
            .any(|(_, e)| matches!(e, Event::VolumeDone { .. }))
    );
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_login_is_final() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _lib) = library(Mode::RoundTrip, false, 200).await;
    let options = ServeOptions::new(
        config(&url, dir.path()),
        Arc::new(FakePipeline::new(FakeConfig::default())),
    );
    let ended = tokio::time::timeout(Duration::from_secs(5), serve(options))
        .await
        .unwrap();
    match ended {
        Err(ServeError::LoginRefused(m)) => assert!(m.contains("401"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        bunko_processor::status::read_status(dir.path())["state"],
        "refused"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_socket_ends_everything_silently_and_registers_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::DropOnFirstPage, true, 200).await;
    let fake = FakePipeline::new(FakeConfig {
        page_delay: Duration::from_millis(50),
        ..Default::default()
    });
    let mut options = ServeOptions::new(config(&url, dir.path()), Arc::new(fake));
    options.backoff_start = Duration::from_millis(100);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    wait_for(&lib, 15, |l| l.sockets >= 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    {
        let l = lib.0.lock();
        assert_eq!(l.registers.len(), 2, "{:?}", l.log);
        let later: Vec<_> = l.events.iter().filter(|(n, _)| *n == 2).collect();
        assert!(
            later.iter().all(|(_, e)| matches!(e, Event::Ping)),
            "nothing of the old session may reach the library: {later:?}"
        );
        assert!(
            !l.events
                .iter()
                .any(|(_, e)| matches!(e, Event::Exit { .. })),
            "no exit: the processor left"
        );
    }
    // A second processor on the same storage is refused.
    let other = ServeOptions::new(
        config(&url, dir.path()),
        Arc::new(FakePipeline::new(FakeConfig::default())),
    );
    assert!(matches!(
        serve(other).await,
        Err(ServeError::StorageLocked(_))
    ));
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// The library answers a registration from its OCR scheduler, which works one message at
/// a time; with a large queue it once took longer than the 30 s the processor waited.
/// The processor then gave up, registered again and so queued yet another registration
/// behind the first. A reply that comes after a minute still registers it.
///
/// The clock is paused, and tokio moves a paused clock forward whenever the runtime has
/// nothing to run, which includes every wait for a real socket. Left to itself the clock
/// could jump past the client's own timeouts while the request or the reply is still on
/// its way. A task that never goes idle keeps it still, and the minute passes only when
/// the test advances it, once the library has the request.
#[tokio::test(start_paused = true)]
async fn a_registration_the_library_answers_after_a_minute_still_registers() {
    let arrived = Arc::new(Notify::new());
    let held = arrived.clone();
    let slow_register = move || async move {
        held.notify_one();
        tokio::time::sleep(Duration::from_secs(60)).await;
        axum::Json(json!({
            "protocol": 3, "processor_id": "p1", "socket": "/_processor/p1/socket",
            "results": "/_processor/p1/results/{sid}/{claim}", "archives": "/mokuro-reader/",
            "version": env!("CARGO_PKG_VERSION"),
        }))
        .into_response()
    };
    let app = Router::new()
        .route(
            "/login/api/token",
            post(|| async { axum::Json(json!({"token": "t", "token_type": "Bearer"})) }),
        )
        .route("/_processor/register", post(slow_register));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = bunko_processor::client::LibraryClient::new(
        &LibrarySettings {
            url,
            username: "gpu".into(),
            password: "pw".into(),
            tls_verify: TlsVerify::Yes,
        },
        "tower",
    )
    .unwrap();
    let request = RegisterRequest {
        protocol: 3,
        name: Some("tower".into()),
        public_name: None,
        host: Default::default(),
        catalog: Default::default(),
        max_sessions: 1,
        availability: None,
    };
    let started = tokio::time::Instant::now();
    let idle_never = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let registering = tokio::spawn(async move { client.register(&request).await });
    arrived.notified().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    let reply = registering.await.unwrap().expect("registered");
    idle_never.abort();
    assert_eq!(reply.processor_id, "p1");
    assert!(started.elapsed() >= Duration::from_secs(60));
}

/// Two claims of one archive, the first asking to keep it (by volume): `(GETs, the
/// second claim's fetch-ready detail)`.
async fn two_claims(
    keep: bool,
    second_etag: &'static str,
    let_go: bool,
) -> (u32, serde_json::Value) {
    two_claims_with(keep, second_etag, let_go, FakeConfig::default()).await
}

/// [`two_claims`] over a fake pipeline configured as `fake`.
async fn two_claims_with(
    keep: bool,
    second_etag: &'static str,
    let_go: bool,
    fake: FakeConfig,
) -> (u32, serde_json::Value) {
    let dir = tempfile::tempdir().unwrap();
    let mode = Mode::TwoClaims {
        keep,
        second_etag,
        let_go,
    };
    let (url, lib) = library(mode, true, 200).await;
    let mut options =
        ServeOptions::new(config(&url, dir.path()), Arc::new(FakePipeline::new(fake)));
    options.backoff_start = Duration::from_millis(100);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    wait_for(&lib, 15, |l| {
        l.events
            .iter()
            .any(|(_, e)| matches!(e, Event::Exit { sid, .. } if sid == "s2"))
    })
    .await;
    let (gets, ready, log) = {
        let l = lib.0.lock();
        let ready = l.events.iter().find_map(|(_, e)| match e {
            Event::Fetch {
                id, state, detail, ..
            } if id == "v2" && state == "ready" => Some(serde_json::to_value(detail).unwrap()),
            _ => None,
        });
        (l.gets, ready, l.log.clone())
    };
    assert!(
        log.iter().any(|e| e == "1:volume_done:v2"),
        "the second claim ran: {log:?}"
    );
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // Nothing kept outlives the connection.
    assert_eq!(
        std::fs::read_dir(dir.path().join(".processing/archives"))
            .unwrap()
            .count(),
        0
    );
    (gets, ready.expect("the second claim's fetch ready"))
}

/// By volume the library asks to keep the archive after a claim: the volume's next
/// claim (another session, another row) runs on the kept copy, downloaded once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_archive_serves_the_next_claim_of_its_volume() {
    let (gets, ready) = two_claims(true, "\"a1\"", false).await;
    assert_eq!(gets, 1, "one download for both claims");
    assert_eq!(ready["reused"], true);
    assert_eq!(ready["requests"], 0);
    assert_eq!(ready["members"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_keep_archive_each_claim_downloads() {
    let (gets, ready) = two_claims(false, "\"a1\"", false).await;
    assert_eq!(gets, 2);
    assert!(ready.get("reused").is_none(), "{ready}");
}

/// The library names another ETag for the second claim (the archive was replaced):
/// the kept copy is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_archive_of_another_version_is_downloaded_again() {
    let (gets, ready) = two_claims(true, "\"a2\"", false).await;
    assert_eq!(gets, 2);
    assert!(ready.get("reused").is_none(), "{ready}");
}

/// The library stopped naming the archive among those it runs on this processor (it
/// let the volume go): the kept copy is dropped, and a later claim downloads again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_archive_the_library_lets_go_is_dropped() {
    let (gets, ready) = two_claims(true, "\"a1\"", true).await;
    assert_eq!(gets, 2);
    assert!(ready.get("reused").is_none(), "{ready}");
}

/// Finding: a claim's copy was kept whenever the library asked, even when its run
/// failed or was cancelled (a late worker could then add a copy after the connection
/// cleared its copies). Only a run that completed keeps its copy: after a failed one
/// the next claim downloads the archive again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_run_keeps_no_copy() {
    let fake = FakeConfig {
        fail_volumes: ["v1".to_string()].into_iter().collect(),
        ..FakeConfig::default()
    };
    let (gets, ready) = two_claims_with(true, "\"a1\"", false, fake).await;
    assert_eq!(gets, 2, "the failed claim's copy was not kept");
    assert!(ready.get("reused").is_none(), "{ready}");
}

/// A processor whose workers are tasks the test can look at and end, over `fake`.
fn with_workers(
    config: ProcessorConfig,
    fake: FakeConfig,
) -> (ServeOptions, Arc<InProcessSpawner>) {
    let pipeline = Arc::new(FakePipeline::new(fake));
    let (work, storage) = (remote::work_dir(&config), config.processor.storage.clone());
    let spawner = InProcessSpawner::new(move |_| {
        Ok(serving_link(
            pipeline.clone(),
            work.clone(),
            BenchConfig::default(),
            Some(remote::remote_options(storage.clone(), 0, 2)),
        ))
    });
    let mut options = ServeOptions::with_workers(config, spawner.clone());
    options.backoff_start = Duration::from_millis(100);
    (options, spawner)
}

/// Replaced after every session, as every worker here is past its limit at once.
fn always_past_its_limit(options: &mut ServeOptions) {
    let recycle = options.worker.recycle.as_mut().expect("on");
    (recycle.max_sessions, recycle.sessions_age) = (1, Duration::ZERO);
}

impl Lib {
    fn count(&self, entry: &str) -> usize {
        self.log.iter().filter(|e| *e == entry).count()
    }

    /// The reason of every `availability`, in order ("": it takes work).
    fn reasons(&self) -> Vec<String> {
        let said = self.events.iter().filter_map(|(_, e)| match e {
            Event::Availability(a) if a.paused => Some(a.reason.clone().unwrap_or_default()),
            Event::Availability(_) => Some(String::new()),
            _ => None,
        });
        said.collect()
    }

    /// Every volume was read and uploaded, once, and nobody was blamed for anything, over
    /// one registration and one socket.
    fn all_read_once(&self, volumes: u32) {
        for n in 1..=volumes {
            for what in ["volume_done", "upload"] {
                let entry = format!("{what}:v{n}");
                assert_eq!(self.count(&entry), 1, "{entry}: {:?}", self.log);
            }
        }
        for never in ["fatal", "spawn_failed"] {
            assert_eq!(self.count(never), 0, "{never}: {:?}", self.log);
        }
        let failed =
            |e: &Event| matches!(e, Event::VolumeFailed { .. } | Event::VolumeReturned { .. });
        assert!(
            !self.events.iter().any(|(_, e)| failed(e)),
            "{:?}",
            self.log
        );
        assert!(self.blamed.is_empty(), "{:?}", self.blamed);
        assert_eq!(
            (self.registers.len(), self.sockets),
            (1, 1),
            "{:?}",
            self.log
        );
        assert_eq!(self.registers[0].availability, None);
    }
}

async fn stop(
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<ServeExit, ServeError>>,
) {
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Workers replaced one after the other under a backlog: the library hears each time that
/// the processor takes no work, and again when it does, and schedules by that alone (it
/// need not know the reason). One registration and one socket throughout, and every
/// volume is read once: those given back too, and those that were on their way when the
/// replacement began.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workers_are_replaced_between_volumes_and_the_processor_stays_connected() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::Backlog(7), true, 200).await;
    lib.0.lock().crosses = true;
    let (mut options, workers) = with_workers(config(&url, dir.path()), FakeConfig::default());
    options.worker.respawn_gap = Duration::from_millis(50);
    always_past_its_limit(&mut options);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    let over = |l: &Lib| {
        (1..=7).all(|n| l.count(&format!("volume_done:v{n}")) > 0)
            && l.reasons().last().is_some_and(String::is_empty)
            && l.queue.is_empty()
    };
    wait_for(&lib, 20, over).await;
    {
        let l = lib.0.lock();
        l.all_read_once(7);
        let reasons = l.reasons();
        for (n, reason) in reasons.iter().enumerate() {
            let expected = if n % 2 == 0 {
                Availability::REPLACING
            } else {
                ""
            };
            assert_eq!(reason, expected, "{reasons:?}");
        }
        assert!(reasons.len() >= 6, "{reasons:?}");
        assert!(workers.spawned() >= 3, "{}", workers.spawned());
        for n in 0..workers.spawned() - 1 {
            assert!(!workers.child(n).unwrap().killed_by_host(), "{n}");
        }
    }
    stop(shutdown, task).await;
}

/// Replaced while the session's next volume is still being downloaded, by a worker that
/// then hangs as it lets the models go: the download is given up and the volume goes back
/// to the library at once, the worker is ended in time, and the library hands the volume
/// out again. The processor stays connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_cut_by_the_replacement_goes_back_to_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::Backlog(2), true, 200).await;
    lib.0.lock().stalled_get = Some(2);
    let (hold, hold_end) = (
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(true)),
    );
    let fake = FakeConfig {
        hold: Some(hold.clone()),
        hold_end: Some(hold_end.clone()),
        ..Default::default()
    };
    let (mut options, workers) = with_workers(config(&url, dir.path()), fake);
    options.worker.cancel_wait = Duration::from_millis(500);
    always_past_its_limit(&mut options);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    // v1 is not finished before the library was asked for v2.
    wait_for(&lib, 15, |l| l.gets >= 2).await;
    hold.store(false, Ordering::SeqCst);
    wait_for(&lib, 15, |l| l.count("released") == 1).await;
    let first = workers.child(0).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(15), first.exited()).await;
    hold_end.store(false, Ordering::SeqCst);
    ended.expect("it is not waited for without an end");
    assert!(first.killed_by_host());
    wait_for(&lib, 15, |l| l.count("volume_done:v2") > 0).await;
    lib.0.lock().all_read_once(2);
    stop(shutdown, task).await;
}

/// A session closed while a volume of it is still downloaded, with nothing else in it (its
/// runner ends at once) or with one its runner has: its `exit` is all that is said of that
/// volume, and nothing of the session comes after it. It names what the runner had left,
/// which is nothing, so the library hands the volume out once more, and it is read once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_that_never_reached_the_runner_of_a_closed_session_goes_back_once() {
    for stalled in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let (url, lib) = library(Mode::Backlog(stalled), true, 200).await;
        {
            let mut l = lib.0.lock();
            (l.stalled_get, l.close_at_get) = (Some(stalled), Some(stalled));
        }
        let hold = Arc::new(AtomicBool::new(true));
        let fake = FakeConfig {
            hold: Some(hold.clone()),
            ..Default::default()
        };
        let (options, _) = with_workers(config(&url, dir.path()), fake);
        let shutdown = options.shutdown.clone();
        let task = tokio::spawn(serve(options));
        wait_for(&lib, 15, |l| l.gets >= stalled).await;
        hold.store(false, Ordering::SeqCst);
        let last = format!("volume_done:v{stalled}");
        wait_for(&lib, 15, |l| l.count(&last) > 0 && l.count("exit") == 2).await;
        {
            let l = lib.0.lock();
            l.all_read_once(stalled);
            assert_eq!(l.count("released"), 0, "{:?}", l.log);
            let of = |(_, e): &(u32, Event)| e.sid().map(str::to_string);
            let first = |sid: &str| {
                let last = l.events.iter().rfind(|e| of(e).as_deref() == Some(sid));
                last.unwrap().1.clone()
            };
            for sid in ["s11", "s12"] {
                let exit = Event::Exit {
                    sid: sid.into(),
                    returncode: Some(0),
                    unfinished: Some(Vec::new()),
                };
                assert_eq!(first(sid), exit, "{:?}", l.log);
            }
        }
        stop(shutdown, task).await;
    }
}

/// A runner that dies while the next volume of its session is still downloaded: the `exit`
/// does not name that one, so nothing is held against it and it is read next.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_still_downloaded_as_the_runner_dies_is_not_its_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::Backlog(2), true, 200).await;
    {
        let mut l = lib.0.lock();
        // (One page: the hold is before it, and so before the runner dies.)
        l.archive = common::volume(1, 10_000);
        l.stalled_get = Some(2);
    }
    let (hold, fatal) = (Arc::new(AtomicBool::new(true)), "v1".to_string());
    let fake = FakeConfig {
        hold: Some(hold.clone()),
        fatal_volumes: [fatal].into(),
        ..Default::default()
    };
    let (options, _) = with_workers(config(&url, dir.path()), fake);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    wait_for(&lib, 15, |l| l.gets >= 2).await;
    hold.store(false, Ordering::SeqCst);
    wait_for(&lib, 15, |l| l.count("volume_done:v2") > 0).await;
    {
        let l = lib.0.lock();
        assert_eq!(l.count("fatal"), 1, "{:?}", l.log);
        assert!(!l.blamed.contains(&"v2".to_string()), "{:?}", l.blamed);
    }
    stop(shutdown, task).await;
}

/// Fails each install: at once while `told` has permits, else when the test gives it one.
#[derive(Clone)]
struct FailsWhenTold {
    told: Arc<Semaphore>,
    /// Installs asked for.
    asked: Arc<AtomicUsize>,
    /// One waits for the test.
    waits: Arc<AtomicBool>,
}

impl bunko_update::auto::ReleaseInstaller for FailsWhenTold {
    fn install(
        &self,
        _version: String,
    ) -> BoxFuture<'static, Result<String, bunko_update::auto::InstallFailure>> {
        let FailsWhenTold { told, asked, waits } = self.clone();
        asked.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match told.try_acquire() {
                Ok(now) => now.forget(),
                Err(_) => {
                    waits.store(true, Ordering::SeqCst);
                    told.acquire().await.unwrap().forget();
                }
            }
            Err(bunko_update::auto::InstallFailure::retry("no such release"))
        })
    }
}

/// The owner's pause, an update's wait and a replacement are held apart: the library hears
/// that work is taken again only when none is left, whichever ends last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_is_taken_again_only_when_no_hold_is_left() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Order {
        /// The owner pauses and resumes while the old worker leaves.
        OwnerWithin,
        /// The owner pauses while it leaves, and resumes when it is gone.
        OwnerLonger,
        /// An update begins and fails while it leaves (or began before).
        UpdateWithin,
        /// The update fails when the old worker is gone.
        UpdateLonger,
    }
    for order in [
        Order::OwnerWithin,
        Order::OwnerLonger,
        Order::UpdateWithin,
        Order::UpdateLonger,
    ] {
        let updates = matches!(order, Order::UpdateWithin | Order::UpdateLonger);
        let dir = tempfile::tempdir().unwrap();
        let (url, lib) = library(Mode::Backlog(0), true, 200).await;
        let mut config = config(&url, dir.path());
        let (spawner, mut children, _) = scripted();
        // Every try fails at once until there is work, however many come before it.
        let fails = FailsWhenTold {
            told: Arc::new(Semaphore::new(1_000_000)),
            asked: Arc::default(),
            waits: Arc::default(),
        };
        if updates {
            config.processor.auto_update = true;
            lib.0.lock().version = Some("99.0.0".into());
        }
        let mut options = ServeOptions::with_workers(config, spawner.clone());
        always_past_its_limit(&mut options);
        // The test says when the old one is gone.
        options.worker.leave_wait = Duration::from_secs(60);
        options.worker.respawn_gap = Duration::from_millis(50);
        options.retry_first = Duration::from_millis(300);
        options.installer = Some(Arc::new(fails.clone()));
        let gone = Arc::new(AtomicUsize::new(0));
        let ends = gone.clone();
        options.worker.on_exit = Some(Arc::new(move |_: &WorkerEnd| {
            ends.fetch_add(1, Ordering::SeqCst);
        }));
        let control = bunko_control::Control::new(bunko_control::ControlConfig::new(
            bunko_control::Role::Processor,
            "tower",
            "0.8.0-test",
            dir.path(),
        ));
        options.control = Some(control.clone());
        let shutdown = options.shutdown.clone();
        let task = tokio::spawn(serve(options));
        let mut child = next_child_within(&mut children, SOON).await;
        child.hello().await;
        // (The first try of the update has failed when there is work.)
        let updates_said = |l: &Lib, state: &str| {
            let said = l
                .events
                .iter()
                .filter(|(_, e)| matches!(e, Event::UpdateStatus(r) if r.state == state));
            said.count()
        };
        if updates {
            wait_for(&lib, 15, |l| updates_said(l, "failed") > 0).await;
        }
        lib.0.lock().queue.push_back("v1".into());
        lib.1.notify_waiters();
        let sid = loop {
            match child.recv_within(SOON).await {
                Some(ToWorker::Op(Op::OpenSession { sid, .. })) => break sid,
                Some(ToWorker::Pause(_) | ToWorker::Library(_)) => {}
                other => panic!("{other:?}"),
            }
        };
        // It has work: from here on a try waits for the test.
        fails.told.forget_permits(usize::MAX);
        child
            .say(Event::Ready {
                sid: sid.clone(),
                startup_seconds: 0.1,
                weights: Default::default(),
                stage_workers: Default::default(),
                queue_capacity: Default::default(),
                stage_device: Default::default(),
                pipeline: String::new(),
                precision: None,
            })
            .await;
        // It leaves the volume to the replacement (or to the update's wait): what is of
        // interest here is what is said of its going.
        loop {
            match child.recv_within(SOON).await {
                Some(ToWorker::Op(Op::Volume(v))) => {
                    child
                        .say(Event::VolumeStarted {
                            sid: v.sid.clone(),
                            id: v.claim.clone(),
                            pages: 1,
                        })
                        .await;
                    child
                        .say(Event::VolumeDone {
                            sid: v.sid,
                            id: v.claim,
                            pages: 1,
                            failed_pages: 0,
                            seconds: 1.0,
                            stats: serde_json::Value::Null,
                            cpu_pressure: None,
                            other_cpu: None,
                            sidecar_sha256: None,
                        })
                        .await;
                }
                Some(ToWorker::Op(Op::CloseSession { sid })) => {
                    let exit = Event::Exit {
                        sid,
                        returncode: Some(0),
                        unfinished: Some(Vec::new()),
                    };
                    child.say(exit).await;
                }
                Some(ToWorker::Leave { .. }) => break,
                Some(ToWorker::Pause(_)) => {}
                other => panic!("{other:?}"),
            }
        }
        // The old worker is leaving: the library was told that no work is taken.
        let last = |l: &Lib| l.reasons().last().cloned().unwrap_or_default();
        wait_for(&lib, 15, |l| !last(l).is_empty()).await;
        let began = lib.0.lock().reasons().len();
        let free = |l: &Lib| l.reasons()[began..].iter().filter(|r| r.is_empty()).count();
        // The old worker is gone, as its host says it.
        let is_gone = |_: &Lib| gone.load(Ordering::SeqCst) == 1;
        match order {
            Order::OwnerWithin | Order::OwnerLonger => {
                control
                    .pause_mode(bunko_control::PauseMode::AfterVolume, None)
                    .unwrap();
                wait_for(&lib, 15, |l| last(l) == "user").await;
                if order == Order::OwnerWithin {
                    control.resume().unwrap();
                    wait_for(&lib, 15, |l| last(l) == Availability::REPLACING).await;
                    child.exit(0);
                } else {
                    child.exit(0);
                    wait_for(&lib, 15, is_gone).await;
                    control.resume().unwrap();
                }
            }
            Order::UpdateWithin | Order::UpdateLonger => {
                // Nothing is running, so it installs at once when its wait is over: this
                // try (none before it, still being told of) waits for the test.
                let waits = |l: &Lib| {
                    fails.waits.load(Ordering::SeqCst)
                        && updates_said(l, "installing") == fails.asked.load(Ordering::SeqCst)
                        && last(l) == "update"
                };
                wait_for(&lib, 30, waits).await;
                let before = updates_said(&lib.0.lock(), "failed");
                if order == Order::UpdateWithin {
                    fails.told.add_permits(1);
                    wait_for(&lib, 15, |l| updates_said(l, "failed") > before).await;
                    child.exit(0);
                } else {
                    child.exit(0);
                    wait_for(&lib, 15, is_gone).await;
                    fails.told.add_permits(1);
                }
            }
        }
        wait_for(&lib, 15, |l| free(l) > 0).await;
        wait_for(&lib, 15, is_gone).await;
        {
            let l = lib.0.lock();
            assert_eq!(free(&l), 1, "{order:?}: {:?}", l.reasons());
            assert_eq!((l.registers.len(), l.sockets), (1, 1), "{:?}", l.log);
        }
        assert_eq!(spawner.spawned(), 1);
        stop(shutdown, task).await;
    }
}

/// A worker that dies while it reads ends the connection, as the processor's own death
/// did when it read by itself: the library hears neither a failure nor an exit (nothing
/// is blamed, it takes the volume back), and the processor registers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_dies_reading_is_a_processor_that_went_away() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::OneVolume, true, 200).await;
    // The volume waits before its last page: the worker is certainly reading it still.
    let (options, workers) = with_workers(
        config(&url, dir.path()),
        FakeConfig {
            hold: Some(Arc::new(AtomicBool::new(true))),
            ..Default::default()
        },
    );
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    wait_for(&lib, 15, |l| l.log.iter().any(|e| e.starts_with("1:page"))).await;
    assert_eq!(workers.spawned(), 1);
    assert!(lib.0.lock().uploads.is_empty());
    workers.child(0).unwrap().crash();
    wait_for(&lib, 15, |l| l.sockets >= 2).await;
    assert_eq!(workers.spawned(), 2);
    {
        let l = lib.0.lock();
        assert!(l.uploads.is_empty(), "it died reading: {:?}", l.log);
        assert_eq!(l.registers.len(), 2, "{:?}", l.log);
        let blamed = l.events.iter().any(|(_, e)| {
            matches!(
                e,
                Event::Exit { .. } | Event::VolumeFailed { .. } | Event::VolumeReturned { .. }
            )
        });
        assert!(!blamed, "{:?}", l.log);
    }
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// The program was updated by hand under a running processor: where a worker starts from
/// the file on disk (Windows, macOS), none of this version starts any more. The processor
/// restarts into the new one, whether it was connecting or connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_program_restarts_the_processor() {
    for connected in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (url, lib) = library(Mode::Backlog(5), true, 200).await;
        let config = config(&url, dir.path());
        let pipeline = Arc::new(FakePipeline::new(FakeConfig::default()));
        let work = remote::work_dir(&config);
        let storage = config.processor.storage.clone();
        let spawner = InProcessSpawner::new(move |n| {
            if connected && n == 0 {
                // Replaced after its first session: the next one is of the new program.
                let (pipeline, work, storage) = (pipeline.clone(), work.clone(), storage.clone());
                return Ok(serving_link(
                    pipeline,
                    work,
                    BenchConfig::default(),
                    Some(remote::remote_options(storage, 0, 2)),
                ));
            }
            Ok(Box::new(|mut io| {
                Box::pin(async move {
                    let hello = Hello {
                        protocol: WORKER_PROTOCOL,
                        version: "99.0.0".into(),
                        pid: 1,
                        catalog: Default::default(),
                        host: Default::default(),
                        report: serde_json::Value::Null,
                    };
                    let hello = FromWorker::Hello(Box::new(hello));
                    let _ = write_frame(&mut io.output, &hello).await;
                    io.killed.cancelled().await;
                    0
                })
            }))
        });
        let mut options = ServeOptions::with_workers(config, spawner);
        options.backoff_start = Duration::from_millis(100);
        if connected {
            let recycle = options.worker.recycle.as_mut().expect("on");
            (recycle.max_sessions, recycle.sessions_age) = (1, Duration::ZERO);
        }
        let ended = tokio::time::timeout(Duration::from_secs(15), serve(options))
            .await
            .unwrap_or_else(|_| panic!("it goes on trying ({connected}): {:?}", lib.0.lock().log));
        assert_eq!(
            ended,
            Ok(ServeExit::Updated("99.0.0".into())),
            "{connected}"
        );
    }
}

/// The library refuses the account for a download (its token was revoked): the worker says
/// so and the processor connects again, blaming no volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_whose_downloads_are_refused_makes_the_processor_register_again() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::OneVolume, true, 200).await;
    lib.0.lock().refuse_first = true;
    let (options, workers) = with_workers(config(&url, dir.path()), FakeConfig::default());
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    wait_for(&lib, 15, |l| l.sockets >= 2).await;
    assert_eq!(workers.spawned(), 2);
    {
        let l = lib.0.lock();
        assert!(l.log.iter().filter(|e| *e == "token").count() >= 2);
        assert!(
            !l.events
                .iter()
                .any(|(_, e)| matches!(e, Event::Exit { .. } | Event::VolumeFailed { .. })),
            "{:?}",
            l.log
        );
    }
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// A worker that leaves for having nothing to do is no reason to leave the library: the
/// next session starts another. That one clears what was left in the work folder (a
/// worker that had to be killed leaves there what it was reading) before it takes work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_leaves_when_idle_keeps_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let mode = Mode::TwoClaims {
        keep: false,
        second_etag: "\"a1\"",
        let_go: false,
    };
    let (url, lib) = library(mode, true, 200).await;
    let (mut options, workers) = with_workers(config(&url, dir.path()), FakeConfig::default());
    options.worker.idle_exit = Duration::from_millis(300);
    let work = options.worker.results_dir.clone();
    let second = Arc::new(Semaphore::new(0));
    lib.0.lock().second = Some(second.clone());
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    wait_for(&lib, 15, |l| l.log.iter().any(|e| e == "1:exit")).await;
    // The worker that read the first session's volume leaves, and only then is there a
    // second session.
    let (served, spawned) = (workers.last().unwrap(), workers.spawned());
    tokio::time::timeout(Duration::from_secs(15), served.exited())
        .await
        .expect("it leaves");
    assert!(!served.killed_by_host());
    let left = work.join("s0/v0/result.mokuro");
    std::fs::create_dir_all(left.parent().unwrap()).unwrap();
    std::fs::write(&left, b"{}").unwrap();
    second.add_permits(1);
    wait_for(&lib, 15, |l| {
        l.events
            .iter()
            .any(|(_, e)| matches!(e, Event::Exit { sid, .. } if sid == "s2"))
    })
    .await;
    assert_eq!(workers.spawned(), spawned + 1);
    assert!(!work.join("s0").exists(), "nobody's any more");
    {
        let l = lib.0.lock();
        assert_eq!((l.registers.len(), l.sockets), (1, 1), "{:?}", l.log);
        assert_eq!(l.uploads.len(), 2, "{:?}", l.log);
    }
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// The OCR worker does not start, whatever the library does. The library is told: the
/// processor registers with nothing to run and as not available, with the reason, and
/// gives back what it is handed. It tries again in longer and longer waits, without a
/// login or a registration for each; a program that can never start is not tried again
/// soon. Once a worker starts, the processor registers again with what it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_processor_whose_worker_does_not_start_says_so_to_its_library() {
    for permanent in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (url, lib) = library(Mode::OneVolume, true, 200).await;
        let config = config(&url, dir.path());
        // When each start was tried.
        let (tries, works) = (
            Arc::new(Mutex::new(Vec::<std::time::Instant>::new())),
            Arc::new(AtomicBool::new(false)),
        );
        let (tried, starts) = (tries.clone(), works.clone());
        let pipeline = Arc::new(FakePipeline::new(FakeConfig::default()));
        let (work, storage) = (remote::work_dir(&config), config.processor.storage.clone());
        let spawner = InProcessSpawner::new(move |_| {
            tried.lock().push(std::time::Instant::now());
            if starts.load(Ordering::SeqCst) {
                return Ok(serving_link(
                    pipeline.clone(),
                    work.clone(),
                    BenchConfig::default(),
                    Some(remote::remote_options(storage.clone(), 0, 2)),
                ));
            }
            Err(if permanent {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no such program")
            } else {
                std::io::Error::other("no such driver")
            })
        });
        let mut options = ServeOptions::with_workers(config, spawner);
        options.backoff_start = Duration::from_millis(100);
        let shutdown = options.shutdown.clone();
        let task = tokio::spawn(serve(options));
        // What the library hands out as it opens the socket comes back unblamed.
        wait_for(&lib, 15, |l| l.log.iter().any(|e| e == "1:exit")).await;
        if permanent {
            // Not tried again soon (load can only make fewer tries).
            tokio::time::sleep(Duration::from_millis(1500)).await;
        } else {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while tries.lock().len() < 4 {
                assert!(tokio::time::Instant::now() < deadline, "{:?}", tries.lock());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let why = if permanent {
            "no such program"
        } else {
            "no such driver"
        };
        {
            let l = lib.0.lock();
            let tried = tries.lock().clone();
            if permanent {
                assert_eq!(tried.len(), 1);
            } else {
                // Each wait at least the one it was due: 0.1, 0.2, 0.4 s, doubling (a
                // busy machine only makes a gap longer).
                for (i, pair) in tried.windows(2).enumerate() {
                    let due = Duration::from_millis(100) * 2u32.pow(i as u32);
                    let gap = pair[1] - pair[0];
                    assert!(
                        gap >= due,
                        "try {}: {gap:?} after the last, due {due:?}",
                        i + 2
                    );
                }
            }
            let logins = l.log.iter().filter(|e| *e == "token").count();
            assert_eq!((logins, l.registers.len()), (1, 1), "{:?}", l.log);
            let told = l.registers[0].availability.clone().unwrap();
            assert_eq!(told.reason.as_deref(), Some(Availability::NO_OCR));
            assert!(
                told.no_ocr_reason().is_some_and(|r| r.contains(why)),
                "{told:?}"
            );
            assert_eq!(told.install.unwrap().needs_owner, permanent);
            assert!(l.registers[0].catalog.engines.is_empty());
            assert!(l.events.iter().any(|(_, e)| matches!(
                e,
                Event::Exit {
                    returncode: None,
                    ..
                }
            )));
        }
        let said = bunko_processor::status::status_line(dir.path());
        assert!(
            said.contains("its OCR does not start") && said.contains(why),
            "{said}"
        );
        if !permanent {
            works.store(true, Ordering::SeqCst);
            wait_for(&lib, 15, |l| l.registers.len() == 2).await;
            let l = lib.0.lock();
            assert_eq!(l.registers[1].availability, None);
            assert!(!l.registers[1].catalog.engines.is_empty());
        }
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

/// The wait between two tries to start a worker is not the connection's: a socket that
/// drops brings no try forward. And the library reads why the last one failed, not why
/// the first did.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_socket_does_not_start_the_worker_again_and_a_new_reason_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let (url, lib) = library(Mode::OneVolume, true, 200).await;
    let tries = Arc::new(AtomicUsize::new(0));
    let tried = tries.clone();
    let spawner = InProcessSpawner::new(move |_| {
        Err(match tried.fetch_add(1, Ordering::SeqCst) {
            0 => std::io::Error::other("no such driver"),
            _ => std::io::Error::new(std::io::ErrorKind::NotFound, "no such program"),
        })
    });
    let mut options = ServeOptions::with_workers(config(&url, dir.path()), spawner);
    options.backoff_start = Duration::from_millis(100);
    let shutdown = options.shutdown.clone();
    let task = tokio::spawn(serve(options));
    // The second try fails for good, while connected.
    let told_new = |l: &Lib| {
        l.events.iter().any(|(_, e)| {
            matches!(e, Event::Availability(a)
                if a.no_ocr_reason().is_some_and(|r| r.contains("no such program"))
                    && a.install.as_ref().is_some_and(|i| i.needs_owner))
        })
    };
    wait_for(&lib, 15, told_new).await;
    // (The status is written after the library was told.)
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let said = bunko_processor::status::status_line(dir.path());
        if said.contains("no such program") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{said}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for registrations in 2..=3 {
        let cut = std::mem::take(&mut lib.0.lock().cut);
        cut.cancel();
        wait_for(&lib, 15, |l| l.registers.len() == registrations).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let l = lib.0.lock();
        let told = l.registers.last().unwrap().availability.clone();
        let why = told.as_ref().and_then(Availability::no_ocr_reason);
        assert!(
            why.is_some_and(|r| r.contains("no such program")),
            "{why:?}"
        );
        assert_eq!(tries.load(Ordering::SeqCst), 2, "tried before it was due");
    }
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
