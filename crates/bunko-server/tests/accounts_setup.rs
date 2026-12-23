//! First-run setup wizard. Ports tests/unit/test_setup_api.py and covers the 0.7 setup
//! code that lets another computer (a Docker host's or a NAS's browser) through the
//! localhost gate.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod accounts_support;

use accounts_support::*;
use bunko_core::Role;
use bunko_server::accounts::{
    ATTEMPTS_PER_IP, LEGACY_TOKEN_FILE, REMOTE_NEEDS_CODE, ROTATE_AFTER, SESSION_COOKIE,
    normalize_code, remove_legacy_token,
};
use serde_json::json;

/// A form POST of the code page.
fn code_form(peer: &str, code: &str) -> http::Request<axum::body::Body> {
    let body = format!("code={}", code.replace(' ', "+"));
    from_peer("POST", "/setup/code", peer)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(body))
        .expect("request")
}

fn remote_refusal() -> serde_json::Value {
    json!({ "error": REMOTE_NEEDS_CODE })
}

fn complete_body() -> serde_json::Value {
    json!({"admin": {"username": "admin", "password": "password123"}, "registration": {"mode": "invite"}})
}

async fn complete(env: &Env, b: http::request::Builder) -> Resp {
    env.send(json_body(b, complete_body())).await
}

#[tokio::test]
async fn complete_requires_localhost() {
    let env = Env::new();
    let r = complete(
        &env,
        from_peer("POST", "/setup/api/complete", "203.0.113.10"),
    )
    .await;
    assert_eq!((r.status, r.json()), (403, remote_refusal()));
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .contains("see the server log for the setup code")
    );
    assert!(env.db.get_user("admin").unwrap().is_none());
}

#[tokio::test]
async fn complete_from_localhost_creates_the_admin_and_saves_the_mode() {
    let env = Env::new();
    let r = complete(&env, req("POST", "/setup/api/complete")).await;
    assert_eq!(r.status, 201);
    assert_eq!(r.json()["success"], true);
    assert_eq!(r.json()["message"], "Setup completed successfully");
    assert_eq!(r.json()["restarting"], false);
    let admin = env.db.get_user("admin").unwrap().unwrap();
    assert_eq!(admin.role, Role::Admin);
    assert_eq!(env.deps.core.config.read().registration.mode, "invite");
    let saved = std::fs::read_to_string(env.dir.path().join("config.yaml")).expect("config saved");
    assert!(saved.contains("invite"), "{saved}");
    // Done: status says so, and a second completion is refused.
    let r = env.send(empty(req("GET", "/setup/api/status"))).await;
    assert_eq!((r.status, r.json()), (200, json!({"needs_setup": false})));
    let r = complete(&env, req("POST", "/setup/api/complete")).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Setup already completed"}))
    );
    // Non-local callers get the status once an admin exists.
    let r = env
        .send(empty(from_peer("GET", "/setup/api/status", "203.0.113.10")))
        .await;
    assert_eq!((r.status, r.json()), (200, json!({"needs_setup": false})));
}

#[tokio::test]
async fn validation_and_body_errors() {
    let env = Env::new();
    let send =
        |body: serde_json::Value| env.send(json_body(req("POST", "/setup/api/complete"), body));
    let r = send(json!({"admin": {"username": "../admin", "password": "password123"}})).await;
    assert_eq!(r.status, 400);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .contains("3-32 characters")
    );
    let r = send(json!({"admin": {"username": "admin", "password": "short"}})).await;
    assert_eq!(
        (r.status, r.json()),
        (
            400,
            json!({"error": "Password must be at least 8 characters"})
        )
    );
    let r = send(json!({})).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Username is required"}))
    );
    let r = env.send(empty(req("POST", "/setup/api/complete"))).await;
    assert_eq!((r.status, r.json()), (400, json!({"error": "Empty body"})));
    let r = env
        .send(raw(req("POST", "/setup/api/complete"), b"{nope"))
        .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Invalid JSON"}))
    );
    // An invalid registration mode is ignored; an existing non-admin name is a 409.
    env.user("taken", "password123", Role::Registered);
    let r = send(json!({"admin": {"username": "taken", "password": "password123"}, "registration": {"mode": "bogus"}})).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.json()["error"], "Username 'taken' already exists");
    let r = send(json!({"admin": {"username": "admin2", "password": "password123"}, "registration": {"mode": "bogus"}})).await;
    assert_eq!(r.status, 201);
    assert_eq!(env.deps.core.config.read().registration.mode, "self");
}

#[tokio::test]
async fn forwarded_clients() {
    let env = Env::new();
    let r = complete(
        &env,
        req("POST", "/setup/api/complete").header("x-forwarded-for", "203.0.113.10"),
    )
    .await;
    assert_eq!(r.status, 403, "a local proxy forwarding a public client");
    // Forwarded at all: the true client is the proxy's word only.
    let r = complete(
        &env,
        req("POST", "/setup/api/complete").header("x-forwarded-for", "127.0.0.1"),
    )
    .await;
    assert_eq!(r.status, 403);
    assert!(env.db.get_user("admin").unwrap().is_none());
}

/// No account at all, and setup still waiting for one.
async fn assert_setup_untouched(env: &Env) {
    assert!(env.db.list_users(None).unwrap().is_empty());
    let r = env
        .send(empty(
            req("GET", "/setup/api/status").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!((r.status, r.json()), (200, json!({"needs_setup": true})));
    assert!(env.deps.setup.has_code(), "the setup code still stands");
}

/// A loopback connection alone does not skip the setup code: the request must also
/// name this machine as its host.
#[tokio::test]
async fn a_loopback_peer_naming_another_host_needs_the_code() {
    for host in ["evil.example.com", "evil.example.com:8080"] {
        let env = Env::new();
        env.deps.setup.issue_code();
        let named = |method: &str, path: &str| req(method, path).header("host", host);
        for path in [
            "/setup/api/status",
            "/setup/api/options",
            "/setup/api/storage",
            "/setup/setup.js",
        ] {
            let r = env.send(empty(named("GET", path))).await;
            assert_eq!(
                (r.status, r.json()),
                (403, remote_refusal()),
                "{host} {path}"
            );
        }
        // The wizard's address answers the code page.
        let r = env.send(empty(named("GET", "/setup"))).await;
        assert_eq!(r.status, 200, "{host}");
        assert!(r.text().contains(r#"name="code""#), "{}", r.text());
        assert!(!r.text().contains("setup.js"), "not the wizard");
        // The code form wants the code.
        let r = env
            .send(
                named("POST", "/setup/code")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("code="))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status, 400, "{host}");
        assert!(r.header("set-cookie").is_none());
        let r = env
            .send(
                named("POST", "/setup/code")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("code=ZZZZZ-ZZZZZ"))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status, 403, "{host}");
        assert!(r.header("set-cookie").is_none());
        // Completing is refused and creates nothing.
        let r = complete(&env, named("POST", "/setup/api/complete")).await;
        assert_eq!((r.status, r.json()), (403, remote_refusal()), "{host}");
        let r = env
            .send(json_body(
                named("POST", "/setup/api/storage/local"),
                json!({}),
            ))
            .await;
        assert_eq!(r.status, 403, "{host}");
        assert_setup_untouched(&env).await;
    }
}

/// A loopback connection naming this machine (any loopback name, any port) needs no
/// code.
#[tokio::test]
async fn a_loopback_host_needs_no_code() {
    for (peer, host) in [
        ("127.0.0.1", "localhost:18100"),
        ("127.0.0.1", "127.0.0.1:18100"),
        ("::1", "[::1]:18100"),
        ("127.0.0.1", "localhost"),
    ] {
        let env = Env::new();
        env.deps.setup.issue_code();
        let named = |method: &str, path: &str| from_peer(method, path, peer).header("host", host);
        let r = env.send(empty(named("GET", "/setup/api/status"))).await;
        assert_eq!(
            (r.status, r.json()),
            (200, json!({"needs_setup": true})),
            "{host}"
        );
        let r = env.send(empty(named("GET", "/setup"))).await;
        assert!(r.text().contains("setup.js"), "{host}: the wizard");
        let r = env
            .send(
                named("POST", "/setup/code")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("code="))
                    .unwrap(),
            )
            .await;
        assert_eq!(
            (r.status, r.header("location")),
            (303, Some("../setup")),
            "{host}"
        );
        let r = complete(&env, named("POST", "/setup/api/complete")).await;
        assert_eq!(r.status, 201, "{host}: {}", r.text());
        assert_eq!(env.db.get_user("admin").unwrap().unwrap().role, Role::Admin);
    }
}

/// A request a proxy says it forwarded needs the code, whatever client it names.
#[tokio::test]
async fn a_forwarded_request_needs_the_code() {
    for (name, value) in [
        ("x-forwarded-for", "127.0.0.1"),
        ("x-forwarded-for", "203.0.113.10"),
        ("x-real-ip", "127.0.0.1"),
        ("x-forwarded-host", "localhost:18100"),
        ("forwarded", "for=127.0.0.1;host=localhost"),
    ] {
        let env = Env::new();
        env.deps.setup.issue_code();
        let fwd = |method: &str, path: &str| {
            req(method, path)
                .header("host", "localhost:18100")
                .header(name, value)
        };
        let r = env.send(empty(fwd("GET", "/setup/api/status"))).await;
        assert_eq!((r.status, r.json()), (403, remote_refusal()), "{name}");
        let r = complete(&env, fwd("POST", "/setup/api/complete")).await;
        assert_eq!((r.status, r.json()), (403, remote_refusal()), "{name}");
        assert_setup_untouched(&env).await;
    }
}

/// The setup code still opens setup for a loopback request naming another host: by the
/// header, and by the code page's session.
#[tokio::test]
async fn the_code_opens_setup_whatever_host_the_request_names() {
    let env = Env::new();
    let code = env.deps.setup.issue_code();
    let named =
        |method: &str, path: &str| req(method, path).header("host", "evil.example.com:8080");
    let r = complete(
        &env,
        named("POST", "/setup/api/complete").header("x-setup-code", code.as_str()),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(env.db.get_user("admin").unwrap().unwrap().role, Role::Admin);

    let env = Env::new();
    let code = env.deps.setup.issue_code();
    let r = env
        .send(
            named("POST", "/setup/code")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(format!("code={code}")))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 303);
    let jar = jar_of(r.header("set-cookie").expect("a session cookie"));
    let r = complete(
        &env,
        named("POST", "/setup/api/complete").header("cookie", jar.as_str()),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
}

/// `this_computer` in the options: a loopback request naming this machine is a browser
/// on this computer; one naming another host (a mapped name, a proxy on this machine)
/// is not, though its connection is local (`local`). The wizard's Browse…, its folder
/// wording and its sign-in flow go by `this_computer`, as the routes behind them do.
#[tokio::test]
async fn the_options_say_whether_the_browser_is_on_this_computer() {
    let env = Env::new();
    let code = env.deps.setup.issue_code();
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/options", "127.0.0.1").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(
        (r.json()["local"].clone(), r.json()["this_computer"].clone()),
        (json!(true), json!(true))
    );
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/options", "127.0.0.1")
                .header("host", "nas.example.net:18100")
                .header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(
        (r.json()["local"].clone(), r.json()["this_computer"].clone()),
        (json!(true), json!(false))
    );
}

/// The admin without a password is for a request naming this machine: one naming
/// another host (with the code) must give a password.
#[tokio::test]
async fn an_admin_without_a_password_needs_a_request_naming_this_machine() {
    let env = Env::with_config(|c| c.server.host = "127.0.0.1".into());
    let code = env.deps.setup.issue_code();
    // As the wizard sends it for "readers: no": nobody registers.
    let no_readers = json!({"admin": {"username": "owner", "password": ""},
                            "registration": {"mode": "disabled"},
                            "library": {"serve_readers": false}});
    for b in [
        req("POST", "/setup/api/complete").header("host", "evil.example.com:18100"),
        req("POST", "/setup/api/complete")
            .header("host", "localhost:18100")
            .header("x-forwarded-for", "127.0.0.1"),
    ] {
        let r = env
            .send(json_body(
                b.header("x-setup-code", code.as_str()),
                no_readers.clone(),
            ))
            .await;
        assert_eq!(
            (r.status, r.json()),
            (400, json!({"error": "Password is required"}))
        );
    }
    assert_setup_untouched(&env).await;
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete").header("host", "localhost:18100"),
            no_readers,
        ))
        .await;
    assert_eq!(r.status, 201, "{:?}", r.json());
}

