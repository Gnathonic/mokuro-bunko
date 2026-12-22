//! A scripted HTTP server on `127.0.0.1` for the retry tests: connection `i` gets
//! `script[i]` (the last entry repeats), one request per connection.

use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// What the server does with one connection.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Reply {
    /// Reads the request, then closes without answering.
    Close,
    /// Answers with this status and no body.
    Status(u16),
    /// Answers with this status, no body and `Retry-After: <seconds>`.
    StatusAfter(u16, u64),
    /// Answers 200 with the headers of the whole file but sends only its first half.
    Half,
    /// Answers 200 with the headers of the whole file, sends its first half, then keeps
    /// the connection open and sends nothing more.
    Stall,
    /// Answers 200 with the whole file in [`PIECES`] pieces, one per
    /// [`Server::next_piece`].
    Pieces,
    /// Answers 200 claiming 16 bytes more than the file, sends the whole file, closes.
    Overlong,
    /// Answers the request: 206 with the rest when it asks for a `Range`, else 200.
    Serve,
    /// Ignores a `Range`: always 200 with the whole file.
    IgnoreRange,
    /// Answers 206, but from byte 0 whatever the `Range` asked for.
    WrongRange,
}

/// How many pieces [`Reply::Pieces`] sends.
pub(crate) const PIECES: usize = 4;

pub(crate) struct Server {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    next: Arc<Notify>,
}

impl Server {
    /// Serves `files` (path → body; a path not listed gets the first body).
    pub async fn start(files: Vec<(&'static str, Vec<u8>)>, script: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let next = Arc::new(Notify::new());
        let piece = next.clone();
        tokio::spawn(async move {
            for i in 0.. {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let head = read_head(&mut sock).await;
                seen.lock().unwrap().push(head.clone());
                let path = head.split_whitespace().nth(1).unwrap_or("/");
                let body = files
                    .iter()
                    .find(|(p, _)| *p == path)
                    .unwrap_or(&files[0])
                    .1
                    .clone();
                let reply = script[i.min(script.len() - 1)];
                answer(&mut sock, reply, &head, &body, &piece).await;
            }
        });
        Self {
            base,
            requests,
            next,
        }
    }

    pub fn next_piece(&self) {
        self.next.notify_one();
    }

    /// `body` as `/pack.tar.zst.001` ([`Server::url`]).
    pub async fn file(body: Vec<u8>, script: Vec<Reply>) -> Self {
        Self::start(vec![("/pack.tar.zst.001", body)], script).await
    }

    pub fn url(&self) -> String {
        self.at("/pack.tar.zst.001")
    }

    pub fn at(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// The head of every request so far.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

async fn read_head(sock: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut b = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut b).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&b[..n]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// The `N` of a `Range: bytes=N-` header.
pub(crate) fn range_start(head: &str) -> Option<usize> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("range").then(|| {
            v.trim()
                .strip_prefix("bytes=")?
                .strip_suffix('-')?
                .parse()
                .ok()
        })?
    })
}

fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut v = format!("HTTP/1.1 {status}\r\n{headers}connection: close\r\n\r\n").into_bytes();
    v.extend_from_slice(body);
    v
}

async fn answer(sock: &mut TcpStream, reply: Reply, head: &str, body: &[u8], piece: &Notify) {
    let len = body.len();
    let whole = |status| response(status, &format!("content-length: {len}\r\n"), body);
    let partial = |from: usize| {
        response(
            "206 Partial Content",
            &format!(
                "content-length: {}\r\ncontent-range: bytes {from}-{}/{len}\r\n",
                len - from,
                len - 1
            ),
            &body[from..],
        )
    };
    let out = match reply {
        Reply::Close => return,
        Reply::Status(code) => response(&format!("{code} Status"), "content-length: 0\r\n", b""),
        Reply::StatusAfter(code, secs) => response(
            &format!("{code} Status"),
            &format!("content-length: 0\r\nretry-after: {secs}\r\n"),
            b"",
        ),
        Reply::Half | Reply::Stall => response(
            "200 OK",
            &format!("content-length: {len}\r\n"),
            &body[..len / 2],
        ),
        Reply::Pieces => response("200 OK", &format!("content-length: {len}\r\n"), b""),
        Reply::Overlong => response("200 OK", &format!("content-length: {}\r\n", len + 16), body),
        Reply::Serve => match range_start(head) {
            Some(from) => partial(from),
            None => whole("200 OK"),
        },
        Reply::IgnoreRange => whole("200 OK"),
        Reply::WrongRange => partial(0),
    };
    let _ = sock.write_all(&out).await;
    let _ = sock.flush().await;
    if matches!(reply, Reply::Pieces) {
        for part in body.chunks(len / PIECES) {
            piece.notified().await;
            let _ = sock.write_all(part).await;
            let _ = sock.flush().await;
        }
    }
    if matches!(reply, Reply::Stall) {
        // Until the client gives up and closes.
        let _ = sock.read(&mut [0u8; 1]).await;
    }
}
