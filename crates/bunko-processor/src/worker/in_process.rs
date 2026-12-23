//! OCR workers inside the current process, for tests: a [`Spawn`] whose children are
//! tasks talking over in-memory pipes, so the host's whole state machine (and a whole
//! processor, [`crate::ServeOptions::new`]) runs with no process, no GPU and no models ([`crate::fake::FakePipeline`]).
//!
//! A child's pipes behave as a process's do: what it wrote before it ended can still be
//! read, then its output ends; writing to it after it ended fails. [`ChildHandle::crash`]
//! ends one as a `SIGKILL` would (its sessions stop at once and say nothing);
//! [`ChildHandle::crash_slowly`] as a crash whose process takes a while to be reaped.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::child::{ChildOptions, RemoteOptions, run};
use super::host::{ExitInfo, Spawn, Spawned};
use crate::bench::BenchConfig;
use crate::pipeline::PagePipeline;

/// The buffer of each in-memory pipe.
const PIPE_BYTES: usize = 64 * 1024;
/// How long a killed child's task may take to stop by itself before it is aborted.
const DIE_WAIT: Duration = Duration::from_secs(1);
/// The signal a kill reports.
const SIGKILL: i32 = 9;

/// One child's ends of its pipes.
pub struct ChildIo {
    /// Its standard input (frames from the host).
    pub input: DuplexStream,
    /// Its standard output (frames to the host).
    pub output: DuplexStream,
    /// Cancelled when it is killed: it must stop at once and say nothing more.
    pub killed: CancellationToken,
}

/// What a child runs; it exits with the code returned.
pub type ChildMain = Box<dyn FnOnce(ChildIo) -> BoxFuture<'static, i32> + Send>;

/// A child that serves `pipeline` with [`super::serve_child`], as `mokuro-bunko ocr-worker`
/// does (its `hello` reports `pipeline.describe()` taken at its start).
pub fn serving(
    pipeline: Arc<dyn PagePipeline>,
    results_dir: PathBuf,
    bench: BenchConfig,
) -> ChildMain {
    serving_link(pipeline, results_dir, bench, None)
}

/// [`serving`] for a library elsewhere, when `remote` says so.
pub fn serving_link(
    pipeline: Arc<dyn PagePipeline>,
    results_dir: PathBuf,
    bench: BenchConfig,
    remote: Option<RemoteOptions>,
) -> ChildMain {
    Box::new(move |io: ChildIo| {
        Box::pin(async move {
            let options = ChildOptions {
                results_dir,
                machine: pipeline.describe(),
                report: serde_json::Value::Null,
                bench,
                remote,
            };
            run(pipeline, options, io.input, io.output, io.killed).await;
            0
        })
    })
}

/// Starts in-process children: the n-th spawn (from 0) runs what `make(n)` returns, or
/// fails with its error.
pub struct InProcessSpawner {
    #[allow(clippy::type_complexity)]
    make: Mutex<Box<dyn FnMut(usize) -> io::Result<ChildMain> + Send>>,
    children: Mutex<Vec<ChildHandle>>,
}

impl InProcessSpawner {
    pub fn new(
        make: impl FnMut(usize) -> io::Result<ChildMain> + Send + 'static,
    ) -> Arc<InProcessSpawner> {
        Arc::new(InProcessSpawner {
            make: Mutex::new(Box::new(make)),
            children: Mutex::new(Vec::new()),
        })
    }

    /// Every child serves `pipeline` ([`serving`]).
    pub fn serving(
        pipeline: Arc<dyn PagePipeline>,
        results_dir: PathBuf,
        bench: BenchConfig,
    ) -> Arc<InProcessSpawner> {
        InProcessSpawner::new(move |_| {
            Ok(serving(
                pipeline.clone(),
                results_dir.clone(),
                bench.clone(),
            ))
        })
    }

    /// How many children were started.
    pub fn spawned(&self) -> usize {
        self.children.lock().len()
    }

    /// The n-th child started (from 0).
    pub fn child(&self, n: usize) -> Option<ChildHandle> {
        self.children.lock().get(n).cloned()
    }

    /// The child started last.
    pub fn last(&self) -> Option<ChildHandle> {
        self.children.lock().last().cloned()
    }
}

impl Spawn for InProcessSpawner {
    fn spawn(&self) -> BoxFuture<'static, io::Result<Spawned>> {
        let made = {
            let n = self.children.lock().len();
            let mut make = self.make.lock();
            make(n)
        };
        let result = made.map(|main| {
            let mut children = self.children.lock();
            let pid = 1_000_000 + children.len() as u32;
            let (spawned, handle) = start_child(pid, main);
            children.push(handle);
            spawned
        });
        Box::pin(async move { result })
    }
}