#[tokio::test]
async fn an_unknown_peer_is_not_local() {
    let env = Env::new();
    let b = http::Request::builder()
        .method("POST")
        .uri("/setup/api/complete");
    assert_eq!(
        complete(&env, b).await.status,
        403,
        "no ConnectInfo: fail closed"
    );
}

#[tokio::test]
async fn ipv6_loopback_is_local() {
    let env = Env::new();
    let r = env
        .send(empty(from_peer("GET", "/setup/api/status", "::1")))
        .await;
    assert_eq!((r.status, r.json()), (200, json!({"needs_setup": true})));
}

#[tokio::test]
async fn pages_are_gated_while_setup_is_needed() {
    let env = Env::new();
    env.deps.setup.issue_code();
    for path in ["/setup/setup.js", "/setup/index.html", "/setup/api/status"] {
        let r = env.send(empty(from_peer("GET", path, "172.17.0.1"))).await;
        assert_eq!((r.status, r.json()), (403, remote_refusal()), "{path}");
    }
    // The wizard's address answers the code page instead (HTML, not JSON)...
    for path in ["/setup", "/setup/"] {
        let r = env.send(empty(from_peer("GET", path, "172.17.0.1"))).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
        assert!(r.text().contains(r#"name="code""#), "{}", r.text());
        assert!(!r.text().contains("setup.js"), "not the wizard");
    }
    // ...whose stylesheet is not gated.
    let r = env
        .send(empty(from_peer("GET", "/setup/setup.css", "172.17.0.1")))
        .await;
    assert_eq!(r.status, 200);
    let r = env.send(empty(req("GET", "/setup"))).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    assert!(r.text().contains("setup.js"));
    let r = env.send(empty(req("GET", "/setup/setup.css"))).await;
    assert_eq!(r.header("content-type"), Some("text/css; charset=utf-8"));
    let r = env.send(empty(req("GET", "/setup/missing.js"))).await;
    assert_eq!((r.status, r.json()), (404, json!({"error": "Not found"})));
    // After setup anyone may load the (now inert) page.
    env.user("root", "password123", Role::Admin);
    let r = env
        .send(empty(from_peer("GET", "/setup/", "172.17.0.1")))
        .await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn root_redirects_browsers_to_setup_until_an_admin_exists() {
    let env = Env::new();
    let r = env
        .send(empty(req("GET", "/").header("accept", "text/html")))
        .await;
    assert_eq!((r.status, r.header("location")), (302, Some("setup")));
    assert!(r.body.is_empty());
    // Non-HTML clients are not redirected: the home page heuristics apply.
    let r = env
        .send(empty(req("GET", "/").header("user-agent", "davfs2/1.5")))
        .await;
    assert_eq!(r.status, 418);
    env.user("root", "password123", Role::Admin);
    let r = env
        .send(empty(req("GET", "/").header("accept", "text/html")))
        .await;
    assert_eq!(r.status, 200, "the home page now");
}

// --- the 0.7 setup code --------------------------------------------------------------

const DOCKER: &str = "172.17.0.1";

/// The session cookie's `name=value` out of a Set-Cookie header.
fn jar_of(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().trim().to_string()
}

#[tokio::test]
async fn a_remote_request_without_a_code_gets_the_code_page() {
    let env = Env::new();
    let code = env.deps.setup.issue_code();
    let r = env.send(empty(from_peer("GET", "/setup", DOCKER))).await;
    assert_eq!(r.status, 200);
    let page = r.text();
    assert!(
        page.contains(r#"<form method="post" action="setup/code""#),
        "{page}"
    );
    assert!(page.contains("server log"), "{page}");
    assert!(!page.contains(&code) && !page.contains(&normalize_code(&code)));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    // The API says how to get one.
    let r = env
        .send(empty(from_peer("GET", "/setup/api/status", DOCKER)))
        .await;
    assert_eq!((r.status, r.json()), (403, remote_refusal()));
    // Without an active code (no startup announcement) the page says so.
    let fresh = Env::new();
    let r = fresh.send(empty(from_peer("GET", "/setup", DOCKER))).await;
    assert!(r.text().contains("No setup code is active"), "{}", r.text());
}

#[tokio::test]
async fn a_wrong_code_is_refused_then_rate_limited() {
    let env = Env::new();
    let code = env.deps.setup.issue_code();
    let peer = "198.51.100.7";
    for i in 0..ATTEMPTS_PER_IP {
        let r = env.send(code_form(peer, "ZZZZZ-ZZZZZ")).await;
        assert_eq!(r.status, 403, "attempt {i}");
        assert!(r.text().contains("not the setup code"));
        assert!(r.header("set-cookie").is_none());
    }
    // Over the limit: refused without looking, even the right code.
    let r = env.send(code_form(peer, &code)).await;
    assert_eq!(r.status, 429);
    assert!(r.text().contains("Too many attempts"));
    assert!(r.header("retry-after").is_some());
    assert!(r.header("set-cookie").is_none());
    // The API's header path counts against the same limit.
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/status", peer).header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(r.status, 429);
    assert!(r.json()["error"].as_str().unwrap().starts_with("Too many"));
    // Another computer still gets its tries.
    let r = env.send(code_form("198.51.100.8", &code)).await;
    assert_eq!(r.status, 303);
    assert!(env.db.get_user("admin").unwrap().is_none());
}

/// A flood of wrong codes from many addresses (and forged X-Forwarded-For headers from
/// an untrusted peer) never locks setup: localhost still works, the code is replaced
/// rather than locked, and a forged header buys no fresh tries.
#[tokio::test]
async fn an_attack_never_locks_the_owner_out() {
    let env = Env::new();
    env.deps.setup.issue_code();
    let attacker = "198.51.100.66";
    // Forged forwarding headers from a peer that is no trusted proxy: one bucket.
    for i in 0..10 {
        let r = env
            .send(
                from_peer("POST", "/setup/code", attacker)
                    .header("x-forwarded-for", format!("10.9.{i}.1"))
                    .header("x-real-ip", format!("10.8.{i}.1"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("code=ZZZZZ-ZZZZZ"))
                    .unwrap(),
            )
            .await;
        assert_eq!(
            r.status,
            if i < ATTEMPTS_PER_IP as usize {
                403
            } else {
                429
            },
            "{i}"
        );
    }
    // Many addresses: past the rotation count, the code is replaced, never locked.
    for i in 0..(ROTATE_AFTER * 2) {
        let r = env
            .send(code_form(
                &format!("203.0.{}.{}", i / 250, i % 250 + 1),
                "ZZZZZ-ZZZZZ",
            ))
            .await;
        assert_eq!(r.status, 403, "attempt {i} is refused, not limited");
    }
    // Localhost always works.
    let r = env
        .send(empty(from_peer("GET", "/setup/api/status", "127.0.0.1")))
        .await;
    assert_eq!((r.status, r.json()), (200, json!({"needs_setup": true})));
    let r = complete(&env, from_peer("POST", "/setup/api/complete", "127.0.0.1")).await;
    assert_eq!(r.status, 201, "{}", r.text());
}

#[tokio::test]
async fn the_right_code_opens_the_wizard_once() {
    let env = Env::new();
    let code = env.deps.setup.issue_code();
    // Typed loosely: lower case, spaces instead of the dash.
    let typed = code.to_lowercase().replace('-', " ");
    let r = env.send(code_form(DOCKER, &typed)).await;
    assert_eq!((r.status, r.header("location")), (303, Some("../setup")));
    let cookie = r
        .header("set-cookie")
        .expect("a session cookie")
        .to_string();
    assert!(
        cookie.starts_with(&format!("{SESSION_COOKIE}=")),
        "{cookie}"
    );
    for attr in ["HttpOnly", "SameSite=Strict", "Max-Age=3600"] {
        assert!(cookie.contains(attr), "{cookie}");
    }
    // No Path: the browser's default for `<mount>/setup/code` is `<mount>/setup`, which
    // `Path=/setup` would miss under a sub-path mount.
    assert!(!cookie.contains("Path="), "{cookie}");
    assert!(!cookie.contains("Secure"), "plain http");
    assert!(
        !cookie.contains(&normalize_code(&code)) && !cookie.contains(&code),
        "the cookie is a session id, not the code"
    );
    let jar = jar_of(&cookie);

    // The wizard and its API calls work with the cookie.
    let r = env
        .send(empty(
            from_peer("GET", "/setup", DOCKER).header("cookie", jar.as_str()),
        ))
        .await;
    assert_eq!(r.status, 200);
    assert!(r.text().contains("setup.js"), "the wizard page");
    let r = env
        .send(empty(
            from_peer("GET", "/setup/setup.js", DOCKER).header("cookie", jar.as_str()),
        ))
        .await;
    assert_eq!(r.status, 200);
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/status", DOCKER).header("cookie", jar.as_str()),
        ))
        .await;
    assert_eq!((r.status, r.json()), (200, json!({"needs_setup": true})));
    // A forged session does not.
    let r = env
        .send(empty(from_peer("GET", "/setup/api/status", DOCKER).header(
            "cookie",
            format!("{SESSION_COOKIE}=forged").as_str(),
        )))
        .await;
    assert_eq!(r.status, 403);

    let r = complete(
        &env,
        from_peer("POST", "/setup/api/complete", DOCKER).header("cookie", jar.as_str()),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(env.db.get_user("admin").unwrap().unwrap().role, Role::Admin);

    // Dead now: the code, the session, the header.
    assert!(!env.deps.setup.has_code());
    let r = complete(
        &env,
        from_peer("POST", "/setup/api/complete", DOCKER).header("cookie", jar.as_str()),
    )
    .await;
    assert_eq!(r.status, 403, "the spent session opens nothing");
    let r = complete(
        &env,
        from_peer("POST", "/setup/api/complete", DOCKER).header("x-setup-code", code.as_str()),
    )
    .await;
    assert_eq!(r.status, 403, "nor the spent code");
    let r = env.send(code_form(DOCKER, &code)).await;
    assert_eq!(
        (r.status, r.header("location"), r.header("set-cookie")),
        (303, Some("../setup"), None),
        "setup is done: the (inert) page, no session"
    );
}

#[tokio::test]
async fn the_code_header_serves_scripts() {
    let env = Env::new();
    let code = env.deps.setup.issue_code();
    let r = complete(
        &env,
        from_peer("POST", "/setup/api/complete", "10.0.0.9")
            .header("x-setup-code", normalize_code(&code).as_str()),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(!r.text().contains(&normalize_code(&code)));
}

#[tokio::test]
async fn an_admin_made_elsewhere_ends_the_code() {
    let env = Env::new();
    let code = env.deps.setup.issue_code();
    // `admin add-user` (another process) writes the database directly.
    env.user("root", "password123", Role::Admin);
    let r = env.send(code_form(DOCKER, &code)).await;
    assert_eq!((r.status, r.header("set-cookie")), (303, None));
    assert!(!env.deps.setup.has_code());
}

#[tokio::test]
async fn https_sessions_are_secure_cookies() {
    let env = Env::with_config(|c| c.ssl.enabled = true);
    let code = env.deps.setup.issue_code();
    let r = env.send(code_form(DOCKER, &code)).await;
    assert!(r.header("set-cookie").unwrap().contains("; Secure"));
}

#[test]
fn the_betas_token_file_is_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let layout = bunko_core::StorageLayout::new(tmp.path());
    std::fs::write(tmp.path().join(LEGACY_TOKEN_FILE), "old").unwrap();
    remove_legacy_token(&layout);
    assert!(!tmp.path().join(LEGACY_TOKEN_FILE).exists());
    remove_legacy_token(&layout); // absent: fine
}

#[test]
fn the_banner_names_the_address_and_the_code_once() {
    let b = bunko_server::app::setup_banner("0.0.0.0", 8080, false, "ABCDE-12345", true, false);
    let text = b.join("\n");
    assert_eq!(text.matches("ABCDE-12345").count(), 1, "{text}");
    assert!(text.contains(
        "First run: create the admin account at http://<this server's address>:8080/setup (setup code: ABCDE-12345)"
    ));
    assert!(
        text.contains("host port mapped to the container's port 8080"),
        "{text}"
    );
    let b = bunko_server::app::setup_banner("192.168.1.5", 8443, true, "X", false, false);
    assert!(b[1].contains("https://192.168.1.5:8443/setup"), "{b:?}");
    assert!(!b.join("\n").contains("Docker"));
    let b = bunko_server::app::setup_banner("127.0.0.1", 8080, false, "X", false, false);
    assert!(b.join("\n").contains("this computer only"));
    let b = bunko_server::app::setup_banner("0.0.0.0", 8081, false, "X", true, true);
    assert!(b[1].contains("<web UI port>"), "behind nginx: {b:?}");
}

#[tokio::test]
async fn cached_once_an_admin_is_seen() {
    let env = Env::new();
    env.user("root", "password123", Role::Admin);
    assert!(!env.deps.setup.needs_setup(&env.db).unwrap());
    // Even a deleted admin keeps setup complete (any status counts, as 0.5.2).
    env.db.delete_user("root").unwrap();
    let fresh = Env::new();
    fresh.user("gone", "password123", Role::Admin);
    fresh.db.delete_user("gone").unwrap();
    assert!(!fresh.deps.setup.needs_setup(&fresh.db).unwrap());
}

/// Regression (review finding, CSRF): the setup completion takes JSON only.
#[tokio::test]
async fn complete_needs_a_json_body() {
    let env = Env::new();
    let body = complete_body().to_string();
    let r = env
        .send(
            req("POST", "/setup/api/complete")
                .header("content-type", "text/plain")
                .header("content-length", body.len().to_string())
                .body(axum::body::Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(
        (r.status, r.json()),
        (
            415,
            json!({"error": "Content-Type must be application/json"})
        )
    );
    assert!(env.db.get_user("admin").unwrap().is_none());
}

/// The machine the setup's OCR step talks to.
#[derive(Default)]
struct FakeMachine {
    changed: parking_lot::Mutex<Vec<(String, bool, bool, bool)>>,
}

impl bunko_server::machine::Machine for FakeMachine {
    fn overview(&self) -> serde_json::Value {
        json!({})
    }
    fn setup_options(&self) -> serde_json::Value {
        json!({"default_on": true, "choices": [{"id": "auto"}, {"id": "rocm"}]})
    }
    fn backend_locked(&self) -> Option<String> {
        None
    }
    fn ocr_changed(
        &self,
        config: &bunko_core::Config,
        backend_changed: bool,
        from_setup: bool,
    ) -> serde_json::Value {
        self.changed.lock().push((
            config.ocr.backend.clone(),
            config.ocr.local_processing,
            backend_changed,
            from_setup,
        ));
        json!({"installing": true, "restarting": false, "message": "Installing in the background."})
    }
    fn install(&self, _: bool) -> Result<serde_json::Value, String> {
        Ok(json!({}))
    }
    fn remove(&self) -> Result<serde_json::Value, String> {
        Ok(json!({}))
    }
    fn start_job(&self, _: &str, _: Option<&str>) -> Result<serde_json::Value, String> {
        Err("no".into())
    }
    fn job(&self, _: u64, _: u64) -> Option<serde_json::Value> {
        None
    }
    fn logs(&self, _: usize) -> serde_json::Value {
        json!({})
    }
}

/// The later steps: remote access (Dynamic DNS, CORS) and OCR on this machine are
/// checked before the admin is made, then saved, and the OCR choice reaches the machine.
#[tokio::test]
async fn remote_access_and_ocr_are_saved_and_the_ocr_choice_applied() {
    let mut env = Env::new();
    let machine = std::sync::Arc::new(FakeMachine::default());
    env.deps.machine = Some(machine.clone());
    let r = env.send(empty(req("GET", "/setup/api/options"))).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["ocr"]["default_on"], true);
    // A remote caller without the code sees nothing.
    let r = env
        .send(empty(from_peer(
            "GET",
            "/setup/api/options",
            "203.0.113.10",
        )))
        .await;
    assert_eq!(r.status, 403);

    let send =
        |body: serde_json::Value| env.send(json_body(req("POST", "/setup/api/complete"), body));
    // A mistake in a later step: nothing is written, not even the admin.
    let r = send(json!({
        "admin": {"username": "admin", "password": "password123"},
        "remote": {"access": "dyndns", "dyndns": {"provider": "duckdns", "domain": "x.duckdns.org"}},
    }))
    .await;
    assert_eq!(r.status, 400);
    assert!(r.json()["error"].as_str().unwrap().contains("token"));
    assert!(env.db.get_user("admin").unwrap().is_none());
    let r = send(json!({
        "admin": {"username": "admin", "password": "password123"},
        "remote": {"ssl": {"mode": "files", "cert_file": "/no/such.pem", "key_file": "/no/key.pem"}},
    }))
    .await;
    assert_eq!(r.status, 400);
    assert!(env.db.get_user("admin").unwrap().is_none());

    let r = send(json!({
        "admin": {"username": "admin", "password": "password123"},
        "registration": {"mode": "approval"},
        "remote": {
            "access": "dyndns",
            "dyndns": {"provider": "duckdns", "domain": "x.duckdns.org", "token": "tok"},
            "ssl": {"mode": "off"},
            "cors_origins": ["https://reader.example"],
        },
        "ocr": {"on": true, "backend": "rocm"},
    }))
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["ocr"]["installing"], true);
    assert_eq!(r.json()["restarting"], false);
    let c = env.deps.core.config.read().clone();
    assert_eq!(c.registration.mode, "approval");
    assert!(c.dyndns.enabled);
    assert_eq!(c.dyndns.domain, "x.duckdns.org");
    assert!(
        c.cors
            .allowed_origins
            .iter()
            .any(|o| o == "https://reader.example")
    );
    assert!(c.ocr.local_processing);
    assert_eq!(c.ocr.backend, "rocm");
    assert_eq!(
        machine.changed.lock().as_slice(),
        &[("rocm".to_string(), true, true, true)]
    );
    let saved = bunko_core::config::load_config(Some(&env.dir.path().join("config.yaml"))).unwrap();
    assert_eq!(saved.ocr.backend, "rocm");
    assert!(saved.dyndns.enabled);
}

/// OCR off: saved as such, and the machine is told (it stops nothing it never started).
#[tokio::test]
async fn ocr_off_is_saved() {
    let mut env = Env::new();
    let machine = std::sync::Arc::new(FakeMachine::default());
    env.deps.machine = Some(machine.clone());
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            json!({"admin": {"username": "admin", "password": "password123"}, "ocr": {"on": false}}),
        ))
        .await;
    assert_eq!(r.status, 201);
    assert!(!env.deps.core.config.read().ocr.local_processing);
    assert_eq!(
        machine.changed.lock().as_slice(),
        &[("auto".to_string(), false, false, true)]
    );
}

/// The setup gate on every setup route: from another computer without the code each
/// is refused (the GETs too), with the code each works, and once an admin exists none
/// describes the machine or writes anything.
#[tokio::test]
async fn every_setup_route_is_gated() {
    let mut env = Env::new();
    env.deps.machine = Some(std::sync::Arc::new(FakeMachine::default()));
    let code = normalize_code(&env.deps.setup.issue_code());
    let far = "203.0.113.10";
    // No code: refused, reads and writes alike; nothing machine-revealing in the answer.
    for (method, path) in [
        ("GET", "/setup/api/status"),
        ("GET", "/setup/api/options"),
        ("GET", "/setup/setup.js"),
    ] {
        let r = env.send(empty(from_peer(method, path, far))).await;
        assert_eq!(r.status, 403, "{method} {path}");
        assert!(!r.text().contains("choices"), "{path}: {}", r.text());
    }
    let r = complete(&env, from_peer("POST", "/setup/api/complete", far)).await;
    assert_eq!(r.status, 403);
    let r = env.send(empty(from_peer("GET", "/setup", far))).await;
    assert!(r.text().contains("setup code"), "the code page");
    assert!(!r.text().contains(&code), "the code is never echoed");

    // The code: each route works.
    let with_code = |method: &str, path: &str| {
        from_peer(method, path, far).header("x-setup-code", code.as_str())
    };
    let r = env
        .send(empty(with_code("GET", "/setup/api/options")))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["local"], false);
    assert_eq!(r.json()["ocr"]["default_on"], true);
    let r = env.send(empty(with_code("GET", "/setup/api/status"))).await;
    assert_eq!(r.json()["needs_setup"], true);
    // From elsewhere a page may not name files on the server.
    let r = env
        .send(json_body(
            with_code("POST", "/setup/api/complete"),
            json!({"admin": {"username": "admin", "password": "password123"},
                   "remote": {"ssl": {"mode": "files", "cert_file": "/etc/hostname", "key_file": "/etc/hostname"}}}),
        ))
        .await;
    assert_eq!(r.status, 400);
    assert!(r.json()["error"].as_str().unwrap().contains("localhost"));
    assert!(env.db.get_user("admin").unwrap().is_none());
    let r = complete(&env, with_code("POST", "/setup/api/complete")).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(!r.text().contains(&code));

    // Done: nothing answers as setup any more, from anywhere.
    for peer in [far, "127.0.0.1"] {
        let r = env
            .send(empty(from_peer("GET", "/setup/api/options", peer)))
            .await;
        assert_eq!(r.status, 410, "{peer}");
        assert!(!r.text().contains("choices"));
        let r = complete(&env, from_peer("POST", "/setup/api/complete", peer)).await;
        assert!(r.status == 400 || r.status == 403, "{peer}: {}", r.status);
    }
    let r = env
        .send(empty(with_code("GET", "/setup/api/options")))
        .await;
    assert_eq!(r.status, 410);
    assert_eq!(env.deps.core.config.read().registration.mode, "invite");
}

/// A server reachable from this computer only, with no readers: the admin password is
/// optional. That account has no password at all, so it signs in only with an empty
/// password from this computer, naming this computer as the host, unproxied; once it
/// sets a password it is an ordinary account.
#[tokio::test]
async fn a_local_only_server_may_have_an_admin_without_a_password() {
    let env = Env::with_config(|c| c.server.host = "127.0.0.1".into());
    // As the wizard sends it for "readers: no": nobody registers.
    let no_readers = json!({"admin": {"username": "owner", "password": ""},
                            "registration": {"mode": "disabled"},
                            "library": {"serve_readers": false}});
    // With readers, the password is still required.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            json!({"admin": {"username": "owner", "password": ""},
                   "library": {"serve_readers": true}}),
        ))
        .await;
    assert_eq!(r.status, 400, "{:?}", r.json());
    let r = env
        .send(json_body(req("POST", "/setup/api/complete"), no_readers))
        .await;
    assert_eq!(r.status, 201, "{:?}", r.json());
    assert_eq!(env.db.get_user("owner").unwrap().unwrap().role, Role::Admin);
    // No password matches it (Basic auth included).
    assert!(env.db.authenticate_user("owner", "").unwrap().is_none());

    let token = |host: &str, extra: Option<(&str, &str)>| {
        let mut b = req("POST", "/login/api/token").header("host", host);
        if let Some((k, v)) = extra {
            b = b.header(k, v);
        }
        env.send(json_body(b, json!({"username": "owner", "password": ""})))
    };
    let r = token("127.0.0.1:18100", None).await;
    assert_eq!(r.status, 200, "{:?}", r.json());
    assert_eq!(r.json()["user"]["has_password"], false);
    let bearer = r.json()["token"].as_str().unwrap().to_string();
    assert_eq!(token("localhost:18100", None).await.status, 200);
    // A DNS-rebinding page names its own host; a proxy says it forwarded.
    assert_eq!(token("evil.example.com:18100", None).await.status, 400);
    assert_eq!(
        token("127.0.0.1:18100", Some(("x-forwarded-for", "203.0.113.10")))
            .await
            .status,
        400
    );
    let remote = env
        .send(json_body(
            from_peer("POST", "/login/api/token", "203.0.113.10").header("host", "127.0.0.1"),
            json!({"username": "owner", "password": ""}),
        ))
        .await;
    assert_eq!(remote.status, 400);

    // It sets its first password without a current one; then it is an ordinary account.
    let r = env
        .send(json_body(
            req("POST", "/api/account/password")
                .header("authorization", format!("Bearer {bearer}")),
            json!({"new_password": "password123"}),
        ))
        .await;
    assert_eq!(r.status, 200, "{:?}", r.json());
    assert_eq!(token("127.0.0.1:18100", None).await.status, 401);
    assert!(
        env.db
            .authenticate_user("owner", "password123")
            .unwrap()
            .is_some()
    );
}

