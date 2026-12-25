//! The worker's side: the session hub of the in-process local processor, driven by
//! frames on its input and saying its events on its output.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bunko_control::PauseState;
use bunko_proto::{Event, Op};
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::wire::{
    FrameError, FromWorker, Hello, LibraryLink, MAX_FRAME_BYTES, ToWorker, WORKER_PROTOCOL,
    encode_frame, read_frame, write_frame,
};
use crate::bench::BenchConfig;
use crate::client::{LibraryClient, http_client};
use crate::fetch::{ArchiveFetcher, FetchTiming};
use crate::pipeline::{MachineInfo, PagePipeline};
use crate::session::{Hub, HubControl, Link, LocalLink as LocalPaths, RemoteLink};
use crate::spool::ArchiveSpool;

/// How long the worker gives its sessions to wind down when its input ends without a
/// `leave` (the server is gone; nobody waits for the rest).
const INPUT_END_WAIT: Duration = Duration::from_secs(10);
/// How long the events said before the leave may take to reach the server.
const FLUSH_WAIT: Duration = Duration::from_secs(2);
/// How often archives kept too long are looked for.
const EXPIRE_EVERY: Duration = Duration::from_secs(1);

/// What a worker serves with.
pub struct ChildOptions {
    /// `<storage>/.processing`: where sidecars land, as for the in-process processor
    /// (a processor's worker: where they wait for their upload).
    pub results_dir: PathBuf,
    /// What `hello` says this machine can run ([`PagePipeline::describe`], taken once
    /// by the caller).
    pub machine: MachineInfo,
    /// Sent in `hello` as is.
    pub report: Value,
    pub bench: BenchConfig,
    /// A processor's worker: archives are downloaded from the library and sidecars
    /// uploaded to it, once a `library` frame says how. None: the library's own, whose
    /// archives are read in place.
    pub remote: Option<RemoteOptions>,
}

/// How a processor's worker keeps the archives it downloads.
#[derive(Debug, Clone)]
pub struct RemoteOptions {
    /// The processor's storage (archives too big for memory go there).
    pub storage: PathBuf,
    /// `processor.archive_memory_mb`.
    pub archive_memory_mb: u64,
    /// Archives kept for a volume's next job: one per session slot.
    pub kept_archives: usize,
    pub timing: FetchTiming,
}

/// A processor's worker connected to its library.
struct Remote {
    link: Box<RemoteLink>,
    spool: Arc<ArchiveSpool>,
    /// The library refused the account for a download.
    lost: CancellationToken,
}

impl RemoteOptions {
    fn connect(self, work: PathBuf, library: &LibraryLink) -> Result<Remote, String> {
        let client = LibraryClient::for_link(library).map_err(|e| e.to_string())?;
        let http = http_client(&client.tls(), self.timing.connect_timeout, false)
            .map_err(|e| e.to_string())?;
        let spool = Arc::new(
            ArchiveSpool::new(&self.storage, self.archive_memory_mb).keeping(self.kept_archives),
        );
        // What a worker that was killed left there: the one before is gone (none is started
        // while it runs), and this one has taken no work yet.
        spool.sweep();
        let _ = std::fs::remove_dir_all(&work);
        let lost = CancellationToken::new();
        Ok(Remote {
            link: Box::new(RemoteLink {
                fetcher: ArchiveFetcher::new(
                    http,
                    client.url(),
                    client.credentials(),
                    spool.clone(),
                    self.timing,
                ),
                client,
                results: library.results.clone(),
                work,
                lost: lost.clone(),
            }),
            spool,
            lost,
        })
    }
}

/// Serve one server over `input` / `output` until it says `leave` or closes `input`:
/// `hello` first, then ops in and events out, with the local link's semantics
/// ([`crate::local`]). Returns once the sessions wound down (bounded by the leave's
/// wait) and the events said before the leave were written.
pub async fn serve_child<R, W>(
    pipeline: Arc<dyn PagePipeline>,
    options: ChildOptions,
    input: R,
    output: W,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    run(pipeline, options, input, output, CancellationToken::new()).await;
}

