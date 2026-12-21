//! The server's OCR worker host ([`host::start`]): its states, with in-process
//! children. Most tests script the child by hand on paused time (every timer runs at
//! its real length, instantly); the rest run the fake engine in it on real time.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bunko_control::{Activity, Changes, PauseMode, PauseState};
use bunko_processor::config::{LibrarySettings, TlsVerify};
use bunko_processor::worker::host::{
    self, EndedBy, ExitInfo, Gone, HostLink, HostOptions, Library, Recycle, WorkerEnd,
};
use bunko_processor::worker::in_process::{ChildIo, ChildMain, InProcessSpawner};
use bunko_processor::worker::wire::{
    FromWorker, Hello, LibraryLink, MAX_FRAME_BYTES, ToWorker, WORKER_PROTOCOL, read_frame,
    write_frame,
};
use bunko_processor::{
    BenchConfig, FakeConfig, FakePipeline, HubControl, LocalConfig, LocalProcessor, PagePipeline,
};
use bunko_proto::{Availability, BenchOp, Event, Op, VolumeOp};
use common::*;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, BufReader, DuplexStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Long enough never to be what fires first on paused time, short enough that a test
/// waiting for something that never comes fails at once instead of hanging.
const NEVER: Duration = Duration::from_secs(24 * 3600);

// --- scripted children ----------------------------------------------------------------------

/// A child the test speaks for.
struct Script {
    from_host: BufReader<DuplexStream>,
    to_host: DuplexStream,
    quit: Option<oneshot::Sender<i32>>,
}

impl Script {
    async fn recv(&mut self) -> Option<ToWorker> {
        tokio::time::timeout(
            NEVER,
            read_frame::<_, ToWorker>(&mut self.from_host, MAX_FRAME_BYTES),
        )
        .await
        .expect("the host said nothing")
        .unwrap()
    }

    async fn expect(&mut self, frame: ToWorker) {
        assert_eq!(self.recv().await, Some(frame));
    }

    async fn send(&mut self, frame: FromWorker) {
        write_frame(&mut self.to_host, &frame).await.unwrap();
    }

    async fn say(&mut self, event: Event) {
        self.send(FromWorker::Event(event)).await;
    }

    async fn hello(&mut self) {
        self.send(FromWorker::Hello(Box::new(hello(
            bunko_processor::worker::VERSION,
        ))))
        .await;
    }

    /// Exit with `code` (its pipes close).
    fn exit(&mut self, code: i32) {
        if let Some(quit) = self.quit.take() {
            let _ = quit.send(code);
        }
    }
}

fn hello(version: &str) -> Hello {
    let machine = FakePipeline::default().describe();
    Hello {
        protocol: WORKER_PROTOCOL,
        version: version.into(),
        pid: 4242,
        catalog: machine.catalog,
        host: machine.host,
        report: serde_json::Value::Null,
    }
}

fn scripted_main(tx: mpsc::UnboundedSender<Script>) -> ChildMain {
    Box::new(move |io: ChildIo| {
        Box::pin(async move {
            let (quit, quit_rx) = oneshot::channel();
            let killed = io.killed.clone();
            let _ = tx.send(Script {
                from_host: BufReader::new(io.input),
                to_host: io.output,
                quit: Some(quit),
            });
            tokio::select! {
                code = quit_rx => code.unwrap_or(0),
                _ = killed.cancelled() => 137,
            }
        })
    })
}

/// A spawner whose children are scripts, handed to the test as they start; while
/// `fail_spawn` is set, a spawn fails.
fn scripted() -> (
    Arc<InProcessSpawner>,
    mpsc::UnboundedReceiver<Script>,
    Arc<AtomicBool>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let fail = Arc::new(AtomicBool::new(false));
    let failing = fail.clone();
    let spawner = InProcessSpawner::new(move |_| {
        if failing.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such file",
            ));
        }
        Ok(scripted_main(tx.clone()))
    });
    (spawner, rx, fail)
}

async fn next_child(children: &mut mpsc::UnboundedReceiver<Script>) -> Script {
    tokio::time::timeout(NEVER, children.recv())
        .await
        .expect("no child started")
        .unwrap()
}

/// Every child's end, as the host reported it.
type Exits = Arc<Mutex<Vec<ExitInfo>>>;

fn options(dir: &Path) -> (HostOptions, Exits) {
    let exits: Exits = Arc::default();
    let mut options = HostOptions::new(dir.join("results"));
    let seen = exits.clone();
    options.on_exit = Some(Arc::new(move |e: &WorkerEnd| seen.lock().push(e.status)));
    (options, exits)
}

/// Every child's end with who ended it, as the host reported it.
type Ends = Arc<Mutex<Vec<WorkerEnd>>>;

fn options_ends(dir: &Path) -> (HostOptions, Ends) {
    let ends: Ends = Arc::default();
    let mut options = HostOptions::new(dir.join("results"));
    let seen = ends.clone();
    options.on_exit = Some(Arc::new(move |e: &WorkerEnd| seen.lock().push(e.clone())));
    (options, ends)
}

/// Wait (on paused time) until `ends` holds `n`.
async fn until_ends(ends: &Ends, n: usize) {
    for _ in 0..1000 {
        if ends.lock().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not {n} ends: {:?}", ends.lock());
}

/// Start a host whose first child is a script that says hello; that child, told the
/// pause, is returned too.
async fn start_up(
    spawner: &Arc<InProcessSpawner>,
    children: &mut mpsc::UnboundedReceiver<Script>,
    options: HostOptions,
) -> (HostLink, Script) {
    let starting = tokio::spawn(host::start(
        spawner.clone(),
        options,
        CancellationToken::new(),
    ));
    let mut child = next_child(children).await;
    child.hello().await;
    let link = starting.await.unwrap().unwrap();
    assert!(matches!(child.recv().await, Some(ToWorker::Pause(_))));
    (link, child)
}

async fn event(link: &mut HostLink) -> Event {
    tokio::time::timeout(NEVER, link.events.recv())
        .await
        .expect("no event")
        .expect("the events ended")
}

async fn no_event(link: &mut HostLink, wait: Duration) {
    if let Ok(e) = tokio::time::timeout(wait, link.events.recv()).await {
        panic!("unexpected {e:?}");
    }
}

fn open(sid: &str) -> Op {
    Op::OpenSession {
        sid: sid.into(),
        generation: row("fake"),
    }
}

fn bench(bid: &str) -> Op {
    Op::Bench(BenchOp {
        bid: bid.into(),
        spec: row("fake"),
        sample: "/samples/sample.cbz".into(),
        pages: 4,
        precision_only: false,
        budget_seconds: None,
        evidence: bunko_proto::BENCH_EVIDENCE,
        mode: None,
    })
}

fn cancel(sid: &str) -> Op {
    Op::Cancel {
        sid: Some(sid.into()),
        claim: None,
        bid: None,
    }
}

fn exit(sid: &str, returncode: Option<i32>) -> Event {
    exit_with(sid, returncode, &[])
}

/// An `exit` whose runner had `unfinished` and did not finish it.
fn exit_with(sid: &str, returncode: Option<i32>, unfinished: &[&str]) -> Event {
    Event::Exit {
        sid: sid.into(),
        returncode,
        unfinished: Some(unfinished.iter().map(|c| c.to_string()).collect()),
    }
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
        volume_uuid: None,
        size: None,
        etag: None,
        keep_archive: false,
        kept_archives: None,
    })
}

fn paused(mode: PauseMode) -> PauseState {
    PauseState {
        mode,
        until: None,
        reason: "user".into(),
        since: chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
    }
}

fn is_fatal(e: &Event, sid: &str, says: &str) -> bool {
    matches!(e, Event::Fatal { sid: s, error } if s == sid && error.contains(says))
}

/// A start failure: the runner was never started (the scheduler blames no volume).
fn is_spawn_failed(e: &Event, sid: &str, says: &str) -> bool {
    matches!(e, Event::SpawnFailed { sid: s, error, .. } if s == sid && error.contains(says))
}

/// Let the idle child leave (it is told to after `IDLE_EXIT`) and exit.
async fn idle_out(child: &mut Script) {
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    child.exit(0);
}

// --- paused time: the state machine -----------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_idle_worker_leaves_after_a_minute_and_work_starts_another() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, exits) = options(dir.path());
    let t0 = Instant::now();
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    assert_eq!(link.hello.pid, 4242);
    // Idle from its hello: told to leave at one minute, not before.
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    let left = t0.elapsed();
    assert!(
        left >= Duration::from_secs(60) && left < Duration::from_secs(61),
        "{left:?}"
    );
    child.exit(0);
    while exits.lock().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*exits.lock(), [ExitInfo::code(0)]);
    let gone = Instant::now();
    assert!(!spawner.child(0).unwrap().running());

    // Down: a session starts the next child (not within 2 s of the last one's end),
    // which hears the pause, then the op.
    link.ops.send(open("s1")).await.unwrap();
    let mut child = next_child(&mut children).await;
    // (`gone` was taken up to one 10 ms poll after the exit.)
    assert!(
        gone.elapsed() >= Duration::from_millis(1990),
        "{:?}",
        gone.elapsed()
    );
    child.hello().await;
    child.expect(ToWorker::Pause(None)).await;
    child.expect(ToWorker::Op(open("s1"))).await;
    // A session open for two minutes keeps it.
    assert!(
        tokio::time::timeout(Duration::from_secs(120), child.recv())
            .await
            .is_err()
    );
    child.say(exit("s1", Some(0))).await;
    assert_eq!(event(&mut link).await, exit("s1", Some(0)));
    let idle_from = Instant::now();
    idle_out(&mut child).await;
    let left = idle_from.elapsed();
    assert!(left >= Duration::from_secs(60), "{left:?}");

    // A benchmark wakes it too.
    link.ops.send(bench("b1")).await.unwrap();
    let mut child = next_child(&mut children).await;
    child.hello().await;
    child.expect(ToWorker::Pause(None)).await;
    child.expect(ToWorker::Op(bench("b1"))).await;
    assert_eq!(spawner.spawned(), 3);
    // Ops naming nothing while Down are dropped (they would start nothing).
    child.say(exit("b1", Some(0))).await;
    event(&mut link).await;
    idle_out(&mut child).await;
    link.ops.send(cancel("s9")).await.unwrap();
    link.ops.send(Op::Heartbeat).await.unwrap();
    no_event(&mut link, Duration::from_secs(10)).await;
    assert_eq!(spawner.spawned(), 3);
    drop(link.ops);
    link.finished.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_pause_while_down_is_said_and_the_next_worker_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (pause, watched) = watch::channel::<Option<PauseState>>(None);
    let (mut options, _) = options(dir.path());
    options.pause = Some(watched);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    idle_out(&mut child).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    // No child: the host says it, as the child's hub would have.
    let state = paused(PauseMode::AfterVolume);
    pause.send_replace(Some(state.clone()));
    assert_eq!(
        event(&mut link).await,
        Event::Availability(state.availability())
    );
    pause.send_replace(None);
    assert_eq!(
        event(&mut link).await,
        Event::Availability(Availability::default())
    );
    // Paused while the next child starts: it is told before any op.
    link.ops.send(open("s1")).await.unwrap();
    let mut child = next_child(&mut children).await;
    pause.send_replace(Some(state.clone()));
    no_event(&mut link, Duration::from_secs(1)).await;
    child.hello().await;
    child.expect(ToWorker::Pause(Some(state.clone()))).await;
    child.expect(ToWorker::Op(open("s1"))).await;
    // Up: a change is the child's to say.
    pause.send_replace(None);
    child.expect(ToWorker::Pause(None)).await;
    no_event(&mut link, Duration::from_secs(1)).await;
}

/// While paused and with no child, work the child's hub would refuse is refused here
/// as the hub would, without starting a child (a GPU runtime's load) just to refuse it;
/// and a change of the pause while a child leaves is said at once, not once it is gone.
#[tokio::test(start_paused = true)]
async fn while_paused_no_worker_starts_just_to_refuse_and_a_leaving_one_does_not_delay_the_pause() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (pause, watched) = watch::channel::<Option<PauseState>>(None);
    let (mut options, _) = options(dir.path());
    options.pause = Some(watched);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    // Leaving (told to, and slow to go): the pause is said now.
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    let state = paused(PauseMode::AfterVolume);
    pause.send_replace(Some(state.clone()));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), link.events.recv())
            .await
            .expect("said while the worker leaves"),
        Some(Event::Availability(state.availability()))
    );
    child.exit(0);
    tokio::time::sleep(Duration::from_secs(5)).await;
    // Down and paused: refused here, as the hub refuses them, and no worker starts.
    link.ops.send(open("s1")).await.unwrap();
    assert_eq!(event(&mut link).await, exit("s1", None));
    link.ops.send(bench("b1")).await.unwrap();
    assert!(is_fatal(
        &event(&mut link).await,
        "b1",
        "paused by its owner"
    ));
    assert_eq!(event(&mut link).await, exit("b1", None));
    no_event(&mut link, Duration::from_secs(10)).await;
    assert_eq!(spawner.spawned(), 1);
    // Resumed: work starts a worker again.
    pause.send_replace(None);
    assert_eq!(
        event(&mut link).await,
        Event::Availability(Availability::default())
    );
    link.ops.send(open("s2")).await.unwrap();
    let mut child = next_child(&mut children).await;
    child.hello().await;
    child.expect(ToWorker::Pause(None)).await;
    child.expect(ToWorker::Op(open("s2"))).await;
}

