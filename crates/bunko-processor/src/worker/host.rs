//! The end of the OCR worker that a server, or `processor serve`, holds: a bridge that
//! looks to the scheduler like a processor that is always there, and runs the OCR in a
//! child process that starts when work arrives and exits when it has had none for a while.
//!
//! ```text
//!                ops closed (retire / stop) from any state ───────────────► ends
//! Down ──open_session|bench──► Starting ──hello──► Up ──idle──► Leaving ──exit──► Down
//!   ▲                             │ failed / ended / no hello / overflow   │ ended
//!   └ spawn_failed+exit for the buffered sessions, benchmarks ◄┘  crash ◄───┘
//! ```
//!
//! * **Down**: no child. An `open_session` or `bench` spawns one (at least
//!   [`RESPAWN_GAP`] after the last one ended, and never while a killed one has not
//!   exited: such a one that is still there [`EXIT_WAIT`] after its kill fails the
//!   starts that wait for it) and waits for it with the op; any other op
//!   names nothing open and is dropped. While paused, an `open_session` or `bench` is
//!   refused here as the child's hub would refuse it (`exit`; a benchmark's `fatal`
//!   first), and no child starts. A change of the pause is said here (`availability`),
//!   as the child's hub would, so the scheduler's view of it stays current while no
//!   child runs; so it is while one leaves.
//! * **Starting**: ops wait (at most [`BUFFER_MAX`]). On `hello` the child is told the
//!   pause, then the ops that waited. A child that says `failed`, ends, or says nothing
//!   within [`HELLO_WAIT`] is a start failure: each waiting `open_session` and `bench`
//!   gets `spawn_failed` + `exit{1}`, and the host is Down. No child saw the volumes, so
//!   the scheduler only backs the start off: it blames no volume and counts no strike.
//!   A child of another protocol or version is let go of before it is told anything.
//!   For a processor, one that can never start is said apart ([`Gone::Unstartable`]).
//! * **Up**: ops and events pass through (the activity is fed both, as the in-process
//!   hub feeds it). The host never waits on the child's input: what it has no room for
//!   waits here (up to [`PENDING_MAX_BYTES`]); a child that falls further behind, or
//!   whose input takes none of what its writer holds for [`INPUT_WAIT`] while more
//!   waits here, is wedged and killed (that clock is the writer's own: it runs only while
//!   the input is full and the host writes to it, never while the host waits on the
//!   scheduler). An op too big for a
//!   frame is never sent: it fails what it is for (`Host::refuse`). With no session
//!   and no benchmark open for [`IDLE_EXIT`] the child is told to `leave`. A session cancelled that says no `exit` within [`CANCEL_WAIT`]
//!   has a wedged runner: the child is killed (time the host spends waiting to pass an
//!   event on does not count, and the frames already read are taken in, and the input
//!   given what it has room for, before any wedge is decided; an exit or a broken input
//!   that has already come then makes it a crash, not a kill). That wait starts at the session's `ready`
//!   if its models were still loading (a runner sees its cancel only once they are
//!   loaded); one that says neither within [`LOAD_CANCEL_WAIT`] is wedged too.
//! * **Leaving**: ops wait; once the child is gone, a waiting `open_session` or `bench`
//!   starts the next (never two children at once).
//! * **Replaced** ([`Recycle`]): a child that never runs out of work never leaves for
//!   being idle, and an OCR process grows for as long as it reads. After a volume, a
//!   session or a benchmark ends, a child past its limits is moved out: it is told to
//!   close every session it has (each finishes the volumes it was given), it is given no
//!   new session, benchmark or volume, and once nothing is open in it it is told to
//!   leave; the next child takes over what waited. A session that was not over goes on
//!   there under its own id: its `exit` is not passed on, it is opened again with the
//!   volumes that were not read, so the scheduler sees one session that paused between
//!   two volumes (told [`ALIVE_EVERY`] that it is alive). While a benchmark is open
//!   nothing is moved: the check comes again when it ends. A child that has read all it
//!   had and does not close its sessions within `cancel_wait` (`load_cancel_wait` while
//!   one still loads) is wedged and killed; they go on in the next all the same.
//!   A session the next child does not start or load for is a failed start: it says
//!   `spawn_failed`, then gives its volumes back (`released`), then its `exit`. In that
//!   order: the scheduler hands a session that gave volumes back new ones, unless it
//!   knows that the session is ending. Volumes that had not reached the runner when its
//!   session was told to close come back at once (`released`) and wait for the next child.
//! * **What comes too late.** A session's `exit` settles its books: it names the volumes
//!   the runner had and did not finish (`unfinished`), and the scheduler takes everything
//!   else it still counts there back unrecorded, whenever it was sent. So an op for a
//!   session that has said its `exit`, and a volume for one whose runner has failed, is
//!   dropped here without an answer (`Host::comes_too_late`), in every state.
//! * **A pause** is told before the volumes it gives back, and its end before the work
//!   that comes with it.
//! * **Crash** (the child ends, is killed, or breaks the protocol while Up): the events
//!   it said before are passed on first, then, after the scratch the open sessions and
//!   benchmarks leave is removed (every claim directory but those whose `volume_done`
//!   was passed on: the server owns those), each open session ends by who answers for
//!   it:
//!   - a session that was ready when the child ended by itself (a crash, an OOM kill:
//!     its output ended or its input broke before the host had decided to kill it,
//!     whatever signal it reports and even if what was left of it had to be killed to
//!     be reaped), or the one the host killed it for (a cancel it never answered), gets
//!     `fatal` +
//!     `exit` (the exit status as the returncode, never 0): the scheduler treats it as a
//!     runner that died (the oldest volume it had blamed, a strike);
//!   - every other session gets `spawn_failed` + `exit{1}`: one that was not ready had
//!     read no volume, and one the host's kill was not about did nothing wrong. This
//!     server's scheduler blames no volume for it and counts no strike, and backs the
//!     row off if the session was not ready (as for a child that never started).
//!
//!   Every open benchmark gets `fatal` + `exit{1}`. The next demand starts a new child.
//! * **Retiring** (the op sender dropped): the child is told to `leave`, given
//!   `leave_wait` plus [`KILL_GRACE`], then killed. Nothing is synthesized: the
//!   scheduler already let go of the machine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bunko_control::{Activity, PauseState};
use bunko_proto::{Availability, Catalog, Event, HostInfo, Op, RowSpec, VolumeOp, valid_id};
use futures_util::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::wire::{
    FrameError, FromWorker, Hello, LibraryLink, MAX_FRAME_BYTES, ToWorker, WORKER_PROTOCOL,
    encode_frame, read_frame,
};

/// A child with no session and no benchmark for this long is told to leave.
pub const IDLE_EXIT: Duration = Duration::from_secs(60);
/// How long a child may take to say `hello` (loading a GPU runtime can be slow).
pub const HELLO_WAIT: Duration = Duration::from_secs(120);
/// How long a leaving child gives its sessions to wind down.
pub const LEAVE_WAIT: Duration = Duration::from_secs(10);
/// How long past its leave's wait a child has to exit before it is killed.
pub const KILL_GRACE: Duration = Duration::from_secs(2);
/// How long a cancelled session may take to say its `exit`, from its cancel or (one
/// whose models were still loading) from its `ready`.
pub const CANCEL_WAIT: Duration = Duration::from_secs(60);
/// How long a session cancelled while its models load may take to say `ready` or
/// `exit` before its worker counts as wedged. A runner sees its cancel only once its
/// models are loaded, and loads take turns, so a cancelled session may wait for others'
/// loads before its own ends. The scheduler gives a session that says nothing this long
/// ([`bunko_proto::SESSION_WEDGE_SECONDS`], a load included) before it calls it wedged,
/// so the worker is never killed for a load the scheduler would still wait for; and a
/// kill at this bound blames no session (none that was loading had read a volume).
pub const LOAD_CANCEL_WAIT: Duration = Duration::from_secs(bunko_proto::SESSION_WEDGE_SECONDS);
/// How long a child may take none of the frames waiting for its input before it counts
/// as wedged (its input is read by a task of its own, which never waits for OCR).
pub const INPUT_WAIT: Duration = Duration::from_secs(60);
/// The most bytes of frames that wait for a child's input beyond its pipe and the
/// writer's queue (`TO_CHILD` frames): a child that far behind is wedged.
pub const PENDING_MAX_BYTES: usize = 8 * 1024 * 1024;
/// How long after its kill a child that has not exited holds the next spawn back
/// before the starts that wait for it fail.
pub const EXIT_WAIT: Duration = Duration::from_secs(30);
/// How many sessions a child opens before it is replaced, whatever it holds: the limit
/// that is left where a process's memory cannot be read ([`super::memory`]).
pub const RECYCLE_SESSIONS: u32 = 250;
/// How long a child runs at least before its sessions' number replaces it: by volume a
/// short volume is a session for each engine, all over in seconds, and that many of them
/// leave little behind for what loading the models again costs.
pub const RECYCLE_SESSIONS_AGE: Duration = Duration::from_secs(60 * 60);
/// How long a child runs at least before what it holds replaces it: under a limit below
/// what the engines need just to run, a new child would be past it at once, and
/// replacing it at every volume would cost more than the reading.
pub const RECYCLE_MIN_AGE: Duration = Duration::from_secs(10 * 60);
/// How often a session that waits for the next child is said to be alive (the scheduler
/// takes one silent for [`bunko_proto::SESSION_WEDGE_SECONDS`] as wedged).
pub const ALIVE_EVERY: Duration = Duration::from_secs(60);
/// The least time between one child's end and the next spawn.
pub const RESPAWN_GAP: Duration = Duration::from_secs(2);
/// The most ops that wait for a child to start (or to finish leaving).
pub const BUFFER_MAX: usize = 256;
/// Ops queued towards the host.
const OPS_CAPACITY: usize = 64;
/// How long one half of an ended child (its output, its process) is waited for once the
/// other half ended, and how long a killed one is waited for.
const REAP_WAIT: Duration = Duration::from_secs(2);
/// Why a child told to leave was killed when its time was up.
const LEFT_LATE: &str = "it did not leave in time";
/// What a program that does not know its command line exits with (a build without the
/// worker's subcommand).
const USAGE_ERROR: i32 = 2;
/// Frames read ahead of the host.
const READ_AHEAD: usize = 16;
/// Frames queued for the task that writes a child's input.
const TO_CHILD: usize = 16;

/// How a child ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: Option<i32>,
    /// The signal that ended it (Unix).
    pub signal: Option<i32>,
}

impl ExitInfo {
    pub fn code(code: i32) -> ExitInfo {
        ExitInfo {
            code: Some(code),
            signal: None,
        }
    }

    pub fn signal(signal: i32) -> ExitInfo {
        ExitInfo {
            code: None,
            signal: Some(signal),
        }
    }

    /// The `exit` returncode of a session it took down: its code, or minus the signal;
    /// never 0 (the scheduler reads 0 as a clean end), so 1 for a child that exited 0.
    pub fn returncode(&self) -> i32 {
        self.code
            .filter(|c| *c != 0)
            .or(self.signal.map(|s| -s))
            .unwrap_or(1)
    }
}

impl std::fmt::Display for ExitInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.code, self.signal) {
            (Some(code), _) => write!(f, "exit status {code}"),
            (None, Some(signal)) => write!(f, "signal {signal}"),
            (None, None) => f.write_str("unknown exit status"),
        }
    }
}

/// A started child: its pipes and its end.
pub struct Spawned {
    /// Its standard input: frames to it.
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    /// Its standard output: frames from it.
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    pub pid: Option<u32>,
    /// Resolves once it has exited (and is reaped).
    pub exit: BoxFuture<'static, ExitInfo>,
    /// Kill it now (it may already be gone). Called at most once.
    pub kill: Box<dyn FnOnce() + Send>,
    /// The last warning or error it wrote to its standard error, if any (never a
    /// routine line): what a start failure says when the child said nothing itself.
    pub last_words: Box<dyn Fn() -> Option<String> + Send + Sync>,
}

/// Starts children (the binary runs `mokuro-bunko ocr-worker`; tests run one in-process,
/// see [`super::in_process`]).
pub trait Spawn: Send + Sync {
    fn spawn(&self) -> BoxFuture<'static, std::io::Result<Spawned>>;
}

/// Told every `hello` (the worker's pid, its catalog, its report).
pub type OnHello = Arc<dyn Fn(&Hello) + Send + Sync>;
/// Who ended a child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndedBy {
    /// It left when told to (idle, or its host retired) and exited 0.
    Leaving,
    /// It ended by itself: a crash, an OOM kill, an exit nobody asked for (also when
    /// what was left of it had to be killed to be reaped).
    Itself,
    /// The host decided to kill it, for this reason.
    Host(String),
}

/// How a child that was spawned ended: who ended it and how its process went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEnd {
    pub by: EndedBy,
    pub status: ExitInfo,
    /// Its process (None: its spawn reported none).
    pub pid: Option<u32>,
}

/// Told every end of a child that was spawned (one killed that lingers: once it has
/// exited, with its real status).
pub type OnExit = Arc<dyn Fn(&WorkerEnd) + Send + Sync>;

/// When a child is replaced by a new one for what it has grown to.
#[derive(Clone)]
pub struct Recycle {
    /// The most it may hold, in bytes (0: no limit). Read at each check, so a changed
    /// setting applies to the child that runs.
    pub memory_limit: Arc<AtomicU64>,
    /// The setting that limit comes from, as the log line names it.
    pub setting: &'static str,
    pub max_sessions: u32,
    /// The least age for `max_sessions` to count.
    pub sessions_age: Duration,
    /// The least age for the memory limit to count.
    pub min_age: Duration,
    /// What a process holds, in bytes ([`super::memory::held`]; tests bring their own).
    pub held: Arc<dyn Fn(u32) -> Option<u64> + Send + Sync>,
}

