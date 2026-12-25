//! Registration API. Ports tests/integration/test_registration.py.

mod accounts_support;

use accounts_support::*;
use bunko_core::Role;
use bunko_db::{InviteStatus, UserStatus};
use serde_json::json;
use std::time::{Duration, Instant};

/// A server that is set up: it has an admin.
fn env(mode: &str, default_role: &str) -> Env {
    let env = Env::with_config(|c| {
        c.registration.mode = mode.into();
        c.registration.default_role = default_role.into();
    });
    env.user("owner", "owner-password-1", Role::Admin);
    env
}

/// The accounts beside the owner's.
fn signed_up(env: &Env) -> usize {
    let users = env.db.list_users(None).unwrap();
    assert_eq!(env.db.count_users(None).unwrap() as usize, users.len());
    users.iter().filter(|u| u.username != "owner").count()
}

async fn register(env: &Env, body: serde_json::Value) -> Resp {
    env.send(json_body(req("POST", "/api/register"), body))
        .await
}

#[tokio::test]
async fn self_registration() {
    let env = env("self", "registered");
    let r = register(
        &env,
        json!({"username": "newuser", "password": "password123"}),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(
        r.json(),
        json!({"success": true, "message": "Registration successful", "username": "newuser", "status": "active"})
    );
    let u = env.db.get_user("newuser").unwrap().unwrap();
    assert_eq!((u.role, u.status), (Role::Registered, UserStatus::Active));
    assert!(
        env.db
            .authenticate_user("newuser", "password123")
            .unwrap()
            .is_some(),
        "hashed, and it verifies"
    );

    let r = register(
        &env,
        json!({"username": "newuser", "password": "password456"}),
    )
    .await;
    assert_eq!(r.status, 409);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .contains("already exists")
    );
}

/// `users/<name>/` holds an account's progress, history and corrections, and a Windows
/// or macOS library disk folds case: a name that differs from an existing one only in
/// case would share that account's tree, so it is taken.
#[tokio::test]
async fn a_name_differing_only_in_case_is_taken() {
    let env = env("self", "registered");
    let r = register(
        &env,
        json!({"username": "alice", "password": "password123"}),
    )
    .await;
    assert_eq!(r.status, 201);
    for name in ["ALICE", "Alice"] {
        let r = register(&env, json!({"username": name, "password": "password123"})).await;
        assert_eq!(r.status, 409, "{name}");
        assert!(env.db.get_user(name).unwrap().is_none(), "{name}");
    }
}

#[tokio::test]
async fn username_is_stripped_before_validation() {
    let env = env("self", "registered");
    let r = register(
        &env,
        json!({"username": "  spaced  ", "password": "password123"}),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(r.json()["username"], "spaced");
    assert!(env.db.get_user("spaced").unwrap().is_some());
}

#[tokio::test]
async fn validation_errors_keep_the_words_register_js_routes_on() {
    let env = env("self", "registered");
    let cases = [
        (json!({"password": "password123"}), "Username"),
        (json!({"username": "testuser"}), "Password"),
        (
            json!({"username": "testuser", "password": "short"}),
            "8 characters",
        ),
        (
            json!({"username": "ab", "password": "password123"}),
            "3-32 characters",
        ),
        (
            json!({"username": "test@user!", "password": "password123"}),
            "3-32 characters",
        ),
        (
            json!({"username": 5, "password": "password123"}),
            "Username is required",
        ),
    ];
    for (body, needle) in cases {
        let r = register(&env, body.clone()).await;
        assert_eq!(r.status, 400, "{body}");
        assert!(
            r.json()["error"].as_str().unwrap().contains(needle),
            "{body} -> {}",
            r.text()
        );
    }
    for bad in [
        "a".repeat(33),
        "user name".into(),
        "user/name".into(),
        "user.name".into(),
    ] {
        assert_eq!(
            register(&env, json!({"username": bad, "password": "password123"}))
                .await
                .status,
            400
        );
    }
    for good in ["user123", "user_name", "user-name"] {
        assert_eq!(
            register(&env, json!({"username": good, "password": "password123"}))
                .await
                .status,
            201
        );
    }
    let r = env
        .send(raw(req("POST", "/api/register"), b"not json"))
        .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Invalid JSON body"}))
    );
    let r = env.send(raw(req("POST", "/api/register"), b"[1]")).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Invalid JSON body"}))
    );
    let r = env.send(empty(req("POST", "/api/register"))).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Invalid JSON body"}))
    );
}