fn quick_bench(bid: &str) -> Op {
    match bench(bid) {
        Op::Bench(b) => Op::Bench(BenchOp {
            mode: Some(bunko_proto::BENCH_QUICK.into()),
            ..b
        }),
        _ => unreachable!(),
    }
}

/// A child that says it runs the quick estimate gets one; the next child, a build at
/// the same version that does not (the executable was replaced), never gets one: it
/// would read it as the full search. The benchmark fails as one that could not start.
#[tokio::test(start_paused = true)]
async fn a_quick_benchmark_goes_only_to_a_child_that_runs_it() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _exits) = options(dir.path());
    let starting = tokio::spawn(host::start(
        spawner.clone(),
        options,
        CancellationToken::new(),
    ));
    let mut child = next_child(&mut children).await;
    let mut capable = hello(bunko_processor::worker::VERSION);
    capable.host.bench_modes = vec![bunko_proto::BENCH_QUICK.into()];
    child.send(FromWorker::Hello(Box::new(capable))).await;
    let mut link = starting.await.unwrap().unwrap();
    assert!(matches!(child.recv().await, Some(ToWorker::Pause(_))));
    link.ops.send(quick_bench("b0")).await.unwrap();
    child.expect(ToWorker::Op(quick_bench("b0"))).await;
    child.say(exit("b0", Some(0))).await;
    assert_eq!(event(&mut link).await, exit("b0", Some(0)));
    idle_out(&mut child).await;

    // Down: the quick benchmark starts the next child, which does not run it.
    link.ops.send(quick_bench("b1")).await.unwrap();
    let mut child = next_child(&mut children).await;
    child.hello().await;
    assert!(is_fatal(
        &event(&mut link).await,
        "b1",
        "does not run that benchmark"
    ));
    assert_eq!(event(&mut link).await, exit("b1", Some(1)));
    child.expect(ToWorker::Pause(None)).await;
    // The op never reached it; an ordinary benchmark still does.
    link.ops.send(bench("b2")).await.unwrap();
    child.expect(ToWorker::Op(bench("b2"))).await;
}

#[tokio::test(start_paused = true)]
async fn a_start_failure_fails_what_waited_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, fail_spawn) = scripted();
    let (options, exits) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    idle_out(&mut child).await;

    // The child says why it cannot start.
    link.ops.send(open("s2")).await.unwrap();
    link.ops.send(bench("b2")).await.unwrap();
    link.ops
        .send(volume_op("s2", "v1", Path::new("/library/a.cbz")))
        .await
        .unwrap();
    let mut child = next_child(&mut children).await;
    child
        .send(FromWorker::Failed {
            error: "the config could not be read".into(),
        })
        .await;
    child.exit(1);
    let said = [
        event(&mut link).await,
        event(&mut link).await,
        event(&mut link).await,
        event(&mut link).await,
    ];
    assert!(
        is_spawn_failed(&said[0], "s2", "the config could not be read"),
        "{said:#?}"
    );
    assert_eq!(said[1], exit("s2", Some(1)));
    assert!(is_spawn_failed(
        &said[2],
        "b2",
        "the config could not be read"
    ));
    assert_eq!(said[3], exit("b2", Some(1)));
    assert_eq!(exits.lock().last(), Some(&ExitInfo::code(1)));

    // It ends before its hello.
    link.ops.send(open("s3")).await.unwrap();
    let mut child = next_child(&mut children).await;
    child.exit(3);
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s3",
        "exit status 3"
    ));
    assert_eq!(event(&mut link).await, exit("s3", Some(1)));

    // It says nothing for two minutes: killed.
    link.ops.send(open("s4")).await.unwrap();
    let t = Instant::now();
    let _silent = next_child(&mut children).await;
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s4",
        "did not start within 120 s"
    ));
    assert!(t.elapsed() >= Duration::from_secs(120));
    assert!(spawner.last().unwrap().killed_by_host());
    assert_eq!(event(&mut link).await, exit("s4", Some(1)));

    // Another build answers (the executable was replaced).
    link.ops.send(open("s5")).await.unwrap();
    let mut child = next_child(&mut children).await;
    child
        .send(FromWorker::Hello(Box::new(hello("0.0.1-other"))))
        .await;
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s5",
        "0.0.1-other"
    ));
    assert_eq!(event(&mut link).await, exit("s5", Some(1)));
    assert!(spawner.last().unwrap().killed_by_host());

    // It cannot be spawned at all.
    fail_spawn.store(true, Ordering::SeqCst);
    link.ops.send(open("s6")).await.unwrap();
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s6",
        "no such file"
    ));
    assert_eq!(event(&mut link).await, exit("s6", Some(1)));

    // And the next demand tries again.
    fail_spawn.store(false, Ordering::SeqCst);
    link.ops.send(open("s7")).await.unwrap();
    let mut child = next_child(&mut children).await;
    child.hello().await;
    child.expect(ToWorker::Pause(None)).await;
    child.expect(ToWorker::Op(open("s7"))).await;
}

#[tokio::test(start_paused = true)]
async fn a_first_worker_that_does_not_start_fails_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, fail_spawn) = scripted();
    let (options, _) = options(dir.path());
    let starting = tokio::spawn(host::start(
        spawner.clone(),
        options.clone(),
        CancellationToken::new(),
    ));
    let mut child = next_child(&mut children).await;
    child
        .send(FromWorker::Failed {
            error: "no OCR backend here".into(),
        })
        .await;
    child.exit(1);
    let error = starting.await.unwrap().err().unwrap();
    assert!(error.contains("no OCR backend here"), "{error}");

    fail_spawn.store(true, Ordering::SeqCst);
    let error = host::start(spawner.clone(), options, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert!(error.contains("no such file"), "{error}");
}

/// A process whose exit is seen at once while what it said last (`failed`) is still in
/// its output pipe, as a process that writes and exits can be reaped before its pipe is
/// read.
struct ExitsBeforeItsOutput;

impl host::Spawn for ExitsBeforeItsOutput {
    fn spawn(&self) -> futures_util::future::BoxFuture<'static, std::io::Result<host::Spawned>> {
        let (mut said, stdout) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let failed = FromWorker::Failed {
                error: "the backend pack did not load".into(),
            };
            let _ = write_frame(&mut said, &failed).await;
        });
        Box::pin(async move {
            Ok(host::Spawned {
                stdin: Box::new(tokio::io::sink()),
                stdout: Box::new(stdout),
                pid: Some(7),
                exit: Box::pin(async { ExitInfo::code(1) }),
                kill: Box::new(|| {}),
                last_words: Box::new(|| None),
            })
        })
    }
}

/// A process that dies before its hello (as a segfault or an OOM kill while it loads a
/// GPU runtime ends it), having logged `last_words` on its standard error.
struct DiesBeforeItsHello(ExitInfo, Option<&'static str>);

impl host::Spawn for DiesBeforeItsHello {
    fn spawn(&self) -> futures_util::future::BoxFuture<'static, std::io::Result<host::Spawned>> {
        let (exit, words) = (self.0, self.1);
        Box::pin(async move {
            Ok(host::Spawned {
                stdin: Box::new(tokio::io::sink()),
                stdout: Box::new(tokio::io::empty()),
                pid: Some(7),
                exit: Box::pin(async move { exit }),
                kill: Box::new(|| {}),
                last_words: Box::new(move || words.map(str::to_string)),
            })
        })
    }
}

/// Why a worker did not start says how it ended, whatever else it says.
#[tokio::test(start_paused = true)]
async fn a_start_failure_says_how_the_worker_ended() {
    let dir = tempfile::tempdir().unwrap();
    let (options, _) = options(dir.path());
    let start = |exit, words| {
        host::start(
            Arc::new(DiesBeforeItsHello(exit, words)),
            options.clone(),
            CancellationToken::new(),
        )
    };
    let error = start(ExitInfo::signal(11), Some("the GPU runtime is too old"))
        .await
        .err()
        .unwrap();
    assert!(
        error.contains("the GPU runtime is too old") && error.contains("signal 11"),
        "{error}"
    );
    let error = start(ExitInfo::code(3), None).await.err().unwrap();
    assert!(error.contains("exit status 3"), "{error}");
}

/// Regression: a worker that said `failed` and exited at once, its exit seen before its
/// output was read, failed its start as "it ended before it was ready": what it said
/// was read while it was reaped, and dropped.
#[tokio::test(start_paused = true)]
async fn what_a_worker_said_before_its_exit_was_seen_is_why_it_did_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let (options, _) = options(dir.path());
    let error = host::start(
        Arc::new(ExitsBeforeItsOutput),
        options,
        CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(error.contains("the backend pack did not load"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_start_kills_the_starting_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, exits) = options(dir.path());
    let cancel = CancellationToken::new();
    let starting = tokio::spawn(host::start(spawner.clone(), options, cancel.clone()));
    let _child = next_child(&mut children).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let t = Instant::now();
    cancel.cancel();
    let error = starting.await.unwrap().err().unwrap();
    assert_eq!(error, "cancelled");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    let child = spawner.child(0).unwrap();
    assert!(child.killed_by_host());
    assert!(!child.running());
    assert_eq!(exits.lock().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn more_ops_than_the_buffer_holds_fail_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    idle_out(&mut child).await;
    link.ops.send(open("s1")).await.unwrap();
    for _ in 0..host::BUFFER_MAX {
        link.ops.send(Op::Heartbeat).await.unwrap();
    }
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s1",
        &format!("more than {} ops", host::BUFFER_MAX)
    ));
    assert_eq!(event(&mut link).await, exit("s1", Some(1)));
    if let Some(child) = spawner.child(1) {
        assert!(!child.running());
    }
}

#[tokio::test(start_paused = true)]
async fn retiring_tells_the_worker_to_leave_and_kills_one_that_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let activity = Activity::new(dir.path(), Changes::default());
    options.activity = Some(activity.clone());
    let (mut link, mut child) = start_up(&spawner, &mut children, options.clone()).await;
    link.ops.send(open("s1")).await.unwrap();
    child.expect(ToWorker::Op(open("s1"))).await;
    assert_eq!(activity.sessions(), 1);
    let t = Instant::now();
    drop(link.ops);
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    // It ignores the leave: killed after the leave's wait and the grace.
    link.finished.await.unwrap();
    let took = t.elapsed();
    assert!(
        took >= Duration::from_secs(12) && took < Duration::from_secs(15),
        "{took:?}"
    );
    assert!(spawner.child(0).unwrap().killed_by_host());
    // Nothing is said for its session: the scheduler let go of the machine.
    assert_eq!(link.events.recv().await, None);
    assert_eq!(activity.sessions(), 0);

    // One that obeys exits by itself, at once.
    let (link, mut child) = start_up(&spawner, &mut children, options).await;
    let t = Instant::now();
    drop(link.ops);
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    child.exit(0);
    link.finished.await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(1));
    assert!(!spawner.child(1).unwrap().killed_by_host());
}

fn ready(sid: &str) -> Event {
    Event::Ready {
        sid: sid.into(),
        startup_seconds: 1.0,
        weights: Default::default(),
        stage_workers: Default::default(),
        queue_capacity: Default::default(),
        stage_device: Default::default(),
        pipeline: String::new(),
        precision: None,
    }
}

fn volume_started(sid: &str, claim: &str) -> Event {
    Event::VolumeStarted {
        sid: sid.into(),
        id: claim.into(),
        pages: 5,
    }
}

