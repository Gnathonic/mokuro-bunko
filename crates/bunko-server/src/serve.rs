//! The HTTP(S) listener: hyper 1 with HTTP/1.1, optional rustls, graceful shutdown on
//! SIGINT/SIGTERM (0.5.2 only handled Ctrl+C, so `docker stop` skipped all cleanup).

use axum::Router;
use axum::extract::ConnectInfo;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower::Service;
use tracing::{debug, info, warn};

use crate::stall::{self, ClientLimits, SendStall, StallLimitedBody, Untaken};

/// Peer address of the connection, inserted into every request's extensions.
pub type PeerAddr = ConnectInfo<SocketAddr>;

/// The connection is TLS (inserted into the extensions of every request on one): the
/// request's own origin is `https://`.
#[derive(Debug, Clone, Copy)]
pub struct Tls;

/// The request came over a TLS connection ([`Tls`]).
pub fn is_tls(extensions: &http::Extensions) -> bool {
    extensions.get::<Tls>().is_some()
}

/// Resolve when SIGINT or SIGTERM arrives.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

/// Most connections served at once.
pub const MAX_CONNECTIONS: usize = 1024;

/// Serve `app` on `listener` until `stop` is cancelled; open connections get
/// `grace` to finish. Long-lived connections (processor WebSockets, downloads) are
/// cut at the end of the grace period.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    stop: CancellationToken,
    grace: Duration,
) -> std::io::Result<()> {
    serve_with(listener, app, tls, stop, grace, None).await
}

/// [`serve`], counting open connections in `gauges` (the analytics' host view).
pub async fn serve_with(
    listener: TcpListener,
    app: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    stop: CancellationToken,
    grace: Duration,
    gauges: Option<Arc<crate::analytics::Gauges>>,
) -> std::io::Result<()> {
    serve_limited(
        listener,
        app,
        tls,
        stop,
        grace,
        gauges,
        ClientLimits::default(),
    )
    .await
}

/// [`serve_with`], holding clients to `limits` ([`crate::stall`]).
pub async fn serve_limited(
    listener: TcpListener,
    app: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    stop: CancellationToken,
    grace: Duration,
    gauges: Option<Arc<crate::analytics::Gauges>>,
    limits: ClientLimits,
) -> std::io::Result<()> {
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    let tracker = tokio_util::task::TaskTracker::new();
    let conn_stop = CancellationToken::new();
    // Last resort: the connections still serving when the shutdown's waits run out
    // are dropped (their responses with them) before this returns, so every response
    // records (as aborted) before the analytics write their last window.
    let conn_abort = CancellationToken::new();
    // Bounded concurrency: past this many open connections, accepting waits (the
    // kernel backlog queues new clients) instead of growing memory without limit.
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = tokio::select! {
            p = slots.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => break },
            _ = stop.cancelled() => break,
        };
        let (stream, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(v) => v,
                Err(e) => {
                    // EMFILE and friends: back off rather than spin.
                    warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = stop.cancelled() => break,
        };
        let _ = stream.set_nodelay(true);
        stall::keepalive(&stream);
        let open = gauges.as_ref().map(|g| g.connection());
        let conn = serve_stream(
            stream,
            peer,
            app.clone(),
            acceptor.clone(),
            limits,
            conn_stop.clone(),
            conn_abort.clone(),
        );
        tracker.spawn(async move {
            let _permit = permit;
            let _open = open;
            conn.await;
        });
    }
    info!("Shutting down...");
    tracker.close();
    if tokio::time::timeout(grace, tracker.wait()).await.is_err() {
        conn_stop.cancel();
        if tokio::time::timeout(Duration::from_secs(2), tracker.wait())
            .await
            .is_err()
        {
            conn_abort.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(1), tracker.wait()).await;
        }
    }
    Ok(())
}

/// One client's connection, from its first byte to its last.
async fn serve_stream<S>(
    stream: S,
    peer: SocketAddr,
    app: Router,
    acceptor: Option<tokio_rustls::TlsAcceptor>,
    limits: ClientLimits,
    stop: CancellationToken,
    abort: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Untaken + Unpin + Send + 'static,
{
    let stream = SendStall::new(stream, limits.send);
    let tls = acceptor.is_some();
    let svc = hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(ConnectInfo(peer));
        if tls {
            req.extensions_mut().insert(Tls);
        }
        let mut app = app.clone();
        // Every handler reads its body through the stall limit.
        let req = req.map(|body| axum::body::Body::new(StallLimitedBody::new(body, limits.body)));
        async move { app.call(req).await }
    });
    let result = match acceptor {
        Some(acceptor) => {
            match tokio::time::timeout(Duration::from_secs(15), acceptor.accept(stream)).await {
                Ok(Ok(tls)) => serve_conn(TokioIo::new(tls), svc, limits.head, stop, abort).await,
                Ok(Err(e)) => {
                    debug!("TLS handshake with {peer} failed: {e}");
                    return;
                }
                Err(_) => return,
            }
        }
        None => serve_conn(TokioIo::new(stream), svc, limits.head, stop, abort).await,
    };
    if let Err(e) = result {
        debug!("connection {peer}: {e}");
    }
}