#[tokio::test]
async fn disabled_mode() {
    let env = env("disabled", "registered");
    let r = register(
        &env,
        json!({"username": "newuser", "password": "password123"}),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (403, json!({"error": "Registration is disabled"}))
    );
}

#[tokio::test]
async fn invite_mode() {
    let env = env("invite", "registered");
    env.user("boss", "boss-password-1", Role::Admin);
    let code = env
        .db
        .create_invite(Role::Editor, "7d", Some("boss"))
        .unwrap();

    let r = register(
        &env,
        json!({"username": "noinvite", "password": "password123"}),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Invite code is required"}))
    );
    let r = register(
        &env,
        json!({"username": "badinvite", "password": "password123", "invite_code": "nope"}),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Invalid or expired invite code"}))
    );
    let r = register(
        &env,
        json!({"username": "nullinvite", "password": "password123", "invite_code": null}),
    )
    .await;
    assert_eq!(
        r.status, 400,
        "null is the string 'None', not a missing code"
    );
    assert_eq!(r.json()["error"], "Invalid or expired invite code");

    let r = register(
        &env,
        json!({"username": "invited", "password": "password123", "invite_code": code}),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(r.json()["status"], "active");
    assert_eq!(
        env.db.get_user("invited").unwrap().unwrap().role,
        Role::Editor
    );
    let info = env.db.invite_info(&code).unwrap().unwrap();
    assert_eq!(info.used_by.as_deref(), Some("invited"));
    assert_eq!(info.status, InviteStatus::Used);

    let r = register(
        &env,
        json!({"username": "second", "password": "password123", "invite_code": code}),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "Invalid or expired invite code"}))
    );
}