/// Open `sid` in `child`, which says it is ready and has started `claim`.
async fn ready_and_reading(link: &mut HostLink, child: &mut Script, sid: &str, claim: &str) {
    let volume = volume_op(sid, claim, Path::new("/library/a.cbz"));
    for op in [open(sid), volume] {
        link.ops.send(op.clone()).await.unwrap();
        child.expect(ToWorker::Op(op)).await;
    }
    for said in [ready(sid), volume_started(sid, claim)] {
        child.say(said.clone()).await;
        assert_eq!(event(link).await, said);
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_session_that_never_exits_gets_its_worker_killed() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    // One that does exit after its cancel is left alone.
    link.ops.send(open("s0")).await.unwrap();
    link.ops.send(cancel("s0")).await.unwrap();
    child.expect(ToWorker::Op(open("s0"))).await;
    child.expect(ToWorker::Op(cancel("s0"))).await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    child.say(exit("s0", None)).await;
    assert_eq!(event(&mut link).await, exit("s0", None));

    // s1 is ready and reading when it is cancelled; s2 is ready too.
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    ready_and_reading(&mut link, &mut child, "s2", "v2").await;
    let t = Instant::now();
    link.ops.send(cancel("s1")).await.unwrap();
    child.expect(ToWorker::Op(cancel("s1"))).await;
    // Its runner is wedged: nothing comes back. s1 is what the kill is for (the
    // scheduler already let go of it); s2 had nothing to do with it and is given back.
    let said = event(&mut link).await;
    assert!(t.elapsed() >= Duration::from_secs(60), "{:?}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(61), "{:?}", t.elapsed());
    assert!(
        is_fatal(&said, "s1", "s1 did not end within 60 s of its cancel"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit_with("s1", Some(-9), &["v1"]));
    let said = event(&mut link).await;
    assert!(
        is_spawn_failed(&said, "s2", "not because of this session"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit_with("s2", Some(1), &["v2"]));
    assert!(spawner.child(0).unwrap().killed_by_host());
}

/// A session cancelled while its models load cannot say `exit` before the load ends
/// (the runner looks at the cancel once the pipeline is open, and loads wait for each
/// other), so its cancel's wait starts at its `ready`: a slow load is no wedge, and the
/// session beside it, mid-volume, finishes.
#[tokio::test(start_paused = true)]
async fn a_cancel_while_the_models_load_does_not_kill_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s2", "v2").await;
    for op in [open("s1"), cancel("s1")] {
        link.ops.send(op.clone()).await.unwrap();
        child.expect(ToWorker::Op(op)).await;
    }
    // Five minutes of loading: far past the cancel's wait, and nothing happens.
    no_event(&mut link, Duration::from_secs(300)).await;
    assert!(!spawner.child(0).unwrap().killed_by_host());
    // The load ends; the session sees its cancel and ends.
    child.say(ready("s1")).await;
    assert_eq!(event(&mut link).await, ready("s1"));
    tokio::time::sleep(Duration::from_secs(30)).await;
    child.say(exit("s1", None)).await;
    assert_eq!(event(&mut link).await, exit("s1", None));
    // s2 was never disturbed.
    let done = Event::VolumeDone {
        sid: "s2".into(),
        id: "v2".into(),
        pages: 5,
        failed_pages: 0,
        seconds: 1.0,
        stats: serde_json::Value::Null,
        cpu_pressure: None,
        other_cpu: None,
        sidecar_sha256: None,
    };
    for said in [done, exit("s2", Some(0))] {
        child.say(said.clone()).await;
        assert_eq!(event(&mut link).await, said);
    }
    no_event(&mut link, Duration::from_secs(30)).await;
    assert!(!spawner.child(0).unwrap().killed_by_host());
    assert!(spawner.child(0).unwrap().running());
}

/// A cancelled session whose models never finish loading has its worker killed after
/// the longer wait a load gets ([`host::LOAD_CANCEL_WAIT`]). Nobody is blamed: the
/// session that would not end never read a volume, and the one beside it did nothing.
#[tokio::test(start_paused = true)]
async fn a_cancel_whose_load_never_ends_kills_the_worker_and_blames_no_one() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s2", "v2").await;
    let t = Instant::now();
    for op in [open("s1"), cancel("s1")] {
        link.ops.send(op.clone()).await.unwrap();
        child.expect(ToWorker::Op(op)).await;
    }
    let said = event(&mut link).await;
    assert!(t.elapsed() >= host::LOAD_CANCEL_WAIT, "{:?}", t.elapsed());
    assert!(
        is_spawn_failed(&said, "s1", "before this session was ready"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit("s1", Some(1)));
    let said = event(&mut link).await;
    assert!(
        is_spawn_failed(&said, "s2", "not because of this session"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit_with("s2", Some(1), &["v2"]));
    assert!(spawner.child(0).unwrap().killed_by_host());
}

/// The host kills a worker that breaks the protocol: no session caused that, so none
/// is blamed (each is given back), whether it was ready or not.
#[tokio::test(start_paused = true)]
async fn a_worker_killed_for_breaking_the_protocol_blames_no_session() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, exits) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    link.ops.send(open("s2")).await.unwrap();
    child.expect(ToWorker::Op(open("s2"))).await;
    child.hello().await;
    let said = event(&mut link).await;
    assert!(
        is_spawn_failed(&said, "s1", "it said hello twice"),
        "{said:?}"
    );
    assert!(
        is_spawn_failed(&said, "s1", "not because of this session"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit_with("s1", Some(1), &["v1"]));
    let said = event(&mut link).await;
    assert!(
        is_spawn_failed(&said, "s2", "before this session was ready"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit("s2", Some(1)));
    assert!(spawner.child(0).unwrap().killed_by_host());
    assert_eq!(*exits.lock(), [ExitInfo::signal(9)]);
}

#[tokio::test(start_paused = true)]
async fn a_crash_passes_on_what_was_said_then_ends_what_was_open() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let (spawner, mut children, _) = scripted();
    let (options, exits) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    for op in [open("s1"), open("s2"), open("s3"), bench("b1")] {
        link.ops.send(op.clone()).await.unwrap();
        child.expect(ToWorker::Op(op)).await;
    }
    // s1 and s2 are ready; s3's models still load when the worker dies.
    for sid in ["s1", "s2"] {
        child.say(ready(sid)).await;
        assert_eq!(event(&mut link).await, ready(sid));
    }
    for (sid, claim) in [("s1", "v1"), ("s1", "v2"), ("s2", "v3")] {
        hand(&mut link, &mut child, volume(sid, claim)).await;
    }
    // What the child left on disk: v1 is done (the server's now), the rest is scratch.
    for (path, file) in [
        ("s1/v1", bunko_proto::RESULT_FILE),
        ("s1/v2", "result.mokuro.tmp"),
        ("s2/v3", "result.mokuro.tmp"),
        ("b1", "work"),
    ] {
        std::fs::create_dir_all(results.join(path)).unwrap();
        std::fs::write(results.join(path).join(file), b"{}").unwrap();
    }
    let done = Event::VolumeDone {
        sid: "s1".into(),
        id: "v1".into(),
        pages: 1,
        failed_pages: 0,
        seconds: 1.0,
        stats: serde_json::Value::Null,
        cpu_pressure: None,
        other_cpu: None,
        sidecar_sha256: Some("00".into()),
    };
    let started = Event::VolumeStarted {
        sid: "s2".into(),
        id: "v3".into(),
        pages: 5,
    };
    child.say(done.clone()).await;
    child.say(started.clone()).await;
    // More than the host reads ahead and passes on unread: its exit is seen first.
    let pages: Vec<Event> = (1..=40)
        .map(|done| Event::Page {
            sid: "s2".into(),
            id: "v3".into(),
            done,
            total: 40,
        })
        .collect();
    for page in &pages {
        child.say(page.clone()).await;
    }
    // Killed from outside right after: what it wrote still reaches the scheduler first.
    spawner.child(0).unwrap().crash();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(event(&mut link).await, done);
    assert_eq!(event(&mut link).await, started);
    for page in pages {
        assert_eq!(event(&mut link).await, page);
    }
    // A ready session's crash is a runner's that died; one that was not ready read
    // nothing yet, so its end is the worker's, not its volume's.
    let error = "this server's OCR worker stopped unexpectedly (signal 9)";
    assert!(is_fatal(&event(&mut link).await, "s1", error));
    assert_eq!(event(&mut link).await, exit_with("s1", Some(-9), &["v2"]));
    assert!(is_fatal(&event(&mut link).await, "s2", error));
    assert_eq!(event(&mut link).await, exit_with("s2", Some(-9), &["v3"]));
    let said = event(&mut link).await;
    assert!(
        is_spawn_failed(
            &said,
            "s3",
            &format!("{error} before this session was ready")
        ),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit("s3", Some(1)));
    assert!(is_fatal(&event(&mut link).await, "b1", error));
    assert_eq!(event(&mut link).await, exit("b1", Some(1)));
    assert!(
        results
            .join("s1/v1")
            .join(bunko_proto::RESULT_FILE)
            .exists()
    );
    assert!(!results.join("s1/v2").exists());
    assert!(!results.join("s2").exists());
    assert!(!results.join("b1").exists());
    assert_eq!(*exits.lock(), [ExitInfo::signal(9)]);
    assert!(!spawner.child(0).unwrap().killed_by_host());

    // The next demand gets a new child; one that dies idle ends nothing.
    link.ops.send(open("s3")).await.unwrap();
    let mut child = next_child(&mut children).await;
    child.hello().await;
    child.expect(ToWorker::Pause(None)).await;
    child.expect(ToWorker::Op(open("s3"))).await;
    child.say(exit("s3", Some(0))).await;
    assert_eq!(event(&mut link).await, exit("s3", Some(0)));
    child.exit(139);
    no_event(&mut link, Duration::from_secs(5)).await;
    assert_eq!(exits.lock().last(), Some(&ExitInfo::code(139)));
}

/// Each worker's end says who ended it: one that left as told, one that crashed by
/// itself, and one the host killed (with the reason), so the admin panel does not call
/// a clean leave or the host's own kill a crash.
#[tokio::test(start_paused = true)]
async fn each_end_says_who_ended_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, ends) = options_ends(dir.path());
    let (link, mut child) = start_up(&spawner, &mut children, options).await;
    idle_out(&mut child).await;
    until_ends(&ends, 1).await;
    assert_eq!(
        ends.lock()[0],
        WorkerEnd {
            by: EndedBy::Leaving,
            status: ExitInfo::code(0),
            pid: Some(spawner.child(0).unwrap().pid()),
        }
    );

    for (n, sid) in [(1, "s1"), (2, "s2")] {
        link.ops.send(open(sid)).await.unwrap();
        let mut child = next_child(&mut children).await;
        child.hello().await;
        child.expect(ToWorker::Pause(None)).await;
        child.expect(ToWorker::Op(open(sid))).await;
        if n == 1 {
            child.exit(139);
        } else {
            child.hello().await;
        }
        until_ends(&ends, n + 1).await;
    }
    let ends = ends.lock().clone();
    assert_eq!(
        ends[1],
        WorkerEnd {
            by: EndedBy::Itself,
            status: ExitInfo::code(139),
            pid: Some(spawner.child(1).unwrap().pid()),
        }
    );
    assert_eq!(
        ends[2],
        WorkerEnd {
            by: EndedBy::Host("it said hello twice".into()),
            status: ExitInfo::signal(9),
            pid: Some(spawner.child(2).unwrap().pid()),
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_later_worker_with_other_devices_bumps_changed() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (link, mut child) = start_up(&spawner, &mut children, options).await;
    assert_eq!(*link.changed.borrow(), 0);
    idle_out(&mut child).await;
    link.ops.send(open("s1")).await.unwrap();
    let mut child = next_child(&mut children).await;
    let mut other = hello(bunko_processor::worker::VERSION);
    other.catalog.engines.push("another".into());
    child.send(FromWorker::Hello(Box::new(other))).await;
    child.expect(ToWorker::Pause(None)).await;
    assert_eq!(*link.changed.borrow(), 1);
}

/// A volume op whose title takes `bytes`.
fn big_volume_op(sid: &str, claim: &str, bytes: usize) -> Op {
    match volume_op(sid, claim, Path::new("/library/a.cbz")) {
        Op::Volume(mut v) => {
            v.title = "x".repeat(bytes);
            Op::Volume(v)
        }
        _ => unreachable!(),
    }
}

/// A child that reads nothing past its first frames is wedged: the host keeps taking
/// ops (never waiting on the child, so what the child says still passes), holds what
/// its input has no room for, and kills it once it has taken nothing for
/// [`host::INPUT_WAIT`]. Nothing the child's sessions did caused that.
#[tokio::test(start_paused = true)]
async fn a_worker_that_stops_reading_its_input_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    link.ops.send(open("s1")).await.unwrap();
    child.expect(ToWorker::Op(open("s1"))).await;
    child.say(ready("s1")).await;
    assert_eq!(event(&mut link).await, ready("s1"));
    // From here on the child reads nothing: 40 ops of 16 KiB fill its pipe and more.
    let t = Instant::now();
    for n in 0..40 {
        link.ops
            .send(big_volume_op("s1", &format!("v{n}"), 16 * 1024))
            .await
            .unwrap();
    }
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    child.say(volume_started("s1", "v0")).await;
    assert_eq!(event(&mut link).await, volume_started("s1", "v0"));
    let said = event(&mut link).await;
    assert!(t.elapsed() >= host::INPUT_WAIT, "{:?}", t.elapsed());
    assert!(
        t.elapsed() < host::INPUT_WAIT + Duration::from_secs(1),
        "{:?}",
        t.elapsed()
    );
    assert!(
        is_spawn_failed(&said, "s1", "it read none of its input for 60 s"),
        "{said:?}"
    );
    assert!(
        is_spawn_failed(&said, "s1", "not because of this session"),
        "{said:?}"
    );
    let sent: Vec<String> = (0..40).map(|n| format!("v{n}")).collect();
    let sent: Vec<&str> = sent.iter().map(String::as_str).collect();
    assert_eq!(event(&mut link).await, exit_with("s1", Some(1), &sent));
    assert!(spawner.child(0).unwrap().killed_by_host());
}

/// Read the events after a stall until none comes for a while: true when the worker
/// was ended (a session got `spawn_failed` or `fatal`).
async fn ended_after_the_stall(link: &mut HostLink, said: &mut Vec<Event>) -> bool {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), link.events.recv()).await {
            Ok(Some(e @ (Event::SpawnFailed { .. } | Event::Fatal { .. }))) => {
                said.push(e);
                return true;
            }
            Ok(Some(e)) => said.push(e),
            _ => return false,
        }
    }
}

