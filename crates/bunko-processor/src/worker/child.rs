//! The worker's side: the session hub of the in-process local processor, driven by
//! frames on its input and saying its events on its output.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bunko_proto::{Event, Op};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::wire::{
    FrameError, FromWorker, Hello, MAX_FRAME_BYTES, ToWorker, WORKER_PROTOCOL, encode_frame,
    read_frame, write_frame,
};
use crate::bench::BenchConfig;
use crate::pipeline::{MachineInfo, PagePipeline};
use crate::session::{Hub, HubControl, Link, LocalLink as LocalPaths};

/// How long the worker gives its sessions to wind down when its input ends without a
/// `leave` (the server is gone; nobody waits for the rest).
const INPUT_END_WAIT: Duration = Duration::from_secs(10);
/// How long the events said before the leave may take to reach the server.
const FLUSH_WAIT: Duration = Duration::from_secs(2);

/// What a worker serves with.
pub struct ChildOptions {
    /// `<storage>/.processing`: where sidecars land, as for the in-process processor.
    pub results_dir: PathBuf,
    /// What `hello` says this machine can run ([`PagePipeline::describe`], taken once
    /// by the caller).
    pub machine: MachineInfo,
    /// Sent in `hello` as is.
    pub report: Value,
    pub bench: BenchConfig,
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
    } = options;
    let hello = FromWorker::Hello(Box::new(Hello {
        protocol: WORKER_PROTOCOL,
        version: super::VERSION.to_string(),
        pid: std::process::id(),
        catalog: machine.catalog,
        host: machine.host,
        report,
    }));
    if let Err(e) = write_frame(&mut output, &hello).await {
        tracing::error!("could not say hello to the server: {e}");
        return;
    }
    let (events_tx, events_rx) = mpsc::unbounded_channel::<Event>();
    // The pause comes as frames and is applied as each arrives, in order with the ops:
    // an op sent after a pause is handled under it.
    let hub = Hub::new(
        pipeline,
        Link::Local(LocalPaths { results_dir }),
        events_tx,
        Arc::new(AtomicBool::new(false)),
        bench,
        HubControl::default(),
        None,
    );
    let flush = CancellationToken::new();
    let writer = tokio::spawn(write_events(output, events_rx, flush.clone(), hub.clone()));
    let mut input = BufReader::new(input);
    let wait = loop {
        let frame = tokio::select! {
            _ = killed.cancelled() => break None,
            frame = read_frame::<_, ToWorker>(&mut input, MAX_FRAME_BYTES) => frame,
        };
        match frame {
            Ok(Some(ToWorker::Op(op))) => hub.handle(op),
            Ok(Some(ToWorker::Pause(state))) => hub.owner_paused(state.as_ref()),
            Ok(Some(ToWorker::Leave { wait_ms })) => break Some(Duration::from_millis(wait_ms)),
            Ok(None) => {
                tracing::info!("the server closed this OCR worker's input: leaving");
                break Some(INPUT_END_WAIT);
            }
            Err(FrameError::NotFrame(line)) => {
                tracing::warn!("ignoring a line from the server that is not a frame: {line}");
            }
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
}

/// Write the hub's events until it is gone, or until `flush`: then only what is already
/// queued (nothing new is said once the hub leaves), and the output is closed. An event
/// too big for a frame fails its session or benchmark ([`too_big`]).
async fn write_events<W: AsyncWrite + Unpin>(
    mut output: W,
    mut events: mpsc::UnboundedReceiver<Event>,
    flush: CancellationToken,
    hub: Arc<Hub>,
) {
    loop {
        let event = tokio::select! {
            biased;
            event = events.recv() => match event {
                Some(event) => event,
                None => break,
            },
            _ = flush.cancelled() => match events.try_recv() {
                Ok(event) => event,
                Err(_) => break,
            },
        };
        let frame = FromWorker::Event(event);
        let line = match (encode_frame(&frame), &frame) {
            (Ok(line), _) => line,
            (Err(e), FromWorker::Event(event)) => match too_big(event, &e, &hub) {
                Some(fatal) => fatal,
                None => continue,
            },
            (Err(_), _) => continue,
        };
        let written = async {
            output.write_all(&line).await?;
            output.flush().await
        };
        // The server is gone: the input ends too, and the worker leaves.
        if written.await.is_err() {
            return;
        }
    }
    let _ = output.shutdown().await;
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
