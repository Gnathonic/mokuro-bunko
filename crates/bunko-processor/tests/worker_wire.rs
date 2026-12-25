//! The OCR worker's frames, and the worker's side ([`serve_child`]) over in-memory
//! pipes with the fake engine.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bunko_control::{PauseMode, PauseState};
use bunko_processor::worker::wire::{
    FrameError, FromWorker, Hello, MAX_FRAME_BYTES, ToWorker, WORKER_PROTOCOL, read_frame,
    write_frame,
};
use bunko_processor::worker::{ChildOptions, serve_child};
use bunko_processor::{BenchConfig, FakeConfig, FakePipeline, PagePipeline};
use bunko_proto::{Availability, Event, Op, VolumeOp};
use common::*;
use sha2::Digest;
use tokio::io::{BufReader, DuplexStream};

async fn round_trip<T>(frame: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let mut bytes = Vec::new();
    write_frame(&mut bytes, frame).await.unwrap();
    assert_eq!(bytes.iter().filter(|b| **b == b'\n').count(), 1);
    assert!(bytes.ends_with(b"\n"));
    let mut reader = BufReader::new(bytes.as_slice());
    let back = read_frame::<_, T>(&mut reader, MAX_FRAME_BYTES)
        .await
        .unwrap()
        .unwrap();
    assert!(
        read_frame::<_, T>(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap()
            .is_none()
    );
    back
}

fn volume_op(sid: &str, claim: &str, archive: &Path) -> Op {
    let stem = archive.file_stem().unwrap().to_string_lossy().into_owned();
    Op::Volume(VolumeOp {
        sid: sid.into(),
        claim: claim.into(),
        archive: archive.to_string_lossy().into_owned(),
        sidecar_name: format!("{stem}.mokuro"),
        title: "Series".into(),
        volume_title: stem,
        title_uuid: None,
        volume_uuid: Some("vu".into()),
        size: None,
        etag: None,
        keep_archive: false,
        kept_archives: None,
    })
}

fn open(sid: &str) -> Op {
    Op::OpenSession {
        sid: sid.into(),
        generation: row("fake"),
    }
}

fn pause(mode: PauseMode) -> PauseState {
    PauseState {
        mode,
        until: None,
        reason: "user".into(),
        since: chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
    }
}

#[tokio::test]
async fn every_frame_round_trips_on_one_line() {
    let hello = FromWorker::Hello(Box::new(Hello {
        protocol: WORKER_PROTOCOL,
        version: "0.0.0-test".into(),
        pid: 42,
        catalog: FakePipeline::default().describe().catalog,
        host: FakePipeline::default().describe().host,
        report: serde_json::json!({"load_seconds": 1.5, "lines": "a\nb"}),
    }));
    let from = [
        hello,
        FromWorker::Failed {
            error: "the config could not be read:\nno such file".into(),
        },
        FromWorker::Event(Event::Exit {
            sid: "s1".into(),
            returncode: Some(-9),
            unfinished: None,
        }),
        FromWorker::Event(Event::Availability(Availability::default())),
        FromWorker::Event(Event::Released {
            claims: vec!["v1".into(), "v2".into()],
        }),
    ];
    for frame in &from {
        assert_eq!(&round_trip(frame).await, frame);
    }
    let to = [
        ToWorker::Op(Op::Heartbeat),
        ToWorker::Op(open("s1")),
        ToWorker::Op(volume_op(
            "s1",
            "v1",
            Path::new("/library/Series/Vol 1.cbz"),
        )),
        ToWorker::Op(Op::Cancel {
            sid: Some("s1".into()),
            claim: None,
            bid: None,
        }),
        ToWorker::Pause(None),
        ToWorker::Pause(Some(pause(PauseMode::Now))),
        ToWorker::Leave { wait_ms: 10_000 },
    ];
    for frame in &to {
        assert_eq!(&round_trip(frame).await, frame);
    }
    // The shape: adjacently tagged, the protocol's own objects as they are.
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &ToWorker::Op(Op::Heartbeat))
        .await
        .unwrap();
    assert_eq!(bytes, b"{\"t\":\"op\",\"c\":{\"op\":\"heartbeat\"}}\n");
}