/// The child is behind its input for a moment (40 ops of 16 KiB: its pipe and the
/// writer's queue are full and the rest waits in the host), then the scheduler stops
/// reading events for 61 s (the host waits to say one) while the child reads all that
/// reached it. When the scheduler reads again, is the child, which never stopped
/// reading, killed as one that read none of its input for 60 s?
async fn killed_after_a_stall_while_it_read() -> bool {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    link.ops.send(open("s1")).await.unwrap();
    child.expect(ToWorker::Op(open("s1"))).await;
    child.say(ready("s1")).await;
    assert_eq!(event(&mut link).await, ready("s1"));
    for n in 0..40 {
        link.ops
            .send(big_volume_op("s1", &format!("v{n}"), 16 * 1024))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    for done in 1..=40u32 {
        child
            .say(Event::Page {
                sid: "s1".into(),
                id: "v0".into(),
                done,
                total: 40,
            })
            .await;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    let mut from_host =
        std::mem::replace(&mut child.from_host, BufReader::new(tokio::io::duplex(1).0));
    let reader = tokio::spawn(async move {
        while let Ok(Some(_)) = read_frame::<_, ToWorker>(&mut from_host, MAX_FRAME_BYTES).await {}
    });
    tokio::time::sleep(Duration::from_secs(61)).await;
    let ended = ended_after_the_stall(&mut link, &mut Vec::new()).await;
    reader.abort();
    ended
}

/// The input clock runs only while the child's input is full and the host is trying to
/// write to it, never while the host itself waits for the scheduler: a child that
/// reads what it gets is never killed for a stall that was not its own (this killed
/// it in 31 of 40 runs when the clock was the time since the host last moved a line).
#[tokio::test(start_paused = true)]
async fn a_scheduler_that_stalls_gets_no_reading_worker_killed_for_unread_input() {
    let mut kills = 0;
    for _ in 0..40 {
        if killed_after_a_stall_while_it_read().await {
            kills += 1;
        }
    }
    assert_eq!(
        kills, 0,
        "{kills} of 40 runs killed a worker that read its input"
    );
}

/// A session is cancelled and answers at once, but the scheduler has stopped reading
/// events (the host waits to say one) and does not read again for 61 s: the answer that
/// came is passed on, not taken for a cancel that went unanswered.
async fn killed_after_a_stall_with_the_cancel_answered() -> (bool, Vec<Event>) {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    ready_and_reading(&mut link, &mut child, "s2", "v2").await;
    link.ops.send(cancel("s1")).await.unwrap();
    child.expect(ToWorker::Op(cancel("s1"))).await;
    for done in 1..=40u32 {
        child
            .say(Event::Page {
                sid: "s2".into(),
                id: "v2".into(),
                done,
                total: 40,
            })
            .await;
    }
    child.say(exit("s1", None)).await;
    tokio::time::sleep(Duration::from_secs(61)).await;
    let mut said = Vec::new();
    let ended = ended_after_the_stall(&mut link, &mut said).await;
    (ended, said)
}

#[tokio::test(start_paused = true)]
async fn a_cancel_answered_while_the_scheduler_stalls_does_not_kill_the_worker() {
    let mut kills = 0;
    for _ in 0..40 {
        let (ended, said) = killed_after_a_stall_with_the_cancel_answered().await;
        if ended {
            kills += 1;
        } else {
            assert!(said.contains(&exit("s1", None)), "{said:?}");
        }
    }
    assert_eq!(
        kills, 0,
        "{kills} of 40 runs killed a worker whose cancel was answered"
    );
}

/// What waits for a child's input is bounded in bytes too: past
/// [`host::PENDING_MAX_BYTES`] the child is that far behind, and is killed at once.
#[tokio::test(start_paused = true)]
async fn a_worker_too_far_behind_its_input_is_killed_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    link.ops.send(open("s1")).await.unwrap();
    child.expect(ToWorker::Op(open("s1"))).await;
    let t = Instant::now();
    let n = host::PENDING_MAX_BYTES / (16 * 1024) + 64;
    for i in 0..n {
        if link
            .ops
            .send(big_volume_op("s1", &format!("v{i}"), 16 * 1024))
            .await
            .is_err()
        {
            break;
        }
    }
    let said = event(&mut link).await;
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(
        is_spawn_failed(&said, "s1", "MiB of ops waited for it"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit("s1", Some(1)));
    assert!(spawner.child(0).unwrap().killed_by_host());
}

/// An op too big for a frame never reaches the child, which runs on: a volume op is
/// that volume's failure, a benchmark's is the benchmark's.
#[tokio::test(start_paused = true)]
async fn an_op_over_the_frame_cap_fails_what_it_was_for_and_the_worker_runs_on() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    link.ops
        .send(big_volume_op("s1", "v2", MAX_FRAME_BYTES))
        .await
        .unwrap();
    let said = event(&mut link).await;
    assert!(
        matches!(&said, Event::VolumeFailed { sid, id, error }
            if sid == "s1" && id == "v2" && error.contains("over the 1048576-byte cap")),
        "{said:?}"
    );
    let mut huge = bench("b1");
    if let Op::Bench(b) = &mut huge {
        b.sample = "x".repeat(MAX_FRAME_BYTES);
    }
    link.ops.send(huge).await.unwrap();
    assert!(is_fatal(&event(&mut link).await, "b1", "over the"));
    assert_eq!(event(&mut link).await, exit("b1", Some(1)));
    // The child got neither, and still gets what comes next.
    link.ops.send(Op::Heartbeat).await.unwrap();
    child.expect(ToWorker::Op(Op::Heartbeat)).await;
    assert!(!spawner.child(0).unwrap().killed_by_host());
    no_event(&mut link, Duration::from_secs(5)).await;
}

/// A child that exits 0 while its sessions run (its input ended under it, say) still
/// crashed: the `exit` said for them never carries 0, which reads as a clean end.
#[tokio::test(start_paused = true)]
async fn a_crash_never_says_returncode_0() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (options, _) = options(dir.path());
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    child.exit(0);
    assert!(is_fatal(
        &event(&mut link).await,
        "s1",
        "stopped unexpectedly (exit status 0)"
    ));
    assert_eq!(event(&mut link).await, exit_with("s1", Some(1), &["v1"]));
}

/// The input of a child the test builds by hand, which breaks when told.
struct Breakable(Arc<AtomicBool>);

impl tokio::io::AsyncWrite for Breakable {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(if self.0.load(Ordering::SeqCst) {
            Err(std::io::Error::other("the pipe broke"))
        } else {
            Ok(buf.len())
        })
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// One child built by hand: it says what the test writes to `say`, its input breaks
/// when `broken` is set, and it exits when killed.
struct ByHand {
    child: Mutex<Option<host::Spawned>>,
}

impl ByHand {
    fn new() -> (Arc<ByHand>, DuplexStream, Arc<AtomicBool>) {
        let (say, stdout) = tokio::io::duplex(64 * 1024);
        let broken = Arc::new(AtomicBool::new(false));
        let (exit_tx, exit_rx) = oneshot::channel();
        let spawned = host::Spawned {
            stdin: Box::new(Breakable(broken.clone())),
            stdout: Box::new(stdout),
            pid: Some(7),
            exit: Box::pin(async move { exit_rx.await.unwrap_or_default() }),
            kill: Box::new(move || {
                let _ = exit_tx.send(ExitInfo::signal(9));
            }),
            last_words: Box::new(|| None),
        };
        let by_hand = Arc::new(ByHand {
            child: Mutex::new(Some(spawned)),
        });
        (by_hand, say, broken)
    }
}

impl host::Spawn for ByHand {
    fn spawn(&self) -> futures_util::future::BoxFuture<'static, std::io::Result<host::Spawned>> {
        let child = self.child.lock().take();
        Box::pin(async move { child.ok_or_else(|| std::io::Error::other("only one child")) })
    }
}

/// A child whose input breaks by itself (the host had not decided to end it) has ended
/// by itself, however it goes: the host says why and kills what does not exit, and the
/// ready session it took down is a runner that died.
#[tokio::test(start_paused = true)]
async fn a_worker_whose_input_breaks_by_itself_ends_as_a_crash_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (by_hand, mut say, broken) = ByHand::new();
    let (options, exits) = options(dir.path());
    let starting = tokio::spawn(host::start(
        by_hand.clone(),
        options,
        CancellationToken::new(),
    ));
    let hello = FromWorker::Hello(Box::new(hello(bunko_processor::worker::VERSION)));
    write_frame(&mut say, &hello).await.unwrap();
    let mut link = starting.await.unwrap().unwrap();
    link.ops.send(open("s1")).await.unwrap();
    write_frame(&mut say, &FromWorker::Event(ready("s1")))
        .await
        .unwrap();
    assert_eq!(event(&mut link).await, ready("s1"));
    broken.store(true, Ordering::SeqCst);
    link.ops.send(Op::Heartbeat).await.unwrap();
    let said = event(&mut link).await;
    assert!(
        is_fatal(
            &said,
            "s1",
            "stopped unexpectedly (signal 9): its input could not be written (the pipe broke)"
        ),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit("s1", Some(-9)));
    assert_eq!(*exits.lock(), [ExitInfo::signal(9)]);
}

/// A child that a kill does not end at once (as a process stuck in the kernel, a GPU
/// driver's teardown, does not): it ends when the test says.
struct Stubborn {
    /// The test's ends of each child spawned, in order.
    children: mpsc::UnboundedSender<Stub>,
    spawned: std::sync::atomic::AtomicUsize,
}

struct Stub {
    script: Script,
    die: Option<oneshot::Sender<ExitInfo>>,
    killed: Arc<AtomicBool>,
}

impl Stub {
    fn die(&mut self) {
        self.die_with(ExitInfo::signal(9));
    }

    /// Its process ends now, saying `status`.
    fn die_with(&mut self, status: ExitInfo) {
        if let Some(die) = self.die.take() {
            let _ = die.send(status);
        }
    }

    /// Its output closes (a crashing process's descriptors close before it is reaped).
    fn close_output(&mut self) {
        drop(std::mem::replace(
            &mut self.script.to_host,
            tokio::io::duplex(1).0,
        ));
    }
}

impl host::Spawn for Stubborn {
    fn spawn(&self) -> futures_util::future::BoxFuture<'static, std::io::Result<host::Spawned>> {
        let pid = 100 + self.spawned.fetch_add(1, Ordering::SeqCst) as u32;
        let (host_in, child_in) = tokio::io::duplex(64 * 1024);
        let (child_out, host_out) = tokio::io::duplex(64 * 1024);
        let (die, exit) = oneshot::channel();
        let killed = Arc::new(AtomicBool::new(false));
        let _ = self.children.send(Stub {
            script: Script {
                from_host: BufReader::new(child_in),
                to_host: child_out,
                quit: None,
            },
            die: Some(die),
            killed: killed.clone(),
        });
        Box::pin(async move {
            Ok(host::Spawned {
                stdin: Box::new(host_in),
                stdout: Box::new(host_out),
                pid: Some(pid),
                exit: Box::pin(async move { exit.await.unwrap_or_default() }),
                kill: Box::new(move || killed.store(true, Ordering::SeqCst)),
                last_words: Box::new(|| None),
            })
        })
    }
}

fn stubborn() -> (Arc<Stubborn>, mpsc::UnboundedReceiver<Stub>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let spawner = Arc::new(Stubborn {
        children: tx,
        spawned: Default::default(),
    });
    (spawner, rx)
}

async fn next_stub(children: &mut mpsc::UnboundedReceiver<Stub>) -> Stub {
    tokio::time::timeout(NEVER, children.recv())
        .await
        .expect("no child started")
        .unwrap()
}

/// Start a host over `spawner` whose first child says hello and is killed for a second
/// one, but does not end: returned with the host, its session `s1` given back.
async fn killed_but_running(
    spawner: &Arc<Stubborn>,
    children: &mut mpsc::UnboundedReceiver<Stub>,
    dir: &Path,
) -> (HostLink, Stub) {
    let (options, _) = options(dir);
    let starting = tokio::spawn(host::start(
        spawner.clone(),
        options,
        CancellationToken::new(),
    ));
    let mut first = next_stub(children).await;
    first.script.hello().await;
    let mut link = starting.await.unwrap().unwrap();
    link.ops.send(open("s1")).await.unwrap();
    first.script.hello().await;
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s1",
        "hello twice"
    ));
    assert_eq!(event(&mut link).await, exit("s1", Some(1)));
    assert!(first.killed.load(Ordering::SeqCst));
    (link, first)
}