/// Listening on every address, an empty admin password is refused as before.
#[tokio::test]
async fn a_server_open_to_the_network_needs_the_admin_password() {
    let env = Env::new();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            json!({"admin": {"username": "owner", "password": ""},
                   "library": {"serve_readers": false}}),
        ))
        .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Password is required"}))
    );
    assert!(env.db.get_user("owner").unwrap().is_none());
}

/// `?path=` for a path: every byte but `A-Za-z0-9-_.~/` percent-encoded.
fn fs_query(p: &std::path::Path) -> String {
    let mut q = String::from("/setup/api/fs?path=");
    for b in p.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            q.push(b as char);
        } else {
            q.push_str(&format!("%{b:02X}"));
        }
    }
    q
}

/// Browse… for a library in a folder you choose: the subfolders of a folder on this
/// machine, for a browser on this machine only. Elsewhere the path is typed: a setup
/// code holder gets 403 too, as the listing would show them the server's disk.
#[tokio::test]
async fn the_folder_browser_answers_this_computer_only() {
    let env = Env::new();
    let root = env.dir.path().join("disk");
    std::fs::create_dir_all(root.join("Manga").join("Series A")).unwrap();
    std::fs::create_dir_all(root.join(".cache")).unwrap();
    std::fs::write(root.join("notes.txt"), "x").unwrap();
    let r = env.send(empty(req("GET", &fs_query(&root)))).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = r.json();
    assert_eq!(v["dirs"], json!(["Manga"]));
    assert_eq!(v["files"], json!([]));
    assert!(v["path"].as_str().unwrap().ends_with("disk"), "{v}");
    assert!(v["parent"].as_str().is_some());
    // Not a folder, missing, not a full path: 400 naming it.
    let r = env
        .send(empty(req("GET", &fs_query(&root.join("notes.txt")))))
        .await;
    assert_eq!(r.status, 400);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .ends_with("is a file, not a folder")
    );
    let r = env
        .send(empty(req("GET", &fs_query(&root.join("nope")))))
        .await;
    assert_eq!(r.status, 400);
    let r = env
        .send(empty(req("GET", "/setup/api/fs?path=manga")))
        .await;
    assert_eq!(r.status, 400);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("manga: not a full path")
    );

    // A browser here naming this machine is served. A page that rebinds its own name
    // to this machine reaches it over loopback too, but names its host; a local proxy
    // forwards requests from anywhere. Both are refused, and see nothing.
    let r = env
        .send(empty(
            req("GET", &fs_query(&root)).header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    for (name, value) in [
        ("host", "rebind.example.com:18100"),
        ("x-forwarded-for", "203.0.113.10"),
    ] {
        let r = env
            .send(empty(req("GET", &fs_query(&root)).header(name, value)))
            .await;
        assert_eq!(r.status, 403, "{name}: {}", r.text());
        assert!(!r.text().contains("Manga"), "{name}");
    }

    // Another computer: refused without the code, and with it.
    let far = "203.0.113.10";
    let r = env
        .send(empty(from_peer("GET", &fs_query(&root), far)))
        .await;
    assert_eq!((r.status, r.json()), (403, remote_refusal()));
    let code = normalize_code(&env.deps.setup.issue_code());
    let r = env
        .send(empty(
            from_peer("GET", &fs_query(&root), far).header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(
        (r.status, r.json()),
        (
            403,
            json!({"error": "Browse works on this computer only: type the folder's path."})
        )
    );
    // The options tell the page whether to offer Browse… at all.
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/options", far).header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(r.json()["local"], false);

    // Once set up, nobody browses through setup.
    let r = complete(&env, req("POST", "/setup/api/complete")).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env.send(empty(req("GET", &fs_query(&root)))).await;
    assert_eq!(r.status, 410);
    assert!(!r.text().contains("Manga"));
}

/// Wait for the setup Connect to settle (no longer starting or checking).
async fn settled_connect(env: &Env) -> serde_json::Value {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let r = env
            .send(empty(req("GET", "/setup/api/storage/connect")))
            .await;
        assert_eq!(r.status, 200, "{}", r.text());
        let v = r.json();
        if !matches!(v["state"].as_str(), Some("starting" | "checking")) {
            return v;
        }
        assert!(std::time::Instant::now() < until, "{v}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Local folder through the setup API: the options carry the path on file and whether
/// MOKURO_LIBRARY_PATH pins it, and a Connect without a full path is refused with the
/// wizard's words before any folder is opened.
#[tokio::test]
async fn the_folder_step_takes_a_full_path() {
    let env = Env::with_config(|c| c.storage.library.path = Some("/srv/manga".into()));
    let v = env
        .send(empty(req("GET", "/setup/api/options")))
        .await
        .json();
    assert_eq!(v["library"]["path"], "/srv/manga");
    let pinned = v["pinned"].as_object().unwrap();
    assert!(pinned.contains_key("path"), "{v}");
    // No path: refused at once.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect"),
            json!({"provider": "folder", "path": "  "}),
        ))
        .await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert_eq!(
        r.json()["error"],
        "Choose the library folder, or type its path."
    );
    // A relative path: the Connect fails before any folder is opened.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect"),
            json!({"provider": "folder", "path": "manga"}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = settled_connect(&env).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(
        v["error"],
        "Type the folder's path from the start: / or ~ on Linux and macOS, a drive letter such as D:\\ on Windows.",
        "{v}"
    );
    assert_eq!(
        env.deps.core.config.read().storage.library.backend,
        bunko_core::LibraryBackend::Local
    );
}

/// Local folder through the setup API, end to end on the live folder driver: Connect
/// with the path, the Check counts the volumes and series, the config names the folder
/// and the credentials keep its stub; a missing folder offers "Create it?", which makes
/// it.
#[tokio::test]
async fn a_folder_library_connects_through_setup() {
    let env = Env::new();
    let folder = env.dir.path().join("Manga");
    std::fs::create_dir_all(folder.join("Series A")).unwrap();
    std::fs::create_dir_all(folder.join("Series B")).unwrap();
    std::fs::write(folder.join("Series A/Vol 1.cbz"), b"zip-1").unwrap();
    std::fs::write(folder.join("Series A/Vol 2.cbz"), b"zip-2").unwrap();
    std::fs::write(folder.join("Series B/Vol 1.cbz"), b"zip-3").unwrap();
    let shown = folder.to_string_lossy().into_owned();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect"),
            json!({"provider": "folder", "path": shown}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = settled_connect(&env).await;
    assert_eq!(v["state"], "connected", "{v}");
    assert_eq!(v["provider"], "folder");
    assert_eq!(v["account"], shown.as_str());
    assert_eq!(v["check"]["folder"], shown.as_str());
    assert_eq!(
        v["check"]["summary"],
        format!("Found {shown}: 3 volumes in 2 series.")
    );
    let c = env.deps.core.config.read().clone();
    assert_eq!(
        c.storage.library.backend,
        bunko_core::LibraryBackend::Folder
    );
    assert_eq!(c.storage.library.path.as_deref(), Some(folder.as_path()));
    let saved = std::fs::read_to_string(env.dir.path().join("config.yaml")).unwrap();
    assert!(saved.contains("backend: folder"), "{saved}");
    let creds =
        std::fs::read_to_string(env.deps.core.layout.cloud_dir().join("credentials.json")).unwrap();
    assert!(creds.contains("\"folder\""), "{creds}");
    let v = env
        .send(empty(req("GET", "/setup/api/storage")))
        .await
        .json();
    assert_eq!(v["configured"]["backend"], "folder");
    assert_eq!(v["configured"]["path"], shown.as_str());
    // Connecting changed nothing in the folder.
    assert!(!folder.join(".mokuro-bunko.json").exists());
}

/// A folder library through setup from anywhere but a browser on this machine (a
/// setup-code holder on another computer, a request a local proxy forwarded, a page
/// naming another host): with no `storage.library.folder_roots`, refused before the
/// folder is opened, saying how to allow it; nothing is configured.
#[tokio::test]
async fn setup_from_elsewhere_needs_a_folder_root() {
    let env = Env::new();
    let folder = env.dir.path().join("Manga");
    std::fs::create_dir_all(folder.join("Series A")).unwrap();
    std::fs::write(folder.join("Series A/Vol 1.cbz"), b"zip-1").unwrap();
    let shown = folder.to_string_lossy().into_owned();
    let code = normalize_code(&env.deps.setup.issue_code());
    let far = "203.0.113.10";
    // Each with the setup code: the setup gate lets them in, the folder rule does not.
    let elsewhere = [
        from_peer("POST", "/setup/api/storage/connect", far),
        req("POST", "/setup/api/storage/connect").header("x-forwarded-for", far),
        req("POST", "/setup/api/storage/connect").header("host", "rebind.example.com:18100"),
    ];
    for b in elsewhere {
        let b = b.header("x-setup-code", code.as_str());
        let r = env
            .send(json_body(b, json!({"provider": "folder", "path": shown})))
            .await;
        assert_eq!(r.status, 200, "{}", r.text());
        let v = settled_connect(&env).await;
        assert_eq!(v["state"], "failed", "{v}");
        let e = v["error"].as_str().unwrap();
        assert!(e.contains("storage.library.folder_roots"), "{e}");
        assert!(e.contains("MOKURO_LIBRARY_FOLDER_ROOTS"), "{e}");
        assert!(e.contains("library connect folder"), "{e}");
        assert!(v["check"].is_null(), "the folder was never opened: {v}");
    }
    assert_eq!(
        env.deps.core.config.read().storage.library.backend,
        bunko_core::LibraryBackend::Local
    );
    // A browser on this machine names it.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect").header("host", "localhost:18100"),
            json!({"provider": "folder", "path": shown}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = settled_connect(&env).await;
    assert_eq!(v["state"], "connected", "{v}");
}

/// `?path=` of the folder field for a path (every byte but `A-Za-z0-9-_.~/` encoded).
fn field_query(p: &str) -> String {
    let mut q = String::from("/setup/api/storage/folder?path=");
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            q.push(b as char);
        } else {
            q.push_str(&format!("%{b:02X}"));
        }
    }
    q
}

/// A folder shaped like Mokuro Reader's Local Folder: series folders of `.cbz` volumes
/// and `.mokuro` sidecars, the root files and `history/`.
fn reader_folder(at: &std::path::Path) {
    for (series, vols) in [("Series A", 2), ("Series B", 1)] {
        std::fs::create_dir_all(at.join(series)).unwrap();
        for v in 1..=vols {
            std::fs::write(at.join(series).join(format!("Vol {v}.cbz")), b"zip").unwrap();
            std::fs::write(at.join(series).join(format!("Vol {v}.mokuro")), b"{}").unwrap();
        }
    }
    std::fs::write(at.join("catalog.json"), b"{}").unwrap();
    std::fs::write(at.join("volume-data.json"), b"{}").unwrap();
    std::fs::create_dir_all(at.join("history/dev")).unwrap();
}

/// The folder field's live answer: a Mokuro Reader library however its path is
/// written (a trailing slash, quotes, a `file://` address), an empty folder, files
/// without volumes, a missing folder, Bunko's own folder; nothing is connected or
/// configured by asking. "Use this folder" then takes the same spellings.
#[tokio::test]
async fn the_folder_field_says_what_is_there() {
    let env = Env::new();
    let lib = env.dir.path().join("Reader Library");
    reader_folder(&lib);
    let shown = lib.to_string_lossy().into_owned();
    for typed in [
        shown.clone(),
        format!("{shown}/"),
        format!("\"{shown}\""),
        format!("file://{}", shown.replace(' ', "%20")),
    ] {
        let r = env.send(empty(req("GET", &field_query(&typed)))).await;
        assert_eq!(r.status, 200, "{typed}: {}", r.text());
        let v = r.json();
        assert_eq!(v["verdict"], "library", "{typed}: {v}");
        assert_eq!(v["path"], shown.as_str(), "{typed}: {v}");
        assert_eq!(
            (v["volumes"].as_u64(), v["series"].as_u64()),
            (Some(3), Some(2))
        );
        assert_eq!(v["title"], "A Mokuro Reader library: 2 series, 3 volumes.");
        assert_eq!(v["usable"], true);
        assert_eq!(v["writable"], true);
    }
    let empty_dir = env.dir.path().join("Empty");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let v = env
        .send(empty(req(
            "GET",
            &field_query(&empty_dir.to_string_lossy()),
        )))
        .await
        .json();
    assert_eq!(
        (v["verdict"].as_str(), v["usable"].as_bool()),
        (Some("empty"), Some(true)),
        "{v}"
    );
    let photos = env.dir.path().join("Photos");
    std::fs::create_dir_all(&photos).unwrap();
    std::fs::write(photos.join("a.jpg"), b"x").unwrap();
    let v = env
        .send(empty(req("GET", &field_query(&photos.to_string_lossy()))))
        .await
        .json();
    assert_eq!(v["verdict"], "files", "{v}");
    let v = env
        .send(empty(req(
            "GET",
            &field_query(&env.dir.path().join("Later").to_string_lossy()),
        )))
        .await
        .json();
    assert_eq!(v["verdict"], "missing", "{v}");
    let cloud = env.deps.core.layout.cloud_dir();
    let v = env
        .send(empty(req("GET", &field_query(&cloud.to_string_lossy()))))
        .await
        .json();
    assert_eq!(
        (v["verdict"].as_str(), v["usable"].as_bool()),
        (Some("refused"), Some(false)),
        "{v}"
    );
    // Asking configured nothing.
    assert_eq!(
        env.deps.core.config.read().storage.library.backend,
        bunko_core::LibraryBackend::Local
    );
    assert_eq!(
        env.send(empty(req("GET", "/setup/api/storage/connect")))
            .await
            .json()["state"],
        "idle"
    );
    // "Use this folder" with the path as it was pasted.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect"),
            json!({"provider": "folder", "path": format!("\"{shown}/\"")}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = settled_connect(&env).await;
    assert_eq!(v["state"], "connected", "{v}");
    assert_eq!(v["account"], shown.as_str());
    assert_eq!(v["check"]["found"], true);
    assert_eq!(
        (
            v["check"]["volumes"].as_u64(),
            v["check"]["series"].as_u64()
        ),
        (Some(3), Some(2))
    );
}

/// A folder Bunko cannot write: refused for the setup that only adds OCR (purpose
/// `simple`), by the field and by Connect, whatever the page does; taken with the
/// Check's warning for hosting, where a read-only library is fine.
#[cfg(unix)]
#[tokio::test]
async fn an_unwritable_folder_is_refused_for_ocr_only() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let lib = env.dir.path().join("Read Only");
    reader_folder(&lib);
    let mode = |m| std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    if std::fs::create_dir(lib.join("probe")).is_ok() {
        // Root writes anywhere: nothing to see.
        mode(0o755);
        return;
    }
    let shown = lib.to_string_lossy().into_owned();
    let field = |simple: bool| {
        let mut q = field_query(&shown);
        if simple {
            q.push_str("&purpose=simple");
        }
        q
    };
    let v = env.send(empty(req("GET", &field(true)))).await.json();
    assert_eq!(
        (v["verdict"].as_str(), v["usable"].as_bool()),
        (Some("unwritable"), Some(false)),
        "{v}"
    );
    assert_eq!(
        v["title"],
        "Bunko cannot write here, so it could not save the OCR text."
    );
    let v = env.send(empty(req("GET", &field(false)))).await.json();
    assert_eq!(
        (v["verdict"].as_str(), v["usable"].as_bool()),
        (Some("unwritable"), Some(true)),
        "{v}"
    );
    // Connect for OCR only: refused, nothing configured.
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect"),
            json!({"provider": "folder", "path": shown, "purpose": "simple"}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = settled_connect(&env).await;
    mode(0o755);
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(
        v["error"],
        "Bunko cannot write here, so it could not save the OCR text. Choose a folder this user can write to, or change the folder's permissions."
    );
    assert_eq!(
        env.deps.core.config.read().storage.library.backend,
        bunko_core::LibraryBackend::Local
    );
    // Hosting: connected, with the Check's warning.
    mode(0o555);
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect"),
            json!({"provider": "folder", "path": shown}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = settled_connect(&env).await;
    mode(0o755);
    assert_eq!(v["state"], "connected", "{v}");
    assert_eq!(v["check"]["unwritable"], true, "{v}");
    assert!(
        v["check"]["warning"]
            .as_str()
            .unwrap()
            .contains("Bunko cannot write to this folder"),
        "{v}"
    );
}

/// The folder field for a browser on another computer (with the setup code): no
/// browsing, no suggestion, the operator's roots named; every folder outside them
/// refused, one inside them looked at.
#[tokio::test]
async fn the_folder_field_from_elsewhere_stays_in_the_roots() {
    let roots_tmp = tempfile::tempdir().unwrap();
    let root = roots_tmp.path().join("library");
    let env = Env::with_config(|c| c.storage.library.folder_roots = vec![root.clone()]);
    let lib = root.join("Manga");
    reader_folder(&lib);
    let outside = env.dir.path().join("Elsewhere");
    reader_folder(&outside);
    let code = normalize_code(&env.deps.setup.issue_code());
    let far = "203.0.113.10";
    let ask = |uri: String| from_peer("GET", &uri, far).header("x-setup-code", code.as_str());
    let v = env
        .send(empty(ask("/setup/api/storage/folder".into())))
        .await
        .json();
    assert_eq!(v["browse"], false, "{v}");
    assert_eq!(v["roots"], json!([root.to_string_lossy()]), "{v}");
    assert!(v["suggestion"].is_null(), "{v}");
    let v = env
        .send(empty(ask(field_query(&outside.to_string_lossy()))))
        .await
        .json();
    assert_eq!(v["verdict"], "refused", "{v}");
    assert_eq!(v["volumes"], 0, "nothing of the folder is told: {v}");
    assert!(
        v["detail"]
            .as_str()
            .unwrap()
            .contains("is not inside the folders"),
        "{v}"
    );
    let v = env
        .send(empty(ask(field_query(&lib.to_string_lossy()))))
        .await
        .json();
    assert_eq!(v["verdict"], "library", "{v}");
    // Without the code: the setup gate.
    let r = env
        .send(empty(from_peer(
            "GET",
            &field_query(&lib.to_string_lossy()),
            far,
        )))
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
    // The folder browser stays refused there, roots or not.
    let r = env.send(empty(ask(fs_query(&root)))).await;
    assert_eq!(r.status, 403);
}

/// "Create it?" through setup: a folder whose parent exists is made, one level only.
#[tokio::test]
async fn setup_creates_a_missing_library_folder() {
    let env = Env::new();
    let folder = env.dir.path().join("New Manga");
    let shown = folder.to_string_lossy().into_owned();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect"),
            json!({"provider": "folder", "path": shown}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = settled_connect(&env).await;
    assert_eq!(v["state"], "connected", "{v}");
    assert_eq!(v["check"]["found"], false, "{v}");
    assert_eq!(
        v["check"]["summary"],
        format!("There is no folder at {shown} yet. Create it?")
    );
    assert!(!folder.exists());
    let r = env
        .send(json_body(
            req("POST", "/setup/api/storage/connect/create"),
            json!({}),
        ))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["check"]["found"], true, "{}", r.text());
    assert!(folder.is_dir());
}

// ---- The simple setup: OCR for a Mokuro Reader library, no hosting ----------------------

/// The wizard's simple path: readers off, registration off, OCR on this machine.
fn simple_body(password: &str) -> serde_json::Value {
    json!({"purpose": "simple",
           "admin": {"username": "admin", "password": password},
           "registration": {"mode": "disabled"},
           "library": {"serve_readers": false, "link_progress": false},
           "ocr": {"on": true}})
}

/// A full build (OCR on this machine) whose restart is counted.
fn simple_env(
    edit: impl FnOnce(&mut bunko_core::Config),
) -> (Env, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let mut env = Env::with_config(edit);
    env.deps.machine = Some(std::sync::Arc::new(FakeMachine::default()));
    let restarts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = restarts.clone();
    env.deps.restart = Some(std::sync::Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    (env, restarts)
}

/// The restart a completion asks for runs 800 ms after its answer.
async fn restarts_after_the_answer(restarts: &std::sync::atomic::AtomicUsize) -> usize {
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    restarts.load(std::sync::atomic::Ordering::SeqCst)
}

/// `POST /login/api/token` with an empty password, as the login page sends it.
async fn passwordless_token(env: &Env, b: http::request::Builder) -> Resp {
    env.send(json_body(
        b,
        json!({"username": "admin", "password": "", "kind": "web"}),
    ))
    .await
}

/// From this computer the simple setup asks for no password: readers off, registration
/// off, the server listens on this computer only from its restart, and the admin page
/// opens from this computer without a sign-in, and from nowhere else.
#[tokio::test]
async fn the_simple_setup_on_this_computer_needs_no_password_and_closes_the_listener() {
    let (env, restarts) = simple_env(|_| {});
    assert_eq!(env.deps.core.config.read().server.host, "0.0.0.0");
    let here = || req("POST", "/setup/api/complete").header("host", "localhost:18100");
    let r = env.send(json_body(here(), simple_body(""))).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["restarting"], true, "{}", r.text());
    assert_eq!(r.json()["listen"], "127.0.0.1", "{}", r.text());
    assert_eq!(restarts_after_the_answer(&restarts).await, 1);
    let c = env.deps.core.config.read().clone();
    assert_eq!(c.server.host, "127.0.0.1");
    assert!(!c.server.serve_readers);
    assert_eq!(c.registration.mode, "disabled");
    let saved = bunko_core::config::load_config(Some(&env.dir.path().join("config.yaml"))).unwrap();
    assert_eq!(saved.server.host, "127.0.0.1");
    assert!(!saved.server.serve_readers);
    assert_eq!(saved.registration.mode, "disabled");
    assert!(env.db.passwordless_user("admin").unwrap().is_some());
    assert!(bunko_server::accounts::local::local_only(&env.deps.core));

    // Until the restart the old listener (every address) still serves: no sign-in
    // without a password yet.
    *env.deps.core.listener.write() = Some("0.0.0.0".parse().unwrap());
    assert!(!bunko_server::accounts::local::local_only(&env.deps.core));
    let r = passwordless_token(
        &env,
        req("POST", "/login/api/token").header("host", "localhost:18100"),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text());
    // Restarted on 127.0.0.1.
    *env.deps.core.listener.write() = Some("127.0.0.1".parse().unwrap());
    assert!(bunko_server::accounts::local::local_only(&env.deps.core));

    // The login page signs this computer in by itself...
    let r = env
        .send(empty(
            req("GET", "/login/api/local").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!((r.status, r.json()), (200, json!({"username": "admin"})));
    let r = passwordless_token(
        &env,
        req("POST", "/login/api/token").header("host", "localhost:18100"),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json()["user"]["role"], "admin");
    // ...and nothing else: a page naming another host (DNS rebinding), a proxied
    // request, another computer.
    for b in [
        || req("GET", "/login/api/local").header("host", "evil.example.com:18100"),
        || {
            req("GET", "/login/api/local")
                .header("host", "localhost:18100")
                .header("x-forwarded-for", "203.0.113.10")
        },
        || from_peer("GET", "/login/api/local", "203.0.113.10").header("host", "localhost:18100"),
    ] {
        let r = env.send(empty(b())).await;
        assert_eq!((r.status, r.json()), (200, json!({"username": null})));
    }
    for b in [
        req("POST", "/login/api/token").header("host", "evil.example.com:18100"),
        req("POST", "/login/api/token")
            .header("host", "localhost:18100")
            .header("x-forwarded-for", "203.0.113.10"),
        from_peer("POST", "/login/api/token", "203.0.113.10").header("host", "localhost:18100"),
    ] {
        assert_eq!(passwordless_token(&env, b).await.status, 400);
    }
}

/// From another computer (Docker, a NAS) the same short path asks for the admin
/// password: the server keeps listening on the network, serves no readers and lets
/// nobody register.
#[tokio::test]
async fn the_simple_setup_from_another_computer_asks_for_the_password() {
    let (env, restarts) = simple_env(|_| {});
    let code = env.deps.setup.issue_code();
    let far = || {
        from_peer("POST", "/setup/api/complete", "203.0.113.10")
            .header("host", "nas.example.net:8080")
            .header("x-setup-code", code.as_str())
    };
    let r = env.send(json_body(far(), simple_body(""))).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Password is required"}))
    );
    assert!(env.db.list_users(None).unwrap().is_empty());
    let r = env.send(json_body(far(), simple_body("password123"))).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["restarting"], false, "{}", r.text());
    assert_eq!(restarts_after_the_answer(&restarts).await, 0);
    let c = env.deps.core.config.read().clone();
    assert_eq!(c.server.host, "0.0.0.0");
    assert!(!c.server.serve_readers);
    assert_eq!(c.registration.mode, "disabled");
    assert!(
        env.db
            .authenticate_user("admin", "password123")
            .unwrap()
            .is_some()
    );
}

/// A listen address set by the environment (or `--host`) at every start cannot be
/// moved to this computer: the simple setup asks for a password then, and says why.
#[tokio::test]
async fn a_pinned_listen_address_makes_the_simple_setup_ask_for_a_password() {
    let (mut env, restarts) = simple_env(|_| {});
    env.deps.setup_env.listen_pinned_by = Some("MOKURO_HOST".into());
    let here = || req("POST", "/setup/api/complete").header("host", "localhost:18100");
    let r = env
        .send(empty(
            req("GET", "/setup/api/options").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!(r.json()["simple"]["offered"], true, "{}", r.text());
    assert_eq!(r.json()["simple"]["passwordless"], false, "{}", r.text());
    let why = r.json()["simple"]["password_reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        why.contains("MOKURO_HOST") && why.contains("0.0.0.0"),
        "{why}"
    );
    let r = env.send(json_body(here(), simple_body(""))).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Password is required"}))
    );
    assert!(env.db.list_users(None).unwrap().is_empty());
    let r = env
        .send(json_body(here(), simple_body("password123")))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["restarting"], false);
    assert_eq!(restarts_after_the_answer(&restarts).await, 0);
    assert_eq!(env.deps.core.config.read().server.host, "0.0.0.0");

    // Pinned to this computer already (a systemd unit's MOKURO_HOST=127.0.0.1): no
    // password, and nothing to move.
    let (mut env, restarts) = simple_env(|c| c.server.host = "127.0.0.1".into());
    env.deps.setup_env.listen_pinned_by = Some("MOKURO_HOST".into());
    let r = env.send(json_body(here(), simple_body(""))).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["restarting"], false);
    assert_eq!(restarts_after_the_answer(&restarts).await, 0);
    assert!(env.db.passwordless_user("admin").unwrap().is_some());
}

/// What the wizard's first step needs: whether the simple setup is offered here (a
/// build with OCR on this machine) and whether it asks for a password.
#[tokio::test]
async fn the_options_describe_the_simple_setup() {
    let (env, _) = simple_env(|_| {});
    let code = env.deps.setup.issue_code();
    let r = env
        .send(empty(
            req("GET", "/setup/api/options").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!(
        r.json()["simple"],
        json!({"offered": true, "passwordless": true, "password_reason": null}),
        "{}",
        r.text()
    );
    assert_eq!(r.json()["admin_preset"], false);
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/options", "203.0.113.10")
                .header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(r.json()["simple"]["offered"], true, "{}", r.text());
    assert_eq!(r.json()["simple"]["passwordless"], false);
    assert!(
        r.json()["simple"]["password_reason"]
            .as_str()
            .unwrap()
            .contains("another computer")
    );
    // A build without OCR here (lite) has no simple setup.
    let env = Env::new();
    let r = env.send(empty(req("GET", "/setup/api/options"))).await;
    assert_eq!(r.json()["simple"]["offered"], false, "{}", r.text());
}

/// The completion names its purpose, and the simple one is checked: no readers, no
/// remote access, OCR on this machine.
#[tokio::test]
async fn the_simple_setup_is_checked() {
    let (env, _) = simple_env(|_| {});
    let send =
        |body: serde_json::Value| env.send(json_body(req("POST", "/setup/api/complete"), body));
    let mut body = simple_body("");
    body["purpose"] = json!("everything");
    let r = send(body).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "purpose: simple or host"}))
    );
    let mut body = simple_body("");
    body["library"]["serve_readers"] = json!(true);
    let r = send(body).await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(r.json()["error"].as_str().unwrap().contains("readers"));
    let mut body = simple_body("");
    body["remote"] = json!({"access": "cloudflare"});
    let r = send(body).await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(r.json()["error"].as_str().unwrap().contains("remote"));
    assert!(env.db.list_users(None).unwrap().is_empty());
    // A build without OCR here.
    let env = Env::new();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            simple_body(""),
        ))
        .await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(r.json()["error"].as_str().unwrap().contains("OCR"));
    assert!(env.db.list_users(None).unwrap().is_empty());
}

/// Hosting a library (the full wizard) leaves the listen address alone, also from this
/// computer.
#[tokio::test]
async fn the_hosting_setup_leaves_the_listener_alone() {
    let (env, restarts) = simple_env(|_| {});
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete").header("host", "localhost:18100"),
            json!({"purpose": "host",
                   "admin": {"username": "owner", "password": ""},
                   "library": {"serve_readers": false}}),
        ))
        .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Password is required"}))
    );
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete").header("host", "localhost:18100"),
            json!({"purpose": "host",
                   "admin": {"username": "owner", "password": "password123"},
                   "registration": {"mode": "invite"},
                   "library": {"serve_readers": true}}),
        ))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["restarting"], false);
    assert_eq!(restarts_after_the_answer(&restarts).await, 0);
    let c = env.deps.core.config.read().clone();
    assert_eq!(c.server.host, "0.0.0.0");
    assert!(c.server.serve_readers);
    assert_eq!(c.registration.mode, "invite");
}

