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

#[tokio::test]
async fn listener_choice_requires_local_admin_and_reader_access() {
    let h = Harness::with(Options {
        configure: Some(Box::new(|c| {
            c.server.host = "127.0.0.1".into();
            c.server.serve_readers = false;
        })),
        ..Options::default()
    });
    let admin = h.admin();
    let network = "/_admin/api/settings/network";
    let change = |allow: bool| {
        let addr: std::net::SocketAddr = "127.0.0.1:4321".parse().unwrap();
        h.send(
            http::Request::builder()
                .method("PUT")
                .uri(network)
                .extension(axum::extract::ConnectInfo(addr))
                .header("host", "localhost:8080")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"allow_network":allow}).to_string(),
                ))
                .unwrap(),
        )
    };
    assert_eq!(change(true).await.status, StatusCode::CONFLICT);
    assert_eq!(
        h.call(
            "PUT",
            READERS,
            Some(&admin),
            Some(json!({"serve_readers":true}))
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        h.call(
            "PUT",
            network,
            Some(&admin),
            Some(json!({"allow_network":true}))
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(h.core.config.read().server.host, "127.0.0.1");
    assert_eq!(change(true).await.status, StatusCode::OK);
    assert_eq!(h.saved_config().server.host, "0.0.0.0");
    assert_eq!(change(false).await.status, StatusCode::OK);
    assert_eq!(h.saved_config().server.host, "127.0.0.1");
}

#[tokio::test]
async fn conversion_requires_an_admin_and_uses_their_own_account() {
    let (h, token) = passwordless();
    let editor = h.login("editor", Role::Editor);
    let source = h.core.layout.library().join("profiles.json");
    bunko_store::fs::write(&source, b"preferences").unwrap();
    let request = json!({"serve_readers":true, "admin_password":"a long password"});
    let r = h
        .call("PUT", READERS, Some(&editor), Some(request.clone()))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(bunko_store::fs::exists(&source));
    assert!(!h.core.config.read().server.serve_readers);
    let r = h.call("PUT", READERS, Some(&token), Some(request)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(!bunko_store::fs::exists(&source));
    assert_eq!(
        bunko_store::fs::read(h.core.layout.users().join("owner/profiles.json")).unwrap(),
        b"preferences"
    );
    assert!(h.saved_config().server.serve_readers);
    assert!(h.saved_config().storage.library.progress_user.is_none());
    let r = h
        .call(
            "PUT",
            READERS,
            Some(&editor),
            Some(json!({"serve_readers":false})),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(h.core.config.read().server.serve_readers);
}

#[tokio::test]
async fn conversion_keeps_the_previous_admin_folder_if_config_cannot_be_saved() {
    use bunko_store::fs;
    let h = Harness::with(Options {
        configure: Some(Box::new(|c| c.server.serve_readers = false)),
        ..Options::default()
    });
    let admin = h.admin();
    let users = h.core.layout.users();
    let folder = users.join("boss");
    let library = h.core.layout.library();
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("positions.json"), b"old").unwrap();
    fs::write(folder.join("goals.json"), b"other").unwrap();
    fs::write(library.join("positions.json"), b"new").unwrap();
    fs::create_dir(&h.config_path).unwrap();
    let response = h
        .call(
            "PUT",
            READERS,
            Some(&admin),
            Some(json!({"serve_readers":true})),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        response.text()
    );
    assert!(!h.core.config.read().server.serve_readers);
    assert_eq!(fs::read(folder.join("positions.json")).unwrap(), b"old");
    assert_eq!(fs::read(folder.join("goals.json")).unwrap(), b"other");
    assert_eq!(fs::read(library.join("positions.json")).unwrap(), b"new");
    assert_eq!(fs::read_dir(users).unwrap().count(), 1);
}