/// [`serve_child`], stopping at once and silently when `killed` is cancelled (an
/// in-process stand-in for a worker process that is killed).
pub(crate) async fn run<R, W>(
    pipeline: Arc<dyn PagePipeline>,
    options: ChildOptions,
    input: R,
    mut output: W,
    killed: CancellationToken,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let ChildOptions {
        results_dir,
        machine,
        report,
        bench,
        remote,
    } = options;
    let mut host = machine.host;
    crate::bench::announce(&mut host);
    let hello = FromWorker::Hello(Box::new(Hello {
        protocol: WORKER_PROTOCOL,
        version: super::VERSION.to_string(),
        pid: std::process::id(),
        catalog: machine.catalog,
        host,
        report,
    }));
    if let Err(e) = write_frame(&mut output, &hello).await {
        tracing::error!("could not say hello to the server: {e}");
        return;
    }
    let mut input = BufReader::new(input);
    // A processor's worker first hears where its archives come from; a pause that comes
    // before is applied once there is something to pause.
    let mut pause_before = None;
    let (link, spool, lost) = match remote {
        None => (Link::Local(LocalPaths { results_dir }), None, None),
        Some(remote) => {
            let library = tokio::select! {
                _ = killed.cancelled() => return,
                library = wait_for_library(&mut input, &mut pause_before) => library,
            };
            let Some(library) = library else {
                return;
            };
            match remote.connect(results_dir, &library) {
                Ok(r) => (Link::Remote(r.link), Some(r.spool), Some(r.lost)),
                Err(reason) => {
                    tracing::error!("this OCR worker cannot reach the library: {reason}");
                    let _ = write_frame(&mut output, &FromWorker::Lost { reason }).await;
                    return;
                }
            }
        }
    };
    let (events_tx, events_rx) = mpsc::unbounded_channel::<Event>();
    // The pause comes as frames and is applied as each arrives, in order with the ops:
    // an op sent after a pause is handled under it.
    let hub = Hub::new(
        pipeline,
        link,
        events_tx,
        Arc::new(AtomicBool::new(false)),
        bench,
        HubControl::default(),
    );
    if pause_before.is_some() {
        hub.owner_paused(pause_before.as_ref());
    }
    let gone = CancellationToken::new();
    if let Some(spool) = spool.clone() {
        let gone = gone.clone();
        tokio::spawn(async move {
            while tokio::time::timeout(EXPIRE_EVERY, gone.cancelled())
                .await
                .is_err()
            {
                spool.expire_idle_kept();
            }
        });
    }
    let flush = CancellationToken::new();
    let writer = tokio::spawn(write_events(
        output,
        events_rx,
        flush.clone(),
        lost,
        hub.clone(),
    ));
    let wait = loop {
        let frame = tokio::select! {
            _ = killed.cancelled() => break None,
            frame = read_frame::<_, ToWorker>(&mut input, MAX_FRAME_BYTES) => frame,
        };
        match frame {
            Ok(Some(ToWorker::Op(op))) => hub.handle(op),
            Ok(Some(ToWorker::Pause(state))) => hub.owner_paused(state.as_ref()),
            Ok(Some(ToWorker::Library(_))) => {
                tracing::warn!("the library of this OCR worker was already named: ignored");
            }
            Ok(Some(ToWorker::Leave { wait_ms })) => break Some(Duration::from_millis(wait_ms)),
            Ok(None) => {
                tracing::info!("the server closed this OCR worker's input: leaving");
                break Some(INPUT_END_WAIT);
            }
            Err(FrameError::NotFrame(line)) => not_a_frame(&line),
            Err(e) => {
                tracing::error!("could not read from the server ({e}): leaving");
                break Some(INPUT_END_WAIT);
            }
        }
    };
    match wait {
        Some(wait) => {
            hub.leave(wait).await;
            flush.cancel();
            let mut writer = writer;
            if tokio::time::timeout(FLUSH_WAIT, &mut writer).await.is_err() {
                writer.abort();
            }
        }
        None => {
            writer.abort();
            hub.leave(Duration::ZERO).await;
        }
    }
    gone.cancel();
    if let Some(spool) = spool {
        spool.clear_kept();
    }
}