/// An admin password given when the container was made (`MOKURO_ADMIN_PASSWORD_FILE`):
/// the wizard asks for none, and the account `admin` gets that one.
#[tokio::test]
async fn an_admin_password_given_at_creation_is_used() {
    let (mut env, _) = simple_env(|_| {});
    let file = env.dir.path().join("admin-password");
    std::fs::write(&file, "a-long-secret-1\n").unwrap();
    env.deps.setup_env.admin_password_file = Some(file.clone());
    let code = env.deps.setup.issue_code();
    let far = || {
        from_peer("POST", "/setup/api/complete", "203.0.113.10")
            .header("x-setup-code", code.as_str())
    };
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/options", "203.0.113.10")
                .header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(r.json()["admin_preset"], true, "{}", r.text());
    assert!(!r.text().contains("a-long-secret-1"), "never shown");
    // Unreadable or too short: refused, nothing made.
    std::fs::write(&file, "short\n").unwrap();
    let r = env.send(json_body(far(), simple_body(""))).await;
    assert_eq!(r.status, 400, "{}", r.text());
    let msg = r.json()["error"].as_str().unwrap().to_string();
    assert!(msg.contains("MOKURO_ADMIN_PASSWORD_FILE"), "{msg}");
    assert!(!msg.contains("short"), "the value is never echoed: {msg}");
    assert!(env.db.list_users(None).unwrap().is_empty());
    std::fs::write(&file, "a-long-secret-1\n").unwrap();
    let r = env.send(json_body(far(), simple_body(""))).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["admin"], "admin");
    assert!(
        env.db
            .authenticate_user("admin", "a-long-secret-1")
            .unwrap()
            .is_some()
    );
}

