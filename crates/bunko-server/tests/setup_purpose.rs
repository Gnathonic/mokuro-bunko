//! What the setup is for (`simple` or `host`) is kept by the server while setup is
//! owed: the desktop app's first screen stores it with the server it starts, the
//! wizard's own first step stores it, and every way into the unfinished wizard reads
//! it (`/setup/api/options` `purpose`), so the wizard resumes past that question.
//! "Change what this Bunko is for" forgets it; finishing setup removes it.

// The purpose file is looked at with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod accounts_support;

use accounts_support::*;
use bunko_core::Role;
use bunko_server::accounts::{DRAFT_FILE, PURPOSE_FILE, store_purpose, stored_purpose};
use serde_json::json;

#[tokio::test]
async fn a_stored_purpose_is_offered_until_setup_ends() {
    for purpose in ["simple", "host"] {
        let env = Env::new();
        let base = env.deps.core.config.read().storage.base_path.clone();
        // Nothing stored: the wizard asks.
        let r = env.send(empty(req("GET", "/setup/api/options"))).await;
        assert_eq!(r.json()["purpose"], serde_json::Value::Null);
        // The first screen stored it with the server it started.
        store_purpose(&base, Some(purpose)).unwrap();
        let r = env.send(empty(req("GET", "/setup/api/options"))).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["purpose"], purpose, "{purpose}");
        // Finishing setup removes it.
        let r = env
            .send(json_body(
                req("POST", "/setup/api/complete"),
                json!({"purpose": "host", "admin": {"username": "admin", "password": "password123"},
                       "library": {"serve_readers": false}}),
            ))
            .await;
        assert_eq!(r.status, 201, "{}", r.text());
        assert_eq!(stored_purpose(&base), None);
        assert!(!base.join(PURPOSE_FILE).exists());
    }
}

#[tokio::test]
async fn the_wizard_keeps_and_forgets_the_purpose() {
    let env = Env::new();
    let base = env.deps.core.config.read().storage.base_path.clone();
    let set = |v: serde_json::Value| {
        env.send(json_body(
            req("POST", "/setup/api/purpose"),
            json!({"purpose": v}),
        ))
    };
    let r = set(json!("simple")).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(stored_purpose(&base), Some("simple"));
    let r = env.send(empty(req("GET", "/setup/api/options"))).await;
    assert_eq!(r.json()["purpose"], "simple");
    // "Change what this Bunko is for".
    let r = set(serde_json::Value::Null).await;
    assert_eq!(r.status, 200);
    assert_eq!(stored_purpose(&base), None);
    // A processor is no purpose of a library server; anything else is refused.
    assert_eq!(set(json!("processor")).await.status, 400);
    // From another computer without the code: refused, nothing stored.
    let r = env
        .send(json_body(
            from_peer("POST", "/setup/api/purpose", "203.0.113.10"),
            json!({"purpose": "host"}),
        ))
        .await;
    assert_eq!(r.status, 403);
    assert_eq!(stored_purpose(&base), None);
    // Set up: gone.
    env.user("admin", "password123", Role::Admin);
    assert_eq!(set(json!("host")).await.status, 410);
}

/// The hosting wizard's answers are the server's to require: a completion that never
/// said whether readers connect, or who may join when they do (a resumed page that
/// skipped those steps), is refused and nothing is set up.
#[tokio::test]
async fn hosting_needs_the_readers_and_join_answers() {
    let env = Env::new();
    let complete =
        |body: serde_json::Value| env.send(json_body(req("POST", "/setup/api/complete"), body));
    let admin = json!({"username": "owner", "password": "password123"});
    let r = complete(json!({"purpose": "host", "admin": admin})).await;
    assert_eq!(r.status, 400);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("library.serve_readers"),
        "{}",
        r.text()
    );
    let r = complete(json!({"purpose": "host", "admin": admin,
                            "library": {"serve_readers": true}}))
    .await;
    assert_eq!(r.status, 400);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("registration.mode"),
        "{}",
        r.text()
    );
    let r = complete(json!({"purpose": "host", "admin": admin,
                            "library": {"serve_readers": true},
                            "registration": {"mode": "sometimes"}}))
    .await;
    assert_eq!(r.status, 400);
    // Still owed: nothing was made.
    let r = env.send(empty(req("GET", "/setup/api/options"))).await;
    assert_eq!(r.status, 200);
    let r = complete(json!({"purpose": "host", "admin": admin,
                            "library": {"serve_readers": true},
                            "registration": {"mode": "invite"}}))
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
}

/// The library the wizard was pointed at before it was quit (its kind and, for a
/// folder, the path typed) is offered again until setup ends; nothing else is kept,
/// and nothing is kept from another computer without the code.
#[tokio::test]
async fn the_chosen_library_is_offered_again_until_setup_ends() {
    let env = Env::new();
    let base = env.deps.core.config.read().storage.base_path.clone();
    let draft = |v: serde_json::Value| env.send(json_body(req("POST", "/setup/api/draft"), v));
    let options = || env.send(empty(req("GET", "/setup/api/options")));
    assert_eq!(options().await.json()["draft"], serde_json::Value::Null);
    let r = draft(json!({"where": "folder", "path": "/home/a/Manga"})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(
        options().await.json()["draft"],
        json!({"where": "folder", "path": "/home/a/Manga"})
    );
    // A cloud: its kind only (a path, or anything else sent, is not kept).
    let r = draft(json!({"where": "webdav", "path": "/x", "password": "secret"})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(options().await.json()["draft"], json!({"where": "webdav"}));
    let kept = std::fs::read_to_string(base.join(DRAFT_FILE)).unwrap();
    assert!(!kept.contains("secret") && !kept.contains("/x"), "{kept}");
    // Not a kind of library: refused.
    assert_eq!(draft(json!({"where": "ftp"})).await.status, 400);
    // From another computer without the code: refused.
    let r = env
        .send(json_body(
            from_peer("POST", "/setup/api/draft", "203.0.113.10"),
            json!({"where": "mega"}),
        ))
        .await;
    assert_eq!(r.status, 403);
    assert_eq!(options().await.json()["draft"], json!({"where": "webdav"}));
    // Finishing setup removes it.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            json!({"purpose": "host", "admin": {"username": "admin", "password": "password123"},
                   "library": {"serve_readers": false}}),
        ))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(!base.join(DRAFT_FILE).exists());
}

/// "Who may join" starts at Nobody: a new server's accounts are made by its admins
/// unless its owner picks another answer (interop/e2e/onboarding.mjs drives the page).
#[test]
fn who_may_join_starts_at_nobody() {
    let page = bunko_server::http::static_files::WebAssets::get("setup/index.html").unwrap();
    let page = String::from_utf8_lossy(&page.data);
    let picked: Vec<&str> = page
        .split("<input ")
        .filter_map(|input| input.split('>').next())
        .filter(|input| input.contains("name=\"reg-mode\"") && input.contains(" checked"))
        .collect();
    assert_eq!(picked.len(), 1, "{picked:?}");
    assert!(picked[0].contains("value=\"disabled\""), "{picked:?}");
}