/// A host over `spawner` whose first child said hello, with session `s1` ready and
/// reading `v1`, and `s2` open (its models still loading).
async fn up_and_reading(
    spawner: &Arc<Stubborn>,
    children: &mut mpsc::UnboundedReceiver<Stub>,
    options: HostOptions,
) -> (HostLink, Stub) {
    let starting = tokio::spawn(host::start(
        spawner.clone(),
        options,
        CancellationToken::new(),
    ));
    let mut child = next_stub(children).await;
    child.script.hello().await;
    let mut link = starting.await.unwrap().unwrap();
    child.script.expect(ToWorker::Pause(None)).await;
    ready_and_reading(&mut link, &mut child.script, "s1", "v1").await;
    link.ops.send(open("s2")).await.unwrap();
    child.script.expect(ToWorker::Op(open("s2"))).await;
    (link, child)
}

/// A worker that crashes reading a volume: its output closes at once (the kernel closes
/// its pipes early in the exit), but the process is reaped only later (a GPU driver's
/// teardown). Quick or slow, that is the worker ending by itself: the ready session is a
/// runner that died, blamed with the signal the process really ended with, even though
/// the host killed what was left of a slow one to reap it. The session that was not
/// ready read nothing and is given back.
#[tokio::test(start_paused = true)]
async fn a_crash_is_a_crash_however_long_the_process_takes_to_exit() {
    for teardown in [Duration::from_millis(500), Duration::from_secs(3)] {
        let dir = tempfile::tempdir().unwrap();
        let (spawner, mut children) = stubborn();
        let (options, exits) = options(dir.path());
        let (mut link, mut child) = up_and_reading(&spawner, &mut children, options).await;
        child.close_output();
        let die = child.die.take().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(teardown).await;
            let _ = die.send(ExitInfo::signal(11));
        });
        let said = event(&mut link).await;
        assert!(
            is_fatal(
                &said,
                "s1",
                "this server's OCR worker stopped unexpectedly (signal 11)"
            ),
            "{teardown:?}: {said:?}"
        );
        assert!(
            !matches!(&said, Event::Fatal { error, .. } if error.contains("was killed (")),
            "{teardown:?}: {said:?}"
        );
        assert_eq!(
            event(&mut link).await,
            exit_with("s1", Some(-11), &["v1"]),
            "{teardown:?}"
        );
        let said = event(&mut link).await;
        assert!(
            is_spawn_failed(&said, "s2", "before this session was ready"),
            "{teardown:?}: {said:?}"
        );
        assert_eq!(event(&mut link).await, exit("s2", Some(1)));
        assert_eq!(*exits.lock(), [ExitInfo::signal(11)], "{teardown:?}");
        // A slow one had to be killed to be reaped; a quick one was left alone.
        assert_eq!(
            child.killed.load(Ordering::SeqCst),
            teardown > Duration::from_secs(2),
            "{teardown:?}"
        );
    }
}

/// A crash whose remains do not exit even once killed (stuck in a driver) is still the
/// worker ending by itself, and its real exit status is recorded when it comes.
#[tokio::test(start_paused = true)]
async fn a_crash_whose_remains_linger_is_a_crash_and_its_exit_is_recorded_later() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children) = stubborn();
    let (options, exits) = options(dir.path());
    let (mut link, mut child) = up_and_reading(&spawner, &mut children, options).await;
    child.close_output();
    let said = event(&mut link).await;
    assert!(
        is_fatal(&said, "s1", "this server's OCR worker stopped unexpectedly"),
        "{said:?}"
    );
    assert!(
        !matches!(&said, Event::Fatal { error, .. } if error.contains("was killed (")),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit_with("s1", Some(1), &["v1"]));
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s2",
        "before this session was ready"
    ));
    assert_eq!(event(&mut link).await, exit("s2", Some(1)));
    assert!(child.killed.load(Ordering::SeqCst));
    assert!(
        exits.lock().is_empty(),
        "not exited yet: {:?}",
        exits.lock()
    );
    // It exits at last: that is what is recorded, and the next worker may start.
    link.ops.send(open("s3")).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(spawner.spawned.load(Ordering::SeqCst), 1);
    child.die_with(ExitInfo::signal(11));
    let mut next = next_stub(&mut children).await;
    assert_eq!(*exits.lock(), [ExitInfo::signal(11)]);
    next.script.hello().await;
    next.script.expect(ToWorker::Pause(None)).await;
    next.script.expect(ToWorker::Op(open("s3"))).await;
}

/// After a kill the next worker starts only once the killed one has really exited (two
/// on one GPU could run out of its memory, and the new one's volume would be blamed),
/// and then at least the respawn gap after that exit.
#[tokio::test(start_paused = true)]
async fn the_next_worker_waits_for_a_killed_one_to_exit() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children) = stubborn();
    let (link, mut first) = killed_but_running(&spawner, &mut children, dir.path()).await;
    link.ops.send(open("s2")).await.unwrap();
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(spawner.spawned.load(Ordering::SeqCst), 1, "none beside it");
    let exited = Instant::now();
    first.die();
    let mut second = next_stub(&mut children).await;
    assert!(
        exited.elapsed() >= host::RESPAWN_GAP,
        "{:?}",
        exited.elapsed()
    );
    second.script.hello().await;
    second.script.expect(ToWorker::Pause(None)).await;
    second.script.expect(ToWorker::Op(open("s2"))).await;
}

/// A killed worker that does not exit within [`host::EXIT_WAIT`] of its kill fails the
/// starts that wait for it (their rows back off) and every one after it, at once,
/// until it is gone: never a second worker beside it.
#[tokio::test(start_paused = true)]
async fn a_killed_worker_that_never_exits_fails_the_next_starts() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children) = stubborn();
    let killed_at = Instant::now();
    let (mut link, mut first) = killed_but_running(&spawner, &mut children, dir.path()).await;
    link.ops.send(open("s2")).await.unwrap();
    let said = event(&mut link).await;
    assert!(
        killed_at.elapsed() >= host::EXIT_WAIT,
        "{:?}",
        killed_at.elapsed()
    );
    assert!(
        is_spawn_failed(&said, "s2", "the last one (pid 100) has not exited"),
        "{said:?}"
    );
    assert_eq!(event(&mut link).await, exit("s2", Some(1)));
    let t = Instant::now();
    link.ops.send(open("s3")).await.unwrap();
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s3",
        "has not exited"
    ));
    assert_eq!(event(&mut link).await, exit("s3", Some(1)));
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(spawner.spawned.load(Ordering::SeqCst), 1);
    // Once it is gone, the next demand starts a worker.
    first.die();
    tokio::time::sleep(Duration::from_secs(1)).await;
    link.ops.send(open("s4")).await.unwrap();
    let mut second = next_stub(&mut children).await;
    second.script.hello().await;
    second.script.expect(ToWorker::Pause(None)).await;
    second.script.expect(ToWorker::Op(open("s4"))).await;
}

// --- paused time: replacing a worker that grew ---------------------------------------------------

const GB: u64 = 1 << 30;

/// A limit of 8 GB on workers that hold what the returned number says.
fn recycling(options: &mut HostOptions) -> Arc<AtomicU64> {
    let holds = Arc::new(AtomicU64::new(4 * GB));
    let reads = holds.clone();
    options.recycle = Some(Recycle {
        held: Arc::new(move |_| Some(reads.load(Ordering::SeqCst))),
        ..Recycle::new(Arc::new(AtomicU64::new(8 * GB)), "ocr.worker_memory_mb")
    });
    holds
}

fn volume(sid: &str, claim: &str) -> Op {
    volume_op(sid, claim, Path::new("/library/a.cbz"))
}

fn volume_done(sid: &str, claim: &str) -> Event {
    Event::VolumeDone {
        sid: sid.into(),
        id: claim.into(),
        pages: 5,
        failed_pages: 0,
        seconds: 1.0,
        stats: serde_json::Value::Null,
        cpu_pressure: None,
        other_cpu: None,
        sidecar_sha256: None,
    }
}

fn close(sid: &str) -> Op {
    Op::CloseSession { sid: sid.into() }
}

/// Send `op` and see the child get it.
async fn hand(link: &mut HostLink, child: &mut Script, op: Op) {
    link.ops.send(op.clone()).await.unwrap();
    child.expect(ToWorker::Op(op)).await;
}

/// The child says `said`, and it is passed on.
async fn told(link: &mut HostLink, child: &mut Script, said: Event) {
    child.say(said.clone()).await;
    assert_eq!(event(link).await, said);
}

/// The child gets nothing for `wait`.
async fn left_alone(child: &mut Script, wait: Duration) {
    if let Ok(frame) = tokio::time::timeout(wait, child.recv()).await {
        panic!("unexpected {frame:?}");
    }
}

/// Past the age at which what a worker holds counts.
async fn grow_old() {
    tokio::time::sleep(host::RECYCLE_MIN_AGE).await;
}

/// The next child, up and told the pause.
async fn next_up(children: &mut mpsc::UnboundedReceiver<Script>) -> Script {
    let mut child = next_child(children).await;
    child.hello().await;
    child.expect(ToWorker::Pause(None)).await;
    child
}

/// A session under a backlog that never ends: its worker is replaced once it is past the
/// limit and not before, only when the volumes it was given are read, and the session
/// goes on in the next worker with what waited. The scheduler never hears of it.
#[tokio::test(start_paused = true)]
async fn a_worker_past_its_limit_is_replaced_between_two_volumes() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, ends) = options_ends(dir.path());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    hand(&mut link, &mut child, volume("s1", "v2")).await;
    grow_old().await;
    // Not past the limit: the next volume starts in the same worker.
    holds.store(8 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    hand(&mut link, &mut child, volume("s1", "v3")).await;
    told(&mut link, &mut child, volume_started("s1", "v2")).await;
    // Past it in the middle of a volume: nothing happens to it there.
    holds.store(8 * GB + 1, Ordering::SeqCst);
    left_alone(&mut child, Duration::from_secs(300)).await;
    // At the volume's end the session is closed: it finishes v3, which it has.
    told(&mut link, &mut child, volume_done("s1", "v2")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    link.ops.send(volume("s1", "v4")).await.unwrap();
    told(&mut link, &mut child, volume_started("s1", "v3")).await;
    // v3 is in hand: v4 waits, and the worker is not told to leave.
    left_alone(&mut child, Duration::from_secs(300)).await;
    told(&mut link, &mut child, volume_done("s1", "v3")).await;
    left_alone(&mut child, Duration::from_secs(5)).await;
    link.ops.send(volume("s1", "v5")).await.unwrap();
    child.say(exit("s1", Some(0))).await;
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    assert_eq!(spawner.spawned(), 1, "never two at once");
    child.exit(0);

    holds.store(4 * GB, Ordering::SeqCst);
    let mut child = next_up(&mut children).await;
    for op in [open("s1"), volume("s1", "v4"), volume("s1", "v5")] {
        child.expect(ToWorker::Op(op)).await;
    }
    // Nothing of the change was said: the next event is the new worker's.
    told(&mut link, &mut child, ready("s1")).await;
    told(&mut link, &mut child, volume_done("s1", "v4")).await;
    told(&mut link, &mut child, volume_done("s1", "v5")).await;
    hand(&mut link, &mut child, close("s1")).await;
    told(&mut link, &mut child, exit("s1", Some(0))).await;
    let first = ends.lock()[0].clone();
    assert_eq!(first.by, EndedBy::Leaving);
    // And it leaves for being idle as before.
    idle_out(&mut child).await;
    until_ends(&ends, 2).await;
    assert_eq!(spawner.spawned(), 2);
}

/// A limit below what the engines need just to run does not replace worker after worker:
/// each reads for ten minutes first.
#[tokio::test(start_paused = true)]
async fn a_young_worker_is_not_replaced_for_what_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    recycling(&mut options).store(20 * GB, Ordering::SeqCst);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    hand(&mut link, &mut child, volume("s1", "v2")).await;
    grow_old().await;
    told(&mut link, &mut child, volume_done("s1", "v2")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
}

/// Without a memory limit, or where a process's memory cannot be read, the number of
/// sessions alone replaces a worker (once it has run for an hour: short volumes make many
/// sessions in no time), and a limit set while it runs applies to it.
#[tokio::test(start_paused = true)]
async fn the_number_of_sessions_replaces_a_worker_too() {
    let dir = tempfile::tempdir().unwrap();
    for readable in [false, true] {
        let (spawner, mut children, _) = scripted();
        let (mut options, _) = options(dir.path());
        options.idle_exit = NEVER;
        // 0: no limit.
        let limit = Arc::new(AtomicU64::new(if readable { 0 } else { GB }));
        options.recycle = Some(Recycle {
            max_sessions: 3,
            held: Arc::new(move |_| readable.then_some(100 * GB)),
            ..Recycle::new(limit.clone(), "ocr.worker_memory_mb")
        });
        let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
        grow_old().await;
        for sid in ["s1", "s2"] {
            hand(&mut link, &mut child, open(sid)).await;
            hand(&mut link, &mut child, close(sid)).await;
            told(&mut link, &mut child, exit(sid, Some(0))).await;
            left_alone(&mut child, Duration::from_secs(30)).await;
        }
        if readable {
            limit.store(GB, Ordering::SeqCst);
        } else {
            for sid in ["y1", "y2"] {
                hand(&mut link, &mut child, open(sid)).await;
                hand(&mut link, &mut child, close(sid)).await;
                told(&mut link, &mut child, exit(sid, Some(0))).await;
                left_alone(&mut child, Duration::from_secs(30)).await;
            }
            tokio::time::sleep(Duration::from_secs(50 * 60)).await;
        }
        hand(&mut link, &mut child, open("s3")).await;
        hand(&mut link, &mut child, close("s3")).await;
        told(&mut link, &mut child, exit("s3", Some(0))).await;
        // At once, not after a minute of being idle.
        let ended = Instant::now();
        child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
        assert!(ended.elapsed() < Duration::from_secs(1));
        child.exit(0);
        // No work: no other starts.
        no_event(&mut link, Duration::from_secs(100)).await;
        assert_eq!(spawner.spawned(), 1);
    }
}

/// A benchmark in progress is measured to its end before anything is moved.
#[tokio::test(start_paused = true)]
async fn a_benchmark_finishes_before_its_worker_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    hand(&mut link, &mut child, bench("bench-1")).await;
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    // Sessions go on beside it too.
    hand(&mut link, &mut child, volume("s1", "v2")).await;
    left_alone(&mut child, Duration::from_secs(1800)).await;
    told(&mut link, &mut child, exit("bench-1", Some(0))).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    // One that is asked for meanwhile runs in the next worker.
    link.ops.send(bench("bench-2")).await.unwrap();
    told(&mut link, &mut child, volume_done("s1", "v2")).await;
    child.say(exit("s1", Some(0))).await;
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    child.exit(0);
    let mut child = next_up(&mut children).await;
    child.expect(ToWorker::Op(open("s1"))).await;
    child.expect(ToWorker::Op(bench("bench-2"))).await;
}