/// `MOKURO_ADMIN_PASSWORD`, the value itself (a quick compose file): used like the
/// file, never shown.
#[tokio::test]
async fn an_admin_password_given_as_a_variable_is_used() {
    let (mut env, _) = simple_env(|_| {});
    env.deps.setup_env.admin_password = Some("a-long-secret-2".into());
    let code = env.deps.setup.issue_code();
    let r = env
        .send(empty(
            from_peer("GET", "/setup/api/options", "203.0.113.10")
                .header("x-setup-code", code.as_str()),
        ))
        .await;
    assert_eq!(r.json()["admin_preset"], true, "{}", r.text());
    assert!(!r.text().contains("a-long-secret-2"), "never shown");
    assert!(
        r.json()["simple"]["password_reason"]
            .as_str()
            .unwrap()
            .contains("MOKURO_ADMIN_PASSWORD)"),
        "{}",
        r.text()
    );
    let r = env
        .send(json_body(
            from_peer("POST", "/setup/api/complete", "203.0.113.10")
                .header("x-setup-code", code.as_str()),
            simple_body(""),
        ))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(!r.text().contains("a-long-secret-2"));
    assert!(
        env.db
            .authenticate_user("admin", "a-long-secret-2")
            .unwrap()
            .is_some()
    );
    let saved = std::fs::read_to_string(env.dir.path().join("config.yaml")).unwrap();
    assert!(!saved.contains("a-long-secret-2"), "not in the config");
}