/// Log a line that is no frame, but never one that may hold the account.
fn not_a_frame(line: &str) {
    if line.contains("password") {
        tracing::warn!("ignoring a line from the server that is not a frame");
    } else {
        tracing::warn!("ignoring a line from the server that is not a frame: {line}");
    }
}

/// Read until the library is named, keeping the last pause said meanwhile. None: told
/// to leave (or its input ended) first.
async fn wait_for_library<R: AsyncRead + Unpin>(
    input: &mut BufReader<R>,
    pause: &mut Option<PauseState>,
) -> Option<Box<LibraryLink>> {
    loop {
        match read_frame::<_, ToWorker>(input, MAX_FRAME_BYTES).await {
            Ok(Some(ToWorker::Library(library))) => return Some(library),
            Ok(Some(ToWorker::Pause(state))) => *pause = state,
            Ok(Some(ToWorker::Op(op))) => {
                tracing::error!("an op before this OCR worker knows its library: dropped {op:?}");
            }
            Ok(Some(ToWorker::Leave { .. })) | Ok(None) => return None,
            Err(FrameError::NotFrame(line)) => not_a_frame(&line),
            Err(e) => {
                tracing::error!("could not read from the server ({e}): leaving");
                return None;
            }
        }
    }
}

/// Write the hub's events until it is gone, or until `flush`: then only what is already
/// queued (nothing new is said once the hub leaves), and the output is closed. An event
/// too big for a frame fails its session or benchmark ([`too_big`]).
///
/// The hub never waits to say something, so its events are taken as they come, also
/// while a write waits for a server that does not read: what waits is held here, and
/// bounded ([`PROGRESS_QUEUED_MAX`]).
async fn write_events<W: AsyncWrite + Unpin + Send + 'static>(
    output: W,
    mut events: mpsc::UnboundedReceiver<Event>,
    flush: CancellationToken,
    lost: Option<CancellationToken>,
    hub: Arc<Hub>,
) {
    // Said once: the hub says nothing more by then.
    let mut lost = lost;
    let mut queue = Backlog::default();
    let mut output = Some(output);
    // The write under way; it hands the output back when done.
    let mut writing: Option<BoxFuture<'static, std::io::Result<W>>> = None;
    let mut taking = true;
    loop {
        if writing.is_none()
            && let Some(line) = queue.pop()
            && let Some(mut out) = output.take()
        {
            writing = Some(Box::pin(async move {
                out.write_all(&line).await?;
                out.flush().await?;
                Ok(out)
            }));
        }
        if writing.is_none() && !taking {
            break;
        }
        tokio::select! {
            biased;
            written = async {
                match writing.as_mut() {
                    Some(w) => w.await,
                    None => std::future::pending().await,
                }
            } => match written {
                Ok(out) => {
                    output = Some(out);
                    writing = None;
                }
                // The server is gone: the input ends too, and the worker leaves.
                Err(_) => return,
            },
            event = events.recv(), if taking => match event {
                Some(event) => queue.push(event, &hub),
                None => taking = false,
            },
            _ = async {
                match &lost {
                    Some(lost) => lost.cancelled().await,
                    None => std::future::pending().await,
                }
            }, if taking => {
                lost = None;
                queue.push_lost("the library refused this account for a download");
            }
            _ = flush.cancelled(), if taking => {
                while let Ok(event) = events.try_recv() {
                    queue.push(event, &hub);
                }
                taking = false;
            }
        }
    }
    if let Some(mut out) = output {
        let _ = out.shutdown().await;
    }
}

/// While this many events wait for the output, new progress events (`page`, `stats`,
/// `bench_progress`) are dropped: a later one says as much, and they are what a busy
/// session says most. Every other event is kept: a handful per volume and per session,
/// so what waits is bounded by the sessions' volumes (themselves bounded by what the
/// server hands out) plus this. A `bench_progress` that says the benchmark's phase
/// (`loading` a model, `measuring` a trial) is kept too: no later event repeats it, and
/// the library's watchdog judges the benchmark's silence by it (one per model load).
const PROGRESS_QUEUED_MAX: usize = 1024;

