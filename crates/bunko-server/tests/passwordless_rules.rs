//! The passwordless admin of a server run from the command line on this computer
//! (`accounts::local`): its bearer tokens work only while Bunko is closed to others,
//! decided on every request; what would open Bunko is refused to it ("set a password
//! first") and, done by an admin with a password, signs it out at once; and its
//! sign-in and the setup without a code take only this server's exact own origin.

mod accounts_support;
mod admin_support;

use accounts_support::{Env, bearer, empty, json_body, req};
use admin_support::{Harness, Options};
use bunko_core::Role;
use bunko_db::{TokenKind, UserStatus};
use http::StatusCode;
use serde_json::json;

/// A server on this computer only, closed to others, its admin `owner` without a
/// password: the harness and a token of that admin.
fn closed() -> (Harness, String) {
    let h = Harness::with(Options {
        configure: Some(Box::new(|c| {
            c.server.host = "127.0.0.1".into();
            c.server.serve_readers = false;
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

/// The admin API's answer to `token` (the admin router alone: a refused token is an
/// anonymous request there, 403; behind the server's auth gate it is 401).
async fn status_of(h: &Harness, token: &str) -> StatusCode {
    h.call("GET", "/_admin/api/status", Some(token), None)
        .await
        .status
}

const REFUSED: StatusCode = StatusCode::FORBIDDEN;

/// The token is honoured while Bunko is closed, refused the moment it is not (whatever
/// opened it), and honoured again once it is closed again: decided per request.
#[tokio::test]
async fn a_passwordless_token_works_only_while_bunko_is_closed() {
    let (h, token) = closed();
    assert_eq!(status_of(&h, &token).await, StatusCode::OK);
    type Open = fn(&mut bunko_core::Config);
    let opened: [(&str, Open); 4] = [
        ("registration", |c| c.registration.mode = "self".into()),
        ("readers", |c| c.server.serve_readers = true),
        ("dynamic DNS", |c| c.dyndns.enabled = true),
        ("listen address", |c| c.server.host = "0.0.0.0".into()),
    ];
    for (what, open) in opened {
        let before = h.core.config.read().clone();
        open(&mut h.core.config.write());
        let r = h
            .call("GET", "/_admin/api/status", Some(&token), None)
            .await;
        assert_eq!(r.status, REFUSED, "{what}: {}", r.text());
        *h.core.config.write() = before;
        assert_eq!(status_of(&h, &token).await, StatusCode::OK, "{what}");
    }
    // A request a proxy or tunnel forwarded.
    for header in ["x-forwarded-for", "cf-connecting-ip", "via", "forwarded"] {
        let r = h
            .send(
                http::Request::get("/_admin/api/status")
                    .header("authorization", format!("Bearer {token}"))
                    .header(header, "203.0.113.9")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status, REFUSED, "{header}");
    }
    // A tunnel that runs.
    *h.core.tunnel_up.write() = Some(std::sync::Arc::new(|| true));
    assert_eq!(status_of(&h, &token).await, REFUSED);
    *h.core.tunnel_up.write() = Some(std::sync::Arc::new(|| false));
    assert_eq!(status_of(&h, &token).await, StatusCode::OK);
    // An admin with a password is not concerned.
    let boss = h.admin();
    h.core.config.write().registration.mode = "self".into();
    assert_eq!(status_of(&h, &boss).await, StatusCode::OK);
}

/// Opening Bunko is refused to an admin without a password, and nothing changes.
#[tokio::test]
async fn opening_paths_refuse_an_admin_without_a_password() {
    let (h, token) = closed();
    for (method, path, body) in [
        (
            "PUT",
            "/_admin/api/settings/registration",
            json!({"mode": "invite"}),
        ),
        (
            "PUT",
            "/_admin/api/settings/dyndns",
            json!({"enabled": true}),
        ),
        ("POST", "/_admin/api/dyndns/start", json!({})),
        ("POST", "/_admin/api/tunnel/start", json!({})),
        (
            "PUT",
            "/_admin/api/storage/readers",
            json!({"serve_readers": true}),
        ),
    ] {
        let r = h.call(method, path, Some(&token), Some(body)).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{path}: {}", r.text());
        assert_eq!(r.json()["password_required"], true, "{path}");
    }
    let c = h.core.config.read().clone();
    assert_eq!(c.registration.mode, "disabled");
    assert!(!c.dyndns.enabled && !c.server.serve_readers);
    assert_eq!(status_of(&h, &token).await, StatusCode::OK, "still closed");
    // What keeps it closed goes through.
    let r = h
        .call(
            "PUT",
            "/_admin/api/settings/registration",
            Some(&token),
            Some(json!({"mode": "disabled", "allow_anonymous_browse": false})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}

/// An admin with a password who opens Bunko signs the passwordless admin out at that
/// moment: its token stays refused even once Bunko is closed again.
#[tokio::test]
async fn opening_bunko_signs_the_passwordless_admin_out() {
    let (h, token) = closed();
    let boss = h.admin();
    let r = h
        .call(
            "PUT",
            "/_admin/api/settings/registration",
            Some(&boss),
            Some(json!({"mode": "self"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(
        h.db.resolve_auth_token(&token).unwrap().is_none(),
        "revoked"
    );
    h.core.config.write().registration.mode = "disabled".into();
    assert_eq!(status_of(&h, &token).await, REFUSED);
    // The same for readers.
    let (h, token) = closed();
    let boss = h.admin();
    let r = h
        .call(
            "PUT",
            "/_admin/api/storage/readers",
            Some(&boss),
            Some(json!({"serve_readers": true})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(
        h.db.resolve_auth_token(&token).unwrap().is_none(),
        "revoked"
    );
}

/// The account routes outside the admin API (`/login/api/me`, the account page's
/// password change) go by the same rule.
#[tokio::test]
async fn me_and_the_account_page_refuse_the_token_once_open() {
    let env = Env::with_config(|c| {
        c.server.host = "127.0.0.1".into();
        c.server.serve_readers = false;
        c.registration.mode = "disabled".into();
    });
    env.db
        .create_user_without_password("owner", Role::Admin, UserStatus::Active, "")
        .unwrap();
    let (token, _) = env
        .db
        .create_auth_token("owner", TokenKind::Web, "test", None)
        .unwrap();
    let me = || {
        env.send(empty(
            req("GET", "/login/api/me").header("authorization", bearer(&token)),
        ))
    };
    let r = me().await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["username"], "owner");
    env.config().registration.mode = "approval".into();
    let r = me().await;
    assert_eq!(r.status, 401, "{}", r.text());
    // The account page: its first password needs Bunko closed too.
    let r = env
        .send(json_body(
            req("POST", "/api/account/password")
                .header("authorization", bearer(&token))
                .header("host", "localhost:18100"),
            json!({"current_password": "", "new_password": "a long password"}),
        ))
        .await;
    assert_eq!(r.status, 401, "{}", r.text());
    env.config().registration.mode = "disabled".into();
    assert_eq!(me().await.status, 200);
}

/// The passwordless sign-in takes this server's exact own origin: another port of the
/// same name, the other scheme, or a `Host` with no port standing for any port, are
/// other origins, with or without `Sec-Fetch-Site`.
#[tokio::test]
async fn the_passwordless_sign_in_takes_the_exact_own_origin_only() {
    let env = Env::with_config(|c| {
        c.server.host = "127.0.0.1".into();
        c.server.serve_readers = false;
        c.registration.mode = "disabled".into();
    });
    env.db
        .create_user_without_password("admin", Role::Admin, UserStatus::Active, "")
        .unwrap();
    *env.deps.core.listener.write() = Some("127.0.0.1".parse().unwrap());
    let local = |host: &'static str, extra: Vec<(&'static str, &'static str)>| {
        let mut b = req("GET", "/login/api/local").header("host", host);
        for (k, v) in extra {
            b = b.header(k, v);
        }
        env.send(empty(b))
    };
    let named = |r: accounts_support::Resp| r.json()["username"].clone();
    assert_eq!(named(local("localhost:8080", vec![]).await), "admin");
    assert_eq!(
        named(local("localhost:8080", vec![("origin", "http://localhost:8080")]).await),
        "admin"
    );
    for (host, origin) in [
        ("localhost:8080", "http://localhost:5173"),
        ("localhost:8080", "http://localhost:8081"),
        ("localhost:8080", "https://localhost:8080"),
        ("localhost", "http://localhost:8080"),
        ("localhost:8080", "http://localhost"),
    ] {
        assert_eq!(
            named(local(host, vec![("origin", origin)]).await),
            json!(null),
            "{host} / {origin}"
        );
        assert_eq!(
            named(
                local(
                    host,
                    vec![("origin", origin), ("sec-fetch-site", "same-site")]
                )
                .await
            ),
            json!(null),
            "{host} / {origin} (same-site)"
        );
    }
    // Default ports written or not.
    assert_eq!(
        named(local("localhost:80", vec![("origin", "http://localhost")]).await),
        "admin"
    );
    assert_eq!(
        named(local("localhost", vec![("origin", "http://localhost:80")]).await),
        "admin"
    );
    // The token request of a page on another local origin is refused too.
    let r = env
        .send(json_body(
            req("POST", "/login/api/token")
                .header("host", "localhost:8080")
                .header("origin", "http://localhost:5173"),
            json!({"username": "admin", "password": "", "kind": "web"}),
        ))
        .await;
    assert_eq!(r.status, 400, "{}", r.text());
}