/// A worker that does not leave when it is to be replaced is killed as any that does not
/// leave, and what waited still goes to the next one.
#[tokio::test(start_paused = true)]
async fn a_worker_that_ignores_its_replacement_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, ends) = options_ends(dir.path());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    child.say(exit("s1", Some(0))).await;
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    let told_at = Instant::now();
    link.ops.send(volume("s1", "v2")).await.unwrap();
    until_ends(&ends, 1).await;
    assert_eq!(
        ends.lock()[0].by,
        EndedBy::Host("it did not leave in time".into())
    );
    assert!(told_at.elapsed() >= Duration::from_secs(12));
    let mut child = next_up(&mut children).await;
    child.expect(ToWorker::Op(open("s1"))).await;
    child.expect(ToWorker::Op(volume("s1", "v2"))).await;
}

/// A volume the session was given and did not read (its download was cut by the close)
/// is given again to the next worker, once.
#[tokio::test(start_paused = true)]
async fn a_volume_cut_by_the_replacement_is_given_again() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let activity = Activity::new(dir.path(), Changes::default());
    options.activity = Some(activity.clone());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    hand(&mut link, &mut child, volume("s1", "v2")).await;
    assert_eq!((activity.sessions(), activity.held()), (1, 2));
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    child.say(exit("s1", Some(0))).await;
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    child.exit(0);
    let mut child = next_up(&mut children).await;
    child.expect(ToWorker::Op(open("s1"))).await;
    child.expect(ToWorker::Op(volume("s1", "v2"))).await;
    left_alone(&mut child, Duration::from_secs(5)).await;
    assert_eq!((activity.sessions(), activity.held()), (1, 1));
}

/// The scheduler knows a session that was carried over as ready, and blames a volume when
/// a ready one ends. So when the next worker does not start, or cannot load the models,
/// it hears first that the start failed (or it would hand the same volumes out to that
/// session again), then the volumes nobody read go back, then the session ends.
#[tokio::test(start_paused = true)]
async fn a_session_that_cannot_go_on_is_a_failed_start_and_gives_its_volumes_back() {
    let released = Event::Released {
        claims: vec!["v2".into()],
    };
    for starts in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (spawner, mut children, _) = scripted();
        let (mut options, _) = options(dir.path());
        let holds = recycling(&mut options);
        let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
        ready_and_reading(&mut link, &mut child, "s1", "v1").await;
        hand(&mut link, &mut child, volume("s1", "v2")).await;
        grow_old().await;
        holds.store(20 * GB, Ordering::SeqCst);
        told(&mut link, &mut child, volume_done("s1", "v1")).await;
        child.expect(ToWorker::Op(close("s1"))).await;
        child.say(exit("s1", Some(0))).await;
        child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
        child.exit(0);
        let mut next = None;
        if starts {
            let mut child = next_up(&mut children).await;
            child.expect(ToWorker::Op(open("s1"))).await;
            child.expect(ToWorker::Op(volume("s1", "v2"))).await;
            child
                .say(Event::Fatal {
                    sid: "s1".into(),
                    error: "no room on the card".into(),
                })
                .await;
            next = Some(child);
        } else {
            drop(children.recv().await.unwrap());
        }
        let said = event(&mut link).await;
        assert!(
            matches!(&said, Event::SpawnFailed { sid, error, reopening: true }
                if sid == "s1" && (!starts || error == "no room on the card")),
            "{said:?}"
        );
        if let Some(child) = &mut next {
            child.say(exit("s1", Some(1))).await;
        }
        assert_eq!(event(&mut link).await, released);
        assert_eq!(event(&mut link).await, exit("s1", Some(1)));
    }
}

/// A session that ends for a failure of its own while its worker is being replaced: the
/// volume that waited for the next worker was read by nobody and goes back, before the
/// session's end. One sent before the scheduler heard of the failure gets no answer but
/// that end, which names nothing its runner had; and no worker goes on with the session.
#[tokio::test(start_paused = true)]
async fn a_session_that_fails_while_its_worker_is_replaced_gives_back_what_waited() {
    let released = |claim: &str| Event::Released {
        claims: vec![claim.into()],
    };
    let dir = tempfile::tempdir().unwrap();
    for crashes in [false, true] {
        let (spawner, mut children, _) = scripted();
        let (mut options, _) = options(dir.path());
        let holds = recycling(&mut options);
        let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
        ready_and_reading(&mut link, &mut child, "s1", "v1").await;
        hand(&mut link, &mut child, volume("s1", "v2")).await;
        grow_old().await;
        holds.store(20 * GB, Ordering::SeqCst);
        told(&mut link, &mut child, volume_done("s1", "v1")).await;
        child.expect(ToWorker::Op(close("s1"))).await;
        link.ops.send(volume("s1", "v3")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let failed = Event::VolumeFailed {
            sid: "s1".into(),
            id: "v2".into(),
            error: "the device was lost".into(),
        };
        told(&mut link, &mut child, failed).await;
        let fatal = Event::Fatal {
            sid: "s1".into(),
            error: "the device was lost".into(),
        };
        told(&mut link, &mut child, fatal).await;
        // Not answered, nor handed to the worker: the end says it was nobody's.
        link.ops.send(volume("s1", "v4")).await.unwrap();
        no_event(&mut link, Duration::from_secs(1)).await;
        if crashes {
            child.exit(3);
            assert!(is_fatal(&event(&mut link).await, "s1", "exit status 3"));
            assert_eq!(event(&mut link).await, released("v3"));
            assert_eq!(event(&mut link).await, exit("s1", Some(3)));
        } else {
            child.say(exit("s1", Some(1))).await;
            assert_eq!(event(&mut link).await, released("v3"));
            assert_eq!(event(&mut link).await, exit("s1", Some(1)));
            child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
            child.exit(0);
        }
        // One that comes after the end starts no worker and waits for none.
        link.ops.send(volume("s1", "v5")).await.unwrap();
        no_event(&mut link, Duration::from_secs(100)).await;
        assert_eq!(spawner.spawned(), 1, "no worker goes on with it");
    }
}

/// A worker that has read all its volumes and does not close its sessions (a driver
/// stuck in letting a model go) is killed after a while, and the next one goes on: its
/// sessions, and the work that waited. As long as it still reads, nothing hurries it.
#[tokio::test(start_paused = true)]
async fn a_worker_stuck_closing_a_session_is_replaced_all_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, ends) = options_ends(dir.path());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    hand(&mut link, &mut child, volume("s1", "v2")).await;
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    link.ops.send(volume("s1", "v3")).await.unwrap();
    link.ops.send(open("s2")).await.unwrap();
    left_alone(&mut child, Duration::from_secs(1)).await;
    // v2 takes its time.
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_secs(60)).await;
        while let Ok(said) = link.events.try_recv() {
            assert!(matches!(said, Event::Stats { .. }), "{said:?}");
        }
    }
    assert!(ends.lock().is_empty());
    child.say(volume_done("s1", "v2")).await;
    let read = Instant::now();
    // Its exit never comes. (s2 waits, and is said to be alive.)
    let events = async {
        loop {
            let said = event(&mut link).await;
            assert!(
                said == volume_done("s1", "v2") || matches!(said, Event::Stats { .. }),
                "{said:?}"
            );
        }
    };
    let mut child = tokio::select! {
        child = next_up(&mut children) => child,
        _ = events => unreachable!(),
    };
    let waited = read.elapsed();
    assert!(
        waited >= host::CANCEL_WAIT && waited < host::CANCEL_WAIT + Duration::from_secs(10),
        "{waited:?}"
    );
    assert!(
        matches!(&ends.lock()[0].by, EndedBy::Host(why) if why.contains("did not close s1 in time")),
        "{:?}",
        ends.lock()
    );
    for op in [open("s1"), volume("s1", "v3"), open("s2")] {
        child.expect(ToWorker::Op(op)).await;
    }
}

/// A session's end names what its runner had and did not finish: a crash that, but not a
/// volume that was sent to a worker whose runner had failed already.
#[tokio::test(start_paused = true)]
async fn an_end_names_only_what_the_runner_had() {
    let dir = tempfile::tempdir().unwrap();
    for failed in [false, true] {
        let (spawner, mut children, _) = scripted();
        let (options, _) = options(dir.path());
        let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
        ready_and_reading(&mut link, &mut child, "s1", "v1").await;
        if failed {
            let error = || "the device was lost".to_string();
            let volume_failed = Event::VolumeFailed {
                sid: "s1".into(),
                id: "v1".into(),
                error: error(),
            };
            told(&mut link, &mut child, volume_failed).await;
            hand(&mut link, &mut child, volume("s1", "v2")).await;
            let fatal = Event::Fatal {
                sid: "s1".into(),
                error: error(),
            };
            told(&mut link, &mut child, fatal).await;
        } else {
            hand(&mut link, &mut child, volume("s1", "v2")).await;
        }
        child.exit(3);
        assert!(is_fatal(&event(&mut link).await, "s1", "exit status 3"));
        let had: &[&str] = if failed { &[] } else { &["v1", "v2"] };
        assert_eq!(event(&mut link).await, exit_with("s1", Some(3), had));
        // What still comes for it is dropped: the next worker never sees it.
        for op in [
            open("s2"),
            volume("s1", "v3"),
            close("s1"),
            volume("s2", "w1"),
        ] {
            link.ops.send(op).await.unwrap();
        }
        let mut child = next_up(&mut children).await;
        for op in [open("s2"), volume("s2", "w1")] {
            child.expect(ToWorker::Op(op)).await;
        }
    }
}