#[tokio::test]
async fn approval_mode() {
    let env = env("approval", "editor");
    let r = register(
        &env,
        json!({"username": "pending1", "password": "password123"}),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(
        r.json(),
        json!({"success": true, "message": "Registration submitted for approval", "username": "pending1", "status": "pending"})
    );
    let u = env.db.get_user("pending1").unwrap().unwrap();
    assert_eq!((u.role, u.status), (Role::Editor, UserStatus::Pending));
    assert!(
        env.db
            .authenticate_user("pending1", "password123")
            .unwrap()
            .is_none()
    );
    env.db.approve_user("pending1").unwrap();
    assert!(
        env.db
            .authenticate_user("pending1", "password123")
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn default_role_is_read_live_and_legacy_writer_maps_to_uploader() {
    let env = env("self", "uploader");
    register(&env, json!({"username": "up1", "password": "password123"})).await;
    assert_eq!(
        env.db.get_user("up1").unwrap().unwrap().role,
        Role::Uploader
    );
    env.config().registration.default_role = "writer".into();
    register(&env, json!({"username": "up2", "password": "password123"})).await;
    assert_eq!(
        env.db.get_user("up2").unwrap().unwrap().role,
        Role::Uploader
    );
    env.config().registration.mode = "disabled".into();
    assert_eq!(
        register(&env, json!({"username": "up3", "password": "password123"}))
            .await
            .status,
        403
    );
}

#[tokio::test]
async fn info_endpoints() {
    for (mode, expected) in [
        ("self", json!({"mode": "self", "enabled": true})),
        ("disabled", json!({"mode": "disabled", "enabled": false})),
        (
            "invite",
            json!({"mode": "invite", "enabled": true, "requires_invite": true}),
        ),
        ("approval", json!({"mode": "approval", "enabled": true})),
    ] {
        let env = env(mode, "registered");
        for path in ["/api/register", "/api/register/config"] {
            let r = env.send(empty(req("GET", path))).await;
            assert_eq!(
                (r.status, r.json()),
                (200, expected.clone()),
                "{mode} {path}"
            );
        }
    }
}

#[tokio::test]
async fn methods_and_pages() {
    let env = env("self", "registered");
    for path in [
        "/api/register",
        "/api/register/config",
        "/register",
        "/register/",
    ] {
        let r = env.send(empty(req("OPTIONS", path))).await;
        assert_eq!(
            (r.status, r.header("allow")),
            (204, Some("GET, POST, OPTIONS")),
            "{path}"
        );
    }
    for (method, path) in [
        ("PUT", "/api/register"),
        ("DELETE", "/api/register"),
        ("POST", "/api/register/config"),
    ] {
        let r = env.send(empty(req(method, path))).await;
        assert_eq!(
            (r.status, r.json()),
            (405, json!({"error": "Method not allowed"})),
            "{method} {path}"
        );
    }
    for path in ["/register", "/register/"] {
        let r = env.send(empty(req("GET", path))).await;
        assert_eq!(r.status, 200);
        assert!(r.text().contains("register.js"));
        assert!(
            r.header("cache-control").is_none(),
            "registration sends no Cache-Control"
        );
    }
    let r = env.send(empty(req("GET", "/register/register.js"))).await;
    assert_eq!(r.status, 200);
    let r = env.send(empty(req("GET", "/register/missing.js"))).await;
    assert_eq!(
        (r.status, r.json()),
        (404, json!({"error": "File not found"}))
    );
    // Unrelated paths are not ours.
    assert_eq!(env.send(empty(req("GET", "/api/other"))).await.status, 418);
}

/// Regression (review finding): 20 parallel registrations with one invite code made 20
/// accounts (the account was created, then the invite consumed in a second step). The
/// account and the invite's consumption are now one transaction: exactly one succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_registrations_with_one_invite_make_one_account() {
    let env = env("invite", "registered");
    let code = env.db.create_invite(Role::Uploader, "7d", None).unwrap();
    let app = env.app();
    let tasks: Vec<_> = (0..20)
        .map(|i| {
            let (app, code) = (app.clone(), code.clone());
            tokio::spawn(async move {
                send(
                    app,
                    json_body(
                        req("POST", "/api/register"),
                        json!({"username": format!("racer{i}"), "password": "password123", "invite_code": code}),
                    ),
                )
                .await
            })
        })
        .collect();
    let mut created = 0;
    for t in tasks {
        let r = t.await.unwrap();
        match r.status {
            201 => created += 1,
            400 => assert_eq!(r.json()["error"], "Invalid or expired invite code"),
            other => panic!("unexpected {other}: {}", r.text()),
        }
    }
    assert_eq!(created, 1);
    let racers = env
        .db
        .list_users(None)
        .unwrap()
        .into_iter()
        .filter(|u| u.username.starts_with("racer"))
        .count();
    assert_eq!(racers, 1);
    assert_eq!(
        env.db.invite_info(&code).unwrap().unwrap().status,
        InviteStatus::Used
    );
}

/// Sign-up opens when setup is finished, as the owner chose there: until the server has
/// an admin nobody registers, in any mode.
#[tokio::test]
async fn sign_up_opens_when_setup_is_finished() {
    for before in ["self", "invite", "approval", "disabled"] {
        for chosen in ["self", "invite", "approval", "disabled"] {
            let what = format!("{before}, then {chosen}");
            let env = Env::with_config(|c| c.registration.mode = before.into());
            let code = env.db.create_invite(Role::Registered, "7d", None).unwrap();
            let body = |name: &str| json!({"username": name, "password": "password123", "invite_code": code});
            let r = register(&env, body("early")).await;
            let said = if before == "disabled" {
                "Registration is disabled"
            } else {
                "Finish setting up this server first"
            };
            assert_eq!(
                (r.status, r.json()),
                (403, json!({"error": said})),
                "{what}"
            );
            assert!(env.db.list_users(None).unwrap().is_empty(), "{what}");

            let r = env
                .send(json_body(
                    req("POST", "/setup/api/complete"),
                    json!({"admin": {"username": "admin", "password": "password123"},
                           "registration": {"mode": chosen}}),
                ))
                .await;
            assert_eq!(r.status, 201, "{what}: {}", r.text());

            let r = register(&env, body("reader")).await;
            let status = env.db.get_user("reader").unwrap().map(|u| u.status);
            let expected = match chosen {
                "disabled" => (403, None),
                "approval" => (201, Some(UserStatus::Pending)),
                _ => (201, Some(UserStatus::Active)),
            };
            assert_eq!((r.status, status), expected, "{what}: {}", r.text());
        }
    }
}

/// Open registration makes a bounded number of accounts, whoever asks and from however
/// many addresses; the ones past it are told when to come back.
#[tokio::test]
async fn open_registration_makes_a_bounded_number_of_accounts() {
    let start = Instant::now();
    let env = env("self", "registered");
    // The limiter's own clock: how long the test takes plays no part.
    let clock = |after: u64| {
        let limiter = &env.deps.core.signup_limiter;
        limiter.set_now(start + Duration::from_secs(after));
    };
    clock(0);
    let sign_up = async |i: usize, peer: &str| {
        let r = env
            .send(json_body(
                from_peer("POST", "/api/register", peer),
                json!({"username": format!("user{i}"), "password": "password123"}),
            ))
            .await;
        if r.status == 429 {
            assert!(r.header("retry-after").unwrap().parse::<u64>().unwrap() > 0);
            assert!(r.json()["error"].as_str().unwrap().contains("Try again in"));
        }
        r.status
    };
    let mut made = 0;
    for i in 0..50 {
        // One IPv6 network is one client, whatever address of it asks.
        let status = sign_up(i, &format!("2001:db8:aa:1::{:x}", i + 1)).await;
        made += usize::from(status == 201);
    }
    assert_eq!(made, 10);
    assert_eq!(signed_up(&env), 10);
    for i in 50..200 {
        let status = sign_up(i, &format!("192.0.2.{i}")).await;
        assert!([201, 429].contains(&status), "{status}");
    }
    assert_eq!(signed_up(&env), 60);
    // A name that is taken costs no sign-up, and then there is one more a minute.
    assert_eq!(sign_up(0, "192.0.2.1").await, 409);
    clock(59);
    assert_eq!(sign_up(200, "192.0.2.1").await, 429);
    clock(60);
    assert_eq!(sign_up(200, "192.0.2.1").await, 201);
    assert_eq!(sign_up(201, "192.0.2.2").await, 429);

    // A wrong form costs nothing, and an invite is let through.
    env.config().registration.mode = "invite".into();
    let code = env.db.create_invite(Role::Registered, "7d", None).unwrap();
    let r = register(
        &env,
        json!({"username": "invited", "password": "password123", "invite_code": code}),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.text());
}

/// With approval, sign-ups stop while a hundred accounts wait for it.
#[tokio::test]
async fn approval_mode_stops_while_too_many_accounts_wait() {
    let env = env("approval", "registered");
    for i in 0..100 {
        env.db
            .create_user(
                &format!("waiting{i}"),
                "password123",
                Role::Registered,
                UserStatus::Pending,
                "",
            )
            .unwrap();
    }
    let body = json!({"username": "late", "password": "password123"});
    let r = register(&env, body.clone()).await;
    assert_eq!(r.status, 429, "{}", r.text());
    assert!(env.db.get_user("late").unwrap().is_none());
    // The owner was told: it is news again only after a sign-up found room.
    let limiter = &env.deps.core.signup_limiter;
    assert!(!limiter.queue_filled(true));
    env.db.approve_user("waiting0").unwrap();
    assert_eq!(register(&env, body).await.status, 201);
    assert!(limiter.queue_filled(true));
    assert!(!limiter.queue_filled(true));
}

/// A sign-up the database refuses at the last moment, after its place was taken, gives
/// that place back: the client's and the server's.
#[tokio::test]
async fn a_failed_account_costs_no_sign_up() {
    let env = env("self", "registered");
    // One moment for the whole test: no place comes back by itself.
    env.deps.core.signup_limiter.set_now(Instant::now());
    let sign_up = async |name: String, peer: &str| {
        env.send(json_body(
            from_peer("POST", "/api/register", peer),
            json!({"username": name, "password": "password123"}),
        ))
        .await
        .status
    };
    let database = rusqlite::Connection::open(env.config().storage.layout().database()).unwrap();
    for mode in ["self", "approval"] {
        env.config().registration.mode = mode.into();
        database
            .execute_batch(
                "CREATE TRIGGER no_more BEFORE INSERT ON users \
                 BEGIN INSERT INTO not_there VALUES (1); END;",
            )
            .unwrap();
        // More than one address may (10), and in all more than the server may (60).
        for i in 0..72 {
            let peer = format!("192.0.2.{}", 1 + i % 6);
            assert_eq!(sign_up(format!("lost{i}"), &peer).await, 500, "{mode} {i}");
        }
        database.execute_batch("DROP TRIGGER no_more").unwrap();
        assert_eq!(signed_up(&env), 0, "{mode}");
    }
    env.config().registration.mode = "self".into();
    for address in 1..=6 {
        let peer = format!("192.0.2.{address}");
        for i in 0..10 {
            let name = format!("made{address}-{i}");
            assert_eq!(sign_up(name, &peer).await, 201, "{peer} {i}");
        }
        assert_eq!(sign_up(format!("over{address}"), &peer).await, 429);
    }
    assert_eq!(signed_up(&env), 60);
    assert_eq!(sign_up("late".into(), "192.0.2.99").await, 429);
}
