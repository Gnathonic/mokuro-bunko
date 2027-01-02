//! Deadlines on every wait for a client. A client that goes silent in the middle of a
//! request, or stops reading its response, would otherwise hold its connection, its
//! task and whatever the response has open (a file, a cloud volume's spool file) until
//! the server stops.
//!
//! Both limits count time without progress they can see, never the time a transfer takes:
//! - a request body moves when a piece of it reaches the handler; under TLS that is a
//!   whole record, so a client that needs longer than the limit for one is cut off;
//! - a response moves when a write to the connection goes through, or, where the system
//!   tells how much it still holds ([`Untaken`]), when that has become less. Elsewhere a
//!   client that takes data too slowly for a single write to go through is cut off.
//!
//! The client is whoever is connected here. Behind a proxy that is the proxy: it may take
//! a response faster than its own client does or keep it for a client that is gone, so
//! nothing here holds for what is behind one.

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bunko_core::BodyStalled;
use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};

/// The longest silence in the middle of a request body: the figure uploads have always
/// had. The client is told and can send it again: 408, but never to a WebDAV request. There
/// an upload keeps the 422 it always had for this, and the rest, which had no limit
/// before, get the 400 of a body that could not be read.
pub const BODY_STALL: Duration = Duration::from_secs(120);

/// The longest a response may wait for a write to go through. What it is for is a response
/// held for good, so it is generous: a phone that sleeps or loses its network for a few
/// minutes goes on where it was, if its connection lived through that. On Linux a queue
/// that has drained since the last look ([`Untaken`]) gives it another ten minutes. A
/// client slower than that is cut off.
pub const SEND_STALL: Duration = Duration::from_secs(600);

/// The target of the event that a write has started to wait for its client.
pub const WAITS: &str = "bunko_server::stall::waits";

/// The longest wait for a request's head, from the first byte on or from the connection
/// (also between two requests).
pub const HEAD_WAIT: Duration = Duration::from_secs(30);

/// How long a connection may be quiet before TCP asks whether the client is still there,
/// how often it asks again, and how many unanswered questions end the connection. A
/// second line for a client that vanished while nothing was being sent (while something
/// is, the system asks nothing): a WebSocket whose other end lost its power.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
const KEEPALIVE_EVERY: Duration = Duration::from_secs(20);
const KEEPALIVE_PROBES: u32 = 4;

/// The limits one listener holds its clients to.
#[derive(Debug, Clone, Copy)]
pub struct ClientLimits {
    /// The longest silence in the middle of a request body.
    pub body: Duration,
    /// The longest wait for a client that takes nothing of what is sent.
    pub send: Duration,
    /// The longest wait for a request's head.
    pub head: Duration,
}

impl Default for ClientLimits {
    fn default() -> Self {
        Self {
            body: BODY_STALL,
            send: SEND_STALL,
            head: HEAD_WAIT,
        }
    }
}

/// Turn TCP keepalive on for an accepted connection.
pub(crate) fn keepalive(stream: &TcpStream) {
    let ask = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_EVERY)
        .with_retries(KEEPALIVE_PROBES);
    if let Err(e) = socket2::SockRef::from(stream).set_tcp_keepalive(&ask) {
        tracing::debug!("TCP keepalive could not be set: {e}");
    }
}

/// A timer that runs only while something waits for the client.
struct Patience {
    limit: Duration,
    timer: Option<Pin<Box<Sleep>>>,
    running: bool,
}

impl Patience {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            timer: None,
            running: false,
        }
    }

    /// Progress: the next wait starts from zero.
    fn progress(&mut self) {
        self.running = false;
    }

    /// Still waiting: ready once that has lasted for the limit.
    fn poll_over(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let limit = self.limit;
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        if !self.running {
            timer.as_mut().reset(Instant::now() + limit);
            self.running = true;
        }
        timer.as_mut().poll(cx)
    }
}

/// A request body that fails ([`BodyStalled`]) when a handler has waited for its next bytes
/// for too long.
/// Nothing runs while no handler asks for them, so a WebSocket, a request without a body
/// and a long answer are untouched, and every handler that reads a body is covered.
pub(crate) struct StallLimitedBody<B> {
    inner: B,
    patience: Patience,
}