/// Both set: the value itself wins, as `MOKURO_SECRETS_KEY` beats its `_FILE` twin.
#[tokio::test]
async fn the_admin_password_variable_beats_its_file() {
    let (mut env, _) = simple_env(|_| {});
    let file = env.dir.path().join("admin-password");
    std::fs::write(&file, "from-the-file-1\n").unwrap();
    env.deps.setup_env.admin_password = Some("from-the-variable-1".into());
    env.deps.setup_env.admin_password_file = Some(file);
    let r = env
        .send(empty(
            req("GET", "/setup/api/options").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!(r.json()["admin_preset"], true);
    assert!(!r.text().contains("from-the-"), "{}", r.text());
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete").header("host", "localhost:18100"),
            simple_body(""),
        ))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    // A preset password: no passwordless admin, and the listener stays.
    assert_eq!(r.json()["passwordless"], false);
    assert_eq!(env.deps.core.config.read().server.host, "0.0.0.0");
    assert!(
        env.db
            .authenticate_user("admin", "from-the-variable-1")
            .unwrap()
            .is_some()
    );
    assert!(
        env.db
            .authenticate_user("admin", "from-the-file-1")
            .unwrap()
            .is_none()
    );
}

/// A blank variable counts as unset (a template's empty default); a short one, or an
/// empty file, stops the setup naming the variable and the reason, never the value.
#[tokio::test]
async fn a_blank_or_short_admin_password_preset() {
    let (mut env, _) = simple_env(|_| {});
    env.deps.setup_env.admin_password = Some("  ".into());
    let r = env.send(empty(req("GET", "/setup/api/options"))).await;
    assert_eq!(r.json()["admin_preset"], false, "{}", r.text());
    assert_eq!(r.json()["simple"]["passwordless"], true, "{}", r.text());

    env.deps.setup_env.admin_password = Some("short7x".into());
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            simple_body(""),
        ))
        .await;
    assert_eq!(
        (r.status, r.json()),
        (
            400,
            json!({"error": "MOKURO_ADMIN_PASSWORD: Password must be at least 8 characters"})
        )
    );
    assert!(env.db.list_users(None).unwrap().is_empty());

    env.deps.setup_env.admin_password = None;
    let file = env.dir.path().join("admin-password");
    std::fs::write(&file, "\n").unwrap();
    env.deps.setup_env.admin_password_file = Some(file.clone());
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            simple_body(""),
        ))
        .await;
    assert_eq!(
        (r.status, r.json()),
        (
            400,
            json!({"error": format!("MOKURO_ADMIN_PASSWORD_FILE {}: the password file is empty", file.display())})
        )
    );
    env.deps.setup_env.admin_password_file = Some(env.dir.path().join("missing"));
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            simple_body(""),
        ))
        .await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("MOKURO_ADMIN_PASSWORD_FILE "),
        "{}",
        r.text()
    );
    assert!(env.db.list_users(None).unwrap().is_empty());
}

