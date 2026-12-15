//! [`super::download`] against a scripted HTTP server on `127.0.0.1`: transient
//! failures are retried and resumed from the `.part` file, other failures are not.

use super::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the server does with one connection (one request each: every answer closes).
#[derive(Clone, Copy, Debug)]
enum Reply {
    /// Reads the request, then closes without answering.
    Close,
    /// Answers with this status and no body.
    Status(u16),
    /// Answers 200 with the headers of the whole file but sends only its first half.
    Half,
    /// Answers the request: 206 with the rest when it asks for a `Range`, else 200.
    Serve,
}

/// The server: answers connection `i` with `script[i]` (the last entry repeats) and
/// records each request's head.
struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    async fn start(body: Vec<u8>, script: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/pack.tar.zst.001", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            for i in 0.. {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let head = read_head(&mut sock).await;
                seen.lock().unwrap().push(head.clone());
                let reply = script[i.min(script.len() - 1)];
                answer(&mut sock, reply, &head, &body).await;
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

async fn read_head(sock: &mut tokio::net::TcpStream) -> String {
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
fn range_start(head: &str) -> Option<usize> {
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

async fn answer(sock: &mut tokio::net::TcpStream, reply: Reply, head: &str, body: &[u8]) {
    let len = body.len();
    let out: Vec<u8> = match reply {
        Reply::Close => return,
        Reply::Status(code) => {
            format!("HTTP/1.1 {code} Status\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .into_bytes()
        }
        Reply::Half => {
            let mut v =
                format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n")
                    .into_bytes();
            v.extend_from_slice(&body[..len / 2]);
            v
        }
        Reply::Serve => match range_start(head) {
            Some(from) => {
                let mut v = format!(
                    "HTTP/1.1 206 Partial Content\r\ncontent-length: {}\r\ncontent-range: bytes {from}-{}/{len}\r\nconnection: close\r\n\r\n",
                    len - from,
                    len - 1
                )
                .into_bytes();
                v.extend_from_slice(&body[from..]);
                v
            }
            None => {
                let mut v = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n"
                )
                .into_bytes();
                v.extend_from_slice(body);
                v
            }
        },
    };
    let _ = sock.write_all(&out).await;
    let _ = sock.flush().await;
}

/// 64 KiB that are not all alike, so a byte in the wrong place changes the sha256.
fn file_body() -> Vec<u8> {
    (0..64 * 1024u32).map(|i| (i % 251) as u8).collect()
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// No waits between attempts: the tests never sleep.
const NO_WAITS: [Duration; 3] = [Duration::ZERO; 3];

async fn fetch(server: &Server, dest: &Path, body: &[u8], sha256: &str) -> Result<()> {
    let client = reqwest::Client::new();
    download_with_waits(
        &client,
        &server.url,
        dest,
        sha256,
        body.len() as u64,
        |_, _| {},
        &NO_WAITS,
    )
    .await
}

#[tokio::test]
async fn a_connection_closed_before_the_answer_is_retried() {
    let body = file_body();
    let server = Server::start(body.clone(), vec![Reply::Close, Reply::Serve]).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("pack.tar.zst.001");
    fetch(&server, &dest, &body, &sha(&body)).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_body_cut_short_resumes_after_the_bytes_already_written() {
    let body = file_body();
    let server = Server::start(body.clone(), vec![Reply::Half, Reply::Serve]).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("pack.tar.zst.001");
    fetch(&server, &dest, &body, &sha(&body)).await.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(range_start(&requests[0]), None);
    assert_eq!(
        range_start(&requests[1]),
        Some(body.len() / 2),
        "{}",
        requests[1]
    );
    assert_eq!(std::fs::read(&dest).unwrap(), body);
}

#[tokio::test]
async fn a_503_is_retried_and_a_404_is_not() {
    let body = file_body();
    let tmp = tempfile::tempdir().unwrap();

    let server = Server::start(body.clone(), vec![Reply::Status(503), Reply::Serve]).await;
    let dest = tmp.path().join("a.tar.zst");
    fetch(&server, &dest, &body, &sha(&body)).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(server.requests().len(), 2);

    let server = Server::start(body.clone(), vec![Reply::Status(404), Reply::Serve]).await;
    let dest = tmp.path().join("b.tar.zst");
    let err = fetch(&server, &dest, &body, &sha(&body)).await.unwrap_err();
    assert!(err.to_string().starts_with("download failed"), "{err}");
    assert!(err.to_string().contains("404"), "{err}");
    assert_eq!(server.requests().len(), 1);
    assert!(!dest.exists());
}

#[tokio::test]
async fn after_four_failed_attempts_the_error_names_the_cause() {
    assert_eq!(
        RETRY_WAITS,
        [1, 3, 9].map(Duration::from_secs),
        "four attempts, 1 s, 3 s and 9 s apart"
    );
    let body = file_body();
    let server = Server::start(body.clone(), vec![Reply::Close]).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("pack.tar.zst.001");
    let err = fetch(&server, &dest, &body, &sha(&body))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(server.requests().len(), 4);
    assert!(err.starts_with("download failed"), "{err}");
    assert!(err.contains("4 attempts"), "{err}");
    // reqwest's own text ends at "for url (...)"; the cause below it follows.
    let (_, below) = err
        .split_once(&format!("for url ({})", server.url))
        .unwrap_or_else(|| panic!("no url in {err}"));
    assert!(
        below.starts_with(": ") && below.len() > ": (4 attempts)".len() + 2,
        "no cause below the top level: {err}"
    );
}

#[tokio::test]
async fn a_checksum_mismatch_is_not_retried() {
    let body = file_body();
    let server = Server::start(body.clone(), vec![Reply::Serve]).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("pack.tar.zst.001");
    let err = fetch(&server, &dest, &body, &"0".repeat(64))
        .await
        .unwrap_err();
    assert!(matches!(err, PackError::Checksum { .. }), "{err}");
    assert_eq!(server.requests().len(), 1);
    assert!(!dest.exists());
}