#[tokio::test]
async fn lines_that_are_not_frames_are_refused() {
    // Stray output is not a frame, and the next line still reads; blank lines are skipped.
    let text =
        b"warning: something native said this\n\n{\"t\":\"leave\",\"c\":{\"wait_ms\":5}}\r\n";
    let mut reader = BufReader::new(&text[..]);
    let first = read_frame::<_, ToWorker>(&mut reader, MAX_FRAME_BYTES).await;
    assert!(
        matches!(&first, Err(FrameError::NotFrame(line)) if line.starts_with("warning: something")),
        "{first:?}"
    );
    assert_eq!(
        read_frame::<_, ToWorker>(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap(),
        Some(ToWorker::Leave { wait_ms: 5 })
    );
    // A frame of the other direction is not one either.
    let mut reader = BufReader::new(&b"{\"t\":\"op\",\"c\":{\"op\":\"heartbeat\"}}\n"[..]);
    assert!(matches!(
        read_frame::<_, FromWorker>(&mut reader, MAX_FRAME_BYTES).await,
        Err(FrameError::NotFrame(_))
    ));
    // Longer than the cap: refused without holding it, however it is split.
    let mut long = vec![b'x'; MAX_FRAME_BYTES + 1];
    long.push(b'\n');
    let mut reader = BufReader::with_capacity(4096, long.as_slice());
    assert!(matches!(
        read_frame::<_, ToWorker>(&mut reader, MAX_FRAME_BYTES).await,
        Err(FrameError::TooLong(_))
    ));
    let mut reader = BufReader::new(&b"0123456789A\n"[..]);
    assert!(matches!(
        read_frame::<_, ToWorker>(&mut reader, 10).await,
        Err(FrameError::TooLong(10))
    ));
    // The stream ending inside a line.
    let mut reader = BufReader::new(&b"{\"t\":\"leave\""[..]);
    assert!(matches!(
        read_frame::<_, ToWorker>(&mut reader, MAX_FRAME_BYTES).await,
        Err(FrameError::Truncated)
    ));
    // A frame over the cap is never written.
    let mut bytes = Vec::new();
    let huge = FromWorker::Failed {
        error: "x".repeat(MAX_FRAME_BYTES),
    };
    let e = write_frame(&mut bytes, &huge).await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    assert!(bytes.is_empty());
}

/// The server's ends of a worker served over in-memory pipes.
struct Worker {
    to: DuplexStream,
    from: BufReader<DuplexStream>,
    task: tokio::task::JoinHandle<()>,
}

impl Worker {
    fn start(fake: &FakePipeline, results: &Path) -> Worker {
        let (to, child_in) = tokio::io::duplex(64 * 1024);
        let (child_out, from) = tokio::io::duplex(64 * 1024);
        let pipeline: Arc<dyn PagePipeline> = Arc::new(fake.clone());
        let options = ChildOptions {
            results_dir: results.to_path_buf(),
            machine: pipeline.describe(),
            report: serde_json::json!({"load_seconds": 0.5}),
            bench: BenchConfig::default(),
            remote: None,
        };
        let task = tokio::spawn(serve_child(pipeline, options, child_in, child_out));
        Worker {
            to,
            from: BufReader::new(from),
            task,
        }
    }

    async fn send(&mut self, frame: ToWorker) {
        write_frame(&mut self.to, &frame).await.unwrap();
    }

    async fn recv(&mut self) -> Option<FromWorker> {
        tokio::time::timeout(
            Duration::from_secs(10),
            read_frame::<_, FromWorker>(&mut self.from, MAX_FRAME_BYTES),
        )
        .await
        .expect("nothing from the worker within 10 s")
        .unwrap()
    }

    async fn event(&mut self) -> Event {
        match self.recv().await {
            Some(FromWorker::Event(e)) => e,
            other => panic!("expected an event, got {other:?}"),
        }
    }

    /// Events up to (and with) the one named `what` (see `names`).
    async fn until(&mut self, what: &str) -> Vec<Event> {
        let mut out = Vec::new();
        loop {
            let e = self.event().await;
            let hit = names(std::slice::from_ref(&e)).first().map(String::as_str) == Some(what);
            out.push(e);
            if hit {
                return out;
            }
        }
    }

    async fn hello(&mut self) -> Hello {
        match self.recv().await {
            Some(FromWorker::Hello(h)) => *h,
            other => panic!("expected hello first, got {other:?}"),
        }
    }

    /// The worker ends: its output closes and its task returns.
    async fn ends(self) -> Vec<FromWorker> {
        let Worker { from, task, .. } = self;
        let mut from = from;
        let mut rest = Vec::new();
        while let Some(frame) = tokio::time::timeout(
            Duration::from_secs(10),
            read_frame::<_, FromWorker>(&mut from, MAX_FRAME_BYTES),
        )
        .await
        .expect("the worker's output did not end")
        .unwrap()
        {
            rest.push(frame);
        }
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the worker did not return")
            .unwrap();
        rest
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hello_comes_first_then_ops_become_events_and_a_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let a = write_volume(dir.path(), "Vol 1.cbz", 3);
    let fake = FakePipeline::new(FakeConfig::default());
    let mut worker = Worker::start(&fake, &results);
    let hello = worker.hello().await;
    assert_eq!(hello.protocol, WORKER_PROTOCOL);
    assert_eq!(hello.version, bunko_processor::worker::VERSION);
    assert_eq!(hello.pid, std::process::id());
    assert_eq!(hello.catalog, fake.describe().catalog);
    assert_eq!(
        hello.host.bench_modes,
        [bunko_proto::BENCH_QUICK],
        "it says it runs the quick first estimate"
    );
    assert_eq!(hello.report["load_seconds"], 0.5);
    worker.send(ToWorker::Pause(None)).await;
    worker.send(ToWorker::Op(open("s1"))).await;
    worker.send(ToWorker::Op(volume_op("s1", "v1", &a))).await;
    let mut events = worker.until("volume_started:v1").await;
    worker
        .send(ToWorker::Op(Op::CloseSession { sid: "s1".into() }))
        .await;
    events.extend(worker.until("exit").await);
    assert_eq!(
        names(&events),
        ["ready", "volume_started:v1", "volume_done:v1", "exit"],
        "{events:#?}"
    );
    let sha = events.iter().find_map(|e| match e {
        Event::VolumeDone { sidecar_sha256, .. } => sidecar_sha256.clone(),
        _ => None,
    });
    let bytes = std::fs::read(results.join("s1/v1").join(bunko_proto::RESULT_FILE)).unwrap();
    assert_eq!(sha, Some(hex::encode(sha2::Sha256::digest(&bytes))));
    worker.send(ToWorker::Leave { wait_ms: 1000 }).await;
    assert!(worker.ends().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_frames_apply_in_order_with_the_ops() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_volume(dir.path(), "Vol 1.cbz", 2);
    let fake = FakePipeline::new(FakeConfig::default());
    let mut worker = Worker::start(&fake, &dir.path().join("results"));
    worker.hello().await;
    worker
        .send(ToWorker::Pause(Some(pause(PauseMode::AfterVolume))))
        .await;
    // Sent right after the pause: refused under it.
    worker.send(ToWorker::Op(open("s1"))).await;
    assert!(matches!(
        worker.event().await,
        Event::Availability(Availability { paused: true, .. })
    ));
    assert_eq!(
        worker.event().await,
        Event::Exit {
            sid: "s1".into(),
            returncode: None,
            unfinished: Some(vec![])
        }
    );
    worker.send(ToWorker::Pause(None)).await;
    assert_eq!(
        worker.event().await,
        Event::Availability(Availability::default())
    );
    worker.send(ToWorker::Op(open("s2"))).await;
    worker.send(ToWorker::Op(volume_op("s2", "v1", &a))).await;
    worker.until("volume_done:v1").await;
    worker.send(ToWorker::Leave { wait_ms: 1000 }).await;
    worker.ends().await;
}

/// `leave` mid-volume: the worker abandons its sessions silently and returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leave_says_nothing_more_and_returns() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let a = write_volume(dir.path(), "Vol 1.cbz", 4);
    let hold = Arc::new(AtomicBool::new(true));
    let fake = FakePipeline::new(FakeConfig {
        hold: Some(hold.clone()),
        ..Default::default()
    });
    let mut worker = Worker::start(&fake, &results);
    worker.hello().await;
    worker.send(ToWorker::Pause(None)).await;
    worker.send(ToWorker::Op(open("s1"))).await;
    worker.send(ToWorker::Op(volume_op("s1", "v1", &a))).await;
    worker.until("volume_started:v1").await;
    worker.send(ToWorker::Leave { wait_ms: 5000 }).await;
    let rest = worker.ends().await;
    let told: Vec<&FromWorker> = rest
        .iter()
        .filter(|f| {
            !matches!(
                f,
                FromWorker::Event(Event::Page { .. } | Event::Stats { .. })
            )
        })
        .collect();
    assert!(told.is_empty(), "said after its leave: {told:#?}");
    // The abandoned claim's workspace is gone.
    assert!(!results.join("s1").join("v1").exists());
    hold.store(false, Ordering::SeqCst);
}

/// The end of its input is a leave too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_its_input_is_a_leave() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_volume(dir.path(), "Vol 1.cbz", 4);
    let hold = Arc::new(AtomicBool::new(true));
    let fake = FakePipeline::new(FakeConfig {
        hold: Some(hold.clone()),
        ..Default::default()
    });
    let mut worker = Worker::start(&fake, &dir.path().join("results"));
    worker.hello().await;
    worker.send(ToWorker::Pause(None)).await;
    worker.send(ToWorker::Op(open("s1"))).await;
    worker.send(ToWorker::Op(volume_op("s1", "v1", &a))).await;
    worker.until("volume_started:v1").await;
    let Worker { to, from, task } = worker;
    drop(to);
    let rest = Worker {
        to: tokio::io::duplex(1).0,
        from,
        task,
    }
    .ends()
    .await;
    assert!(
        !rest
            .iter()
            .any(|f| matches!(f, FromWorker::Event(Event::Exit { .. }))),
        "{rest:#?}"
    );
    hold.store(false, Ordering::SeqCst);
}

/// An event too big for a frame is not dropped (the server would wait for it until the
/// session counts as wedged): its session fails with a `fatal` that says why, and ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_over_the_frame_cap_fails_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakePipeline::new(FakeConfig {
        fail_open: Some("x".repeat(MAX_FRAME_BYTES)),
        ..Default::default()
    });
    let mut worker = Worker::start(&fake, &dir.path().join("results"));
    worker.hello().await;
    worker.send(ToWorker::Pause(None)).await;
    worker.send(ToWorker::Op(open("s1"))).await;
    let said = worker.until("exit").await;
    assert!(
        matches!(&said[..], [Event::Fatal { sid, error }, Event::Exit { .. }]
            if sid == "s1" && error.contains("over the 1048576-byte cap")),
        "{said:#?}"
    );
    worker.send(ToWorker::Leave { wait_ms: 1000 }).await;
    worker.ends().await;
}