// ---- The passwordless admin, hardened (security review) -----------------------------

/// A simple setup finished from this computer, restarted onto 127.0.0.1.
async fn passwordless_env() -> Env {
    let (env, _) = simple_env(|_| {});
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete").header("host", "localhost:18100"),
            simple_body(""),
        ))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    *env.deps.core.listener.write() = Some("127.0.0.1".parse().unwrap());
    env
}

/// `GET /login/api/local` and the empty-password token with extra headers: (the name it
/// answers, the token's status).
async fn passwordless_answers(env: &Env, extra: &[(&str, &str)]) -> (serde_json::Value, u16) {
    let with = |mut b: http::request::Builder| {
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        b
    };
    let local = env
        .send(empty(with(
            req("GET", "/login/api/local").header("host", "localhost:18100"),
        )))
        .await;
    let token = passwordless_token(
        env,
        with(req("POST", "/login/api/token").header("host", "localhost:18100")),
    )
    .await;
    (local.json()["username"].clone(), token.status)
}

/// A page on another origin of this computer (a dev server, the reader) is not this
/// computer's owner: an `Origin` must be this server's own, a `Sec-Fetch-Site` must be
/// `same-origin` or `none`. No `Origin` (curl, a top-level navigation) passes as before.
#[tokio::test]
async fn pages_on_other_origins_are_not_this_computer() {
    let env = passwordless_env().await;
    assert_eq!(passwordless_answers(&env, &[]).await, (json!("admin"), 200));
    assert_eq!(
        passwordless_answers(
            &env,
            &[
                ("origin", "http://localhost:18100"),
                ("sec-fetch-site", "same-origin")
            ]
        )
        .await,
        (json!("admin"), 200)
    );
    assert_eq!(
        passwordless_answers(&env, &[("sec-fetch-site", "none")]).await,
        (json!("admin"), 200)
    );
    for extra in [
        &[("origin", "http://localhost:5173")][..],
        &[("origin", "https://reader.mokuro.app")][..],
        &[("origin", "null")][..],
        &[("sec-fetch-site", "cross-site")][..],
        &[("sec-fetch-site", "same-site")][..],
        &[
            ("origin", "http://localhost:18100"),
            ("sec-fetch-site", "same-site"),
        ][..],
    ] {
        assert_eq!(
            passwordless_answers(&env, extra).await,
            (serde_json::Value::Null, 400),
            "{extra:?}"
        );
    }
    // Finishing setup without the code, on a fresh install.
    for origin in ["http://localhost:5173", "https://reader.mokuro.app"] {
        let env = Env::new();
        env.deps.setup.issue_code();
        let r = complete(
            &env,
            req("POST", "/setup/api/complete")
                .header("host", "localhost:18100")
                .header("origin", origin),
        )
        .await;
        assert_eq!((r.status, r.json()), (403, remote_refusal()), "{origin}");
        assert_setup_untouched(&env).await;
    }
    let env = Env::new();
    let r = complete(
        &env,
        req("POST", "/setup/api/complete")
            .header("host", "localhost:18100")
            .header("origin", "http://localhost:18100"),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
}

/// The passwordless admin signs in only while nothing but this computer reaches
/// Bunko: readers off, registration disabled, Dynamic DNS off, no tunnel, and no sign
/// that a proxy or tunnel forwarded the request.
#[tokio::test]
async fn the_passwordless_admin_needs_bunko_closed() {
    let env = passwordless_env().await;
    type Edit = fn(&mut bunko_core::Config);
    let opens: [(&str, Edit, Edit); 3] = [
        (
            "readers",
            |c| c.server.serve_readers = true,
            |c| c.server.serve_readers = false,
        ),
        (
            "registration",
            |c| c.registration.mode = "self".into(),
            |c| c.registration.mode = "disabled".into(),
        ),
        (
            "dyndns",
            |c| c.dyndns.enabled = true,
            |c| c.dyndns.enabled = false,
        ),
    ];
    for (what, open, close) in opens {
        open(&mut env.config());
        assert_eq!(
            passwordless_answers(&env, &[]).await,
            (serde_json::Value::Null, 400),
            "{what}"
        );
        close(&mut env.config());
        assert_eq!(
            passwordless_answers(&env, &[]).await,
            (json!("admin"), 200),
            "{what}"
        );
    }
    let up = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let probe = up.clone();
    *env.deps.core.tunnel_up.write() = Some(std::sync::Arc::new(move || {
        probe.load(std::sync::atomic::Ordering::SeqCst)
    }));
    assert_eq!(
        passwordless_answers(&env, &[]).await,
        (serde_json::Value::Null, 400),
        "tunnel"
    );
    up.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(passwordless_answers(&env, &[]).await, (json!("admin"), 200));
    for (name, value) in [
        ("x-real-ip", "127.0.0.1"),
        ("forwarded", "for=127.0.0.1"),
        ("x-forwarded-host", "localhost:18100"),
        ("x-forwarded-proto", "https"),
        ("cf-connecting-ip", "203.0.113.10"),
        ("true-client-ip", "203.0.113.10"),
        ("via", "1.1 proxy"),
    ] {
        assert_eq!(
            passwordless_answers(&env, &[(name, value)]).await,
            (serde_json::Value::Null, 400),
            "{name}"
        );
    }
    // No Host, or a name that only looks like this computer.
    let r = env.send_as_is(empty(req("GET", "/login/api/local"))).await;
    assert_eq!(r.json()["username"], serde_json::Value::Null);
    let r = env
        .send_as_is(json_body(
            req("POST", "/login/api/token"),
            json!({"username": "admin", "password": ""}),
        ))
        .await;
    assert_eq!(r.status, 400);
    for host in ["localhost.:18100", "127.0.0.1.example.com:18100"] {
        let r = env
            .send(empty(req("GET", "/login/api/local").header("host", host)))
            .await;
        assert_eq!(r.json()["username"], serde_json::Value::Null, "{host}");
    }
    // The answer is not cached.
    let r = env
        .send(empty(
            req("GET", "/login/api/local").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!(r.header("cache-control"), Some("no-store"));
}

/// The code-free setup path wants a `Host` naming this computer too.
#[tokio::test]
async fn setup_without_a_host_needs_the_code() {
    let env = Env::new();
    env.deps.setup.issue_code();
    let r = env
        .send_as_is(json_body(
            req("POST", "/setup/api/complete"),
            complete_body(),
        ))
        .await;
    assert_eq!((r.status, r.json()), (403, remote_refusal()));
    assert_setup_untouched(&env).await;
}

/// Without a password only a web token (7 days) is issued; and the token route reads
/// JSON only.
#[tokio::test]
async fn a_passwordless_sign_in_gets_a_web_token_only() {
    let env = passwordless_env().await;
    for kind in ["reader", "processor"] {
        let r = env
            .send(json_body(
                req("POST", "/login/api/token").header("host", "localhost:18100"),
                json!({"username": "admin", "password": "", "kind": kind}),
            ))
            .await;
        assert_eq!(r.status, 400, "{kind}: {}", r.text());
    }
    let r = passwordless_token(
        &env,
        req("POST", "/login/api/token").header("host", "localhost:18100"),
    )
    .await;
    assert_eq!((r.status, r.json()["kind"].clone()), (200, json!("web")));
    let body = json!({"username": "admin", "password": ""}).to_string();
    let r = env
        .send(
            req("POST", "/login/api/token")
                .header("host", "localhost:18100")
                .header("content-type", "text/plain")
                .header("content-length", body.len().to_string())
                .body(axum::body::Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 415, "{}", r.text());
}

/// A config that cannot be saved must not leave an admin behind whose sign-in waits for
/// a listen address that never comes: the completion fails and setup stays open.
#[tokio::test]
async fn a_failed_save_leaves_setup_open() {
    let (env, restarts) = simple_env(|_| {});
    std::fs::create_dir(env.dir.path().join("config.yaml")).unwrap();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete").header("host", "localhost:18100"),
            simple_body(""),
        ))
        .await;
    assert_eq!(r.status, 500, "{}", r.text());
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .contains("could not save"),
        "{}",
        r.text()
    );
    assert!(env.db.list_users(None).unwrap().is_empty());
    assert_eq!(env.deps.core.config.read().server.host, "0.0.0.0");
    assert_eq!(restarts_after_the_answer(&restarts).await, 0);
    let r = env
        .send(empty(
            req("GET", "/setup/api/status").header("host", "localhost:18100"),
        ))
        .await;
    assert_eq!(r.json(), json!({"needs_setup": true}));
}

/// Hosting: a registration mode that could not be saved would be another one after the
/// next start. Setup reports the error and stays open; with the file writable again the
/// same answers finish it.
#[tokio::test]
async fn hosting_reports_a_mode_it_cannot_save() {
    let env = Env::new();
    let config = env.dir.path().join("config.yaml");
    std::fs::write(&config, "server:\n  port: 8080\n").unwrap();
    // The new file is written here first: a directory in its place stops the save.
    let blocked = env.dir.path().join("config.yaml.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let finish = |mode: &str| {
        json_body(
            req("POST", "/setup/api/complete"),
            json!({"purpose": "host",
                   "admin": {"username": "admin", "password": "password123"},
                   "library": {"serve_readers": true},
                   "registration": {"mode": mode}}),
        )
    };
    let r = env.send(finish("disabled")).await;
    assert_eq!(r.status, 500, "{}", r.text());
    let error = r.json()["error"].as_str().unwrap().to_string();
    assert!(error.contains("could not write"), "{error}");
    assert!(
        error.contains(
            "Make the config file and its folder writable, or set MOKURO_REGISTRATION_MODE, and finish setup again."
        ),
        "{error}"
    );
    assert!(env.db.list_users(None).unwrap().is_empty());
    assert_eq!(env.deps.core.config.read().registration.mode, "self");
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "server:\n  port: 8080\n"
    );
    let r = env.send(empty(req("GET", "/setup/api/status"))).await;
    assert_eq!(r.json(), json!({"needs_setup": true}));

    std::fs::remove_dir(&blocked).unwrap();
    let r = env.send(finish("disabled")).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let saved = bunko_core::config::load_config(Some(&config)).unwrap();
    assert_eq!(saved.registration.mode, "disabled");

    // The mode the server has already: nothing is lost, setup goes on as before.
    let env = Env::new();
    std::fs::create_dir(env.dir.path().join("config.yaml.tmp")).unwrap();
    let r = env.send(finish("self")).await;
    assert_eq!(r.status, 201, "{}", r.text());
}