/// A worker that is being replaced has nothing left to read once its volumes went back,
/// by the owner's pause or because they had not reached its runner when their session was
/// closed. If it does not end then, it is killed in time, and what the scheduler was not
/// told of goes on in the next. As long as another session reads, nothing hurries it.
#[tokio::test(start_paused = true)]
async fn a_worker_stuck_with_nothing_left_to_read_is_replaced_all_the_same() {
    // (Closed: the volumes go back while s2 still reads, or after it has.)
    for (by_pause, s2_reads) in [(true, true), (false, true), (false, false)] {
        let dir = tempfile::tempdir().unwrap();
        let (spawner, mut children, _) = scripted();
        let (pause, watched) = watch::channel::<Option<PauseState>>(None);
        let (mut options, ends) = options_ends(dir.path());
        options.pause = Some(watched);
        let holds = recycling(&mut options);
        let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
        ready_and_reading(&mut link, &mut child, "s1", "v1").await;
        hand(&mut link, &mut child, volume("s1", "v2")).await;
        hand(&mut link, &mut child, open("s2")).await;
        told(&mut link, &mut child, ready("s2")).await;
        hand(&mut link, &mut child, volume("s2", "w1")).await;
        grow_old().await;
        holds.store(20 * GB, Ordering::SeqCst);
        told(&mut link, &mut child, volume_done("s1", "v1")).await;
        child.expect(ToWorker::Op(close("s1"))).await;
        child.expect(ToWorker::Op(close("s2"))).await;
        let released = |claims: &[&str]| Event::Released {
            claims: claims.iter().map(|c| c.to_string()).collect(),
        };
        if by_pause {
            let state = paused(PauseMode::Now);
            pause.send_replace(Some(state.clone()));
            child.expect(ToWorker::Pause(Some(state.clone()))).await;
            told(
                &mut link,
                &mut child,
                Event::Availability(state.availability()),
            )
            .await;
            told(&mut link, &mut child, released(&["v2", "w1"])).await;
            // The scheduler closes what it has nothing in any more.
            hand(&mut link, &mut child, close("s1")).await;
            hand(&mut link, &mut child, close("s2")).await;
        } else {
            let said = if s2_reads {
                released(&["v2"])
            } else {
                volume_done("s2", "w1")
            };
            child.say(said.clone()).await;
            if !s2_reads {
                assert_eq!(event(&mut link).await, said);
            }
            // One is still outstanding: nothing is said of v2, and nothing is hurried.
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(60)).await;
                while let Ok(said) = link.events.try_recv() {
                    assert!(matches!(said, Event::Stats { .. }), "{said:?}");
                }
            }
            assert!(ends.lock().is_empty());
            if s2_reads {
                told(&mut link, &mut child, volume_done("s2", "w1")).await;
            } else {
                child.say(released(&["v2"])).await;
            }
        }
        let since = Instant::now();
        until_ends(&ends, 1).await;
        let waited = since.elapsed();
        assert!(
            waited >= host::CANCEL_WAIT - Duration::from_secs(1)
                && waited < host::CANCEL_WAIT + Duration::from_secs(10),
            "{waited:?}"
        );
        assert!(
            matches!(&ends.lock()[0].by, EndedBy::Host(why) if why.contains("in time")),
            "{:?}",
            ends.lock()
        );
        if by_pause {
            for sid in ["s1", "s2"] {
                loop {
                    let said = event(&mut link).await;
                    if said == exit(sid, Some(1)) {
                        break;
                    }
                    assert!(is_spawn_failed(&said, sid, ""), "{said:?}");
                }
            }
            pause.send_replace(None);
            assert!(matches!(
                event(&mut link).await,
                Event::Availability(Availability { paused: false, .. })
            ));
            link.ops.send(open("s3")).await.unwrap();
            let mut child = next_up(&mut children).await;
            child.expect(ToWorker::Op(open("s3"))).await;
        } else {
            let mut child = next_up(&mut children).await;
            for op in [open("s1"), open("s2"), volume("s1", "v2")] {
                child.expect(ToWorker::Op(op)).await;
            }
            no_event(&mut link, Duration::from_secs(1)).await;
        }
    }
}

/// The owner resumes and the scheduler, which heard of it first, sends work at once: the
/// worker is told of the resume before the work, or it would refuse it as paused and the
/// session would end as one that never started.
#[tokio::test(start_paused = true)]
async fn work_sent_after_a_resume_finds_the_worker_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (pause, watched) = watch::channel::<Option<PauseState>>(None);
    let (mut options, _) = options(dir.path());
    options.pause = Some(watched);
    let (link, mut child) = start_up(&spawner, &mut children, options).await;
    // The two reach the host by ways of their own: often enough to see any order.
    for n in 0..32 {
        let state = Some(paused(PauseMode::AfterVolume));
        pause.send_replace(state.clone());
        child.expect(ToWorker::Pause(state)).await;
        pause.send_replace(None);
        let op = open(&format!("s{n}"));
        link.ops.try_send(op.clone()).unwrap();
        child.expect(ToWorker::Pause(None)).await;
        child.expect(ToWorker::Op(op)).await;
    }
}

/// The options of a processor's host, registered with the account below.
fn at_a_library(options: &mut HostOptions) -> mpsc::UnboundedReceiver<Gone> {
    let link = LibraryLink {
        library: LibrarySettings {
            url: "http://library.test".into(),
            username: "gpu".into(),
            password: "the-password".into(),
            tls_verify: TlsVerify::Yes,
        },
        name: "tower".into(),
        token: Some("the-token".into()),
        results: "/r/{sid}/{claim}".into(),
    };
    let (lost_tx, lost) = mpsc::unbounded_channel();
    options.library = Some(Library {
        link: watch::channel(Some(link)).1,
        lost: lost_tx,
    });
    lost
}

/// The account goes only to a worker that knows the frame it comes in. One of the same
/// version that speaks the older protocol (an earlier build put in the program's place)
/// would log the line as one it cannot read, the password in it: it is let go at its
/// hello, told nothing, and the processor is told to restart into that program.
#[tokio::test(start_paused = true)]
async fn an_older_worker_is_never_told_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let mut lost = at_a_library(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    idle_out(&mut child).await;
    // (This build's is told before its first op.)
    link.ops.send(open("s1")).await.unwrap();
    let mut child = next_up(&mut children).await;
    assert!(matches!(child.recv().await, Some(ToWorker::Library(_))));
    child.expect(ToWorker::Op(open("s1"))).await;
    told(&mut link, &mut child, exit("s1", Some(0))).await;
    idle_out(&mut child).await;

    link.ops.send(open("s2")).await.unwrap();
    let mut old = next_child(&mut children).await;
    let hello = Hello {
        protocol: 1,
        ..hello(bunko_processor::worker::VERSION)
    };
    old.send(FromWorker::Hello(Box::new(hello))).await;
    let mut heard = String::new();
    let _ = tokio::time::timeout(NEVER, old.from_host.read_to_string(&mut heard)).await;
    assert_eq!(heard, "", "nothing at all is said to it");
    assert!(is_spawn_failed(
        &event(&mut link).await,
        "s2",
        "it speaks worker protocol 1"
    ));
    assert_eq!(event(&mut link).await, exit("s2", Some(1)));
    assert_eq!(
        lost.try_recv(),
        Ok(Gone::Replaced(bunko_processor::worker::VERSION.into()))
    );
}

/// A worker replaced while the library had closed its session already, and stuck in that:
/// the session only ends, and the processor stays connected.
#[tokio::test(start_paused = true)]
async fn a_processors_worker_stuck_in_a_closed_session_costs_no_connection() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let holds = recycling(&mut options);
    let mut lost = at_a_library(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    link.ops.send(open("s1")).await.unwrap();
    assert!(matches!(child.recv().await, Some(ToWorker::Library(_))));
    child.expect(ToWorker::Op(open("s1"))).await;
    told(&mut link, &mut child, ready("s1")).await;
    hand(&mut link, &mut child, volume("s1", "v1")).await;
    hand(&mut link, &mut child, close("s1")).await;
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    assert_eq!(event(&mut link).await, exit("s1", None));
    assert!(lost.try_recv().is_err());
    link.ops.send(open("s2")).await.unwrap();
    let mut child = next_up(&mut children).await;
    assert!(matches!(child.recv().await, Some(ToWorker::Library(_))));
    child.expect(ToWorker::Op(open("s2"))).await;
}

/// A program that is not there, or that does not know the worker's command line, will
/// not start by trying again: the processor is told so. One that merely ended is another
/// matter.
#[tokio::test(start_paused = true)]
async fn a_worker_that_can_never_start_is_told_from_one_that_ended() {
    let dir = tempfile::tempdir().unwrap();
    for (code, permanent) in [(None, true), (Some(2), true), (Some(1), false)] {
        let (spawner, mut children, fail) = scripted();
        fail.store(code.is_none(), Ordering::SeqCst);
        let (mut options, _) = options(dir.path());
        let mut lost = at_a_library(&mut options);
        let starting = tokio::spawn(host::start(
            spawner.clone(),
            options,
            CancellationToken::new(),
        ));
        if let Some(code) = code {
            next_child(&mut children).await.exit(code);
        }
        assert!(starting.await.unwrap().is_err());
        let told = matches!(lost.try_recv(), Ok(Gone::Unstartable(_)));
        assert_eq!(told, permanent, "{code:?}");
    }
}

/// Work that ends while it waits for the next worker ends at once, and no worker is
/// started for it.
#[tokio::test(start_paused = true)]
async fn work_that_ends_while_it_waits_starts_no_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    for sid in ["s2", "s3"] {
        hand(&mut link, &mut child, open(sid)).await;
        told(&mut link, &mut child, ready(sid)).await;
        hand(&mut link, &mut child, volume(sid, &format!("{sid}-v1"))).await;
    }
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s2", "s2-v1")).await;
    for sid in ["s1", "s2", "s3"] {
        child.expect(ToWorker::Op(close(sid))).await;
    }
    child.say(exit("s2", Some(0))).await;
    // (Seen before the close: a close that crosses it goes to the worker.)
    tokio::time::sleep(Duration::from_secs(1)).await;
    // s1 reads on, so all this waits: a session with nothing left is closed, one is
    // cancelled, and a benchmark is.
    link.ops.send(close("s2")).await.unwrap();
    assert_eq!(event(&mut link).await, exit("s2", Some(0)));
    link.ops.send(open("s4")).await.unwrap();
    link.ops.send(volume("s4", "s4-v1")).await.unwrap();
    link.ops.send(cancel("s4")).await.unwrap();
    assert_eq!(event(&mut link).await, exit("s4", None));
    link.ops.send(bench("bench-1")).await.unwrap();
    link.ops
        .send(Op::Cancel {
            sid: None,
            claim: None,
            bid: Some("bench-1".into()),
        })
        .await
        .unwrap();
    assert!(is_fatal(&event(&mut link).await, "bench-1", "cancelled"));
    assert_eq!(event(&mut link).await, exit("bench-1", Some(1)));
    // One the worker still has is cancelled there, and its end is its own.
    link.ops.send(volume("s3", "s3-v2")).await.unwrap();
    hand(&mut link, &mut child, cancel("s3")).await;
    told(&mut link, &mut child, exit("s3", None)).await;
    // So is the end of one the scheduler closed.
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    hand(&mut link, &mut child, close("s1")).await;
    told(&mut link, &mut child, exit("s1", Some(0))).await;
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    child.exit(0);
    no_event(&mut link, Duration::from_secs(100)).await;
    assert_eq!(spawner.spawned(), 1);
}

/// A worker that crashes while it is being replaced takes down the session that was
/// reading; one that had read all it was given goes on in the next, and the volume that
/// waited for it is blamed for nothing.
#[tokio::test(start_paused = true)]
async fn a_crash_during_the_replacement_blames_only_what_was_being_read() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    hand(&mut link, &mut child, open("s2")).await;
    told(&mut link, &mut child, ready("s2")).await;
    hand(&mut link, &mut child, volume("s2", "w1")).await;
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s2", "w1")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    child.expect(ToWorker::Op(close("s2"))).await;
    link.ops.send(volume("s1", "v2")).await.unwrap();
    link.ops.send(volume("s2", "w2")).await.unwrap();
    link.ops.send(open("s3")).await.unwrap();
    left_alone(&mut child, Duration::from_secs(5)).await;
    child.exit(3);
    assert!(is_fatal(
        &event(&mut link).await,
        "s1",
        "stopped unexpectedly (exit status 3)"
    ));
    assert_eq!(
        event(&mut link).await,
        Event::Released {
            claims: vec!["v2".into()]
        }
    );
    assert_eq!(event(&mut link).await, exit_with("s1", Some(3), &["v1"]));
    let mut child = next_up(&mut children).await;
    for op in [open("s2"), volume("s2", "w2"), open("s3")] {
        child.expect(ToWorker::Op(op)).await;
    }
    left_alone(&mut child, Duration::from_secs(5)).await;
}

/// A session that waits while another finishes a long volume is said to be alive, so the
/// scheduler does not take it for a wedged one.
#[tokio::test(start_paused = true)]
async fn a_session_that_waits_for_the_next_worker_is_said_to_be_alive() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (mut options, _) = options(dir.path());
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    hand(&mut link, &mut child, open("s2")).await;
    told(&mut link, &mut child, ready("s2")).await;
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    hand(&mut link, &mut child, volume("s2", "w1")).await;
    told(&mut link, &mut child, volume_done("s2", "w1")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    child.expect(ToWorker::Op(close("s2"))).await;
    child.say(exit("s2", Some(0))).await;
    for _ in 0..20 {
        let before = Instant::now();
        let said = event(&mut link).await;
        assert!(
            matches!(&said, Event::Stats { sid, pipeline, cpu_pressure: None, other_cpu: None }
                if sid == "s2" && pipeline.is_null()),
            "{said:?}"
        );
        assert!(before.elapsed() <= host::ALIVE_EVERY);
    }
    // The session that reads speaks for itself.
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
}

