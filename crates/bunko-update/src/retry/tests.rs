//! The signed manifest and its signature are read with the same bounded retry as the
//! pack's parts ([`crate::fetch_signed_with`]); a missing file or a signature that does
//! not verify is never read again.

use super::*;
use crate::test_server::{Reply, Server};
use crate::{UpdateError, fetch_signed, fetch_signed_with};
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};

fn no_waits() -> Retry {
    Retry::with_waits(vec![Duration::ZERO; WAITS.len()])
}

/// A release server holding a manifest signed by a new key, and that key.
async fn release(script: Vec<Reply>, signed_by_the_key: bool) -> (Server, String) {
    let b64 = base64::engine::general_purpose::STANDARD;
    let key = SigningKey::generate(&mut rand_core::OsRng);
    let other = SigningKey::generate(&mut rand_core::OsRng);
    let manifest = br#"{"version": "9.9.9"}"#.to_vec();
    let signer = if signed_by_the_key { &key } else { &other };
    let sig = b64.encode(signer.sign(&manifest).to_bytes()).into_bytes();
    let server = Server::start(
        vec![("/release.json", manifest), ("/release.json.sig", sig)],
        script,
    )
    .await;
    (server, b64.encode(key.verifying_key().to_bytes()))
}

#[tokio::test]
async fn the_manifest_is_read_again_after_a_transient_failure() {
    // The manifest: closed, 503, served; then its signature, served.
    let (server, key) = release(vec![Reply::Close, Reply::Status(503), Reply::Serve], true).await;
    let client = reqwest::Client::new();
    let m = fetch_signed_with(&client, &server.at("/release.json"), &key, &no_waits())
        .await
        .unwrap();
    assert_eq!(m.version, "9.9.9");
    assert_eq!(server.requests().len(), 4);
}

#[tokio::test]
async fn the_signature_is_read_again_after_a_transient_failure() {
    let (server, key) = release(vec![Reply::Serve, Reply::Status(502), Reply::Serve], true).await;
    let client = reqwest::Client::new();
    fetch_signed_with(&client, &server.at("/release.json"), &key, &no_waits())
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[2].starts_with("GET /release.json.sig "),
        "{}",
        requests[2]
    );
}

#[tokio::test]
async fn a_signature_that_does_not_verify_is_not_read_again() {
    let (server, key) = release(vec![Reply::Serve], false).await;
    let client = reqwest::Client::new();
    let err = fetch_signed_with(&client, &server.at("/release.json"), &key, &no_waits())
        .await
        .unwrap_err();
    assert!(matches!(err, UpdateError::BadSignature), "{err}");
    assert_eq!(
        server.requests().len(),
        2,
        "the manifest and its signature, once"
    );
}

#[tokio::test]
async fn a_missing_manifest_is_not_read_again() {
    let (server, key) = release(vec![Reply::Status(404)], true).await;
    let client = reqwest::Client::new();
    let err = fetch_signed_with(&client, &server.at("/release.json"), &key, &no_waits())
        .await
        .unwrap_err();
    assert!(matches!(err, UpdateError::NotPublished(_)), "{err}");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_unreachable_manifest_names_the_cause_and_the_attempts() {
    let (server, key) = release(vec![Reply::Close], true).await;
    let client = reqwest::Client::new();
    let err = fetch_signed_with(&client, &server.at("/release.json"), &key, &no_waits())
        .await
        .unwrap_err();
    assert_eq!(server.requests().len(), 4);
    let text = err.to_string();
    assert!(text.contains("4 attempts"), "{text}");
    let direct = client
        .get(server.at("/release.json"))
        .send()
        .await
        .unwrap_err();
    let cause = std::error::Error::source(&direct).unwrap().to_string();
    assert!(text.contains(&cause), "{text} lacks the cause {cause}");
}

/// The updater's own check keeps a single attempt: it runs again on its schedule.
#[tokio::test]
async fn fetch_signed_makes_one_attempt() {
    let (server, key) = release(vec![Reply::Close], true).await;
    let client = reqwest::Client::new();
    assert!(
        fetch_signed(&client, &server.at("/release.json"), &key)
            .await
            .is_err()
    );
    assert_eq!(server.requests().len(), 1);
}