/// What the next start would not have is an error; what the owner can set again in the
/// admin panel is a note.
#[tokio::test]
async fn hosting_reports_the_answers_it_cannot_save() {
    const RETRY: &str = "Make the config file and its folder writable";
    let readers = |on: bool| json!({"serve_readers": on});
    let ddns = json!({"access": "dyndns",
        "dyndns": {"provider": "duckdns", "domain": "x.duckdns.org", "token": "tok"}});
    for (what, file, library, mode, remote, refused) in [
        (
            "no readers",
            "registration: {mode: disabled}",
            readers(false),
            "disabled",
            json!({}),
            Some(", or set MOKURO_SERVE_READERS, and"),
        ),
        (
            "no readers, another mode",
            "server: {port: 8080}",
            readers(false),
            "disabled",
            json!({}),
            Some(", or set MOKURO_REGISTRATION_MODE and MOKURO_SERVE_READERS, and"),
        ),
        (
            "HTTPS",
            "server: {port: 8080}",
            readers(true),
            "self",
            json!({"ssl": {"mode": "self-signed"}}),
            Some(" and finish"),
        ),
        (
            "Dynamic DNS",
            "server: {port: 8080}",
            readers(true),
            "self",
            ddns,
            Some(" and finish"),
        ),
        (
            "an unreadable file",
            "server: [",
            readers(true),
            "self",
            json!({}),
            Some(", or set MOKURO_REGISTRATION_MODE and MOKURO_SERVE_READERS, and"),
        ),
        (
            "web apps",
            "server: {port: 8080}",
            readers(true),
            "self",
            json!({"cors_origins": ["https://reader.example"]}),
            None,
        ),
    ] {
        let env = Env::new();
        std::fs::write(env.dir.path().join("config.yaml"), file).unwrap();
        std::fs::create_dir(env.dir.path().join("config.yaml.tmp")).unwrap();
        let r = env
            .send(json_body(
                req("POST", "/setup/api/complete"),
                json!({"purpose": "host",
                       "admin": {"username": "admin", "password": "password123"},
                       "library": library, "remote": remote,
                       "registration": {"mode": mode}}),
            ))
            .await;
        let users = env.db.list_users(None).unwrap().len();
        if let Some(instead) = refused {
            assert_eq!((r.status, users), (500, 0), "{what}: {}", r.text());
            let error = r.json()["error"].as_str().unwrap().to_string();
            assert!(
                error.contains(&format!("{RETRY}{instead}")),
                "{what}: {error}"
            );
        } else {
            assert_eq!((r.status, users), (201, 1), "{what}: {}", r.text());
            assert!(r.text().contains(RETRY), "{what}: {}", r.text());
        }
    }
}

/// An attempt that was cut off (the browser went away during the save) leaves its answers
/// in the running configuration only. The next attempt goes by the file.
#[tokio::test]
async fn the_answers_of_an_attempt_that_was_cut_off_are_not_saved_ones() {
    let file = "server: {host: 0.0.0.0}\nregistration: {mode: self}\n";
    let env = Env::with_config(|c| c.registration.mode = "disabled".into());
    std::fs::write(env.dir.path().join("config.yaml"), file).unwrap();
    std::fs::create_dir(env.dir.path().join("config.yaml.tmp")).unwrap();
    let r = env
        .send(json_body(
            req("POST", "/setup/api/complete"),
            json!({"purpose": "host",
                   "admin": {"username": "admin", "password": "password123"},
                   "library": {"serve_readers": true},
                   "registration": {"mode": "disabled"}}),
        ))
        .await;
    assert_eq!(r.status, 500, "{}", r.text());
    assert!(env.db.list_users(None).unwrap().is_empty());

    // The simple setup from this computer: its listen address as well, and the restart
    // onto it.
    let (env, restarts) = simple_env(|c| {
        c.server.host = "127.0.0.1".into();
        c.server.serve_readers = false;
        c.registration.mode = "disabled".into();
    });
    let blocked = env.dir.path().join("config.yaml.tmp");
    std::fs::write(
        env.dir.path().join("config.yaml"),
        "server: {host: 0.0.0.0, serve_readers: false}\nregistration: {mode: disabled}\n",
    )
    .unwrap();
    std::fs::create_dir(&blocked).unwrap();
    let r = simple_here(&env).await;
    assert_eq!(r.status, 500, "{}", r.text());
    std::fs::remove_dir(&blocked).unwrap();
    let r = simple_here(&env).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["listen"], "127.0.0.1");
    assert_eq!(restarts_after_the_answer(&restarts).await, 1);
}

/// A browser at `http://[::1]:…` keeps reaching the server: it listens on `::1`.
#[tokio::test]
async fn a_browser_at_the_ipv6_loopback_keeps_it() {
    let (env, _) = simple_env(|_| {});
    let r = env
        .send(json_body(
            from_peer("POST", "/setup/api/complete", "::1").header("host", "[::1]:18100"),
            simple_body(""),
        ))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(r.json()["listen"], "::1");
    let saved = bunko_core::config::load_config(Some(&env.dir.path().join("config.yaml"))).unwrap();
    assert_eq!(saved.server.host, "::1");
}

/// The simple setup's completion from this computer.
async fn simple_here(env: &Env) -> Resp {
    env.send(json_body(
        req("POST", "/setup/api/complete").header("host", "localhost:18100"),
        simple_body(""),
    ))
    .await
}

/// A password file: a UTF-8 BOM and the line end go, inner and outer spaces stay; a
/// second line or a large file is refused.
#[tokio::test]
async fn the_admin_password_file_is_read_carefully() {
    let (mut env, _) = simple_env(|_| {});
    let file = env.dir.path().join("admin-password");
    env.deps.setup_env.admin_password_file = Some(file.clone());
    std::fs::write(&file, "one\nsecond-line-2\n").unwrap();
    let r = simple_here(&env).await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(
        r.json()["error"].as_str().unwrap().contains("one line"),
        "{}",
        r.text()
    );
    std::fs::write(&file, vec![b'x'; 5000]).unwrap();
    let r = simple_here(&env).await;
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(
        r.json()["error"].as_str().unwrap().contains("4 KiB"),
        "{}",
        r.text()
    );
    assert!(env.db.list_users(None).unwrap().is_empty());
    std::fs::write(&file, "\u{feff} two words 1 \r\n").unwrap();
    let r = simple_here(&env).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(
        env.db
            .authenticate_user("admin", " two words 1 ")
            .unwrap()
            .is_some()
    );
}

/// `--host` in either spelling pins the listen address, as the variables do.
#[test]
fn the_listen_address_pins() {
    use bunko_server::accounts::local::listen_pinned_in;
    let args = |a: &[&str]| {
        a.iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>()
            .into_iter()
    };
    let none = |_: &str| false;
    assert_eq!(
        listen_pinned_in(none, args(&["-c", "x.yaml", "serve"])),
        None
    );
    assert_eq!(
        listen_pinned_in(none, args(&["serve", "--host", "0.0.0.0"])).as_deref(),
        Some("--host")
    );
    assert_eq!(
        listen_pinned_in(none, args(&["serve", "--host=::"])).as_deref(),
        Some("--host")
    );
    assert_eq!(listen_pinned_in(none, args(&["serve", "--hostname"])), None);
    assert_eq!(
        listen_pinned_in(|n| n == "MOKURO_SERVER_HOST", args(&[])).as_deref(),
        Some("MOKURO_SERVER_HOST")
    );
}
