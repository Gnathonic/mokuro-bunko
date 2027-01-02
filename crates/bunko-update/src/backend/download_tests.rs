//! [`super::download_with`] against a scripted HTTP server on `127.0.0.1`: transient
//! failures are retried and resumed from the `.part` file, other failures are not.

use super::*;
use crate::test_server::{Reply, Server, range_start};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 64 KiB that are not all alike, so a byte in the wrong place changes the sha256.
fn file_body() -> Vec<u8> {
    (0..64 * 1024u32).map(|i| (i % 251) as u8).collect()
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// The default attempts without waiting: the tests never sleep.
fn no_waits() -> Retry {
    Retry::with_waits(vec![Duration::ZERO; retry::WAITS.len()])
}

/// Where `download` keeps what has arrived of `dest`.
fn part_of(dest: &Path) -> PathBuf {
    dest.with_file_name(format!(
        "{}.part",
        dest.file_name().unwrap().to_string_lossy()
    ))
}

async fn fetch(
    server: &Server,
    dest: &Path,
    body: &[u8],
    sha256: &str,
    retry: &Retry,
) -> Result<()> {
    let client = reqwest::Client::new();
    download_with(
        &client,
        &server.url(),
        dest,
        sha256,
        body.len() as u64,
        |_, _| {},
        retry,
    )
    .await
}

/// A folder with `dest` and, when given, its `.part` holding `saved`.
fn setup(saved: Option<&[u8]>) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("pack.tar.zst.001");
    if let Some(saved) = saved {
        std::fs::write(part_of(&dest), saved).unwrap();
    }
    (tmp, dest)
}

#[tokio::test]
async fn a_connection_closed_before_the_answer_is_retried() {
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Close, Reply::Serve]).await;
    let (_tmp, dest) = setup(None);
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_body_cut_short_resumes_after_the_bytes_already_written() {
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Half, Reply::Serve]).await;
    let (_tmp, dest) = setup(None);
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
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

    let server = Server::file(body.clone(), vec![Reply::Status(503), Reply::Serve]).await;
    let (_tmp, dest) = setup(None);
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(server.requests().len(), 2);

    let server = Server::file(body.clone(), vec![Reply::Status(404), Reply::Serve]).await;
    let (_tmp, dest) = setup(None);
    let err = fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("download failed"), "{err}");
    assert!(err.to_string().contains("404"), "{err}");
    assert_eq!(server.requests().len(), 1);
    assert!(!dest.exists());
}

#[tokio::test]
async fn after_four_failed_attempts_the_error_names_the_cause() {
    assert_eq!(
        retry::WAITS,
        [1, 3, 9].map(Duration::from_secs),
        "four attempts, 1 s, 3 s and 9 s apart"
    );
    assert_eq!(Retry::default().attempts(), 4);
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Close]).await;
    let (_tmp, dest) = setup(None);
    let err = fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(server.requests().len(), 4);
    assert!(err.starts_with("download failed"), "{err}");
    assert!(err.contains("4 attempts"), "{err}");
    // The same failure as reqwest reports it: its own text and the cause below it,
    // whatever their wording, are both in the error.
    let direct = reqwest::Client::new()
        .get(server.url())
        .send()
        .await
        .unwrap_err();
    let top = direct.to_string();
    let cause = std::error::Error::source(&direct)
        .expect("reqwest names a cause")
        .to_string();
    assert!(err.contains(&top), "{err} lacks {top}");
    assert!(!top.contains(&cause), "the cause is below the top level");
    assert!(err.contains(&cause), "{err} lacks the cause {cause}");
}

#[tokio::test]
async fn a_checksum_mismatch_is_not_retried() {
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Serve]).await;
    let (_tmp, dest) = setup(None);
    let err = fetch(&server, &dest, &body, &"0".repeat(64), &no_waits())
        .await
        .unwrap_err();
    assert!(matches!(err, PackError::Checksum { .. }), "{err}");
    assert_eq!(server.requests().len(), 1);
    assert!(!dest.exists());
    assert!(
        !part_of(&dest).exists(),
        "the part that failed the check is gone"
    );
}

/// A `.part` that already holds every byte (an earlier run stopped before checking
/// it) is checked, not asked for: `Range: bytes=<size>-` would get 416 every time.
#[tokio::test]
async fn a_whole_part_left_over_is_checked_without_a_request() {
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Status(416)]).await;
    let (_tmp, dest) = setup(Some(&body));
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert!(server.requests().is_empty());
}

/// A whole `.part` left over with the wrong bytes is thrown away and the file is
/// downloaded afresh.
#[tokio::test]
async fn a_whole_part_left_over_with_wrong_bytes_is_downloaded_again() {
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Serve]).await;
    let (_tmp, dest) = setup(Some(&vec![b'x'; body.len()]));
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(range_start(&requests[0]), None);
}

