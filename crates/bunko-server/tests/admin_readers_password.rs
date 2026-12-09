//! "Let readers connect" (`PUT /_admin/api/storage/readers`) on an install whose admin
//! has no password (a server that listens on this computer only, set up without one):
//! readers are not served until that admin has a password, and the one request that
//! turns them on sets it. `GET /_admin/api/status` tells the panel which tabs to show
//! (`panel`).

mod admin_support;

use admin_support::{Harness, Options};
use bunko_core::Role;
use bunko_db::{TokenKind, UserStatus};
use http::StatusCode;
use serde_json::json;

const READERS: &str = "/_admin/api/storage/readers";

/// A local-only server without readers, its admin `owner` with no password: the
/// harness and that admin's token.
fn passwordless() -> (Harness, String) {
    let h = Harness::with(Options {
        configure: Some(Box::new(|c| {
            c.server.host = "127.0.0.1".into();
            c.server.serve_readers = false;
            // Closed to others: the passwordless admin's token works only so.
            c.registration.mode = "disabled".into();
        })),
        ..Options::default()
    });
    h.db.create_user_without_password("owner", Role::Admin, UserStatus::Active, "")
        .expect("passwordless admin");
    let token =
        h.db.create_auth_token("owner", TokenKind::Web, "test", None)
            .expect("token")
            .0;
    (h, token)
}

#[tokio::test]
async fn readers_stay_off_while_the_admin_has_no_password() {
    let (h, token) = passwordless();
    let r = h
        .call(
            "PUT",
            READERS,
            Some(&token),
            Some(json!({"serve_readers": true})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(r.json()["password_required"], true);
    // A password the rules refuse changes nothing either.
    let r = h
        .call(
            "PUT",
            READERS,
            Some(&token),
            Some(json!({"serve_readers": true, "admin_password": "short"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert!(!h.core.config.read().server.serve_readers);
    assert!(!bunko_store::fs::exists(&h.config_path), "nothing saved");
    assert!(h.db.passwordless_user("owner").unwrap().is_some());
    // Turning readers off never needs one.
    let r = h
        .call(
            "PUT",
            READERS,
            Some(&token),
            Some(json!({"serve_readers": false})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["password_set"], false);
    assert!(h.db.passwordless_user("owner").unwrap().is_some());
}

#[tokio::test]
async fn the_password_and_readers_come_in_one_request() {
    let (h, token) = passwordless();
    let r = h
        .call(
            "PUT",
            READERS,
            Some(&token),
            Some(json!({"serve_readers": true, "admin_password": "a long password"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["serve_readers"], true);
    assert_eq!(r.json()["password_set"], true);
    assert!(h.core.config.read().server.serve_readers);
    assert!(h.saved_config().server.serve_readers);
    // The password is set: no empty password signs the account in any more.
    assert!(h.db.passwordless_user("owner").unwrap().is_none());
    assert!(h.db.authenticate_user("owner", "").unwrap().is_none());
    assert!(
        h.db.authenticate_user("owner", "a long password")
            .unwrap()
            .is_some()
    );
    // Its sessions ended with the change, as with every new password.
    let r = h
        .call("GET", "/_admin/api/status", Some(&token), None)
        .await;
    assert_ne!(r.status, StatusCode::OK);
    // Signed in again, the panel sees an admin with a password.
    let fresh =
        h.db.create_auth_token("owner", TokenKind::Web, "test", None)
            .unwrap()
            .0;
    let r = h
        .call("GET", "/_admin/api/status", Some(&fresh), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.json()["panel"],
        json!({"serve_readers": true, "local_only": true, "has_password": true, "in_app": false})
    );
}

#[tokio::test]
async fn an_admin_with_a_password_turns_readers_on_as_before() {
    let h = Harness::with(Options {
        configure: Some(Box::new(|c| c.server.serve_readers = false)),
        ..Options::default()
    });
    let admin = h.admin();
    // A stray admin_password is no way to change a password.
    let r = h
        .call(
            "PUT",
            READERS,
            Some(&admin),
            Some(json!({"serve_readers": true, "admin_password": "another password"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["password_set"], false);
    assert!(h.core.config.read().server.serve_readers);
    assert!(
        h.db.authenticate_user("boss", "password123")
            .unwrap()
            .is_some()
    );
    assert!(
        h.db.authenticate_user("boss", "another password")
            .unwrap()
            .is_none()
    );
    // The session goes on.
    let r = h
        .call("GET", "/_admin/api/status", Some(&admin), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.json()["panel"],
        json!({"serve_readers": true, "local_only": false, "has_password": true, "in_app": false})
    );
}

#[tokio::test]
async fn status_tells_the_panel_its_mode() {
    let (h, token) = passwordless();
    let r = h
        .call("GET", "/_admin/api/status", Some(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(
        r.json()["panel"],
        json!({"serve_readers": false, "local_only": true, "has_password": false, "in_app": false})
    );
}