/// While the server does not read its output, the worker holds at most a bounded
/// backlog of progress events (`page`, `stats`: later ones say as much) and drops the
/// rest; every other event is kept, so the volume's start and end and the session's
/// exit still arrive once the server reads again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unread_output_keeps_the_events_that_matter_and_drops_progress() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let pages = 4000;
    let a = write_volume(dir.path(), "Vol 1.cbz", pages);
    let fake = FakePipeline::new(FakeConfig::default());
    let mut worker = Worker::start(&fake, &results);
    worker.hello().await;
    worker.send(ToWorker::Pause(None)).await;
    worker.send(ToWorker::Op(open("s1"))).await;
    worker.send(ToWorker::Op(volume_op("s1", "v1", &a))).await;
    let mut events = worker.until("volume_started:v1").await;
    worker
        .send(ToWorker::Op(Op::CloseSession { sid: "s1".into() }))
        .await;
    // Nothing more is read until the volume is done (its sidecar is there).
    let sidecar = results.join("s1/v1").join(bunko_proto::RESULT_FILE);
    let t = std::time::Instant::now();
    while !sidecar.exists() {
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "the volume never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    events.extend(worker.until("exit").await);
    let page_events = events
        .iter()
        .filter(|e| matches!(e, Event::Page { .. }))
        .count();
    assert!(
        page_events < pages / 2,
        "{page_events} of {pages} page events were held"
    );
    assert_eq!(
        names(&events),
        ["ready", "volume_started:v1", "volume_done:v1", "exit"]
    );
    worker.send(ToWorker::Leave { wait_ms: 1000 }).await;
    worker.ends().await;
}

/// A processor's worker gets its library's account over its input: the frame is
/// whole, and no log line made of it shows a secret.
#[test]
fn the_library_link_travels_whole_and_prints_no_secret() {
    let frame = ToWorker::Library(Box::new(bunko_processor::worker::wire::LibraryLink {
        library: bunko_processor::config::LibrarySettings {
            url: "https://library.example.com".into(),
            username: "gpu".into(),
            password: "a-password".into(),
            tls_verify: bunko_processor::TlsVerify::Yes,
        },
        name: "tower".into(),
        token: Some("a-token".into()),
        results: "/_processor/p1/results/{sid}/{claim}".into(),
    }));
    let json = serde_json::to_string(&frame).unwrap();
    assert_eq!(serde_json::from_str::<ToWorker>(&json).unwrap(), frame);
    let shown = format!("{frame:?}");
    assert!(shown.contains("tower"), "{shown}");
    assert!(
        !shown.contains("a-password") && !shown.contains("a-token"),
        "{shown}"
    );
}