impl Recycle {
    /// The defaults, with the memory limit `setting` gives.
    pub fn new(memory_limit: Arc<AtomicU64>, setting: &'static str) -> Recycle {
        Recycle {
            memory_limit,
            setting,
            max_sessions: RECYCLE_SESSIONS,
            sessions_age: RECYCLE_SESSIONS_AGE,
            min_age: RECYCLE_MIN_AGE,
            held: Arc::new(super::memory::held),
        }
    }
}

/// Who runs the OCR worker, as its log lines name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whose {
    /// A library's own OCR ("this server's OCR worker").
    Server,
    /// `processor serve`.
    Processor,
}

impl std::fmt::Display for Whose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Whose::Server => "server",
            Whose::Processor => "processor",
        })
    }
}

/// What a processor's host needs besides: its children serve a library elsewhere.
#[derive(Clone)]
pub struct Library {
    /// The registration in force, once there is one: every child is told before its
    /// first op.
    pub link: watch::Receiver<Option<LibraryLink>>,
    /// Told why the connection to the library must end: the library refused the account
    /// for a download, or the child died with work in hand. In the second case the host
    /// has ended without a word of its sessions: to the library that is a processor that
    /// went away, which takes its volumes back and blames none of them.
    pub lost: mpsc::UnboundedSender<Gone>,
}

/// Why a processor's connection has to end ([`Library::lost`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gone {
    Lost(String),
    /// The program on disk is this version now (updated by hand under this process):
    /// where a child is started from the file, none of this version starts any more.
    /// This version too, when it is another build of it (it speaks another worker
    /// protocol).
    Replaced(String),
    /// No child can be started, and trying again changes nothing: the program is not
    /// there, or does not know the worker's command line.
    Unstartable(String),
    /// Said by whoever stood in for a child that would not start: one has.
    Started,
}

/// How the host runs.
#[derive(Clone)]
pub struct HostOptions {
    /// `<storage>/.processing`, as the children are told (their scratch is removed here
    /// after a crash).
    pub results_dir: PathBuf,
    /// The owner's pause the children obey.
    pub pause: Option<watch::Receiver<Option<PauseState>>>,
    /// Fed the ops and events the in-process hub would feed it.
    pub activity: Option<Arc<Activity>>,
    pub idle_exit: Duration,
    pub hello_wait: Duration,
    pub leave_wait: Duration,
    pub cancel_wait: Duration,
    pub load_cancel_wait: Duration,
    pub input_wait: Duration,
    pub respawn_gap: Duration,
    pub whose: Whose,
    /// A processor's: where its children's archives come from.
    pub library: Option<Library>,
    /// When a child that grew is replaced (None: only an idle one leaves).
    pub recycle: Option<Recycle>,
    pub on_hello: Option<OnHello>,
    pub on_exit: Option<OnExit>,
}

impl HostOptions {
    /// The defaults ([`IDLE_EXIT`], [`HELLO_WAIT`], ...), no pause, no activity.
    pub fn new(results_dir: PathBuf) -> HostOptions {
        HostOptions {
            results_dir,
            pause: None,
            activity: None,
            idle_exit: IDLE_EXIT,
            hello_wait: HELLO_WAIT,
            leave_wait: LEAVE_WAIT,
            cancel_wait: CANCEL_WAIT,
            load_cancel_wait: LOAD_CANCEL_WAIT,
            input_wait: INPUT_WAIT,
            respawn_gap: RESPAWN_GAP,
            whose: Whose::Server,
            library: None,
            recycle: None,
            on_hello: None,
            on_exit: None,
        }
    }
}

/// A running host: what [`start`] hands back.
pub struct HostLink {
    /// Ops in. Dropping it retires the host: its child leaves, and `finished` ends.
    pub ops: mpsc::Sender<Op>,
    /// Events out, bounded ([`crate::local::EVENTS_CAPACITY`]).
    pub events: mpsc::Receiver<Event>,
    /// The first child's `hello`: what this machine registers with.
    pub hello: Hello,
    /// Ends once the host retired and its child is gone.
    pub finished: tokio::task::JoinHandle<()>,
    /// Bumped when a later child's catalog or host differs from the first's.
    pub changed: watch::Receiver<u64>,
}

/// Start a host and its first child, and wait for that child's `hello`. A first child
/// that does not start is an `Err` (the caller retries later); so is `cancel` (the child
/// is killed before this returns).
pub async fn start(
    spawn: Arc<dyn Spawn>,
    options: HostOptions,
    cancel: CancellationToken,
) -> Result<HostLink, String> {
    let (events_tx, events) = mpsc::channel(crate::local::EVENTS_CAPACITY);
    let (ops, ops_rx) = mpsc::channel(OPS_CAPACITY);
    let (changed_tx, changed) = watch::channel(0u64);
    let (first_tx, first_rx) = oneshot::channel();
    let mut host = Host::new(spawn, options, events_tx, ops_rx, changed_tx);
    host.first = Some(first_tx);
    let finished = tokio::spawn(host.run());
    let outcome = tokio::select! {
        outcome = first_rx => outcome.unwrap_or_else(|_| Err("the OCR worker's host stopped".to_string())),
        _ = cancel.cancelled() => Err("cancelled".to_string()),
    };
    match outcome {
        Ok(hello) => Ok(HostLink {
            ops,
            events,
            hello,
            finished,
            changed,
        }),
        Err(error) => {
            // Retire it: a child still starting is killed and reaped.
            drop(ops);
            let _ = finished.await;
            Err(error)
        }
    }
}

// --- one child -----------------------------------------------------------------------------

// As the frames themselves (wire.rs): one at a time, on its way through.
#[allow(clippy::large_enum_variant)]
enum Incoming {
    Frame(FromWorker),
    /// It broke the protocol: it cannot be read any further.
    Violation(String),
}

struct Child {
    pid: Option<u32>,
    /// Lines to the task that writes its input (None: closed).
    to: Option<mpsc::Sender<Vec<u8>>>,
    /// Lines that task has no room for yet, oldest first, and their bytes.
    pending: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    /// Since when that task has held bytes the child's input took none of (None: it
    /// holds none): the clock of a child that does not read, kept by the task itself,
    /// so it runs only while the input is full and the host is writing to it.
    holding: Holding,
    /// Close the input once `pending` is handed over.
    closing: bool,
    /// Why writing its input failed (once).
    write_failed: Option<oneshot::Receiver<String>>,
    from: mpsc::Receiver<Incoming>,
    output_ended: bool,
    exit: oneshot::Receiver<ExitInfo>,
    exited: Option<(ExitInfo, Instant)>,
    kill: Option<Box<dyn FnOnce() + Send>>,
    killed_at: Option<Instant>,
    /// Why the host decided to kill it (None: it did not; a kill only to reap one that
    /// ended by itself is no decision).
    killed_for: Option<String>,
    /// It was told to leave.
    told_to_leave: bool,
    /// Killed and not exited when the host stopped waiting for it ([`Host::lingering`]
    /// waits for its exit): `exited` holds no status of its own.
    lingers: bool,
    last_words: Box<dyn Fn() -> Option<String> + Send + Sync>,
    spawned_at: Instant,
}

impl Child {
    async fn spawn(spawn: &Arc<dyn Spawn>) -> std::io::Result<Child> {
        let spawned = spawn.spawn().await?;
        let (to, to_rx) = mpsc::channel(TO_CHILD);
        let (failed_tx, failed) = oneshot::channel();
        let holding = Holding::default();
        tokio::spawn(write_frames(
            spawned.stdin,
            to_rx,
            failed_tx,
            holding.clone(),
        ));
        let (from_tx, from) = mpsc::channel(READ_AHEAD);
        tokio::spawn(read_frames(spawned.stdout, from_tx));
        let (exit_tx, exit) = oneshot::channel();
        let ended = spawned.exit;
        tokio::spawn(async move {
            let _ = exit_tx.send(ended.await);
        });
        Ok(Child {
            pid: spawned.pid,
            to: Some(to),
            pending: VecDeque::new(),
            pending_bytes: 0,
            holding,
            closing: false,
            write_failed: Some(failed),
            from,
            output_ended: false,
            exit,
            exited: None,
            kill: Some(spawned.kill),
            killed_at: None,
            killed_for: None,
            told_to_leave: false,
            lingers: false,
            last_words: spawned.last_words,
            spawned_at: Instant::now(),
        })
    }

    /// Queue a frame for its input. `Err`: it is too far behind to take more (the
    /// frame is dropped; the child is to be killed).
    fn send(&mut self, frame: &ToWorker) -> Result<(), String> {
        match encode_frame(frame) {
            Ok(line) => self.send_line(line),
            // Only an op can be that big, and ops are checked before (`Host::forward`).
            Err(e) => {
                tracing::error!("a frame for the OCR worker was dropped: {e}");
                Ok(())
            }
        }
    }

    fn send_line(&mut self, line: Vec<u8>) -> Result<(), String> {
        if self.to.is_none() || self.closing {
            return Ok(());
        }
        // What the writer has room for first: the child may have read it all since the
        // host last looked (a room wake not yet taken), and is not behind for that.
        self.flush();
        if self.to.is_none() {
            return Ok(());
        }
        if self.pending_bytes + line.len() > PENDING_MAX_BYTES {
            return Err(format!(
                "more than {} MiB of ops waited for it to read them",
                PENDING_MAX_BYTES / (1024 * 1024)
            ));
        }
        self.pending_bytes += line.len();
        self.pending.push_back(line);
        self.flush();
        Ok(())
    }

    /// Hand the writer what it has room for.
    fn flush(&mut self) {
        let Some(to) = &self.to else {
            self.pending.clear();
            self.pending_bytes = 0;
            return;
        };
        while let Some(line) = self.pending.pop_front() {
            let len = line.len();
            match to.try_send(line) {
                Ok(()) => {
                    self.pending_bytes -= len;
                }
                Err(mpsc::error::TrySendError::Full(line)) => {
                    self.pending.push_front(line);
                    break;
                }
                // The writer is gone (its failure, if any, is said on `write_failed`).
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.pending.clear();
                    self.pending_bytes = 0;
                    self.to = None;
                    return;
                }
            }
        }
        if self.pending.is_empty() && self.closing {
            self.to = None;
        }
    }

    /// Since when it has taken none of its input while lines wait for it here (None:
    /// none wait, or its writer is not stuck).
    fn unread_since(&self) -> Option<Instant> {
        if self.pending.is_empty() {
            return None;
        }
        *self.holding.lock()
    }

    /// When it counts as wedged for not reading its input, as things stand now (lines
    /// wait here but its writer holds none yet: looked at again `input_wait` from now).
    fn unread_deadline(&self, input_wait: Duration) -> Option<Instant> {
        if self.pending.is_empty() {
            return None;
        }
        Some(self.unread_since().unwrap_or_else(Instant::now) + input_wait)
    }

    /// Close its input once what waits for it is handed over.
    fn close(&mut self) {
        self.closing = true;
        self.flush();
    }

    fn kill(&mut self) {
        if let Some(kill) = self.kill.take() {
            kill();
            self.killed_at = Some(Instant::now());
        }
    }

    /// The host decided to kill it, for `why` (the first reason holds).
    fn kill_for(&mut self, why: &str) {
        self.killed_for.get_or_insert_with(|| why.to_string());
        self.kill();
    }

    /// Who ended it, as far as is known now.
    fn ended_by(&self) -> EndedBy {
        match &self.killed_for {
            Some(why) => EndedBy::Host(why.clone()),
            None if self.told_to_leave && self.status().code == Some(0) => EndedBy::Leaving,
            None => EndedBy::Itself,
        }
    }

    fn gone(&self) -> bool {
        self.output_ended && self.exited.is_some()
    }

    fn status(&self) -> ExitInfo {
        self.exited.map(|(e, _)| e).unwrap_or_default()
    }

    /// How it ended, as a log line says it.
    fn status_text(&self) -> String {
        if self.lingers {
            "it has not exited yet".to_string()
        } else {
            self.status().to_string()
        }
    }

    fn pid_text(&self) -> String {
        self.pid.map(|p| format!("pid {p}")).unwrap_or_default()
    }
}

/// Since when the task that writes a child's input has held bytes the input took none
/// of (None: it holds none).
type Holding = Arc<parking_lot::Mutex<Option<Instant>>>;

/// Write the lines to the child's input, saying in `holding` since when what it holds
/// has not moved; a write that fails is said on `failed`, and nothing more is written.
async fn write_frames(
    mut stdin: Box<dyn AsyncWrite + Send + Unpin>,
    mut lines: mpsc::Receiver<Vec<u8>>,
    failed: oneshot::Sender<String>,
    holding: Holding,
) {
    while let Some(line) = lines.recv().await {
        *holding.lock() = Some(Instant::now());
        let mut rest = &line[..];
        let mut error = None;
        while !rest.is_empty() {
            match stdin.write(rest).await {
                Ok(0) => {
                    error = Some(std::io::Error::from(std::io::ErrorKind::WriteZero));
                    break;
                }
                Ok(n) => {
                    rest = &rest[n..];
                    *holding.lock() = Some(Instant::now());
                }
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }
        if error.is_none() {
            error = stdin.flush().await.err();
        }
        *holding.lock() = None;
        if let Some(e) = error {
            let _ = failed.send(e.to_string());
            return;
        }
    }
    let _ = stdin.shutdown().await;
}

/// `to` (the writer of a child's input, while something waits for it) has room.
async fn room_sender(to: Option<&mpsc::Sender<Vec<u8>>>) {
    match to {
        Some(to) => {
            let _ = to.reserve().await;
        }
        None => std::future::pending().await,
    }
}

/// Why the writer failed (None: it ended without failing).
async fn failed_opt(failed: Option<&mut oneshot::Receiver<String>>) -> Option<String> {
    match failed {
        Some(failed) => failed.await.ok(),
        None => std::future::pending().await,
    }
}

async fn read_frames(stdout: Box<dyn AsyncRead + Send + Unpin>, to: mpsc::Sender<Incoming>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let incoming = match read_frame::<_, FromWorker>(&mut reader, MAX_FRAME_BYTES).await {
            Ok(Some(frame)) => Incoming::Frame(frame),
            Ok(None) => return,
            Err(FrameError::NotFrame(line)) => {
                tracing::warn!("OCR worker: {line}");
                continue;
            }
            Err(FrameError::Truncated) => {
                tracing::warn!("the OCR worker's output ended inside a line; dropped it");
                return;
            }
            Err(e) => Incoming::Violation(format!("its output could not be read: {e}")),
        };
        let violation = matches!(incoming, Incoming::Violation(_));
        if to.send(incoming).await.is_err() || violation {
            return;
        }
    }
}

