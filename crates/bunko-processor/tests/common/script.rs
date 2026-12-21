//! OCR workers whose part a test plays, frame by frame.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bunko_processor::worker::in_process::{ChildIo, ChildMain, InProcessSpawner};
use bunko_processor::worker::wire::{
    FromWorker, Hello, MAX_FRAME_BYTES, ToWorker, WORKER_PROTOCOL, read_frame, write_frame,
};
use bunko_processor::{FakePipeline, PagePipeline};
use bunko_proto::Event;
use tokio::io::{BufReader, DuplexStream};
use tokio::sync::{mpsc, oneshot};

/// Long enough never to be what fires first on paused time, short enough that a test
/// waiting for something that never comes fails at once instead of hanging.
pub const NEVER: Duration = Duration::from_secs(24 * 3600);

/// A child the test speaks for.
pub struct Script {
    pub from_host: BufReader<DuplexStream>,
    pub to_host: DuplexStream,
    pub quit: Option<oneshot::Sender<i32>>,
}

/// The same on real time: long for a busy machine, short for whoever waits for the test.
pub const SOON: Duration = Duration::from_secs(20);

impl Script {
    pub async fn recv(&mut self) -> Option<ToWorker> {
        self.recv_within(NEVER).await
    }

    pub async fn recv_within(&mut self, wait: Duration) -> Option<ToWorker> {
        tokio::time::timeout(
            wait,
            read_frame::<_, ToWorker>(&mut self.from_host, MAX_FRAME_BYTES),
        )
        .await
        .expect("the host said nothing")
        .unwrap()
    }

    pub async fn expect(&mut self, frame: ToWorker) {
        assert_eq!(self.recv().await, Some(frame));
    }

    pub async fn send(&mut self, frame: FromWorker) {
        write_frame(&mut self.to_host, &frame).await.unwrap();
    }

    pub async fn say(&mut self, event: Event) {
        self.send(FromWorker::Event(event)).await;
    }

    pub async fn hello(&mut self) {
        self.send(FromWorker::Hello(Box::new(hello(
            bunko_processor::worker::VERSION,
        ))))
        .await;
    }

    /// Exit with `code` (its pipes close).
    pub fn exit(&mut self, code: i32) {
        if let Some(quit) = self.quit.take() {
            let _ = quit.send(code);
        }
    }
}

pub fn hello(version: &str) -> Hello {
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

pub fn scripted_main(tx: mpsc::UnboundedSender<Script>) -> ChildMain {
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
pub fn scripted() -> (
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

pub async fn next_child(children: &mut mpsc::UnboundedReceiver<Script>) -> Script {
    next_child_within(children, NEVER).await
}

pub async fn next_child_within(
    children: &mut mpsc::UnboundedReceiver<Script>,
    wait: Duration,
) -> Script {
    tokio::time::timeout(wait, children.recv())
        .await
        .expect("no child started")
        .unwrap()
}