/// HTTP/1.1 only (as 0.5.2), by hyper's own HTTP/1 server: hyper-util's automatic one
/// looks for HTTP/2 whatever it is told once upgrades are on, and an HTTP/2 client that
/// gives a response no credit leaves the socket writable, out of [`SendStall`]'s sight.
async fn serve_conn<I, S>(
    io: I,
    svc: S,
    head: Duration,
    stop: CancellationToken,
    abort: CancellationToken,
) -> hyper::Result<()>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    S: hyper::service::HttpService<
            hyper::body::Incoming,
            ResBody = axum::body::Body,
            Error = std::convert::Infallible,
        >,
{
    let conn = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(head)
        .keep_alive(true)
        .serve_connection(io, svc)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        r = conn.as_mut() => r,
        _ = stop.cancelled() => {
            conn.as_mut().graceful_shutdown();
            tokio::select! {
                r = conn.as_mut() => r,
                // Dropping the connection drops the response it was sending.
                _ = abort.cancelled() => Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::task::JoinHandle;

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A response still streaming when the shutdown's waits run out is dropped before
    /// `serve_with` returns: its body's end (the request accounting's record) happens
    /// before the analytics write their last window, not at process exit after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_response_still_streaming_at_shutdown_is_dropped_before_serve_returns() {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let app = Router::new().route(
            "/",
            axum::routing::get(move || {
                let guard = Dropped(flag.clone());
                async move {
                    let chunks = futures_util::stream::unfold(guard, |g| async move {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Some((
                            Ok::<_, std::io::Error>(bytes::Bytes::from_static(&[0u8; 1024])),
                            g,
                        ))
                    });
                    axum::body::Body::from_stream(chunks)
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve_with(
            listener,
            app,
            None,
            stop.clone(),
            Duration::from_millis(100),
            None,
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 256];
        let n = client.read(&mut buf).await.unwrap();
        assert!(n > 0);
        stop.cancel();
        // The client keeps reading slowly; the download never ends by itself.
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok(n) = client.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        server.await.unwrap().unwrap();
        assert!(
            dropped.load(Ordering::SeqCst),
            "the streaming response outlived serve_with"
        );
        reader.abort();
    }

    /// A client's connection to `app`, in memory and in the test's own time, with the
    /// limits a server has. The task ends with the connection.
    fn connect(
        app: &Router,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> (DuplexStream, JoinHandle<()>) {
        let (near, far) = tokio::io::duplex(16 * 1024);
        let conn = serve_stream(
            near,
            SocketAddr::from(([127, 0, 0, 1], 9)),
            app.clone(),
            tls.map(tokio_rustls::TlsAcceptor::from),
            ClientLimits::default(),
            CancellationToken::new(),
            CancellationToken::new(),
        );
        (far, tokio::spawn(conn))
    }

    const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";

    /// Everything a server serves, on a library below `dir` with the series `S`, with
    /// these accounts (each password is the name with `-password`).
    fn whole_server(
        dir: &std::path::Path,
        accounts: &[(&str, bunko_core::Role)],
    ) -> (crate::app::Services, Router) {
        let mut config = bunko_core::Config::default();
        config.storage.base_path = dir.join("storage");
        config.registration.mode = "self".into();
        config.update.check = false;
        config.update.auto = false;
        config.ocr.local_processing = false;
        config.ocr.autobench = false;
        config.catalog.enrich_community = false;
        let opts = crate::app::ServeOptions::default();
        let series = config.storage.layout().library().join("S");
        let services = crate::app::Services::new(config, None, &opts).unwrap();
        bunko_store::fs::create_dir_all(series).unwrap();
        for (name, role) in accounts {
            let active = bunko_db::UserStatus::Active;
            services
                .db
                .create_user(name, &format!("{name}-password"), *role, active, "")
                .unwrap();
        }
        let app = crate::app::assemble(&services, &opts);
        (services, app)
    }

    /// The credentials of an account of [`whole_server`].
    fn basic(name: &str) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(format!("{name}:{name}-password"))
    }

    /// The answer to `head` when its body stops coming: after two minutes, and then the
    /// connection ends.
    async fn answer_when_stalled(
        services: &crate::app::Services,
        app: &Router,
        head: &str,
    ) -> String {
        let (mut client, conn) = connect(app, None);
        let t0 = tokio::time::Instant::now();
        client.write_all(head.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        ends(client.read_to_end(&mut answer)).await.unwrap();
        assert_eq!(t0.elapsed().as_secs(), 120, "{head}");
        conn.await.unwrap();
        assert_eq!(services.writes.count(), 0, "{head}");
        String::from_utf8_lossy(&answer).into_owned()
    }

    /// A client that sends a request's head and never its body is told so, by every kind
    /// of handler that reads one, and is let go: it no longer counts as a write in flight
    /// (which would hold an automatic update, and new OCR work with it, for good).
    #[tokio::test(start_paused = true)]
    async fn a_request_whose_body_never_comes_is_answered_and_let_go() {
        use bunko_core::Role;
        let dir = tempfile::tempdir().unwrap();
        let accounts = [("alice", Role::Admin), ("box", Role::Processor)];
        let (services, app) = whole_server(dir.path(), &accounts);
        let admin = format!("{}/api/users", services.core.config.read().admin.path);
        for (user, method, path, status) in [
            ("alice", "POST", "/login/api/check", 408),
            ("alice", "POST", "/login/api/token", 408),
            ("alice", "POST", "/api/register", 408),
            ("alice", "POST", admin.as_str(), 408),
            ("box", "POST", "/_processor/register", 408),
            // No WebDAV request answers 408. The body could not be read: 400.
            ("alice", "LOCK", "/mokuro-reader/volume-data.json", 400),
            ("alice", "PROPPATCH", "/mokuro-reader/S", 400),
            ("alice", "PUT", "/mokuro-reader/S/series.json", 400),
            // An upload's answer says that it can be sent again, as it always has.
            ("alice", "PUT", "/mokuro-reader/volume-data.json", 422),
            ("alice", "PUT", "/mokuro-reader/S/v.cbz", 422),
        ] {
            let auth = basic(user);
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic {auth}\r\n\
                 Origin: http://localhost\r\nDepth: 0\r\nContent-Type: application/json\r\n\
                 Content-Length: 20\r\n\r\nhalf"
            );
            let answer = answer_when_stalled(&services, &app, &head).await;
            let first = answer.lines().next().unwrap_or_default();
            assert!(
                first.contains(&format!(" {status} ")),
                "{method} {path}: {answer}"
            );
            assert!(
                status != 422 || answer.contains(r#""retry": true"#),
                "{answer}"
            );
        }
    }

    /// The same for the setup code a browser on another computer sends to a server that
    /// has no administrator yet: the page comes back and asks for it again.
    #[tokio::test(start_paused = true)]
    async fn a_setup_code_that_stalls_is_asked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        let (services, app) = whole_server(dir.path(), &[]);
        let head = "POST /setup/code HTTP/1.1\r\nHost: bunko.example.com\r\n\
                    Origin: http://bunko.example.com\r\n\
                    Content-Type: application/x-www-form-urlencoded\r\n\
                    Content-Length: 16\r\n\r\ncode=";
        let answer = answer_when_stalled(&services, &app, head).await;
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
        assert!(
            answer.contains("The setup code did not arrive."),
            "{answer}"
        );
    }

    /// A listing whose request body stops coming is answered like one whose body could
    /// not be read, not with a 408, and its connection is let go.
    #[tokio::test(start_paused = true)]
    async fn a_propfind_that_stalls_is_a_bad_request_and_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let (services, app) = whole_server(dir.path(), &[("alice", bunko_core::Role::Admin)]);
        let auth = basic("alice");
        let head = format!(
            "PROPFIND /mokuro-reader/ HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic {auth}\r\n\
             Depth: 1\r\nContent-Type: application/xml\r\nContent-Length: 200\r\n\r\n<D:propfind"
        );
        let answer = answer_when_stalled(&services, &app, &head).await;
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
        assert!(
            answer.contains("could not read the request body"),
            "{answer}"
        );
    }

    /// A response of endless zeros, and whether it was dropped.
    fn endless() -> (Router, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let app = Router::new().route(
            "/",
            axum::routing::get(move || {
                let guard = Dropped(flag.clone());
                async move {
                    let chunks = futures_util::stream::unfold(guard, |g| async move {
                        Some((
                            Ok::<_, std::io::Error>(bytes::Bytes::from_static(&[0u8; 65536])),
                            g,
                        ))
                    });
                    axum::body::Body::from_stream(chunks)
                }
            }),
        );
        (app, dropped)
    }

    /// `client` takes a little every nine and a half minutes, then nothing more.
    async fn reads_slowly_then_stops(
        mut client: impl AsyncRead + AsyncWrite + Unpin,
        conn: JoinHandle<()>,
        dropped: &AtomicBool,
    ) {
        client.write_all(GET).await.unwrap();
        let t0 = tokio::time::Instant::now();
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(570)).await;
            // More than one TLS record, or it may come from what the client has already.
            client.read_exact(&mut [0u8; 64 * 1024]).await.unwrap();
        }
        assert!(
            !dropped.load(Ordering::SeqCst),
            "cut off while it was reading"
        );
        ends(conn).await.unwrap();
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(t0.elapsed().as_secs(), 6 * 570 + 600);
    }

    /// Each write that goes through gives a client the whole limit again. One that stops,
    /// but stays connected, is let go after ten minutes: the response, and the file it has
    /// open, goes with the connection. The same over TLS: the limit sits below the
    /// encryption.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_is_let_go() {
        let (app, dropped) = endless();
        let (client, conn) = connect(&app, None);
        reads_slowly_then_stops(client, conn, &dropped).await;

        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
        crate::tls::generate_self_signed(&cert, &key, "localhost").unwrap();
        let ssl = bunko_core::config::SslConfig {
            enabled: true,
            auto_cert: false,
            cert_file: cert.display().to_string(),
            key_file: key.display().to_string(),
        };
        let tls = crate::tls::server_config(&ssl).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        let pem = bunko_store::fs::read(&cert).unwrap();
        for cert in CertificateDer::pem_slice_iter(&pem) {
            roots.add(cert.unwrap()).unwrap();
        }
        let trusts = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let (app, dropped) = endless();
        let (client, conn) = connect(&app, tls);
        let client = tokio_rustls::TlsConnector::from(Arc::new(trusts))
            .connect("localhost".try_into().unwrap(), client)
            .await
            .unwrap();
        reads_slowly_then_stops(client, conn, &dropped).await;
    }

    /// The same on a real socket, with a limit short enough to wait for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_socket_that_nobody_reads_is_closed() {
        let (app, dropped) = endless();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, gauges) = (CancellationToken::new(), Arc::default());
        let server = tokio::spawn(serve_limited(
            listener,
            app,
            None,
            stop.clone(),
            Duration::from_millis(100),
            Some(Arc::clone(&gauges)),
            ClientLimits {
                send: Duration::from_millis(300),
                ..Default::default()
            },
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(GET).await.unwrap();
        let let_go = async {
            while !dropped.load(Ordering::SeqCst) || gauges.take_peaks().connections > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(50), let_go)
            .await
            .expect("the response is still held");
        stop.cancel();
        server.await.unwrap().unwrap();
        drop(client);
    }

    /// What `wait` gives, within a day of the test's own time.
    async fn ends<T>(wait: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(24 * 3600), wait)
            .await
            .expect("the connection is held for good")
    }

    /// A connection that says nothing, stops within a request's head, or says no more
    /// after an answer, is closed.
    #[tokio::test(start_paused = true)]
    async fn a_silent_connection_is_closed() {
        let app = Router::new().route("/", axum::routing::get(|| async { "hello" }));
        for (sent, answered) in [(&b""[..], false), (&GET[..20], false), (GET, true)] {
            let (mut client, conn) = connect(&app, None);
            let t0 = tokio::time::Instant::now();
            client.write_all(sent).await.unwrap();
            let mut got = Vec::new();
            ends(client.read_to_end(&mut got)).await.unwrap();
            conn.await.unwrap();
            assert_eq!(t0.elapsed().as_secs(), 30, "{sent:?}");
            assert_eq!(got.ends_with(b"hello"), answered, "{sent:?}");
        }
    }

    /// A client that starts with HTTP/2 is turned away at once: a response it gives no
    /// credit would leave the socket writable, and the send limit blind.
    #[tokio::test(start_paused = true)]
    async fn http2_is_turned_away() {
        let (app, dropped) = endless();
        let (mut client, conn) = connect(&app, None);
        let t0 = tokio::time::Instant::now();
        // The preface and an empty SETTINGS frame.
        let hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
        client.write_all(hello).await.unwrap();
        let mut got = Vec::new();
        ends(client.read_to_end(&mut got)).await.unwrap();
        conn.await.unwrap();
        assert_eq!(t0.elapsed().as_secs(), 0);
        assert!(
            got.is_empty() || got.starts_with(b"HTTP/1.1 400 "),
            "{got:?}"
        );
        assert!(!dropped.load(Ordering::SeqCst), "no handler ran");
    }

    /// A processor's WebSocket still upgrades, and may be silent for as long as it likes.
    #[tokio::test(start_paused = true)]
    async fn a_websocket_upgrades_and_has_no_limit() {
        use axum::extract::ws::WebSocketUpgrade;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let app = Router::new().route(
            "/socket",
            axum::routing::get(|up: WebSocketUpgrade| async {
                up.on_upgrade(|mut ws| async move {
                    while let Some(Ok(m)) = ws.recv().await {
                        let _ = ws.send(m).await;
                    }
                })
            }),
        );
        let (client, _conn) = connect(&app, None);
        let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/socket", client)
            .await
            .unwrap();
        for said in ["one", "two"] {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            ws.send(Message::text(said)).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), Message::text(said));
        }
    }
}