/// Whether `event` is progress a later event repeats, which may be dropped while the
/// output is behind ([`PROGRESS_QUEUED_MAX`]).
fn droppable(event: &Event) -> bool {
    match event {
        Event::Page { .. } | Event::Stats { .. } => true,
        Event::BenchProgress { detail, .. } => !detail.contains_key("phase"),
        _ => false,
    }
}

/// The encoded events that wait for the output, oldest first.
#[derive(Default)]
struct Backlog {
    lines: std::collections::VecDeque<Vec<u8>>,
    /// Progress events dropped since the backlog was last empty.
    dropped: u64,
}

impl Backlog {
    fn push(&mut self, event: Event, hub: &Arc<Hub>) {
        if droppable(&event) && self.lines.len() >= PROGRESS_QUEUED_MAX {
            if self.dropped == 0 {
                tracing::warn!(
                    "the server reads this OCR worker's events slowly: progress events are dropped until it catches up"
                );
            }
            self.dropped += 1;
            return;
        }
        let frame = FromWorker::Event(event);
        let line = match (encode_frame(&frame), &frame) {
            (Ok(line), _) => line,
            (Err(e), FromWorker::Event(event)) => match too_big(event, &e, hub) {
                Some(fatal) => fatal,
                None => return,
            },
            (Err(_), _) => return,
        };
        self.lines.push_back(line);
    }

    fn push_lost(&mut self, reason: &str) {
        let frame = FromWorker::Lost {
            reason: reason.to_string(),
        };
        if let Ok(line) = encode_frame(&frame) {
            self.lines.push_back(line);
        }
    }

    fn pop(&mut self) -> Option<Vec<u8>> {
        let line = self.lines.pop_front();
        if self.lines.is_empty() && self.dropped > 0 {
            tracing::info!(
                "the server caught up with this OCR worker's events ({} progress events dropped)",
                self.dropped
            );
            self.dropped = 0;
        }
        line
    }
}

/// An event that cannot be sent (`e`: over the frame cap): the session or benchmark it
/// is about is cancelled (it says nothing more but its `exit`), and the `fatal` to send
/// instead is returned, so the server learns why it ended rather than waiting for what
/// never comes. An event about neither is logged and dropped.
fn too_big(event: &Event, e: &std::io::Error, hub: &Arc<Hub>) -> Option<Vec<u8>> {
    let (id, cancel) = match event {
        Event::BenchReady { bid, .. }
        | Event::BenchProgress { bid, .. }
        | Event::BenchTrial { bid, .. }
        | Event::BenchDone { bid, .. } => (
            bid.clone(),
            Op::Cancel {
                sid: None,
                claim: None,
                bid: Some(bid.clone()),
            },
        ),
        other => match other.sid() {
            Some(sid) => (
                sid.to_string(),
                Op::Cancel {
                    sid: Some(sid.to_string()),
                    claim: None,
                    bid: None,
                },
            ),
            None => {
                tracing::error!("an event could not be sent to the server and was dropped: {e}");
                return None;
            }
        },
    };
    let error = format!("this OCR worker could not send an event of {id} ({e}), so it ends");
    tracing::error!("{error}");
    hub.handle(cancel);
    encode_frame(&FromWorker::Event(Event::Fatal { sid: id, error })).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (finding #10 of the benchmark review): behind a full backlog the
    /// `bench_progress` that said a later model load (or the measuring after it) was
    /// dropped like any page count, and the library judged the benchmark's silence by
    /// a phase it never heard of.
    #[test]
    fn a_benchmarks_phase_is_never_dropped_behind_a_slow_server() {
        let progress = |detail: serde_json::Value| Event::BenchProgress {
            bid: "bench-1".into(),
            detail: detail.as_object().unwrap().clone(),
        };
        assert!(!droppable(&progress(
            serde_json::json!({"phase": "loading"})
        )));
        assert!(!droppable(&progress(
            serde_json::json!({"phase": "measuring"})
        )));
        assert!(droppable(&progress(
            serde_json::json!({"trial": 2, "pages_done": 40})
        )));
        assert!(!droppable(&Event::BenchTrial {
            bid: "bench-1".into(),
            detail: Default::default(),
        }));
    }
}