/// Paused while a worker is being replaced: the sessions that wait are ended as a paused
/// processor ends them, and no worker starts for them.
#[tokio::test(start_paused = true)]
async fn a_pause_during_the_replacement_starts_no_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (spawner, mut children, _) = scripted();
    let (pause, watched) = watch::channel::<Option<PauseState>>(None);
    let (mut options, _) = options(dir.path());
    options.pause = Some(watched);
    let holds = recycling(&mut options);
    let (mut link, mut child) = start_up(&spawner, &mut children, options).await;
    ready_and_reading(&mut link, &mut child, "s1", "v1").await;
    grow_old().await;
    holds.store(20 * GB, Ordering::SeqCst);
    told(&mut link, &mut child, volume_done("s1", "v1")).await;
    child.expect(ToWorker::Op(close("s1"))).await;
    link.ops.send(volume("s1", "v2")).await.unwrap();
    child.say(exit("s1", Some(0))).await;
    child.expect(ToWorker::Leave { wait_ms: 10_000 }).await;
    let state = paused(PauseMode::AfterVolume);
    pause.send_replace(Some(state.clone()));
    assert_eq!(
        event(&mut link).await,
        Event::Availability(state.availability())
    );
    child.exit(0);
    assert_eq!(event(&mut link).await, exit("s1", None));
    no_event(&mut link, Duration::from_secs(100)).await;
    assert_eq!(spawner.spawned(), 1);
}

// --- real time: the fake engine in the child -------------------------------------------------

fn serving(fake: &FakePipeline, results: &Path) -> Arc<InProcessSpawner> {
    InProcessSpawner::serving(
        Arc::new(fake.clone()),
        results.to_path_buf(),
        BenchConfig::default(),
    )
}

async fn started(spawner: &Arc<InProcessSpawner>, options: HostOptions) -> HostLink {
    host::start(spawner.clone(), options, CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_mid_volume_ends_its_session_and_the_next_one_runs() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let a = write_volume(dir.path(), "Vol 1.cbz", 2);
    let b = write_volume(dir.path(), "Vol 2.cbz", 4);
    let hold = Arc::new(AtomicBool::new(false));
    let fake = FakePipeline::new(FakeConfig {
        hold: Some(hold.clone()),
        ..Default::default()
    });
    let spawner = serving(&fake, &results);
    let (mut options, _) = options(dir.path());
    options.respawn_gap = Duration::from_millis(100);
    let mut link = started(&spawner, options).await;
    link.ops.send(open("s1")).await.unwrap();
    link.ops.send(volume_op("s1", "v1", &a)).await.unwrap();
    until_name(&mut link, "volume_done:v1").await;
    hold.store(true, Ordering::SeqCst);
    link.ops.send(volume_op("s1", "v2", &b)).await.unwrap();
    until_name(&mut link, "volume_started:v2").await;
    spawner.child(0).unwrap().crash();
    let rest = until_exit(&mut link.events, "s1", 10).await;
    let told = names(&rest);
    assert_eq!(told, ["fatal", "exit"], "{rest:#?}");
    assert_eq!(rest.last(), Some(&exit_with("s1", Some(-9), &["v2"])));
    assert!(
        results
            .join("s1/v1")
            .join(bunko_proto::RESULT_FILE)
            .exists()
    );
    assert!(!results.join("s1/v2").exists());
    hold.store(false, Ordering::SeqCst);
    // A new worker takes the next session.
    link.ops.send(open("s2")).await.unwrap();
    link.ops.send(volume_op("s2", "v3", &a)).await.unwrap();
    let mut events = until_name(&mut link, "volume_started:v3").await;
    link.ops
        .send(Op::CloseSession { sid: "s2".into() })
        .await
        .unwrap();
    events.extend(until_exit(&mut link.events, "s2", 10).await);
    assert_eq!(
        names(&events),
        ["ready", "volume_started:v3", "volume_done:v3", "exit"]
    );
    assert_eq!(spawner.spawned(), 2);
    drop(link.ops);
    link.finished.await.unwrap();
}

async fn until_name(link: &mut HostLink, what: &str) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let e = next_event(&mut link.events, 10).await;
        let hit = names(std::slice::from_ref(&e)).first().map(String::as_str) == Some(what);
        out.push(e);
        if hit {
            return out;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_while_up_reaches_the_worker_which_gives_work_back() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_volume(dir.path(), "Vol 1.cbz", 4);
    let b = write_volume(dir.path(), "Vol 2.cbz", 4);
    let hold = Arc::new(AtomicBool::new(true));
    let fake = FakePipeline::new(FakeConfig {
        hold: Some(hold.clone()),
        ..Default::default()
    });
    let spawner = serving(&fake, &dir.path().join("results"));
    let (pause, watched) = watch::channel::<Option<PauseState>>(None);
    let (mut options, _) = options(dir.path());
    options.pause = Some(watched);
    let mut link = started(&spawner, options).await;
    link.ops.send(open("s1")).await.unwrap();
    link.ops.send(volume_op("s1", "v1", &a)).await.unwrap();
    link.ops.send(volume_op("s1", "v2", &b)).await.unwrap();
    until_name(&mut link, "volume_started:v1").await;
    let state = paused(PauseMode::AfterVolume);
    pause.send_replace(Some(state.clone()));
    let said = until_name(&mut link, "released").await;
    assert!(said.contains(&Event::Availability(state.availability())));
    assert_eq!(
        said.last(),
        Some(&Event::Released {
            claims: vec!["v2".into()]
        })
    );
    hold.store(false, Ordering::SeqCst);
    until_name(&mut link, "volume_done:v1").await;
    drop(link.ops);
    link.finished.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_idle_exit_the_next_session_runs_on_a_new_worker() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_volume(dir.path(), "Vol 1.cbz", 2);
    let fake = FakePipeline::new(FakeConfig::default());
    let spawner = serving(&fake, &dir.path().join("results"));
    let (mut options, exits) = options(dir.path());
    options.idle_exit = Duration::from_millis(300);
    options.respawn_gap = Duration::from_millis(100);
    let mut link = started(&spawner, options).await;
    let t = std::time::Instant::now();
    while exits.lock().is_empty() {
        assert!(t.elapsed() < Duration::from_secs(10), "it never left");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(*exits.lock(), [ExitInfo::code(0)]);
    link.ops.send(open("s1")).await.unwrap();
    link.ops.send(volume_op("s1", "v1", &a)).await.unwrap();
    let mut events = until_name(&mut link, "volume_started:v1").await;
    link.ops
        .send(Op::CloseSession { sid: "s1".into() })
        .await
        .unwrap();
    events.extend(until_exit(&mut link.events, "s1", 10).await);
    assert_eq!(
        names(&events),
        ["ready", "volume_started:v1", "volume_done:v1", "exit"]
    );
    assert_eq!(spawner.spawned(), 2);
}

/// The activity the host feeds is what the in-process hub would have fed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_activity_matches_the_in_process_hubs() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_volume(dir.path(), "Vol 1.cbz", 2);
    let b = write_volume(dir.path(), "Vol 2.cbz", 3);
    let hold = Arc::new(AtomicBool::new(false));
    let fake = FakePipeline::new(FakeConfig {
        hold: Some(hold.clone()),
        ..Default::default()
    });
    let (here, there) = (dir.path().join("here"), dir.path().join("there"));
    std::fs::create_dir_all(&here).unwrap();
    std::fs::create_dir_all(&there).unwrap();
    let in_process = Activity::new(&here, Changes::default());
    let hosted = Activity::new(&there, Changes::default());
    let (pause_a, watched_a) = watch::channel::<Option<PauseState>>(None);
    let (pause_b, watched_b) = watch::channel::<Option<PauseState>>(None);
    let mut local = LocalProcessor::spawn_with_control(
        Arc::new(fake.clone()),
        LocalConfig {
            results_dir: here.join("results"),
        },
        BenchConfig::default(),
        HubControl {
            pause: Some(watched_a),
            activity: Some(in_process.clone()),
        },
    );
    let spawner = serving(&fake, &there.join("results"));
    let (mut options, _) = options(&there);
    options.activity = Some(hosted.clone());
    options.pause = Some(watched_b);
    let mut link = started(&spawner, options).await;

    // Refused while paused: neither taps it.
    for p in [&pause_a, &pause_b] {
        p.send_replace(Some(paused(PauseMode::AfterVolume)));
    }
    next_event(&mut local.events, 5).await;
    next_event(&mut link.events, 5).await;
    local.ops.send(open("s0")).await.unwrap();
    link.ops.send(open("s0")).await.unwrap();
    next_event(&mut local.events, 5).await;
    next_event(&mut link.events, 5).await;
    assert_eq!((in_process.sessions(), hosted.sessions()), (0, 0));
    for p in [&pause_a, &pause_b] {
        p.send_replace(None);
    }
    next_event(&mut local.events, 5).await;
    next_event(&mut link.events, 5).await;

    hold.store(true, Ordering::SeqCst);
    for op in [
        open("s1"),
        volume_op("s1", "v1", &a),
        volume_op("s1", "v2", &b),
    ] {
        local.ops.send(op.clone()).await.unwrap();
        link.ops.send(op).await.unwrap();
    }
    wait_said(&mut local.events, "page").await;
    wait_said(&mut link.events, "page").await;
    let view = |a: &Activity| {
        a.current()
            .into_iter()
            .map(|c| (c.volume, c.engine, c.pages_total))
            .collect::<Vec<_>>()
    };
    assert_eq!(view(&in_process), view(&hosted));
    assert_eq!(view(&hosted).len(), 1);
    assert_eq!(in_process.sessions(), hosted.sessions());
    hold.store(false, Ordering::SeqCst);
    // A close abandons what the session has not started yet: v2 is under way first.
    until_named(&mut local.events, "volume_started:v2", 10).await;
    until_named(&mut link.events, "volume_started:v2", 10).await;
    for op in [Op::CloseSession { sid: "s1".into() }] {
        local.ops.send(op.clone()).await.unwrap();
        link.ops.send(op).await.unwrap();
    }
    until_exit(&mut local.events, "s1", 10).await;
    until_exit(&mut link.events, "s1", 10).await;
    let counts = |a: &Activity| {
        let (today, total) = a.counts();
        (today.volumes, today.pages, total.volumes, total.pages)
    };
    assert_eq!(counts(&in_process), counts(&hosted));
    assert_eq!(counts(&hosted), (2, 5, 2, 5));
    assert_eq!((in_process.sessions(), hosted.sessions()), (0, 0));
    local.shutdown().await;
}

async fn wait_said(events: &mut mpsc::Receiver<Event>, what: &str) {
    loop {
        let e = next_event(events, 10).await;
        if serde_json::to_value(&e).unwrap()["event"] == what {
            return;
        }
    }
}

/// The fake engine under a backlog with a limit every worker is past: one session is
/// carried from worker to worker, and each volume is read once, by one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_carried_over_reads_every_volume_once() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let spawner = serving(&FakePipeline::new(FakeConfig::default()), &results);
    let (mut options, exits) = options(dir.path());
    options.respawn_gap = Duration::from_millis(50);
    options.recycle = Some(Recycle {
        min_age: Duration::ZERO,
        held: Arc::new(|_| Some(GB)),
        ..Recycle::new(Arc::new(AtomicU64::new(1)), "ocr.worker_memory_mb")
    });
    let mut link = started(&spawner, options).await;
    link.ops.send(open("s1")).await.unwrap();
    // Two at a time, as the scheduler offers them.
    let volumes: Vec<_> = (0..7)
        .map(|i| write_volume(dir.path(), &format!("Vol {i}.cbz"), 2))
        .collect();
    let mut next = volumes.iter().enumerate();
    let mut said = Vec::new();
    let mut offered = 0;
    let mut done = 0;
    while done < volumes.len() {
        while offered - done < 2
            && let Some((i, path)) = next.next()
        {
            link.ops
                .send(volume_op("s1", &format!("v{i}"), path))
                .await
                .unwrap();
            offered += 1;
        }
        let e = next_event(&mut link.events, 10).await;
        done += usize::from(matches!(e, Event::VolumeDone { .. }));
        said.push(e);
    }
    link.ops.send(close("s1")).await.unwrap();
    said.extend(until_exit(&mut link.events, "s1", 10).await);
    let told = names(&said);
    for i in 0..volumes.len() {
        for what in ["volume_started", "volume_done"] {
            let what = format!("{what}:v{i}");
            assert_eq!(told.iter().filter(|t| **t == what).count(), 1, "{told:?}");
        }
        let sidecar = results.join(format!("s1/v{i}"));
        assert!(sidecar.join(bunko_proto::RESULT_FILE).exists(), "{i}");
    }
    assert_eq!(told.iter().filter(|t| *t == "exit").count(), 1, "{told:?}");
    assert_eq!(told.iter().filter(|t| *t == "fatal").count(), 0, "{told:?}");
    assert!(spawner.spawned() >= 3, "{}", spawner.spawned());
    assert!(exits.lock().iter().all(|e| *e == ExitInfo::code(0)));
    drop(link.ops);
    link.finished.await.unwrap();
}