/// Every byte arrived, then the body read failed: the part is complete, so it is
/// checked rather than resumed (which would ask for bytes past the end).
#[tokio::test]
async fn every_byte_then_a_body_error_needs_no_second_request() {
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Overlong, Reply::Status(416)]).await;
    let (_tmp, dest) = setup(None);
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(server.requests().len(), 1);

    // Also on the last attempt.
    let server = Server::file(body.clone(), vec![Reply::Overlong, Reply::Status(416)]).await;
    let (_tmp, dest) = setup(None);
    fetch(&server, &dest, &body, &sha(&body), &Retry::once())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
}

/// A resume answered with a 206 that starts elsewhere is not appended: the next
/// attempt asks for the whole file.
#[tokio::test]
async fn a_206_from_the_wrong_byte_is_not_appended() {
    let body = file_body();
    let half = body.len() / 2;
    let server = Server::file(body.clone(), vec![Reply::WrongRange, Reply::Serve]).await;
    let (_tmp, dest) = setup(Some(&body[..half]));
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(range_start(&requests[0]), Some(half));
    assert_eq!(range_start(&requests[1]), None, "the whole file next");
}

/// When no attempt gets a usable answer, the bytes saved before stay as they were.
#[tokio::test]
async fn a_206_from_the_wrong_byte_leaves_the_saved_prefix() {
    let body = file_body();
    let half = body.len() / 2;
    let server = Server::file(body.clone(), vec![Reply::WrongRange]).await;
    let (_tmp, dest) = setup(Some(&body[..half]));
    let err = fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("download failed"), "{err}");
    assert_eq!(server.requests().len(), 4);
    assert_eq!(std::fs::read(part_of(&dest)).unwrap(), &body[..half]);
}

/// A server that ignores `Range` and sends the whole file: the part starts over.
#[tokio::test]
async fn a_server_that_ignores_range_starts_the_part_over() {
    let body = file_body();
    let half = body.len() / 2;
    let server = Server::file(body.clone(), vec![Reply::IgnoreRange]).await;
    let (_tmp, dest) = setup(Some(&body[..half]));
    fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(range_start(&requests[0]), Some(half));
}

/// Only a missing `.part` means "nothing saved yet": one that cannot be read is a
/// local error, returned without a request.
#[cfg(unix)]
#[tokio::test]
async fn a_part_that_cannot_be_read_is_a_local_error() {
    let body = file_body();
    let server = Server::file(body.clone(), vec![Reply::Serve]).await;
    let (_tmp, dest) = setup(None);
    let part = part_of(&dest);
    // A link to itself: reading it fails with "too many levels of symbolic links".
    std::os::unix::fs::symlink(&part, &part).unwrap();
    let err = fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap_err();
    assert!(matches!(err, PackError::Io(_)), "{err}");
    assert!(server.requests().is_empty());
}

/// `Retry-After` on a 429 or 503 lengthens the wait (to 30 s at most), never shortens
/// it, and is not read on other statuses.
#[tokio::test]
async fn retry_after_is_honoured_up_to_30_s() {
    let body = file_body();
    let secs = |v: &[u64]| {
        v.iter()
            .map(|&s| Duration::from_secs(s))
            .collect::<Vec<_>>()
    };
    for (script, want) in [
        (
            vec![
                Reply::StatusAfter(503, 20),
                Reply::StatusAfter(429, 120),
                Reply::StatusAfter(500, 20),
                Reply::Serve,
            ],
            secs(&[20, 30, 9]),
        ),
        (vec![Reply::StatusAfter(503, 0), Reply::Serve], secs(&[1])),
    ] {
        let waited = Arc::new(Mutex::new(Vec::new()));
        let retry = Retry::recorded(retry::WAITS.to_vec(), waited.clone());
        let server = Server::file(body.clone(), script).await;
        let (_tmp, dest) = setup(None);
        fetch(&server, &dest, &body, &sha(&body), &retry)
            .await
            .unwrap();
        assert_eq!(*waited.lock().unwrap(), want);
    }
}

/// Only a 200 replaces the saved bytes: a malformed 206 and then another success
/// status (204 here) leave them as they were.
#[tokio::test]
async fn only_a_200_replaces_the_saved_prefix() {
    let body = file_body();
    let half = body.len() / 2;
    let server = Server::file(body.clone(), vec![Reply::WrongRange, Reply::Status(204)]).await;
    let (_tmp, dest) = setup(Some(&body[..half]));
    let err = fetch(&server, &dest, &body, &sha(&body), &no_waits())
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("download failed"), "{err}");
    assert!(err.to_string().contains("204"), "{err}");
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        range_start(&requests[1]),
        None,
        "the whole file after the bad 206"
    );
    assert_eq!(std::fs::read(part_of(&dest)).unwrap(), &body[..half]);
}