impl<B> StallLimitedBody<B> {
    pub(crate) fn new(inner: B, limit: Duration) -> Self {
        Self {
            inner,
            patience: Patience::new(limit),
        }
    }
}

impl<B> Body for StallLimitedBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<axum::BoxError>,
{
    type Data = Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::BoxError>>> {
        let this = self.get_mut();
        if let Poll::Ready(frame) = Pin::new(&mut this.inner).poll_frame(cx) {
            this.patience.progress();
            return Poll::Ready(frame.map(|f| f.map_err(Into::into)));
        }
        ready!(this.patience.poll_over(cx));
        Poll::Ready(Some(Err(BodyStalled(this.patience.limit).into())))
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// What is written to a stream and not yet taken by the other end.
pub(crate) trait Untaken {
    /// `None` where the platform does not say, or the question fails.
    fn untaken(&self) -> Option<usize>;
}

impl Untaken for TcpStream {
    /// Linux calls a socket writable again only once a third of its send buffer is free,
    /// which can be over a megabyte: on a very slow link the client takes data for
    /// minutes before a write goes through. The unacknowledged bytes tell that client
    /// from one that takes nothing. How much the other hosts let drain before a writer
    /// wakes is theirs to choose, and not asked here.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn untaken(&self) -> Option<usize> {
        use std::os::fd::AsRawFd;
        let mut n: libc::c_int = 0;
        // SAFETY: TIOCOUTQ writes one int through the pointer, which outlives the call;
        // the descriptor is this open socket's.
        let rc = unsafe { libc::ioctl(self.as_raw_fd(), libc::TIOCOUTQ, &mut n) };
        (rc == 0).then_some(n.max(0) as usize)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn untaken(&self) -> Option<usize> {
        None
    }
}

#[cfg(test)]
impl Untaken for tokio::io::DuplexStream {
    fn untaken(&self) -> Option<usize> {
        None
    }
}

/// A connection whose writes fail when the client has taken nothing for too long. It
/// wraps the socket below TLS, so an encrypted connection is held to the same limit.
/// Where the system tells what it still holds, that is looked at once per limit, so a
/// client that stops is cut off after one limit, or nearly two when it still took
/// something early in the first.
///
/// There is no limit on reads here: hyper keeps a read open during every handler and
/// every download to notice a client that leaves, so silence there is ordinary.
pub(crate) struct SendStall<S> {
    inner: S,
    patience: Patience,
    /// [`Untaken`] when the running wait started or last saw progress.
    left: Option<usize>,
}

impl<S: Untaken> SendStall<S> {
    pub(crate) fn new(inner: S, limit: Duration) -> Self {
        Self {
            inner,
            patience: Patience::new(limit),
            left: None,
        }
    }

    /// `got` is the inner stream's answer to a write: a finished one is progress, a
    /// pending one waits at most the limit.
    fn watch<T>(&mut self, cx: &mut Context<'_>, got: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if got.is_ready() {
            self.patience.progress();
            return got;
        }
        if !self.patience.running {
            self.left = self.inner.untaken();
            tracing::trace!(target: WAITS, "a write waits for the client");
        }
        loop {
            ready!(self.patience.poll_over(cx));
            // No write went through, but the client took some of what was sent before.
            let left = self.inner.untaken();
            if matches!((left, self.left), (Some(now), Some(before)) if now < before) {
                self.left = left;
                self.patience.progress();
                continue;
            }
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "the client took nothing for {} s",
                    self.patience.limit.as_secs()
                ),
            )));
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for SendStall<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Untaken + Unpin> AsyncWrite for SendStall<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let got = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.watch(cx, got)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let got = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.watch(cx, got)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // A socket's flush is always done and is no sign of the client: only a pending
        // one (another kind of stream) is watched.
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Pending => this.watch(cx, Poll::Pending),
            done => done,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// A body that hands out one byte after each of `waits`, then nothing for good.
    fn slow_body(waits: Vec<Duration>) -> axum::body::Body {
        let chunks = futures_util::stream::unfold(waits.into_iter(), |mut waits| async move {
            match waits.next() {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
            Some((Ok::<_, io::Error>(Bytes::from_static(b"x")), waits))
        });
        axum::body::Body::from_stream(chunks)
    }

    /// An upload may take as long as it likes while bytes keep coming, however far
    /// apart; only silence for the whole limit ends it.
    #[tokio::test(start_paused = true)]
    async fn a_body_is_cut_off_after_silence_and_never_for_its_length() {
        let limit = Duration::from_secs(120);
        let mut body = StallLimitedBody::new(slow_body(vec![Duration::from_secs(119); 50]), limit);
        let t0 = Instant::now();
        for _ in 0..50 {
            assert!(body.frame().await.unwrap().is_ok());
        }
        assert_eq!(t0.elapsed().as_secs(), 50 * 119);
        // Time in which no handler asks for the body counts for nothing.
        tokio::time::sleep(limit * 10).await;
        let t0 = Instant::now();
        let e = body.frame().await.unwrap().unwrap_err();
        assert_eq!(t0.elapsed().as_secs(), 120);
        assert!(BodyStalled::caused(&*e), "{e}");
    }

    /// A pipe that says how much of what was written the "kernel" still holds.
    struct Pipe(DuplexStream, Arc<AtomicUsize>);

    impl Untaken for Pipe {
        fn untaken(&self) -> Option<usize> {
            Some(self.1.load(Ordering::SeqCst))
        }
    }
    impl AsyncRead for Pipe {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for Pipe {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
        }
        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().0).poll_flush(cx)
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
        }
    }

    /// A client that takes a little all the time, but never enough for a write to go
    /// through, goes on for as long as the system tells of it. Where it does not, or
    /// cannot, the client is cut off at the limit.
    #[tokio::test(start_paused = true)]
    async fn a_slow_drain_goes_on_only_where_the_system_tells_of_it() {
        for (told, cut_off) in [(true, false), (false, true)] {
            let (near, _far) = tokio::io::duplex(1);
            let held = Arc::new(AtomicUsize::new(1_000_000));
            let drain = tokio::spawn({
                let held = held.clone();
                async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        held.fetch_sub(100, Ordering::SeqCst);
                    }
                }
            });
            let write = async {
                if told {
                    let mut conn = SendStall::new(Pipe(near, held), SEND_STALL);
                    conn.write_all(b"xx").await
                } else {
                    // Of this kind of stream nothing is known.
                    let mut conn = SendStall::new(near, SEND_STALL);
                    conn.write_all(b"xx").await
                }
            };
            let t0 = Instant::now();
            let got = tokio::time::timeout(SEND_STALL * 5, write).await;
            drain.abort();
            if cut_off {
                assert!(matches!(got, Ok(Err(_))), "{got:?}");
                assert_eq!(t0.elapsed(), SEND_STALL);
            } else {
                assert!(got.is_err(), "still going on: {got:?}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_is_cut_off_when_the_client_takes_nothing_and_never_for_its_length() {
        let limit = Duration::from_secs(120);
        let held = Arc::new(AtomicUsize::new(1000));
        let (near, mut far) = tokio::io::duplex(1);
        let mut conn = SendStall::new(Pipe(near, held.clone()), limit);
        // One byte every 119 s: a transfer of any length.
        let t0 = Instant::now();
        let reader = tokio::spawn(async move {
            for _ in 0..50 {
                tokio::time::sleep(Duration::from_secs(119)).await;
                far.read_u8().await.unwrap();
            }
            far
        });
        conn.write_all(&[0u8; 51]).await.unwrap();
        assert_eq!(t0.elapsed().as_secs(), 50 * 119);
        let _far = reader.await.unwrap();
        // The pipe is full. An idle connection, with nothing to send, has no limit.
        tokio::time::sleep(limit * 10).await;
        // No write goes through, but the client still takes what was sent before.
        let t0 = Instant::now();
        let taking = tokio::spawn({
            let held = held.clone();
            async move {
                for _ in 0..5 {
                    tokio::time::sleep(Duration::from_secs(100)).await;
                    held.fetch_sub(1, Ordering::SeqCst);
                }
            }
        });
        let e = conn.write_all(b"x").await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        taking.await.unwrap();
        // The last byte was taken at 500 s, seen at 600 s, and nothing followed.
        assert_eq!(t0.elapsed().as_secs(), 720);
        // Silence from the start: one limit.
        let t0 = Instant::now();
        conn.patience.progress();
        assert!(conn.write_all(b"x").await.is_err());
        assert_eq!(t0.elapsed().as_secs(), 120);
    }
}