// --- the host ------------------------------------------------------------------------------

enum Phase {
    Down,
    Starting {
        /// None until `spawn_at` (the gap after the last child).
        child: Option<Child>,
        buffer: Vec<Op>,
        spawn_at: Instant,
        hello_by: Option<Instant>,
    },
    Up {
        child: Child,
        /// Nothing open since then.
        idle_since: Option<Instant>,
    },
    Leaving {
        child: Child,
        buffer: Vec<Op>,
        kill_at: Instant,
        /// It leaves to be replaced, not for being idle.
        replaced: bool,
    },
}

/// What a session was given that it has not finished: what the next child needs to go on
/// with it.
struct Given {
    generation: RowSpec,
    /// Its volumes with no terminal event yet, in order.
    volumes: Vec<VolumeOp>,
    /// The scheduler ended it (a close or a cancel was passed on): its `exit` is its own.
    ending: bool,
    /// Its runner said why it cannot go on (`fatal`, `spawn_failed`): only its `exit` is
    /// to come, and no child goes on with it.
    failed: bool,
}

impl Given {
    fn claims(&self) -> Vec<String> {
        self.volumes.iter().map(|v| v.claim.clone()).collect()
    }
}

/// The child in Up is being replaced: its sessions finish what they have.
struct Moving {
    /// What the next child takes over: new sessions and benchmarks, and the sessions that
    /// go on, each opened again before its volumes.
    held: Vec<Op>,
    /// When the sessions that wait are next said to be alive.
    alive_at: Instant,
    /// Nothing is left to read in it: when it is killed if its sessions have not ended
    /// by then (None: it still has a volume or a benchmark).
    close_by: Option<Instant>,
}

enum Wake {
    Op(Op),
    OpsClosed,
    Pause,
    PauseGone,
    Frame(FromWorker),
    Violation(String),
    OutputEnded,
    Exited(ExitInfo),
    /// The killed child that lingered has exited.
    LingeringExited(ExitInfo),
    /// The writer of the child's input has room for what waits.
    Room,
    /// Writing the child's input failed (None: the writer just ended).
    WriteFailed(Option<String>),
    Timer,
}

struct Lingering {
    exit: oneshot::Receiver<ExitInfo>,
    /// Who ended it (its status is told with it once it has exited).
    by: EndedBy,
    pid: Option<u32>,
    /// When the starts that wait for it fail.
    give_up_at: Instant,
}

/// How a child's end came about: what ended it, never how its process went.
enum Ending {
    /// It ended by itself: it exited, its output ended or its input broke before the
    /// host decided anything (a process still there then is killed only to be reaped).
    ByItself,
    /// The host decided to kill it (a wedge, a protocol break, a leave that took too
    /// long), for the session or benchmark named, if any.
    Killed(Option<String>),
}

struct Host {
    spawn: Arc<dyn Spawn>,
    options: HostOptions,
    events: mpsc::Sender<Event>,
    ops: mpsc::Receiver<Op>,
    changed: watch::Sender<u64>,
    /// [`start`] waits for the first child's hello (or why there is none).
    first: Option<oneshot::Sender<Result<Hello, String>>>,
    registered: Option<(Catalog, HostInfo)>,
    /// The benchmark modes the child in Up said it runs (its hello's `bench_modes`): a
    /// child that replaced an earlier one may run fewer than the machine registered with.
    child_bench_modes: Vec<String>,
    /// The pause the child in Up was last told (what its hub obeys).
    told_pause: Option<PauseState>,
    /// The child in Up was told its library (a processor's).
    told_library: bool,
    /// The `availability` last said (None: none, or not paused).
    said: Option<Availability>,
    open_sids: HashSet<String>,
    open_bids: HashSet<String>,
    /// Open sessions that said `ready` and benchmarks that said `bench_ready`.
    ready: HashSet<String>,
    /// Cancelled sessions and benchmarks not yet ended, and when their runner counts
    /// as wedged.
    wedged_by: HashMap<String, Instant>,
    /// Per open session, what the child in Up was given of it.
    given: HashMap<String, Given>,
    /// Sessions carried over from a child that was replaced, until they are `ready` in
    /// the next one. The scheduler knows them as ready: one that ends before that is said
    /// to have failed to start again ([`Self::not_started`]), and its volumes go back
    /// ([`Self::give_back`]), or one that nobody read is blamed.
    carried: HashSet<String>,
    /// Sessions the child in Up opened.
    opened: u32,
    /// A volume, a session or a benchmark ended since the child's size was last looked at.
    something_ended: bool,
    moving: Option<Moving>,
    last_exit: Option<Instant>,
    /// A killed child that had not exited when the host stopped waiting for it: no
    /// other is spawned until it has (two on one GPU could run out of its memory).
    lingering: Option<Lingering>,
    phase: Phase,
    ended: bool,
}