fn start_child(pid: u32, main: ChildMain) -> (Spawned, ChildHandle) {
    let (host_in, child_in) = tokio::io::duplex(PIPE_BYTES);
    let (child_out, host_out) = tokio::io::duplex(PIPE_BYTES);
    let killed = CancellationToken::new();
    let gone = CancellationToken::new();
    let by_host = Arc::new(AtomicBool::new(false));
    let slow: Slow = Arc::default();
    let (exit_tx, exit_rx) = watch::channel(None::<ExitInfo>);
    let mut task = tokio::spawn(main(ChildIo {
        input: child_in,
        output: child_out,
        killed: killed.clone(),
    }));
    {
        let (killed, gone, slow) = (killed.clone(), gone.clone(), slow.clone());
        tokio::spawn(async move {
            // A kill wins over whatever the child does about it, as a SIGKILL does.
            let exit = tokio::select! {
                biased;
                _ = killed.cancelled() => {
                    if tokio::time::timeout(DIE_WAIT, &mut task).await.is_err() {
                        task.abort();
                    }
                    let slowly = slow.lock().take();
                    match slowly {
                        // Its pipes end now, its process only later, whatever kills it.
                        Some((after, status)) => {
                            gone.cancel();
                            tokio::time::sleep(after).await;
                            status
                        }
                        None => ExitInfo::signal(SIGKILL),
                    }
                }
                code = &mut task => ExitInfo::code(code.unwrap_or(101)),
            };
            gone.cancel();
            let _ = exit_tx.send(Some(exit));
        });
    }
    let handle = ChildHandle {
        pid,
        killed: killed.clone(),
        by_host: by_host.clone(),
        slow,
        exit: exit_rx,
    };
    let waiting = handle.clone();
    let spawned = Spawned {
        stdin: Box::new(Pipe::new(host_in, &gone)),
        stdout: Box::new(Pipe::new(host_out, &gone)),
        pid: Some(pid),
        exit: Box::pin(async move { waiting.exited().await }),
        kill: Box::new(move || {
            by_host.store(true, Ordering::SeqCst);
            killed.cancel();
        }),
        last_words: Box::new(|| None),
    };
    (spawned, handle)
}

/// How long a child that crashes slowly takes to be reaped, and the status it ends with.
type Slow = Arc<Mutex<Option<(Duration, ExitInfo)>>>;

/// One in-process child.
#[derive(Clone)]
pub struct ChildHandle {
    pid: u32,
    killed: CancellationToken,
    by_host: Arc<AtomicBool>,
    slow: Slow,
    exit: watch::Receiver<Option<ExitInfo>>,
}

impl ChildHandle {
    /// The pid its spawn reported (made up; its `hello` says the test process's).
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// End it now, as a `SIGKILL` from outside would.
    pub fn crash(&self) {
        self.killed.cancel();
    }

    /// Crash it now, its process reaped only `after` from now, ending with `status`
    /// whatever kill it is sent meanwhile (a GPU driver's teardown at exit): its sessions
    /// stop at once and its pipes end, as a crashed process's descriptors close first.
    pub fn crash_slowly(&self, after: Duration, status: ExitInfo) {
        *self.slow.lock() = Some((after, status));
        self.killed.cancel();
    }

    /// Its host killed it.
    pub fn killed_by_host(&self) -> bool {
        self.by_host.load(Ordering::SeqCst)
    }

    pub fn running(&self) -> bool {
        self.exit.borrow().is_none()
    }

    /// Wait for its end.
    pub async fn exited(&self) -> ExitInfo {
        let mut exit = self.exit.clone();
        match exit.wait_for(Option::is_some).await {
            Ok(exit) => {
                let exit: Option<ExitInfo> = *exit;
                exit.unwrap_or_default()
            }
            Err(_) => ExitInfo::default(),
        }
    }
}

/// The host's end of a child's pipe: once the child is gone, what it wrote is still
/// read, then the pipe ends; a write fails.
struct Pipe {
    inner: DuplexStream,
    gone: CancellationToken,
    ended: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl Pipe {
    fn new(inner: DuplexStream, gone: &CancellationToken) -> Pipe {
        Pipe {
            inner,
            gone: gone.clone(),
            ended: Box::pin(gone.clone().cancelled_owned()),
        }
    }

    fn broken() -> io::Error {
        io::Error::new(io::ErrorKind::BrokenPipe, "the OCR worker is gone")
    }
}

impl AsyncRead for Pipe {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Pending if self.ended.as_mut().poll(cx).is_ready() => Poll::Ready(Ok(())),
            other => other,
        }
    }
}

impl AsyncWrite for Pipe {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.gone.is_cancelled() {
            return Poll::Ready(Err(Pipe::broken()));
        }
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Pending if self.ended.as_mut().poll(cx).is_ready() => {
                Poll::Ready(Err(Pipe::broken()))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.gone.is_cancelled() {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.gone.is_cancelled() {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