async fn recv_opt<T>(rx: Option<&mut mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn exit_opt(exit: Option<&mut oneshot::Receiver<ExitInfo>>) -> ExitInfo {
    match exit {
        Some(exit) => exit.await.unwrap_or_default(),
        None => std::future::pending().await,
    }
}

async fn changed_opt(pause: Option<&mut watch::Receiver<Option<PauseState>>>) -> bool {
    match pause {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

async fn sleep_opt(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl Host {
    /// About to start its first child.
    fn new(
        spawn: Arc<dyn Spawn>,
        options: HostOptions,
        events: mpsc::Sender<Event>,
        ops: mpsc::Receiver<Op>,
        changed: watch::Sender<u64>,
    ) -> Host {
        Host {
            spawn,
            options,
            events,
            ops,
            changed,
            first: None,
            registered: None,
            child_bench_modes: Vec::new(),
            told_pause: None,
            told_library: false,
            said: None,
            open_sids: HashSet::new(),
            open_bids: HashSet::new(),
            ready: HashSet::new(),
            wedged_by: HashMap::new(),
            given: HashMap::new(),
            carried: HashSet::new(),
            opened: 0,
            something_ended: false,
            moving: None,
            last_exit: None,
            lingering: None,
            phase: Phase::Starting {
                child: None,
                buffer: Vec::new(),
                spawn_at: Instant::now(),
                hello_by: None,
            },
            ended: false,
        }
    }

    async fn run(mut self) {
        while !self.ended {
            let wake = self.next().await;
            self.on_wake(wake).await;
            if !self.ended {
                self.check_size().await;
            }
        }
        // A killed child still exiting: its end is still told, when it comes.
        if let (Some(l), Some(on_exit)) = (self.lingering.take(), self.options.on_exit.clone()) {
            tokio::spawn(async move {
                if let Ok(status) = l.exit.await {
                    on_exit(&WorkerEnd {
                        by: l.by,
                        status,
                        pid: l.pid,
                    });
                }
            });
        }
    }

    async fn next(&mut self) -> Wake {
        let deadline = self.deadline();
        let Host {
            ops,
            options,
            phase,
            lingering,
            ..
        } = self;
        let child = match phase {
            Phase::Starting {
                child: Some(child), ..
            }
            | Phase::Up { child, .. }
            | Phase::Leaving { child, .. } => Some(child),
            _ => None,
        };
        let (from, exit, failed, room) = match child {
            Some(c) => {
                let Child {
                    from,
                    exit,
                    write_failed,
                    output_ended,
                    exited,
                    to,
                    pending,
                    ..
                } = c;
                (
                    (!*output_ended).then_some(from),
                    exited.is_none().then_some(exit),
                    write_failed.as_mut(),
                    to.as_ref().filter(|_| !pending.is_empty()),
                )
            }
            None => (None, None, None, None),
        };
        tokio::select! {
            _ = room_sender(room) => Wake::Room,
            failed = failed_opt(failed) => Wake::WriteFailed(failed),
            incoming = recv_opt(from) => match incoming {
                Some(Incoming::Frame(frame)) => Wake::Frame(frame),
                Some(Incoming::Violation(why)) => Wake::Violation(why),
                None => Wake::OutputEnded,
            },
            exit = exit_opt(exit) => Wake::Exited(exit),
            exit = exit_opt(lingering.as_mut().map(|l| &mut l.exit)) => Wake::LingeringExited(exit),
            op = ops.recv() => match op {
                Some(op) => Wake::Op(op),
                None => Wake::OpsClosed,
            },
            changed = changed_opt(options.pause.as_mut()) => {
                if changed { Wake::Pause } else { Wake::PauseGone }
            },
            _ = sleep_opt(deadline) => Wake::Timer,
        }
    }

    /// The next time something is due.
    fn deadline(&self) -> Option<Instant> {
        match &self.phase {
            Phase::Down => None,
            Phase::Starting {
                child: None,
                spawn_at,
                ..
            } => Some(match &self.lingering {
                // Its exit is a wake of its own.
                Some(l) => l.give_up_at,
                None => *spawn_at,
            }),
            Phase::Starting { hello_by, .. } => *hello_by,
            Phase::Up { idle_since, child } => {
                let idle = idle_since.map(|t| t + self.options.idle_exit);
                let wedged = self.wedged_by.values().min().copied();
                let stuck = child.unread_deadline(self.options.input_wait);
                let alive = self
                    .moving
                    .as_ref()
                    .filter(|m| m.held.iter().any(|op| matches!(op, Op::OpenSession { .. })))
                    .map(|m| m.alive_at);
                let close = self.moving.as_ref().and_then(|m| m.close_by);
                idle.into_iter()
                    .chain(wedged)
                    .chain(stuck)
                    .chain(alive)
                    .chain(close)
                    .min()
            }
            Phase::Leaving { kill_at, .. } => Some(*kill_at),
        }
    }

    async fn on_wake(&mut self, wake: Wake) {
        let whose = self.options.whose;
        match wake {
            Wake::Op(op) => {
                // A pause lifted before the op was sent is lifted for it: the scheduler
                // heard of it first, and sends work a paused child would refuse.
                if self.pause_changed() {
                    self.on_pause().await;
                }
                self.on_op(op).await
            }
            Wake::OpsClosed => self.retire().await,
            Wake::Pause => self.on_pause().await,
            Wake::PauseGone => self.options.pause = None,
            Wake::Frame(frame) => self.on_frame(frame).await,
            Wake::Violation(why) => self.on_child_end(Some(why), Ending::Killed(None)).await,
            Wake::OutputEnded => {
                if let Some(child) = self.child_mut() {
                    child.output_ended = true;
                }
                self.on_child_end(None, Ending::ByItself).await;
            }
            Wake::Exited(exit) => {
                if let Some(child) = self.child_mut() {
                    child.exited = Some((exit, Instant::now()));
                }
                self.on_child_end(None, Ending::ByItself).await;
            }
            Wake::LingeringExited(exit) => {
                let now = Instant::now();
                if let Some(l) = self.lingering.take() {
                    tracing::info!(
                        "the last OCR worker of this {whose} ({}) has exited ({exit}) since it was killed",
                        l.pid.map(|p| format!("pid {p}")).unwrap_or_default()
                    );
                    // Its end is told now that it is known (`child_gone` did not).
                    if let Some(on_exit) = &self.options.on_exit {
                        on_exit(&WorkerEnd {
                            by: l.by,
                            status: exit,
                            pid: l.pid,
                        });
                    }
                }
                self.last_exit = Some(now);
                if let Phase::Starting {
                    child: None,
                    spawn_at,
                    ..
                } = &mut self.phase
                {
                    *spawn_at = (*spawn_at).max(now + self.options.respawn_gap);
                }
            }
            Wake::Room => {
                if let Some(child) = self.child_mut() {
                    child.flush();
                }
            }
            Wake::WriteFailed(failed) => {
                let Some(child) = self.child_mut() else {
                    return;
                };
                child.write_failed = None;
                if let Some(e) = failed {
                    tracing::warn!("could not write to this {whose}'s OCR worker: {e}");
                    // It ended by itself: one that does not exit is killed to be reaped.
                    let why = Some(format!("its input could not be written ({e})"));
                    self.on_child_end(why, Ending::ByItself).await;
                }
            }
            Wake::Timer => self.on_timer().await,
        }
    }

    fn phase_name(&self) -> &'static str {
        match &self.phase {
            Phase::Down => "down",
            Phase::Starting { .. } => "starting",
            Phase::Up { .. } => "up",
            Phase::Leaving { .. } => "leaving",
        }
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        match &mut self.phase {
            Phase::Starting {
                child: Some(child), ..
            }
            | Phase::Up { child, .. }
            | Phase::Leaving { child, .. } => Some(child),
            _ => None,
        }
    }

    fn pause_now(&self) -> Option<PauseState> {
        self.options
            .pause
            .as_ref()
            .and_then(|rx| rx.borrow().clone())
    }

    /// The pause changed and [`Self::on_pause`] has not seen it.
    fn pause_changed(&self) -> bool {
        self.options
            .pause
            .as_ref()
            .is_some_and(|rx| rx.has_changed().unwrap_or(false))
    }

    // --- ops ---------------------------------------------------------------------------

    async fn on_op(&mut self, op: Op) {
        let whose = self.options.whose;
        if self.comes_too_late(&op) {
            tracing::debug!("dropped {op:?}: its session has ended");
            return;
        }
        match &mut self.phase {
            Phase::Down => {
                if !matches!(op, Op::OpenSession { .. } | Op::Bench(_)) {
                    tracing::debug!("this {whose}'s OCR worker is not running; dropped {op:?}");
                    return;
                }
                // Paused: refused here as the child's hub would refuse it, rather than
                // start a child (a GPU runtime's load) only for that.
                if self.pause_now().is_some() {
                    self.refuse_paused(op).await;
                    return;
                }
                let now = Instant::now();
                let spawn_at = self
                    .last_exit
                    .map_or(now, |t| (t + self.options.respawn_gap).max(now));
                self.phase = Phase::Starting {
                    child: None,
                    buffer: vec![op],
                    spawn_at,
                    hello_by: None,
                };
                if spawn_at <= now && self.lingering.is_none() {
                    self.spawn_child().await;
                }
            }
            Phase::Starting { buffer, .. } | Phase::Leaving { buffer, .. } => {
                let settled = queue_behind(buffer, op);
                if buffer.len() <= BUFFER_MAX {
                    for event in settled {
                        self.say(event).await;
                    }
                } else {
                    let error =
                        format!("more than {BUFFER_MAX} ops waited for this {whose}'s OCR worker");
                    match std::mem::replace(&mut self.phase, Phase::Down) {
                        Phase::Starting {
                            mut child, buffer, ..
                        } => {
                            if let Some(child) = child.as_mut() {
                                child.kill_for(&error);
                            }
                            self.start_failed(child, buffer, error).await
                        }
                        Phase::Leaving {
                            mut child, buffer, ..
                        } => {
                            child.kill_for(&error);
                            self.reap(&mut child, Instant::now(), None, true).await;
                            self.child_gone(&child);
                            self.start_failed(None, buffer, error).await
                        }
                        other => self.phase = other,
                    }
                }
            }
            Phase::Up { .. } => {
                if self.moving.is_some() {
                    self.hold_or_forward(op).await;
                } else {
                    self.forward(op).await;
                }
            }
        }
    }

    /// Is `op` for a session this host has let go of (its `exit` was said), or work for
    /// one whose runner failed (its `exit` is to come)? The two crossed. That is the one
    /// rule for all that comes too late: it is not queued, not handed to a child and not
    /// answered. The `exit` settles it: whatever that does not name as its runner's goes
    /// back unrecorded, whenever it was sent ([`Event::Exit`]).
    fn comes_too_late(&self, op: &Op) -> bool {
        let (sid, work) = match op {
            Op::Volume(v) => (&v.sid, true),
            Op::CloseSession { sid } | Op::Cancel { sid: Some(sid), .. } => (sid, false),
            _ => return false,
        };
        if let Some(given) = self.given.get(sid) {
            return work && given.failed;
        }
        let waits = match &self.phase {
            Phase::Starting { buffer, .. } | Phase::Leaving { buffer, .. } => opens(buffer, sid),
            Phase::Up { .. } => self.moving.as_ref().is_some_and(|m| opens(&m.held, sid)),
            Phase::Down => false,
        };
        !waits
    }

    /// An op while the child in Up is being replaced: what starts something new, or goes
    /// on with a session that is moving, waits for the next child; what is about work the
    /// child still has goes to it.
    async fn hold_or_forward(&mut self, op: Op) {
        let whose = self.options.whose;
        let Some(moving) = &mut self.moving else {
            return;
        };
        // In the child, and to go on in the next one.
        let moves = |sid: &String| self.given.get(sid).is_some_and(|g| !g.ending);
        let waits = match &op {
            Op::OpenSession { .. } | Op::Bench(_) => true,
            Op::Volume(v) => moves(&v.sid) || opens(&moving.held, &v.sid),
            // A close comes after the volumes the session still waits for.
            Op::CloseSession { sid } => {
                opens(&moving.held, sid) || (moves(sid) && has_volumes(&moving.held, sid))
            }
            Op::Cancel { sid, bid, .. } => {
                sid.as_ref().is_some_and(|sid| opens(&moving.held, sid))
                    || bid.as_ref().is_some_and(|bid| benches(&moving.held, bid))
            }
            Op::Heartbeat => false,
        };
        if !waits {
            self.forward(op).await;
            return;
        }
        let settled = queue_behind(&mut moving.held, op);
        if moving.held.len() > BUFFER_MAX {
            let why = format!("more than {BUFFER_MAX} ops waited for it to be replaced");
            tracing::error!("{why}: killing this {whose}'s OCR worker");
            self.on_child_end(Some(why), Ending::Killed(None)).await;
            return;
        }
        for event in settled {
            self.say(event).await;
        }
    }

    /// Hand an op to the child in Up, and keep the books the crash handling needs.
    /// False: the child is gone (killed: it is too far behind its input).
    async fn forward(&mut self, op: Op) -> bool {
        let whose = self.options.whose;
        // A benchmark in a mode this child does not run would be read as the full
        // search (an older child ignores the mode): it fails instead, as the library
        // expects of a benchmark that could not start.
        if let Op::Bench(b) = &op
            && let Some(mode) = &b.mode
            && !self.child_bench_modes.contains(mode)
        {
            self.refuse(
                op,
                format!("this {whose}'s OCR worker does not run that benchmark (it was replaced by another build; restart the {whose})"),
            )
            .await;
            return true;
        }
        if !self.tell_library().await {
            return false;
        }
        let line = match encode_frame(&ToWorker::Op(op.clone())) {
            Ok(line) => line,
            Err(e) => {
                self.refuse(
                    op,
                    format!("its op could not be sent to this {whose}'s OCR worker: {e}"),
                )
                .await;
                return true;
            }
        };
        let now = Instant::now();
        match &op {
            Op::OpenSession { sid, generation } => {
                self.opened = self.opened.saturating_add(1);
                if self.open_sids.insert(sid.clone()) {
                    self.given.insert(
                        sid.clone(),
                        Given {
                            generation: generation.clone(),
                            volumes: Vec::new(),
                            ending: false,
                            failed: false,
                        },
                    );
                }
            }
            Op::Volume(v) => {
                if let Some(given) = self.given.get_mut(&v.sid)
                    && !given.volumes.iter().any(|had| had.claim == v.claim)
                {
                    given.volumes.push(v.clone());
                }
            }
            Op::CloseSession { sid } => {
                if let Some(given) = self.given.get_mut(sid) {
                    given.ending = true;
                }
            }
            Op::Bench(b) => {
                self.open_bids.insert(b.bid.clone());
            }
            Op::Cancel { sid, bid, .. } => {
                if let Some(given) = sid.as_ref().and_then(|sid| self.given.get_mut(sid)) {
                    given.ending = true;
                }
                for id in [sid, bid].into_iter().flatten() {
                    if self.open_sids.contains(id) || self.open_bids.contains(id) {
                        // Still loading: its wait starts at its ready (`say`).
                        let wait = if self.ready.contains(id) {
                            self.options.cancel_wait
                        } else {
                            self.options.load_cancel_wait
                        };
                        self.wedged_by.entry(id.clone()).or_insert(now + wait);
                    }
                }
            }
            Op::Heartbeat => {}
        }
        if let Some(a) = &self.options.activity
            && hub_takes(&op, self.told_pause.is_some())
        {
            a.op(&op);
        }
        let opens = matches!(op, Op::OpenSession { .. } | Op::Bench(_));
        let Phase::Up { child, idle_since } = &mut self.phase else {
            return true;
        };
        if opens {
            *idle_since = None;
        }
        if let Err(why) = child.send_line(line) {
            tracing::error!("{why}: killing this {whose}'s OCR worker");
            self.on_child_end(Some(why), Ending::Killed(None)).await;
            return false;
        }
        true
    }

    /// Tell the child in Up its library, once there is one to tell (a processor's child
    /// may be up before the registration). False: the child is gone.
    async fn tell_library(&mut self) -> bool {
        if self.told_library {
            return true;
        }
        let Some(link) = self
            .options
            .library
            .as_ref()
            .and_then(|l| l.link.borrow().clone())
        else {
            return true;
        };
        let Phase::Up { child, .. } = &mut self.phase else {
            return true;
        };
        self.told_library = true;
        match child.send(&ToWorker::Library(Box::new(link))) {
            Ok(()) => true,
            Err(why) => {
                self.on_child_end(Some(why), Ending::Killed(None)).await;
                false
            }
        }
    }

    /// An op that cannot reach the child (too big for a frame) fails what it is for, as
    /// the child would have failed it, and nothing else: the child runs on.
    async fn refuse(&mut self, op: Op, error: String) {
        tracing::error!("{error}");
        match op {
            Op::Volume(v) => {
                self.say(Event::VolumeFailed {
                    sid: v.sid,
                    id: v.claim,
                    error,
                })
                .await;
            }
            // Its runner never started: the row backs off.
            Op::OpenSession { sid, .. } => {
                self.not_started(&sid, error).await;
                self.say(ended(sid, Some(1), Vec::new())).await;
            }
            Op::Bench(b) => {
                self.say(Event::Fatal {
                    sid: b.bid.clone(),
                    error,
                })
                .await;
                self.say(ended(b.bid, Some(1), Vec::new())).await;
            }
            Op::Cancel { .. } | Op::CloseSession { .. } | Op::Heartbeat => {}
        }
    }

    /// An `open_session` or `bench` while paused with no child: what the hub says.
    async fn refuse_paused(&mut self, op: Op) {
        // Before the first `exit`: what ends in a pause is nobody's failure.
        self.announce().await;
        match op {
            Op::OpenSession { sid, .. } => {
                tracing::info!("session {sid}: paused, not opening it");
                self.say(ended(sid, None, Vec::new())).await;
            }
            Op::Bench(b) => {
                tracing::info!("benchmark {}: paused, not running it", b.bid);
                self.say(Event::Fatal {
                    sid: b.bid.clone(),
                    error: crate::session::PAUSED.to_string(),
                })
                .await;
                self.say(ended(b.bid, None, Vec::new())).await;
            }
            _ => {}
        }
    }

    // --- the pause -----------------------------------------------------------------------

    async fn on_pause(&mut self) {
        let whose = self.options.whose;
        let state = match self.options.pause.as_mut() {
            Some(rx) => rx.borrow_and_update().clone(),
            None => return,
        };
        if let Phase::Up { child, .. } = &mut self.phase {
            let sent = child.send(&ToWorker::Pause(state.clone()));
            self.told_pause = state;
            if let Err(why) = sent {
                tracing::error!("{why}: killing this {whose}'s OCR worker");
                self.on_child_end(Some(why), Ending::Killed(None)).await;
            }
        } else if matches!(self.phase, Phase::Down | Phase::Leaving { .. }) {
            // A leaving child is told nothing more: the change is said here at once.
            self.announce().await;
        }
        // Starting: told at the hello.
    }

    /// Say the pause in force, unless it was the last thing said of it (as the hub's
    /// `announce` does): the scheduler gives no lanes to a machine it thinks is paused.
    async fn announce(&mut self) {
        let now = self.pause_now().map(|s| s.availability());
        if self.said == now {
            return;
        }
        self.say(Event::Availability(now.unwrap_or_default())).await;
    }

    // --- frames ----------------------------------------------------------------------------

    async fn on_frame(&mut self, frame: FromWorker) {
        let phase = self.phase_name();
        match (phase, frame) {
            ("starting", FromWorker::Hello(hello)) => self.on_hello(*hello).await,
            ("starting", FromWorker::Failed { error }) => {
                if let Phase::Starting { child, buffer, .. } =
                    std::mem::replace(&mut self.phase, Phase::Down)
                {
                    self.start_failed(child, buffer, error).await;
                }
            }
            ("starting", FromWorker::Event(_)) => {
                let why = Some("it spoke before its hello".into());
                self.on_child_end(why, Ending::Killed(None)).await;
            }
            ("up" | "leaving", FromWorker::Event(event)) => {
                self.pass_on(event).await;
            }
            ("up" | "leaving", FromWorker::Lost { reason }) => self.lost(Gone::Lost(reason)),
            ("up", FromWorker::Hello(_)) => {
                let why = Some("it said hello twice".into());
                self.on_child_end(why, Ending::Killed(None)).await;
            }
            ("up", FromWorker::Failed { error }) => {
                let why = Some(format!(
                    "it said it could not start after its hello ({error})"
                ));
                self.on_child_end(why, Ending::Killed(None)).await;
            }
            _ => {}
        }
    }

    async fn on_hello(&mut self, hello: Hello) {
        let whose = self.options.whose;
        let Phase::Starting {
            child: Some(child),
            buffer,
            ..
        } = std::mem::replace(&mut self.phase, Phase::Down)
        else {
            return;
        };
        let refused = if hello.protocol != WORKER_PROTOCOL {
            Some(format!(
                "it speaks worker protocol {} and this {whose} {WORKER_PROTOCOL} (restart the {whose})",
                hello.protocol
            ))
        } else if hello.version != super::VERSION {
            Some(format!(
                "it is version {} and this {whose} {} (restart the {whose})",
                hello.version,
                super::VERSION
            ))
        } else {
            None
        };
        if let Some(error) = refused {
            self.lost(Gone::Replaced(hello.version.clone()));
            let mut child = child;
            child.kill_for(&error);
            self.start_failed(Some(child), buffer, error).await;
            return;
        }
        let machine = (hello.catalog.clone(), hello.host.clone());
        self.child_bench_modes = hello.host.bench_modes.clone();
        match &self.registered {
            None => self.registered = Some(machine),
            Some(registered) if *registered != machine => {
                tracing::warn!(
                    "this {whose}'s OCR worker offers other engines or devices than when its OCR started"
                );
                self.changed.send_modify(|n| *n += 1);
            }
            Some(_) => {}
        }
        tracing::info!(
            "This {whose}'s OCR worker started ({}, {:.1} s)",
            child.pid_text(),
            child.spawned_at.elapsed().as_secs_f64()
        );
        if let Some(on_hello) = &self.options.on_hello {
            on_hello(&hello);
        }
        let pause = self.pause_now();
        let mut child = child;
        // Its input has room for the first frame.
        let _ = child.send(&ToWorker::Pause(pause.clone()));
        self.told_pause = pause;
        self.told_library = false;
        self.opened = 0;
        self.something_ended = false;
        self.phase = Phase::Up {
            child,
            idle_since: None,
        };
        let mut ops = buffer.into_iter();
        while let Some(op) = ops.next() {
            if !self.forward(op).await {
                // Killed: what is left waits for the next child.
                for op in ops.by_ref() {
                    Box::pin(self.on_op(op)).await;
                }
            }
        }
        self.check_idle();
        if let Some(first) = self.first.take() {
            let _ = first.send(Ok(hello));
        }
    }

    /// An event of the child: said, unless it is the end of a session that goes on in the
    /// next one.
    async fn pass_on(&mut self, event: Event) {
        match event {
            Event::Exit {
                sid,
                returncode: Some(0),
                ..
            } if self.moving.is_some()
                && self
                    .given
                    .get(&sid)
                    .is_some_and(|given| !given.ending && !given.failed) =>
            {
                self.carry_over(sid);
            }
            Event::Exit { ref sid, .. } => {
                let sid = sid.clone();
                if self.given.get(&sid).is_some_and(|given| !given.ending) {
                    self.give_back(&sid, Vec::new()).await;
                }
                self.say(event).await;
            }
            // Its sessions were told to close: what they gave back never reached a runner.
            // It waits for the next child, but for a session that does not go on there
            // (and while paused all of it goes back to the scheduler).
            Event::Released { claims } if self.moving.is_some() && self.told_pause.is_none() => {
                let claims = self.wait_for_the_next(claims);
                if !claims.is_empty() {
                    self.say(Event::Released { claims }).await;
                }
            }
            Event::Fatal { sid, error } | Event::SpawnFailed { sid, error, .. }
                if self.carried.contains(&sid) =>
            {
                self.not_started(&sid, error).await;
            }
            _ => self.say(event).await,
        }
    }

    /// The claims a session's runner had when its child went, and did not finish (none, if
    /// it had failed before: what was sent to it since was read by nobody).
    fn had(&self, sid: &str) -> Vec<String> {
        match self.given.get(sid) {
            Some(given) if !given.failed => given.claims(),
            _ => Vec::new(),
        }
    }

    /// Say that a session's runner did not start: no volume of it was read. The scheduler
    /// hands it no more, and counts one carried over (which it knows as ready) as a
    /// start that failed too.
    async fn not_started(&mut self, sid: &str, error: String) {
        self.say(Event::SpawnFailed {
            sid: sid.to_string(),
            error,
            reopening: self.carried.contains(sid),
        })
        .await;
    }

    /// Before the `exit` of a session the scheduler did not end, and after the scheduler
    /// heard why (or it would hand the same volumes out to it again): the volumes nobody
    /// read go back. Those are the ones that wait for the next child, and of a session
    /// carried over that did not get ready again all it has (`waiting`: those no child
    /// was given).
    async fn give_back(&mut self, sid: &str, waiting: Vec<String>) {
        let mut claims = Vec::new();
        if self.carried.remove(sid) {
            claims = waiting;
            if let Some(given) = self.given.get(sid) {
                claims.extend(given.claims());
            }
        }
        if let Some(moving) = &mut self.moving {
            moving.held.retain(|op| match op {
                Op::Volume(v) if v.sid == sid => {
                    claims.push(v.claim.clone());
                    false
                }
                _ => true,
            });
        }
        if !claims.is_empty() {
            self.say(Event::Released { claims }).await;
        }
    }

    /// Say an event, keeping the books.
    async fn say(&mut self, event: Event) {
        match &event {
            Event::Exit { sid, .. } => {
                self.open_sids.remove(sid);
                self.open_bids.remove(sid);
                self.ready.remove(sid);
                self.wedged_by.remove(sid);
                self.given.remove(sid);
                self.carried.remove(sid);
                if let Some(moving) = &mut self.moving {
                    moving.held.retain(|op| !is_about(op, sid));
                }
                self.something_ended = true;
            }
            Event::Ready { sid: id, .. } | Event::BenchReady { bid: id, .. } => {
                self.carried.remove(id);
                // One told to close while its models loaded can close now (`bound_close`).
                self.something_ended |= self.moving.is_some();
                if self.open_sids.contains(id) || self.open_bids.contains(id) {
                    self.ready.insert(id.clone());
                }
                // Cancelled while its models loaded: it can answer the cancel now.
                if let Some(by) = self.wedged_by.get_mut(id) {
                    *by = (*by).min(Instant::now() + self.options.cancel_wait);
                }
            }
            Event::VolumeDone { sid, id, .. }
            | Event::VolumeFailed { sid, id, .. }
            | Event::VolumeReturned { sid, id, .. } => self.volume_ended(sid, id),
            Event::Fatal { sid, .. } | Event::SpawnFailed { sid, .. } => {
                if let Some(given) = self.given.get_mut(sid) {
                    given.failed = true;
                }
                // Nothing may be left to read now (`bound_close`).
                self.something_ended |= self.moving.is_some();
            }
            Event::Released { claims } => {
                for given in self.given.values_mut() {
                    given.volumes.retain(|v| !claims.contains(&v.claim));
                }
                // By a pause: nothing may be left to read now (`bound_close`).
                self.something_ended |= self.moving.is_some();
            }
            Event::Availability(a) => {
                self.said = (*a != Availability::default()).then(|| a.clone());
            }
            _ => {}
        }
        if let Some(a) = &self.options.activity {
            a.event(&event);
        }
        let waiting = Instant::now();
        let _ = self.events.send(event).await;
        // Meanwhile the host read nothing of the child: a cancel's answer may have come
        // and waits to be read. Those clocks do not run while the host waits on the
        // scheduler (the input's clock, kept by its writer, needs no such care).
        let waited = waiting.elapsed();
        if !waited.is_zero() {
            let closing = self.moving.as_mut().and_then(|m| m.close_by.as_mut());
            for by in self.wedged_by.values_mut().chain(closing) {
                *by += waited;
            }
        }
        self.check_idle();
    }

    fn volume_ended(&mut self, sid: &str, claim: &str) {
        if let Some(given) = self.given.get_mut(sid) {
            given.volumes.retain(|v| v.claim != claim);
        }
        self.something_ended = true;
    }

    /// A processor's connection has to end: whoever holds it is told.
    fn lost(&self, gone: Gone) {
        if let Some(library) = &self.options.library {
            let _ = library.lost.send(gone);
        }
    }

    // --- replacing a child that grew ---------------------------------------------------------

    /// After something ended in the child in Up: move it out if it is past its limits, and
    /// tell it to leave once nothing is open in it.
    async fn check_size(&mut self) {
        let whose = self.options.whose;
        if !std::mem::take(&mut self.something_ended) || !matches!(self.phase, Phase::Up { .. }) {
            return;
        }
        if self.moving.is_none() {
            // A benchmark in progress is measured to its end; its `exit` looks again.
            if !self.open_bids.is_empty() {
                return;
            }
            let Some(why) = self.outgrown() else {
                return;
            };
            tracing::info!(
                "This {whose}'s OCR worker {why}: {}",
                if self.open_sids.is_empty() {
                    "it leaves, and a new one starts when there is work"
                } else {
                    "it finishes the volumes it has, then a new one takes over"
                }
            );
            self.moving = Some(Moving {
                held: Vec::new(),
                alive_at: Instant::now() + ALIVE_EVERY,
                close_by: None,
            });
            let mut going_on: Vec<String> = self
                .given
                .iter()
                .filter(|(_, given)| !given.ending)
                .map(|(sid, _)| sid.clone())
                .collect();
            going_on.sort();
            for sid in going_on {
                let Phase::Up { child, .. } = &mut self.phase else {
                    return;
                };
                if let Err(why) = child.send(&ToWorker::Op(Op::CloseSession { sid })) {
                    tracing::error!("{why}: killing this {whose}'s OCR worker");
                    self.on_child_end(Some(why), Ending::Killed(None)).await;
                    return;
                }
            }
        }
        if self.open_sids.is_empty() && self.open_bids.is_empty() {
            let held = self.moving.take().map(|m| m.held).unwrap_or_default();
            self.tell_to_leave(held, true);
        } else {
            self.bound_close();
        }
    }

    /// The child being replaced has nothing left to read: its sessions, told to close,
    /// only let their models go. That is bounded as a cancelled session's end is (one
    /// stuck in a driver would hold the next child back for ever).
    fn bound_close(&mut self) {
        // (A runner that failed reads no more, whatever was still sent to it.)
        let done = |g: &Given| g.failed || g.volumes.is_empty();
        let read = self.open_bids.is_empty() && self.given.values().all(done);
        let wait = if self.open_sids.iter().all(|sid| self.ready.contains(sid)) {
            self.options.cancel_wait
        } else {
            self.options.load_cancel_wait
        };
        if let Some(moving) = &mut self.moving {
            let by = Instant::now() + wait;
            moving.close_by = read.then(|| moving.close_by.map_or(by, |had| had.min(by)));
        }
    }

    /// Why the child in Up is to be replaced (None: it is not), as its log line says it.
    fn outgrown(&self) -> Option<String> {
        let recycle = self.options.recycle.as_ref()?;
        let Phase::Up { child, .. } = &self.phase else {
            return None;
        };
        let age = child.spawned_at.elapsed();
        let limit = recycle.memory_limit.load(Ordering::Relaxed);
        if limit > 0
            && age >= recycle.min_age
            && let Some(held) = child.pid.and_then(|pid| (recycle.held)(pid))
            && held > limit
        {
            return Some(format!(
                "holds {:.1} GB of memory after {} min and {} session(s), more than its limit of {:.1} GB ({})",
                gb(held),
                age.as_secs() / 60,
                self.opened,
                gb(limit),
                recycle.setting
            ));
        }
        (self.opened >= recycle.max_sessions && age >= recycle.sessions_age).then(|| {
            format!(
                "has run {} sessions in {} min",
                self.opened,
                age.as_secs() / 60
            )
        })
    }

    /// A session of the child being replaced finished the volumes it was given, and the
    /// scheduler has not ended it: the next child goes on with it.
    fn carry_over(&mut self, sid: String) {
        self.open_sids.remove(&sid);
        self.ready.remove(&sid);
        self.wedged_by.remove(&sid);
        self.something_ended = true;
        let (Some(given), Some(moving)) = (self.given.remove(&sid), &mut self.moving) else {
            return;
        };
        // Told again when the next child gets them; the volumes wait meanwhile.
        if let Some(a) = &self.options.activity
            && !given.volumes.is_empty()
        {
            a.event(&Event::Released {
                claims: given.claims(),
            });
        }
        self.carried.insert(sid.clone());
        let mut held = vec![Op::OpenSession {
            sid,
            generation: given.generation,
        }];
        held.extend(given.volumes.into_iter().map(Op::Volume));
        held.append(&mut moving.held);
        moving.held = held;
    }

    /// Volumes the child being replaced gave back unread: those of the sessions that go on
    /// in the next one join what waits for it. Returns the others.
    fn wait_for_the_next(&mut self, claims: Vec<String>) -> Vec<String> {
        let Some(moving) = &mut self.moving else {
            return claims;
        };
        let (mut waiting, mut taken) = (Vec::new(), Vec::new());
        for given in self.given.values_mut().filter(|g| !g.ending && !g.failed) {
            for volume in std::mem::take(&mut given.volumes) {
                if claims.contains(&volume.claim) {
                    taken.push(volume.claim.clone());
                    waiting.push(Op::Volume(volume));
                } else {
                    given.volumes.push(volume);
                }
            }
        }
        if !taken.is_empty() {
            // Before what came later. (Its session is put before them all when it ends.)
            waiting.append(&mut moving.held);
            moving.held = waiting;
            // Nothing may be left to read now (`bound_close`).
            self.something_ended = true;
            if let Some(a) = &self.options.activity {
                a.event(&Event::Released {
                    claims: taken.clone(),
                });
            }
        }
        let others = claims.into_iter().filter(|c| !taken.contains(c));
        others.collect()
    }

    /// Say that the sessions waiting for the next child are alive.
    async fn say_alive(&mut self) {
        let Some(moving) = &mut self.moving else {
            return;
        };
        moving.alive_at = Instant::now() + ALIVE_EVERY;
        let waiting: Vec<String> = moving
            .held
            .iter()
            .filter_map(|op| match op {
                Op::OpenSession { sid, .. } => Some(sid.clone()),
                _ => None,
            })
            .collect();
        for sid in waiting {
            self.say(Event::Stats {
                sid,
                pipeline: serde_json::Value::Null,
                cpu_pressure: None,
                other_cpu: None,
            })
            .await;
        }
    }

    /// Up, with nothing open: the child is told to leave; `buffer` waits for the next.
    fn tell_to_leave(&mut self, buffer: Vec<Op>, replaced: bool) {
        match std::mem::replace(&mut self.phase, Phase::Down) {
            Phase::Up { mut child, .. } => {
                // One too far behind to take it is killed when the leave's wait ends.
                let _ = child.send(&ToWorker::Leave {
                    wait_ms: self.options.leave_wait.as_millis() as u64,
                });
                child.told_to_leave = true;
                child.close();
                self.phase = Phase::Leaving {
                    child,
                    buffer,
                    kill_at: Instant::now() + self.options.leave_wait + KILL_GRACE,
                    replaced,
                };
            }
            other => self.phase = other,
        }
    }

    /// Before a wedge decision in Up: hand the child's input what it has room for, take
    /// in the frames already read from it (at most a read-ahead's worth: what had come
    /// when the timer fired), then an exit or a broken input that has already come (an
    /// end that came with the deadline is the child's own, not the host's kill). False:
    /// the child is no longer Up.
    async fn catch_up(&mut self) -> bool {
        for _ in 0..READ_AHEAD {
            let Phase::Up { child, .. } = &mut self.phase else {
                return false;
            };
            child.flush();
            let wake = match child.from.try_recv() {
                Ok(Incoming::Frame(frame)) => Wake::Frame(frame),
                Ok(Incoming::Violation(why)) => Wake::Violation(why),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => Wake::OutputEnded,
            };
            Box::pin(self.on_wake(wake)).await;
        }
        if let Phase::Up { child, .. } = &mut self.phase {
            use oneshot::error::TryRecvError;
            let exited = match child.exited {
                Some(_) => None,
                None => match child.exit.try_recv() {
                    Ok(exit) => Some(Wake::Exited(exit)),
                    // As `exit_opt` reads a sender gone without a word.
                    Err(TryRecvError::Closed) => Some(Wake::Exited(ExitInfo::default())),
                    Err(TryRecvError::Empty) => None,
                },
            };
            let ended = exited.or_else(|| match child.write_failed.as_mut()?.try_recv() {
                Ok(e) => Some(Wake::WriteFailed(Some(e))),
                Err(TryRecvError::Closed) => Some(Wake::WriteFailed(None)),
                Err(TryRecvError::Empty) => None,
            });
            if let Some(wake) = ended {
                Box::pin(self.on_wake(wake)).await;
            }
        }
        if let Phase::Up { child, .. } = &mut self.phase {
            child.flush();
            return true;
        }
        false
    }

    /// Start the idle clock in Up once nothing is open.
    fn check_idle(&mut self) {
        let idle = self.open_sids.is_empty() && self.open_bids.is_empty();
        if let Phase::Up { idle_since, .. } = &mut self.phase {
            match (idle, &idle_since) {
                (true, None) => *idle_since = Some(Instant::now()),
                (false, Some(_)) => *idle_since = None,
                _ => {}
            }
        }
    }

    // --- time --------------------------------------------------------------------------------

    async fn on_timer(&mut self) {
        let whose = self.options.whose;
        // Up: what the child said already and what its input has room for come first.
        // No wedge is decided over an answer that came, or over input it would take.
        if matches!(self.phase, Phase::Up { .. }) && !self.catch_up().await {
            return;
        }
        let now = Instant::now();
        match &mut self.phase {
            Phase::Starting {
                child: None,
                spawn_at,
                ..
            } => match &self.lingering {
                Some(l) if l.give_up_at <= now => {
                    let error = format!(
                        "the last one ({}) has not exited {} s after it was killed",
                        l.pid.map(|p| format!("pid {p}")).unwrap_or_default(),
                        EXIT_WAIT.as_secs()
                    );
                    if let Phase::Starting { buffer, .. } =
                        std::mem::replace(&mut self.phase, Phase::Down)
                    {
                        self.start_failed(None, buffer, error).await;
                    }
                }
                Some(_) => {}
                None if *spawn_at <= now => self.spawn_child().await,
                None => {}
            },
            Phase::Starting {
                hello_by: Some(at), ..
            } if *at <= now => {
                let error = format!(
                    "it did not start within {} s",
                    self.options.hello_wait.as_secs()
                );
                if let Phase::Starting { child, buffer, .. } =
                    std::mem::replace(&mut self.phase, Phase::Down)
                {
                    let mut child = child;
                    if let Some(c) = child.as_mut() {
                        c.kill_for(&error);
                    }
                    self.start_failed(child, buffer, error).await;
                }
            }
            Phase::Up { idle_since, child } => {
                let mut wedged: Vec<&String> = self
                    .wedged_by
                    .iter()
                    .filter(|(_, by)| **by <= now)
                    .map(|(id, _)| id)
                    .collect();
                wedged.sort();
                if let Some(id) = wedged.first().map(|id| (*id).clone()) {
                    let why = if self.ready.contains(&id) {
                        format!(
                            "{id} did not end within {} s of its cancel",
                            self.options.cancel_wait.as_secs()
                        )
                    } else {
                        format!(
                            "{id} was cancelled while its models loaded and said nothing for {} s",
                            self.options.load_cancel_wait.as_secs()
                        )
                    };
                    tracing::error!("{why}: killing this {whose}'s OCR worker");
                    self.on_child_end(Some(why), Ending::Killed(Some(id))).await;
                    return;
                }
                if child
                    .unread_since()
                    .is_some_and(|t| t + self.options.input_wait <= now)
                {
                    let why = format!(
                        "it read none of its input for {} s",
                        self.options.input_wait.as_secs()
                    );
                    tracing::error!("{why}: killing this {whose}'s OCR worker");
                    self.on_child_end(Some(why), Ending::Killed(None)).await;
                    return;
                }
                if self
                    .moving
                    .as_ref()
                    .is_some_and(|m| m.close_by.is_some_and(|by| by <= now))
                {
                    let mut open: Vec<&str> = self.open_sids.iter().map(String::as_str).collect();
                    open.sort_unstable();
                    let why = format!(
                        "it was to be replaced and had read all its volumes, but did not close {} in time",
                        open.join(", ")
                    );
                    tracing::error!("{why}: killing this {whose}'s OCR worker");
                    self.on_child_end(Some(why), Ending::Killed(None)).await;
                    return;
                }
                if idle_since.is_some_and(|t| t + self.options.idle_exit <= now) {
                    self.tell_to_leave(Vec::new(), false);
                } else if self.moving.as_ref().is_some_and(|m| m.alive_at <= now) {
                    self.say_alive().await;
                }
            }
            Phase::Leaving { kill_at, .. } if *kill_at <= now => {
                tracing::warn!("this {whose}'s OCR worker did not leave in time: killing it");
                let why = Some(LEFT_LATE.into());
                self.on_child_end(why, Ending::Killed(None)).await;
            }
            _ => {}
        }
    }

    // --- children coming and going ------------------------------------------------------

    /// Starting, at `spawn_at`: spawn the child.
    async fn spawn_child(&mut self) {
        match Child::spawn(&self.spawn).await {
            Ok(child) => {
                if let Phase::Starting {
                    child: slot,
                    hello_by,
                    ..
                } = &mut self.phase
                {
                    *hello_by = Some(Instant::now() + self.options.hello_wait);
                    *slot = Some(child);
                }
            }
            Err(e) => {
                let error = format!("it could not be started: {e}");
                use std::io::ErrorKind::{NotFound, PermissionDenied};
                if matches!(e.kind(), NotFound | PermissionDenied) {
                    self.lost(Gone::Unstartable(error.clone()));
                }
                if let Phase::Starting { buffer, .. } =
                    std::mem::replace(&mut self.phase, Phase::Down)
                {
                    self.start_failed(None, buffer, error).await;
                }
            }
        }
    }

    /// The child ended, or the host ends it (`why`): what that means depends on the
    /// phase.
    async fn on_child_end(&mut self, why: Option<String>, ending: Ending) {
        let whose = self.options.whose;
        let kill = matches!(ending, Ending::Killed(_));
        if kill && let Some(child) = self.child_mut() {
            child.kill_for(why.as_deref().unwrap_or("its host killed it"));
        }
        match std::mem::replace(&mut self.phase, Phase::Down) {
            Phase::Starting {
                child: Some(mut child),
                buffer,
                ..
            } => {
                // Its end may be seen before what it said last (`failed`) is read.
                let said = self
                    .reap(&mut child, Instant::now() + REAP_WAIT, None, false)
                    .await;
                // How it ended is always said: a crash's signal is often the reason.
                let status = child.status();
                if !kill && said.is_none() && status.code == Some(USAGE_ERROR) {
                    self.lost(Gone::Unstartable(format!(
                        "the program on disk does not know the OCR worker's command line ({status}): it is another version"
                    )));
                }
                let error = match why.or(said).or_else(|| (child.last_words)()) {
                    Some(reason) => format!("{reason} ({status})"),
                    None => format!("it ended ({status}) before it was ready"),
                };
                self.start_failed(Some(child), buffer, error).await;
            }
            Phase::Up { mut child, .. } => {
                self.reap(&mut child, Instant::now() + REAP_WAIT, None, true)
                    .await;
                // What ended it decides, not how its process went: one whose output
                // ended or whose input broke before the host had decided to kill it
                // ended by itself, whatever signal it reports, even if what was left
                // of it had to be killed to be reaped (a GPU driver's slow teardown).
                let culprit = match ending {
                    Ending::Killed(culprit) => Some(culprit),
                    Ending::ByItself => None,
                };
                self.crashed(child, why, culprit).await;
                // What waited for its successor (its own sessions ended with it) goes to
                // the child that starts now.
                let held = self.moving.take().map(|m| m.held).unwrap_or_default();
                for op in held {
                    Box::pin(self.on_op(op)).await;
                }
            }
            Phase::Leaving {
                mut child,
                buffer,
                replaced,
                ..
            } => {
                let kill_at = if kill {
                    Instant::now()
                } else {
                    Instant::now() + REAP_WAIT
                };
                self.reap(&mut child, kill_at, None, true).await;
                self.child_gone(&child);
                let status = child.status();
                if status.code == Some(0) && replaced {
                    tracing::info!(
                        "This {whose}'s OCR worker ({}) stopped and gave its memory back",
                        child.pid_text()
                    );
                } else if status.code == Some(0) {
                    tracing::info!(
                        "This {whose}'s OCR worker stopped: idle for {} s",
                        self.options.idle_exit.as_secs()
                    );
                } else {
                    tracing::warn!(
                        "This {whose}'s OCR worker stopped while leaving ({status}){}",
                        why.map(|w| format!(": {w}")).unwrap_or_default()
                    );
                }
                self.down().await;
                for op in buffer {
                    Box::pin(self.on_op(op)).await;
                }
            }
            other => self.phase = other,
        }
    }

    /// Wait until both halves of `child` ended: its output and its process. At `kill_at`
    /// a child still running is killed (for `why`, the host's decision; None: only to
    /// reap one that ended); one killed (or one whose output still runs after it exited,
    /// held open by something it started) is waited for [`REAP_WAIT`] more. Events read
    /// meanwhile are passed on when `forward`; what a `failed` read meanwhile says is
    /// returned.
    async fn reap(
        &mut self,
        child: &mut Child,
        kill_at: Instant,
        why: Option<&str>,
        forward: bool,
    ) -> Option<String> {
        let whose = self.options.whose;
        let mut failed = None;
        loop {
            if child.gone() {
                return failed;
            }
            let deadline = match (child.exited, child.killed_at) {
                (Some((_, at)), _) => at + REAP_WAIT,
                (None, Some(at)) => at + REAP_WAIT,
                (None, None) => kill_at,
            };
            let room = child.to.clone().filter(|_| !child.pending.is_empty());
            tokio::select! {
                _ = room_sender(room.as_ref()) => child.flush(),
                incoming = child.from.recv(), if !child.output_ended => match incoming {
                    Some(Incoming::Frame(FromWorker::Event(event))) if forward => self.pass_on(event).await,
                    Some(Incoming::Frame(FromWorker::Failed { error })) => failed = Some(error),
                    Some(_) => {}
                    None => child.output_ended = true,
                },
                exit = &mut child.exit, if child.exited.is_none() => {
                    child.exited = Some((exit.unwrap_or_default(), Instant::now()));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    if child.exited.is_some() {
                        child.output_ended = true;
                    } else if child.killed_at.is_none() {
                        match why {
                            Some(why) => child.kill_for(why),
                            None => child.kill(),
                        }
                    } else {
                        // Gone as far as its sessions go; the next child waits for its exit.
                        tracing::warn!(
                            "this {whose}'s OCR worker ({}) did not end within {} s of its kill: no other starts until it has",
                            child.pid_text(),
                            REAP_WAIT.as_secs()
                        );
                        let killed_at = child.killed_at.unwrap_or_else(Instant::now);
                        let exit = std::mem::replace(&mut child.exit, oneshot::channel().1);
                        self.lingering = Some(Lingering {
                            exit,
                            by: child.ended_by(),
                            pid: child.pid,
                            give_up_at: killed_at + EXIT_WAIT,
                        });
                        child.exited = Some((ExitInfo::default(), Instant::now()));
                        child.lingers = true;
                        child.output_ended = true;
                    }
                }
            }
        }
    }

    /// A spawned child is gone (reaped, or let go of while it lingers: its end is told
    /// once it has exited).
    fn child_gone(&mut self, child: &Child) {
        self.last_exit = Some(Instant::now());
        if let Some(on_exit) = &self.options.on_exit
            && !child.lingers
        {
            on_exit(&WorkerEnd {
                by: child.ended_by(),
                status: child.status(),
                pid: child.pid,
            });
        }
    }

    /// No child: say the pause if it changed meanwhile.
    async fn down(&mut self) {
        self.phase = Phase::Down;
        self.told_pause = None;
        self.announce().await;
    }

    /// A child (or its spawn) did not start: every session and benchmark that waited for
    /// it fails as one whose runner could not be started (`spawn_failed`), which backs
    /// the start off and blames none of the volumes it never saw.
    async fn start_failed(&mut self, child: Option<Child>, buffer: Vec<Op>, error: String) {
        let whose = self.options.whose;
        if let Some(mut child) = child {
            if !child.gone() {
                self.reap(&mut child, Instant::now() + REAP_WAIT, None, false)
                    .await;
            }
            self.child_gone(&child);
        }
        if let Some(first) = self.first.take() {
            tracing::error!("This {whose}'s OCR worker did not start: {error}");
            let _ = first.send(Err(error));
            self.ended = true;
            return;
        }
        let error = format!("this {whose}'s OCR worker did not start: {error}");
        tracing::error!("{error}");
        self.down().await;
        for op in &buffer {
            let id = match op {
                Op::OpenSession { sid, .. } => sid.clone(),
                Op::Bench(b) => b.bid.clone(),
                _ => continue,
            };
            let waiting = buffer.iter().filter_map(|op| match op {
                Op::Volume(v) if v.sid == id => Some(v.claim.clone()),
                _ => None,
            });
            let waiting = waiting.collect();
            self.not_started(&id, error.clone()).await;
            self.give_back(&id, waiting).await;
            self.say(ended(id, Some(1), Vec::new())).await;
        }
    }

    /// The child in Up is gone: its sessions and benchmarks end with it. `killed`: the
    /// host killed it, for the session named (if any); else it ended by itself.
    async fn crashed(&mut self, child: Child, why: Option<String>, killed: Option<Option<String>>) {
        let whose = self.options.whose;
        self.child_gone(&child);
        let status = child.status();
        if self.moving.is_some() {
            // Those that had finished what this child was given go on in the next one: the
            // volumes they still have waited here, and none of them was read.
            let mut finished: Vec<String> = self
                .given
                .iter()
                .filter(|(_, given)| !given.ending && !given.failed && given.volumes.is_empty())
                .map(|(sid, _)| sid.clone())
                .collect();
            // (Each is put before the last.)
            finished.sort();
            for sid in finished.into_iter().rev() {
                self.carry_over(sid);
            }
        }
        let mut sids: Vec<String> = self.open_sids.drain().collect();
        let mut bids: Vec<String> = self.open_bids.drain().collect();
        sids.sort();
        bids.sort();
        let ready = std::mem::take(&mut self.ready);
        let how = match (&killed, why) {
            (Some(_), Some(why)) => format!("was killed ({why})"),
            (Some(_), None) => format!("was killed ({status})"),
            (None, why) => {
                let why = why.map(|w| format!(": {w}")).unwrap_or_default();
                // Ended by itself, but its process was still exiting: killed to be reaped.
                let reaped = match child.killed_at {
                    Some(_) => format!(
                        "; still exiting {} s on, it was killed to be reaped",
                        REAP_WAIT.as_secs()
                    ),
                    None => String::new(),
                };
                format!(
                    "stopped unexpectedly ({}){why}{reaped}",
                    child.status_text()
                )
            }
        };
        // Who answers for it: a ready session when it ended by itself (what its runner
        // read may have brought it down), or the one it was killed for.
        let blamed = |sid: &String| {
            ready.contains(sid)
                && match &killed {
                    None => true,
                    Some(culprit) => culprit.as_ref() == Some(sid),
                }
        };
        if sids.is_empty() && bids.is_empty() {
            tracing::warn!("This {whose}'s OCR worker {how} while idle");
        } else {
            let crashes = sids.iter().filter(|s| blamed(s)).count();
            tracing::error!(
                "This {whose}'s OCR worker {how}: {}",
                what_ends(crashes, sids.len() - crashes, bids.len())
            );
        }
        let cancelled = std::mem::take(&mut self.wedged_by);
        let results = self.options.results_dir.clone();
        let unfinished = |sid: &String| {
            let given = self.given.get(sid);
            (sid.clone(), given.map(Given::claims).unwrap_or_default())
        };
        let scratch: Vec<_> = sids.iter().map(unfinished).collect();
        let benches = bids.clone();
        let _ =
            tokio::task::spawn_blocking(move || clean_scratch(&results, &scratch, &benches)).await;
        let error = format!("this {whose}'s OCR worker {how}");
        if self.options.library.is_some() {
            // As when the processor itself died: the library takes back what it had, and
            // blames nothing. Not for work it had cancelled, or a session it had closed
            // whose volumes are all sent, which only end.
            let in_hand = |id: &String| {
                !cancelled.contains_key(id)
                    && !self
                        .given
                        .get(id)
                        .is_some_and(|given| given.ending && given.volumes.is_empty())
            };
            if sids.iter().any(in_hand) || bids.iter().any(in_hand) {
                self.phase = Phase::Down;
                self.moving = None;
                self.ended = true;
                if let Some(a) = &self.options.activity {
                    a.clear();
                }
                self.lost(Gone::Lost(error));
                return;
            }
            self.down().await;
            for sid in sids.into_iter().chain(bids) {
                self.say(ended(sid, None, Vec::new())).await;
            }
            return;
        }
        self.down().await;
        for sid in sids {
            // What its runner read may have brought the worker down, blamed or not: the
            // scheduler does not hand it out again at once. (Looked up before the failure
            // is said, which settles the session.)
            let had = match ready.contains(&sid) {
                true => self.had(&sid),
                false => Vec::new(),
            };
            if blamed(&sid) {
                self.say(Event::Fatal {
                    sid: sid.clone(),
                    error: error.clone(),
                })
                .await;
                self.give_back(&sid, Vec::new()).await;
                self.say(ended(sid, Some(status.returncode()), had)).await;
                continue;
            }
            // (One whose runner had failed has said why it ends.)
            if !self.given.get(&sid).is_some_and(|given| given.failed) {
                let error = if ready.contains(&sid) {
                    format!("{error}, not because of this session")
                } else {
                    format!("{error} before this session was ready")
                };
                self.not_started(&sid, error).await;
            }
            self.give_back(&sid, Vec::new()).await;
            self.say(ended(sid, Some(1), had)).await;
        }
        for bid in bids {
            self.say(Event::Fatal {
                sid: bid.clone(),
                error: error.clone(),
            })
            .await;
            self.say(ended(bid, Some(1), Vec::new())).await;
        }
    }

    /// The op sender is gone: the child leaves (or is killed), and the host ends. The
    /// scheduler dropped this machine, so nothing more is said.
    async fn retire(&mut self) {
        self.ended = true;
        let now = Instant::now();
        match std::mem::replace(&mut self.phase, Phase::Down) {
            Phase::Down => {}
            Phase::Starting { child, .. } => {
                if let Some(mut child) = child {
                    child.kill_for("its start was called off");
                    self.reap(&mut child, now, None, false).await;
                    self.child_gone(&child);
                }
            }
            Phase::Up { mut child, .. } => {
                let _ = child.send(&ToWorker::Leave {
                    wait_ms: self.options.leave_wait.as_millis() as u64,
                });
                child.told_to_leave = true;
                child.close();
                let kill_at = now + self.options.leave_wait + KILL_GRACE;
                self.reap(&mut child, kill_at, Some(LEFT_LATE), false).await;
                self.child_gone(&child);
            }
            Phase::Leaving {
                mut child, kill_at, ..
            } => {
                self.reap(&mut child, kill_at, Some(LEFT_LATE), false).await;
                self.child_gone(&child);
            }
        }
        if let Some(a) = &self.options.activity {
            a.clear();
        }
        if let Some(first) = self.first.take() {
            let _ = first.send(Err("cancelled".to_string()));
        }
    }
}

fn gb(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 30)
}

/// The `exit` of a session or benchmark the host ends itself; `had`: the claims its child
/// had and did not finish.
fn ended(sid: String, returncode: Option<i32>, had: Vec<String>) -> Event {
    Event::Exit {
        sid,
        returncode,
        unfinished: Some(had),
    }
}

/// Is `op` about session or benchmark `id`?
fn is_about(op: &Op, id: &str) -> bool {
    match op {
        Op::OpenSession { sid, .. } | Op::CloseSession { sid } => sid == id,
        Op::Volume(v) => v.sid == id,
        Op::Cancel { sid, bid, .. } => sid.as_deref() == Some(id) || bid.as_deref() == Some(id),
        Op::Bench(b) => b.bid == id,
        Op::Heartbeat => false,
    }
}

fn opens(ops: &[Op], id: &str) -> bool {
    ops.iter()
        .any(|op| matches!(op, Op::OpenSession { sid, .. } if sid == id))
}

fn benches(ops: &[Op], id: &str) -> bool {
    ops.iter()
        .any(|op| matches!(op, Op::Bench(b) if b.bid == id))
}

fn has_volumes(ops: &[Op], id: &str) -> bool {
    ops.iter()
        .any(|op| matches!(op, Op::Volume(v) if v.sid == id))
}

/// Put `op` behind the ops that wait for a child, unless it ends one of them that no
/// child has seen: that one is taken out, and its end is what is returned (no child is
/// started, and no model loaded, for work that is over).
fn queue_behind(ops: &mut Vec<Op>, op: Op) -> Vec<Event> {
    let (id, end) = match &op {
        Op::CloseSession { sid } if opens(ops, sid) && !has_volumes(ops, sid) => {
            let end = vec![ended(sid.clone(), Some(0), Vec::new())];
            (sid.clone(), end)
        }
        Op::Cancel { sid: Some(sid), .. } if opens(ops, sid) => {
            let end = vec![ended(sid.clone(), None, Vec::new())];
            (sid.clone(), end)
        }
        Op::Cancel { bid: Some(bid), .. } if benches(ops, bid) => {
            let end = vec![
                Event::Fatal {
                    sid: bid.clone(),
                    error: "cancelled".into(),
                },
                ended(bid.clone(), Some(1), Vec::new()),
            ];
            (bid.clone(), end)
        }
        _ => {
            ops.push(op);
            return Vec::new();
        }
    };
    ops.retain(|op| !is_about(op, &id));
    end
}

/// What a crash ends, as its log line says: sessions, counted as such (what becomes of
/// their volumes is the scheduler's to say), and benchmarks.
fn what_ends(crashes: usize, blame_free: usize, benches: usize) -> String {
    let benches = match benches {
        0 => String::new(),
        n => format!(", {n} benchmark(s) fail"),
    };
    format!("{crashes} session(s) end as a crash, {blame_free} session(s) end blame-free{benches}")
}

/// Are all the ids `op` names ids? The child's hub drops one that has any other.
pub(crate) fn valid_ids(op: &Op) -> bool {
    let ids: [Option<&String>; 3] = match op {
        Op::OpenSession { sid, .. } | Op::CloseSession { sid } => [Some(sid), None, None],
        Op::Volume(v) => [Some(&v.sid), Some(&v.claim), None],
        Op::Cancel { sid, claim, bid } => [sid.as_ref(), claim.as_ref(), bid.as_ref()],
        Op::Bench(b) => [Some(&b.bid), None, None],
        Op::Heartbeat => [None, None, None],
    };
    ids.into_iter().flatten().all(|id| valid_id(id))
}

/// Would the child's hub take this op (and tap it into its activity)? Ids must be ids,
/// and work offered while paused goes straight back untapped.
fn hub_takes(op: &Op, paused: bool) -> bool {
    valid_ids(op)
        && !(paused && matches!(op, Op::Volume(_) | Op::OpenSession { .. } | Op::Bench(_)))
}

/// The scratch a crashed child leaves: the claim directories of the volumes its open
/// sessions had not finished (the server collects the finished ones), a session's
/// directory once empty, and each open benchmark's directory.
fn clean_scratch(results: &std::path::Path, unfinished: &[(String, Vec<String>)], bids: &[String]) {
    // Ids come from the scheduler; one that is not an id (empty, `.`, `..`, a path)
    // must never name a directory to remove.
    for (sid, claims) in unfinished.iter().filter(|(sid, _)| valid_id(sid)) {
        let dir = results.join(sid);
        for claim in claims.iter().filter(|id| valid_id(id)) {
            let _ = std::fs::remove_dir_all(dir.join(claim));
        }
        let _ = std::fs::remove_dir(&dir);
    }
    for bid in bids.iter().filter(|id| valid_id(id)) {
        let _ = std::fs::remove_dir_all(results.join(bid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, DuplexStream};

    /// One child's pipes and end, handed over once.
    struct Once(parking_lot::Mutex<Option<Spawned>>);

    impl Spawn for Once {
        fn spawn(&self) -> BoxFuture<'static, std::io::Result<Spawned>> {
            let spawned = self.0.lock().take();
            Box::pin(async move { spawned.ok_or_else(|| std::io::Error::other("only one")) })
        }
    }

    /// The test's ends of a child over in-memory pipes (its process ends when killed,
    /// with signal 9).
    struct Pipes {
        /// Its input, as the child reads it.
        input: DuplexStream,
        /// Its output, as the child writes it.
        _output: DuplexStream,
    }

    async fn child_over_pipes() -> (Child, Pipes) {
        let (host_in, input) = tokio::io::duplex(64 * 1024);
        let (output, host_out) = tokio::io::duplex(64 * 1024);
        let (exit, exit_rx) = oneshot::channel();
        let spawned = Spawned {
            stdin: Box::new(host_in),
            stdout: Box::new(host_out),
            pid: Some(7),
            exit: Box::pin(async move { exit_rx.await.unwrap_or_default() }),
            kill: Box::new(move || {
                let _ = exit.send(ExitInfo::signal(9));
            }),
            last_words: Box::new(|| None),
        };
        let spawn: Arc<dyn Spawn> = Arc::new(Once(parking_lot::Mutex::new(Some(spawned))));
        let child = Child::spawn(&spawn).await.unwrap();
        let pipes = Pipes {
            input,
            _output: output,
        };
        (child, pipes)
    }

    /// A host Up with `child`, its sessions `s1` and `s2` ready, `s1` cancelled and its
    /// wait over now: the timer that fires next decides a wedge.
    fn host_at_a_wedge_deadline(
        child: Child,
    ) -> (
        Host,
        mpsc::Receiver<Event>,
        Arc<parking_lot::Mutex<Vec<WorkerEnd>>>,
    ) {
        let (events_tx, events) = mpsc::channel(64);
        let (_, ops) = mpsc::channel(1);
        let ends: Arc<parking_lot::Mutex<Vec<WorkerEnd>>> = Arc::default();
        // Never created: the scratch cleanup after the end finds nothing to remove.
        let mut options = HostOptions::new(PathBuf::from("no-such-results-dir"));
        let seen = ends.clone();
        options.on_exit = Some(Arc::new(move |e: &WorkerEnd| seen.lock().push(e.clone())));
        let sessions: HashSet<String> = ["s1".to_string(), "s2".to_string()].into();
        let mut host = Host::new(
            Arc::new(Once(parking_lot::Mutex::new(None))),
            options,
            events_tx,
            ops,
            watch::channel(0).0,
        );
        host.open_sids = sessions.clone();
        host.ready = sessions;
        host.wedged_by = [("s1".to_string(), Instant::now())].into();
        host.phase = Phase::Up {
            child,
            idle_since: None,
        };
        (host, events, ends)
    }

    fn all_said(events: &mut mpsc::Receiver<Event>) -> Vec<Event> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    fn is_fatal(e: &Event, sid: &str, says: &str) -> bool {
        matches!(e, Event::Fatal { sid: s, error } if s == sid && error.contains(says))
    }

    /// The child's end has already come (its exit, or its input broke) when a wedge's
    /// deadline fires with it: that end is the child's own, a crash in which every
    /// ready session answers, never the host's kill for the cancel (which would end
    /// `s2` blame-free). The order is set by hand: the end is in its channel before
    /// the timer is handled.
    #[tokio::test(start_paused = true)]
    async fn an_end_that_came_with_a_wedge_deadline_is_a_crash() {
        // Its exit came.
        let (mut child, _pipes) = child_over_pipes().await;
        let (exited, exit) = oneshot::channel();
        exited.send(ExitInfo::signal(11)).unwrap();
        child.exit = exit;
        let (mut host, mut events, ends) = host_at_a_wedge_deadline(child);
        host.on_timer().await;
        let said = all_said(&mut events);
        let crash = "this server's OCR worker stopped unexpectedly (signal 11)";
        assert!(is_fatal(&said[0], "s1", crash), "{said:?}");
        assert!(is_fatal(&said[2], "s2", crash), "{said:?}");
        let ends = ends.lock().clone();
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert_eq!(
            (&ends[0].by, ends[0].status),
            (&EndedBy::Itself, ExitInfo::signal(11))
        );

        // Its input broke.
        let (mut child, _pipes) = child_over_pipes().await;
        let (failed, write_failed) = oneshot::channel();
        failed.send("the pipe broke".to_string()).unwrap();
        child.write_failed = Some(write_failed);
        let (mut host, mut events, ends) = host_at_a_wedge_deadline(child);
        host.on_timer().await;
        let said = all_said(&mut events);
        let crash = "its input could not be written (the pipe broke)";
        assert!(is_fatal(&said[0], "s1", crash), "{said:?}");
        assert!(is_fatal(&said[2], "s2", crash), "{said:?}");
        let ends = ends.lock().clone();
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert_eq!(ends[0].by, EndedBy::Itself);
    }

    /// A child that fell behind (its writer's queue full and almost the cap waiting
    /// here: more than the cap in all), then read everything its writer had before the
    /// host looked again, is not killed by the next op for a backlog that has room now:
    /// what has room is handed over before the backlog is counted.
    #[tokio::test]
    async fn the_backlog_is_counted_once_what_has_room_is_handed_over() {
        let (mut child, mut pipes) = child_over_pipes().await;
        const LINE: usize = 256 * 1024;
        let waiting = PENDING_MAX_BYTES / LINE - 1;
        for _ in 0..TO_CHILD + waiting {
            child.send_line(vec![b'x'; LINE]).unwrap();
        }
        assert_eq!(child.pending_bytes, waiting * LINE);
        // The child reads all its writer had; the host has not looked since.
        let mut read = 0;
        let mut buf = vec![0; 64 * 1024];
        while read < TO_CHILD * LINE {
            read += pipes.input.read(&mut buf).await.unwrap();
        }
        assert_eq!(child.pending_bytes, waiting * LINE, "nothing flushed yet");
        assert_eq!(child.send_line(vec![b'y'; 2 * LINE]), Ok(()));
        assert_eq!(
            child.pending_bytes,
            (waiting - TO_CHILD) * LINE + 2 * LINE,
            "the writer's queue took what it had room for"
        );
    }

    /// A crash's log line counts sessions and says so: those that end as a crash and
    /// those that end blame-free (what becomes of their volumes is the scheduler's).
    #[test]
    fn the_crash_log_line_counts_sessions_as_sessions() {
        assert_eq!(
            what_ends(1, 1, 0),
            "1 session(s) end as a crash, 1 session(s) end blame-free"
        );
        assert_eq!(
            what_ends(0, 2, 1),
            "0 session(s) end as a crash, 2 session(s) end blame-free, 1 benchmark(s) fail"
        );
    }

    /// Ids come from the scheduler; one that is not an id (empty, `.`, `..`, a path)
    /// never names a directory to remove, least of all the results directory itself.
    #[test]
    fn the_scratch_cleanup_removes_only_what_ids_name() {
        let dir = tempfile::tempdir().unwrap();
        let results = dir.path().join("results");
        std::fs::create_dir_all(results.join("s1/v1")).unwrap();
        std::fs::create_dir_all(results.join("s2/read")).unwrap();
        std::fs::create_dir_all(results.join("s2/v2")).unwrap();
        std::fs::create_dir_all(results.join("kept/v1")).unwrap();
        std::fs::write(results.join("top-level"), b"x").unwrap();
        // Never an absolute path here: with a broken guard, what an id names is removed.
        let odd: Vec<String> = ["", ".", "..", "kept/v1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        for id in &odd {
            assert!(!valid_id(id), "{id:?} passes as an id");
        }
        let mut unfinished: Vec<_> = odd.iter().map(|id| (id.clone(), Vec::new())).collect();
        unfinished.push(("s2".to_string(), odd.clone()));
        clean_scratch(&results, &unfinished, &odd);
        assert!(results.join("top-level").exists());
        assert!(results.join("kept/v1").is_dir());
        assert!(dir.path().exists());
        assert!(results.join("s2/v2").is_dir());
        let of = |sid: &str, claim: &str| (sid.to_string(), vec![claim.to_string()]);
        clean_scratch(&results, &[of("s1", "v1"), of("s2", "v2")], &[]);
        assert!(!results.join("s1").exists());
        assert!(results.join("kept/v1").is_dir());
        // A finished one waits for the server to collect it.
        assert!(!results.join("s2/v2").exists());
        assert!(results.join("s2/read").is_dir());
    }

    /// Starts children that read every volume they are given at once.
    #[derive(Default)]
    struct Reading(AtomicU64);

    impl Spawn for Reading {
        fn spawn(&self) -> BoxFuture<'static, std::io::Result<Spawned>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let (stdin, input) = tokio::io::duplex(64 * 1024);
            let (mut output, stdout) = tokio::io::duplex(64 * 1024);
            let (exited, exit) = oneshot::channel();
            tokio::spawn(async move {
                let hello = FromWorker::Hello(Box::new(Hello {
                    protocol: WORKER_PROTOCOL,
                    version: super::super::VERSION.into(),
                    pid: 7,
                    catalog: Catalog::default(),
                    host: HostInfo::default(),
                    report: serde_json::Value::Null,
                }));
                super::super::wire::write_frame(&mut output, &hello)
                    .await
                    .unwrap();
                let mut input = BufReader::new(input);
                while let Ok(Some(frame)) =
                    read_frame::<_, ToWorker>(&mut input, MAX_FRAME_BYTES).await
                {
                    let said = match frame {
                        ToWorker::Op(Op::OpenSession { sid, .. }) => {
                            serde_json::json!({"event": "ready", "sid": sid, "startup_seconds": 1.0})
                        }
                        ToWorker::Op(Op::Volume(v)) => serde_json::json!({
                            "event": "volume_done", "sid": v.sid, "id": v.claim,
                            "pages": 1, "seconds": 1.0,
                        }),
                        ToWorker::Op(Op::CloseSession { sid }) => {
                            serde_json::json!({"event": "exit", "sid": sid, "returncode": 0})
                        }
                        ToWorker::Leave { .. } => break,
                        _ => continue,
                    };
                    let event = FromWorker::Event(serde_json::from_value(said).unwrap());
                    super::super::wire::write_frame(&mut output, &event)
                        .await
                        .unwrap();
                }
                let _ = exited.send(ExitInfo::code(0));
            });
            Box::pin(async move {
                Ok(Spawned {
                    stdin: Box::new(stdin),
                    stdout: Box::new(stdout),
                    pid: Some(7),
                    exit: Box::pin(async move { exit.await.unwrap_or_default() }),
                    kill: Box::new(|| {}),
                    last_words: Box::new(|| None),
                })
            })
        }
    }

    /// Everything a host keeps, counted. Taken apart to the last field, here and below: a
    /// new one does not compile until it is counted, or said to keep nothing.
    fn kept(host: &Host) -> Vec<usize> {
        let Host {
            spawn: _,
            options: _,
            events,
            ops,
            changed: _,
            first: _,
            registered: _,
            child_bench_modes,
            told_pause: _,
            told_library: _,
            said: _,
            open_sids,
            open_bids,
            ready,
            wedged_by,
            given,
            carried,
            opened,
            something_ended: _,
            moving,
            last_exit: _,
            lingering,
            phase,
            ended: _,
        } = host;
        let mut kept = vec![
            events.max_capacity() - events.capacity(),
            ops.len(),
            child_bench_modes.len(),
            open_sids.len(),
            open_bids.len(),
            ready.len(),
            wedged_by.len(),
            given.len(),
            carried.len(),
            *opened as usize,
            usize::from(lingering.is_some()),
        ];
        for given in given.values() {
            let Given {
                generation: _,
                volumes,
                ending: _,
                failed: _,
            } = given;
            kept.push(volumes.len());
        }
        kept.push(moving.as_ref().map_or(0, |moving| {
            let Moving {
                held,
                alive_at: _,
                close_by: _,
            } = moving;
            held.len()
        }));
        kept.push(match phase {
            Phase::Down => 0,
            Phase::Up {
                child: _,
                idle_since: _,
            } => 0,
            Phase::Starting {
                child: _,
                buffer,
                spawn_at: _,
                hello_by: _,
            }
            | Phase::Leaving {
                child: _,
                buffer,
                kill_at: _,
                replaced: _,
            } => buffer.len(),
        });
        kept
    }

    /// One session that goes on through 1,000 workers leaves nothing behind in the host:
    /// what it keeps after them is what it kept after one. (It kept the claim of every
    /// volume ever finished: the session's `exit`, which dropped them, never came.)
    #[tokio::test(start_paused = true)]
    async fn a_thousand_workers_leave_nothing_behind_in_the_host() {
        let spawner = Arc::new(Reading::default());
        let mut options = HostOptions::new(PathBuf::from("no-such-results-dir"));
        options.recycle = Some(Recycle {
            max_sessions: 1,
            sessions_age: Duration::ZERO,
            held: Arc::new(|_| None),
            ..Recycle::new(Arc::new(AtomicU64::new(0)), "ocr.worker_memory_mb")
        });
        let (events_tx, mut events) = mpsc::channel(64);
        let (ops, ops_rx) = mpsc::channel(8);
        let mut host = Host::new(
            spawner.clone(),
            options,
            events_tx,
            ops_rx,
            watch::channel(0).0,
        );
        let op = |value| serde_json::from_value::<Op>(value).unwrap();
        ops.send(op(serde_json::json!({
            "op": "open_session", "sid": "s1", "generation": {"id": "g", "name": "g", "engine": "fake"},
        })))
        .await
        .unwrap();
        let mut after_one = None;
        for n in 1..=1000u64 {
            let claim = format!("v{n}");
            ops.send(op(serde_json::json!({
                "op": "volume", "sid": "s1", "claim": claim, "archive": "/library/a.cbz",
                "sidecar_name": "a.mokuro", "title": "A", "volume_title": "a",
            })))
            .await
            .unwrap();
            // Until it is read and its worker is gone.
            let mut done = false;
            while !(done && matches!(host.phase, Phase::Starting { .. })) {
                let wake = host.next().await;
                host.on_wake(wake).await;
                host.check_size().await;
                done |= all_said(&mut events)
                    .iter()
                    .any(|e| matches!(e, Event::VolumeDone { id, .. } if *id == claim));
            }
            let now = kept(&host);
            let after_one = after_one.get_or_insert_with(|| now.clone());
            assert_eq!(now, *after_one, "after {n} workers");
        }
        assert_eq!(spawner.0.load(Ordering::SeqCst), 1000);
    }
}
