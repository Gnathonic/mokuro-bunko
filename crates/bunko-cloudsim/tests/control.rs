//! The control API over HTTP, as the reader and the rig drive it: seeding and listing,
//! faults, knobs, the request log, reset, and CORS.

use base64::Engine;
use serde_json::{Value, json};

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn post(base: &str, path: &str, body: Value) -> (u16, Value) {
    let r = http()
        .post(format!("{base}/_sim/{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn get(base: &str, path: &str) -> Value {
    http()
        .get(format!("{base}/_sim/{path}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

async fn token(base: &str, provider: &str, account: &str) -> String {
    let (s, v) = post(
        base,
        "token",
        json!({"provider": provider, "account": account}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    v["access_token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn health_names_the_providers() {
    let sim = bunko_cloudsim::start().await;
    assert_eq!(
        get(&sim.base, "health").await,
        json!({"ok": true, "providers": ["google", "microsoft", "mega"],
               "preauth": sim.preauth_base})
    );
}

#[tokio::test]
async fn seeded_files_are_listed_on_every_provider() {
    let sim = bunko_cloudsim::start().await;
    let files = json!([
        {"path": "mokuro-reader/Series A/Vol 1.cbz", "content_base64": b64(b"cbz bytes")},
        {"path": "mokuro-reader/Series A/Vol 1.mokuro", "content_base64": b64(b"{}")},
    ]);
    for p in ["google", "microsoft", "mega"] {
        let (s, v) = post(
            &sim.base,
            "seed",
            json!({"provider": p, "account": "alice", "files": files}),
        )
        .await;
        assert_eq!((s, v), (200, json!({"seeded": 2})), "{p}");
        let listed = get(&sim.base, &format!("files?provider={p}&account=alice")).await;
        assert_eq!(
            listed,
            json!([
                {"path": "mokuro-reader/Series A/Vol 1.cbz", "size": 9,
                 "sha256": "0dc2f81a560197a880619a8d3d023ee545836571d26115356beacc0627db95bc"},
                {"path": "mokuro-reader/Series A/Vol 1.mokuro", "size": 2,
                 "sha256": "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"},
            ]),
            "{p}"
        );
        // Another account sees nothing.
        let other = get(&sim.base, &format!("files?provider={p}&account=bob")).await;
        assert_eq!(other, json!([]), "{p}");
    }
    // Seeding the same path again replaces the file.
    post(
        &sim.base,
        "seed",
        json!({"provider": "google", "account": "alice",
               "files": [{"path": "mokuro-reader/Series A/Vol 1.mokuro", "content_base64": b64(b"{\"v\":2}")}]}),
    )
    .await;
    let listed = get(&sim.base, "files?provider=google&account=alice").await;
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[1]["size"], 7);
}

#[tokio::test]
async fn a_fault_fires_its_times_then_stops() {
    let sim = bunko_cloudsim::start().await;
    let t = token(&sim.base, "google", "default").await;
    let (s, _) = post(
        &sim.base,
        "fault",
        json!({"provider": "google", "method": "GET", "path_has": "/drive/v3/about",
               "status": 429, "reason": "rateLimitExceeded", "retry_after": 1, "times": 2}),
    )
    .await;
    assert_eq!(s, 200);
    let about = || {
        http()
            .get(format!("{}/drive/v3/about", sim.drive_api_base()))
            .bearer_auth(&t)
            .send()
    };
    for _ in 0..2 {
        let r = about().await.unwrap();
        assert_eq!(r.status(), 429);
        assert_eq!(r.headers()["retry-after"], "1");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"]["errors"][0]["reason"], "rateLimitExceeded");
    }
    assert_eq!(about().await.unwrap().status(), 200);

    // OneDrive the same way.
    let mt = token(&sim.base, "microsoft", "default").await;
    post(
        &sim.base,
        "fault",
        json!({"provider": "microsoft", "path_has": "/me/drive", "status": 503,
               "reason": "serviceNotAvailable"}),
    )
    .await;
    let r = || {
        http()
            .get(format!("{}/me/drive", sim.graph_api_base()))
            .bearer_auth(&mt)
            .send()
    };
    assert_eq!(r().await.unwrap().status(), 503);
    assert_eq!(r().await.unwrap().status(), 200);
}

/// A fault planted for many requests stays until it is lifted, its account's alone.
#[tokio::test]
async fn a_fault_stays_until_it_is_lifted() {
    let sim = bunko_cloudsim::start().await;
    let lift = |body: Value| {
        http()
            .delete(format!("{}/_sim/fault", sim.base))
            .json(&body)
            .send()
    };
    for (p, path) in [("google", "/drive/v3/about"), ("microsoft", "/me/drive")] {
        let t = token(&sim.base, p, "default").await;
        let url = match p {
            "google" => format!("{}{path}", sim.drive_api_base()),
            _ => format!("{}{path}", sim.graph_api_base()),
        };
        let status = || async {
            let r = http().get(&url).bearer_auth(&t).send().await.unwrap();
            r.status().as_u16()
        };
        post(
            &sim.base,
            "fault",
            json!({"provider": p, "path_has": path, "status": 507, "times": 1000}),
        )
        .await;
        assert_eq!((status().await, status().await), (507, 507), "{p}");
        let other = lift(json!({"provider": p, "account": "other"})).await;
        assert_eq!(other.unwrap().status(), 200);
        assert_eq!(status().await, 507, "{p}");
        assert_eq!(lift(json!({"provider": p})).await.unwrap().status(), 200);
        assert_eq!(status().await, 200, "{p}");
    }

    sim.mega_account("m", "m@cloudsim.test", "pw");
    let sid = mega_sid(&sim, "m@cloudsim.test").await;
    let url = format!("{}cs?id=1&sid={sid}", sim.mega_origin());
    let ug = || async {
        let r = http().post(&url).body("[{\"a\":\"ug\"}]").send().await;
        r.unwrap().text().await.unwrap()
    };
    let (s, v) = post(
        &sim.base,
        "knobs",
        json!({"provider": "mega", "account": "m",
               "fail_command": {"command": "ug", "code": -17, "times": 1000}}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!((ug().await, ug().await), ("[-17]".into(), "[-17]".into()));
    let r = lift(json!({"provider": "mega", "account": "m"})).await;
    assert_eq!(r.unwrap().status(), 200);
    assert!(ug().await.starts_with("[{"));
}

#[tokio::test]
async fn knobs_change_behaviour_and_unknown_ones_are_refused() {
    let sim = bunko_cloudsim::start().await;
    let t = token(&sim.base, "google", "default").await;
    for n in 0..3 {
        sim.drive("default").put("root", &format!("f{n}"), b"x");
    }
    let (s, _) = post(
        &sim.base,
        "knobs",
        json!({"provider": "google", "page_size": 2, "sha256": false}),
    )
    .await;
    assert_eq!(s, 200);
    let v: Value = http()
        .get(format!("{}/drive/v3/files", sim.drive_api_base()))
        .bearer_auth(&t)
        .query(&[("q", "'me' in owners")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["files"].as_array().unwrap().len(), 2);
    assert!(v["nextPageToken"].is_string());
    assert!(v["files"][0].get("sha256Checksum").is_none());
    let (s, v) = post(
        &sim.base,
        "knobs",
        json!({"provider": "google", "no_such_knob": 1}),
    )
    .await;
    assert_eq!(s, 400);
    assert!(v["error"].as_str().unwrap().contains("no_such_knob"));
    let (s, _) = post(
        &sim.base,
        "knobs",
        json!({"provider": "mega", "account": "m", "eagain": 2, "overquota": true}),
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = post(
        &sim.base,
        "knobs",
        json!({"provider": "microsoft", "ignore_range": true, "interrupt_fragment": null}),
    )
    .await;
    assert_eq!(s, 200);
    assert!(sim.onedrive("default").lock().ignore_range);
}

#[tokio::test]
async fn the_log_records_classes_units_and_bytes() {
    let sim = bunko_cloudsim::start().await;
    let t = token(&sim.base, "google", "default").await;
    let data: Vec<u8> = (0..1000).map(|i| (i % 256) as u8).collect();
    let id = sim.drive("default").put("root", "a.cbz", &data);
    let api = sim.drive_api_base();
    let r = http()
        .get(format!("{api}/drive/v3/files/{id}"))
        .query(&[("alt", "media")])
        .bearer_auth(&t)
        .send()
        .await
        .unwrap();
    assert_eq!(r.bytes().await.unwrap().len(), 1000);
    let body = format!(
        "--b\r\nContent-Type: application/json\r\n\r\n{}\r\n--b\r\nContent-Type: application/octet-stream\r\n\r\n{}\r\n--b--",
        json!({"name": "up.bin", "parents": ["root"]}),
        "u".repeat(500)
    );
    let up_len = body.len() as u64;
    let r = http()
        .post(format!("{api}/upload/drive/v3/files"))
        .query(&[("uploadType", "multipart")])
        .bearer_auth(&t)
        .header("Content-Type", "multipart/related; boundary=b")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = http()
        .get(format!("{api}/drive/v3/about"))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    let log = get(&sim.base, "log").await;
    let log = log.as_array().unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    assert_eq!(log[0]["seq"], 1);
    assert_eq!(log[0]["provider"], "google");
    assert_eq!(log[0]["account"], "default");
    assert_eq!(log[0]["class"], "download");
    assert_eq!(log[0]["method"], "GET");
    assert_eq!(log[0]["path"], format!("/google/drive/v3/files/{id}"));
    assert_eq!(log[0]["bytes_out"], 1000);
    assert_eq!(log[0]["units"], 1);
    assert_eq!(log[0]["status"], 200);
    assert_eq!(log[1]["class"], "upload");
    assert_eq!(log[1]["bytes_in"], up_len);
    assert_eq!(log[2]["status"], 401);
    assert_eq!(log[2]["account"], "");
    assert_eq!(log[2]["units"], 1, "a refused request still costs a unit");
    assert_eq!(
        sim.files(bunko_cloudsim::Provider::Google, "default").len(),
        2
    );

    let r = http()
        .delete(format!("{}/_sim/log", sim.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(get(&sim.base, "log").await, json!([]));
}

/// Clearing the violations answers the ones it cleared: one call, so a violation a
/// client commits between a read and a clear is never wiped unseen.
#[tokio::test]
async fn clearing_the_violations_answers_what_it_cleared() {
    let sim = bunko_cloudsim::start().await;
    let t = token(&sim.base, "google", "alice").await;
    for q in ["fullText contains 'x'", "fullText contains 'y'"] {
        http()
            .get(format!("{}/drive/v3/files", sim.drive_api_base()))
            .bearer_auth(&t)
            .query(&[("q", q)])
            .send()
            .await
            .unwrap();
    }
    let r = http()
        .delete(format!("{}/_sim/violations", sim.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let taken: Vec<String> = r.json().await.unwrap();
    assert_eq!(taken.len(), 2, "{taken:?}");
    assert!(
        taken[0].contains("'x'") && taken[1].contains("'y'"),
        "{taken:?}"
    );
    assert_eq!(get(&sim.base, "violations").await, json!([]));
    let r = http()
        .delete(format!("{}/_sim/violations", sim.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap(), json!([]));
}

#[tokio::test]
async fn reset_empties_everything() {
    let sim = bunko_cloudsim::start().await;
    let t = token(&sim.base, "google", "alice").await;
    post(
        &sim.base,
        "seed",
        json!({"provider": "google", "account": "alice",
               "files": [{"path": "a/b.cbz", "content_base64": b64(b"b")}]}),
    )
    .await;
    // A violation, to see it cleared.
    http()
        .get(format!("{}/drive/v3/files", sim.drive_api_base()))
        .bearer_auth(&t)
        .query(&[("q", "fullText contains 'x'")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        get(&sim.base, "violations").await.as_array().unwrap().len(),
        1
    );
    assert!(!get(&sim.base, "log").await.as_array().unwrap().is_empty());
    let (s, _) = post(&sim.base, "reset", json!({})).await;
    assert_eq!(s, 204);
    assert_eq!(
        get(&sim.base, "files?provider=google&account=alice").await,
        json!([])
    );
    assert_eq!(get(&sim.base, "log").await, json!([]));
    assert_eq!(get(&sim.base, "violations").await, json!([]));
    let r = http()
        .get(format!("{}/drive/v3/about", sim.drive_api_base()))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "tokens are gone too");
    // The 401 was logged after the reset.
    assert_eq!(get(&sim.base, "log").await.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn cors_on_preflights_and_answers() {
    let sim = bunko_cloudsim::start().await;
    let r = http()
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/drive/v3/files", sim.drive_api_base()),
        )
        .header("Origin", "http://localhost:5173")
        .header("Access-Control-Request-Method", "PATCH")
        .header(
            "Access-Control-Request-Headers",
            "authorization,content-type",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let h = r.headers();
    assert_eq!(h["access-control-allow-origin"], "http://localhost:5173");
    assert_eq!(h["access-control-allow-methods"], "PATCH");
    assert_eq!(
        h["access-control-allow-headers"],
        "authorization,content-type"
    );

    let t = token(&sim.base, "google", "default").await;
    let r = http()
        .get(format!("{}/drive/v3/about", sim.drive_api_base()))
        .header("Origin", "http://localhost:5173")
        .bearer_auth(&t)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers()["access-control-allow-origin"],
        "http://localhost:5173"
    );
    let expose = r.headers()["access-control-expose-headers"]
        .to_str()
        .unwrap();
    for h in ["Location", "Content-Range", "Retry-After", "X-Hashcash"] {
        assert!(expose.contains(h), "{expose}");
    }
    // No Origin: `*`, on the control API and MEGA too.
    let r = http()
        .get(format!("{}/_sim/health", sim.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
    let r = http()
        .post(format!("{}cs?id=1", sim.mega_origin()))
        .body("[{\"a\":\"us0\",\"user\":\"nobody@example.com\"}]")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
}

#[tokio::test]
async fn a_mega_account_logs_in_by_password_and_is_logged() {
    let sim = bunko_cloudsim::start().await;
    let (s, _) = post(
        &sim.base,
        "mega/account",
        json!({"account": "m", "email": "M@cloudsim.test", "password": "cloudsim"}),
    )
    .await;
    assert_eq!(s, 200);
    // The prelogin answers the account's salt (v2) for its email, any case.
    let v: Value = http()
        .post(format!("{}cs?id=1", sim.mega_origin()))
        .body("[{\"a\":\"us0\",\"user\":\"m@cloudsim.test\"}]")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v[0]["v"], 2, "{v}");
    let log = get(&sim.base, "log").await;
    assert_eq!(log[0]["provider"], "mega");
    assert_eq!(log[0]["account"], "m");
    assert_eq!(log[0]["class"], "auth");
    assert_eq!(log[0]["units"], 0);
    let (s, v) = post(&sim.base, "token", json!({"provider": "mega"})).await;
    assert_eq!(s, 400, "{v}");
}

/// The reply carries a saved session, so a server spawned by the rig can be signed in
/// without a password login of its own (as a connected server's credentials hold one).
#[tokio::test]
async fn a_mega_account_hands_out_a_session_the_client_resumes() {
    let sim = bunko_cloudsim::start().await;
    let (s, v) = post(
        &sim.base,
        "mega/account",
        json!({"account": "m", "email": "m@cloudsim.test", "password": "pw"}),
    )
    .await;
    assert_eq!(s, 200);
    let blob = v["session"].as_str().expect("a session").to_string();
    let cfg = bunko_mega::ClientConfig {
        api_origin: sim.mega_origin(),
        min_cs_interval: std::time::Duration::ZERO,
        ..bunko_mega::ClientConfig::default()
    };
    let client = bunko_mega::Client::resume(cfg.clone(), &blob)
        .await
        .unwrap();
    // It is that account's session.
    assert_eq!(client.user_info().await.unwrap().email, "m@cloudsim.test");
    // A login by password is a session of its own (as MEGA's is), and the saved one
    // still resumes after it.
    assert_ne!(
        client.session().unwrap().sid(),
        mega_sid(&sim, "m@cloudsim.test").await
    );
    let again = bunko_mega::Client::resume(cfg, &blob).await.unwrap();
    assert_eq!(again.session().unwrap().serialize().unwrap(), blob);
}

async fn mega_sid(sim: &bunko_cloudsim::CloudSim, email: &str) -> String {
    let cfg = bunko_mega::ClientConfig {
        api_origin: sim.mega_origin(),
        min_cs_interval: std::time::Duration::ZERO,
        ..bunko_mega::ClientConfig::default()
    };
    let client = bunko_mega::Client::login(cfg, email, "pw", None)
        .await
        .unwrap();
    client.session().unwrap().sid().to_string()
}

/// A MEGA session saved before a reset opens nothing after it, not whichever account
/// is created next in the same slot.
#[tokio::test]
async fn a_mega_session_from_before_a_reset_is_refused_after_it() {
    let sim = bunko_cloudsim::start().await;
    sim.mega_account("m", "m@cloudsim.test", "pw");
    let old = mega_sid(&sim, "m@cloudsim.test").await;
    let cs = |sid: String| {
        let url = format!("{}cs?id=1&sid={sid}", sim.mega_origin());
        async move {
            http()
                .post(url)
                .body(r#"[{"a":"uq"}]"#)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    assert!(cs(old.clone()).await[0]["mstrg"].is_number());
    let (s, _) = post(&sim.base, "reset", json!({})).await;
    assert_eq!(s, 204);
    // The same account name again, and another one.
    sim.mega_account("m", "m@cloudsim.test", "pw");
    sim.mega_account("n", "n@cloudsim.test", "pw");
    assert_eq!(cs(old.clone()).await, json!([-15]));
    let new = mega_sid(&sim, "m@cloudsim.test").await;
    assert_ne!(new, old);
    assert_ne!(new, mega_sid(&sim, "n@cloudsim.test").await);
    // A second simulator never hands out the first one's session ids either.
    let other = bunko_cloudsim::start().await;
    other.mega_account("m", "m@cloudsim.test", "pw");
    assert_ne!(mega_sid(&other, "m@cloudsim.test").await, new);
}

// ---- /_sim/node and /_sim/tree --------------------------------------------------------

/// Create a node; `(status, body)`.
async fn node(base: &str, body: Value) -> (u16, Value) {
    post(base, "node", body).await
}

async fn node_id(base: &str, body: Value) -> String {
    let (s, v) = node(base, body.clone()).await;
    assert_eq!(s, 200, "{body} -> {v}");
    v["id"].as_str().unwrap().to_string()
}

fn epoch(rfc3339: &str) -> i64 {
    time::OffsetDateTime::parse(rfc3339, &time::format_description::well_known::Rfc3339)
        .unwrap()
        .unix_timestamp()
}

/// The `/_sim/tree` row with id `id`.
fn row<'a>(tree: &'a Value, id: &str) -> &'a Value {
    tree.as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no row {id} in {tree}"))
}

fn ids(tree: &Value) -> Vec<String> {
    tree.as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

/// `cs` `f` (fetch every node) on a MEGA session.
async fn mega_f(sim: &bunko_cloudsim::CloudSim, sid: &str) -> Vec<Value> {
    let v: Value = http()
        .post(format!("{}cs?id=1&sid={sid}", sim.mega_origin()))
        .body(r#"[{"a":"f","c":1}]"#)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v[0]["f"].as_array().unwrap().clone()
}

const T1: &str = "2026-01-02T03:04:05Z";
const T2: &str = "2026-02-03T04:05:06Z";
const T3: &str = "2026-03-04T05:06:07Z";

/// `/_sim/node` answers the new node's own `/_sim/tree` row, its stamps as the tree
/// lists them: a caller can tell the node as made from the node rewritten since without
/// a second read (which a write in between would already have moved).
#[tokio::test]
async fn a_new_node_answers_its_own_tree_row() {
    let sim = bunko_cloudsim::start().await;
    sim.mega_account("a", "a@cloudsim.test", "pw");
    for p in ["google", "microsoft", "mega"] {
        let (s, folder) = node(
            &sim.base,
            json!({"provider": p, "account": "a", "name": "mokuro-reader", "folder": true,
                   "modified": T2}),
        )
        .await;
        assert_eq!(s, 200, "{p}: {folder}");
        let (s, file) = node(
            &sim.base,
            json!({"provider": p, "account": "a", "parent_id": folder["id"],
                   "name": "volume-data.json", "content_base64": b64(b"{}")}),
        )
        .await;
        assert_eq!(s, 200, "{p}: {file}");
        let tree = get(&sim.base, &format!("tree?provider={p}&account=a")).await;
        for made in [&folder, &file] {
            let id = made["id"].as_str().unwrap();
            assert_eq!(made, row(&tree, id), "{p}");
        }
    }
}

/// Two same-named folders under one parent, as a second client's race leaves them: path
/// seeding cannot make them, `/_sim/node` can, and each provider's own listing shows
/// both.
#[tokio::test]
async fn same_named_folders_sit_side_by_side_on_google_and_mega() {
    let sim = bunko_cloudsim::start().await;
    for p in ["google", "mega"] {
        let a = node_id(
            &sim.base,
            json!({"provider": p, "account": "a", "name": "mokuro-reader", "folder": true,
                   "created": T1, "modified": T2}),
        )
        .await;
        let b = node_id(
            &sim.base,
            json!({"provider": p, "account": "a", "name": "mokuro-reader", "folder": true,
                   "modified": T3}),
        )
        .await;
        assert_ne!(a, b, "{p}");
        let file = node_id(
            &sim.base,
            json!({"provider": p, "account": "a", "parent_id": b, "name": "volume-data.json",
                   "content_base64": b64(b"{}")}),
        )
        .await;
        let tree = get(&sim.base, &format!("tree?provider={p}&account=a")).await;
        assert_eq!(tree.as_array().unwrap().len(), 3, "{p}: {tree}");
        let ra = row(&tree, &a);
        assert_eq!(ra["name"], "mokuro-reader", "{p}");
        assert_eq!(ra["folder"], true, "{p}");
        assert_eq!(ra["trashed"], false, "{p}");
        assert_eq!(ra["size"], 0, "{p}");
        assert_eq!(ra["sha256"], Value::Null, "{p}");
        assert_eq!(epoch(ra["modified"].as_str().unwrap()), epoch(T2), "{p}");
        let rf = row(&tree, &file);
        assert_eq!(rf["parent_id"], b.as_str(), "{p}");
        assert_eq!(rf["folder"], false, "{p}");
        assert_eq!(rf["size"], 2, "{p}");
        assert_eq!(
            rf["sha256"], "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
            "{p}"
        );
        assert_eq!(ra["parent_id"], row(&tree, &b)["parent_id"], "{p}");
        // `/_sim/files` names it by path, whichever folder holds it.
        assert_eq!(
            get(&sim.base, &format!("files?provider={p}&account=a")).await[0]["path"],
            "mokuro-reader/volume-data.json",
            "{p}"
        );
    }

    // Drive's own `q` lists both, with the times given.
    let t = token(&sim.base, "google", "a").await;
    let v: Value = http()
        .get(format!("{}/drive/v3/files", sim.drive_api_base()))
        .bearer_auth(&t)
        .query(&[(
            "q",
            "'root' in parents and name = 'mokuro-reader' and trashed = false",
        )])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let files = v["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{v}");
    let tree = get(&sim.base, "tree?provider=google&account=a").await;
    for f in files {
        let r = row(&tree, f["id"].as_str().unwrap());
        assert_eq!(f["modifiedTime"], r["modified"]);
        assert_eq!(f["createdTime"], r["created"]);
        assert_eq!(f["mimeType"], "application/vnd.google-apps.folder");
    }
    let first = files.iter().find(|f| created_at(&tree, f, T1)).unwrap();
    assert_eq!(epoch(first["createdTime"].as_str().unwrap()), epoch(T1));
    assert_eq!(epoch(first["modifiedTime"].as_str().unwrap()), epoch(T2));

    // MEGA's `f` lists both under the cloud root, `ts` as given.
    sim.mega_account("a", "a@cloudsim.test", "pw");
    let sid = mega_sid(&sim, "a@cloudsim.test").await;
    let tree = get(&sim.base, "tree?provider=mega&account=a").await;
    let folders: Vec<&Value> = tree
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["folder"] == true)
        .collect();
    let nodes = mega_f(&sim, &sid).await;
    for r in &folders {
        let n = nodes
            .iter()
            .find(|n| n["h"] == r["id"])
            .expect("listed by f");
        assert_eq!(n["p"], bunko_cloudsim::mega::ROOT);
        assert_eq!(n["t"], 1);
        assert_eq!(n["ts"], epoch(r["modified"].as_str().unwrap()));
        assert_eq!(
            sim.mega("a").name_of(n["h"].as_str().unwrap()).unwrap().0,
            "mokuro-reader"
        );
    }
    let mut ts: Vec<i64> = folders
        .iter()
        .map(|r| epoch(r["modified"].as_str().unwrap()))
        .collect();
    ts.sort();
    assert_eq!(ts, [epoch(T2), epoch(T3)]);
}

/// Whether the tree row of Drive file `f` was created at `at`.
fn created_at(tree: &Value, f: &Value, at: &str) -> bool {
    epoch(
        row(tree, f["id"].as_str().unwrap())["created"]
            .as_str()
            .unwrap(),
    ) == epoch(at)
}

/// `modified` and `created` are what each provider's API reports for the node.
#[tokio::test]
async fn modified_and_created_are_honoured() {
    let sim = bunko_cloudsim::start().await;
    // Only one given: the other takes it.
    let id = node_id(
        &sim.base,
        json!({"provider": "google", "name": "v.cbz", "content_base64": b64(b"x"),
               "modified": T2}),
    )
    .await;
    let t = token(&sim.base, "google", "default").await;
    let f: Value = http()
        .get(format!("{}/drive/v3/files/{id}", sim.drive_api_base()))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(epoch(f["modifiedTime"].as_str().unwrap()), epoch(T2));
    assert_eq!(epoch(f["createdTime"].as_str().unwrap()), epoch(T2));
    // A later write is later than the seeded time, not before it.
    sim.drive("default")
        .lock()
        .rewrite(&id, b"y".to_vec().into());
    let tree = get(&sim.base, "tree?provider=google").await;
    assert!(epoch(row(&tree, &id)["modified"].as_str().unwrap()) > epoch(T2));

    let id = node_id(
        &sim.base,
        json!({"provider": "microsoft", "name": "v.cbz", "content_base64": b64(b"x"),
               "created": T1, "modified": T3}),
    )
    .await;
    let t = token(&sim.base, "microsoft", "default").await;
    let f: Value = http()
        .get(format!("{}/me/drive/items/{id}", sim.graph_api_base()))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        epoch(f["lastModifiedDateTime"].as_str().unwrap()),
        epoch(T3)
    );
    assert_eq!(epoch(f["createdDateTime"].as_str().unwrap()), epoch(T1));
    let tree = get(&sim.base, "tree?provider=microsoft").await;
    assert_eq!(
        epoch(row(&tree, &id)["created"].as_str().unwrap()),
        epoch(T1)
    );
    assert_eq!(row(&tree, &id)["parent_id"], "ROOT");

    // MEGA keeps one time per node (`ts`): the modified one.
    let id = node_id(
        &sim.base,
        json!({"provider": "mega", "name": "v.cbz", "content_base64": b64(b"x"),
               "created": T1, "modified": T3}),
    )
    .await;
    assert_eq!(sim.mega("default").node(&id).unwrap().ts, epoch(T3));
    let tree = get(&sim.base, "tree?provider=mega").await;
    assert_eq!(
        epoch(row(&tree, &id)["modified"].as_str().unwrap()),
        epoch(T3)
    );
    assert_eq!(
        epoch(row(&tree, &id)["created"].as_str().unwrap()),
        epoch(T3)
    );
    // A file's content round-trips through MEGA's crypto.
    assert_eq!(
        sim.mega("default").content(&id).unwrap(),
        (b"x".to_vec(), true)
    );
}

/// A node in the trash, or under a trashed folder, is in `/_sim/tree` only with
/// `include_trashed=1` (marked `trashed`, and `explicitly_trashed` when it went to the
/// trash itself), and never in `/_sim/files`.
#[tokio::test]
async fn trashed_nodes_show_only_in_the_full_tree() {
    let sim = bunko_cloudsim::start().await;
    for p in ["google", "microsoft", "mega"] {
        let series = node_id(
            &sim.base,
            json!({"provider": p, "parent_path": "mokuro-reader", "name": "S", "folder": true}),
        )
        .await;
        let vol = node_id(
            &sim.base,
            json!({"provider": p, "parent_path": "/mokuro-reader/S/", "name": "v.cbz",
                   "content_base64": b64(b"v")}),
        )
        .await;
        let tree = get(&sim.base, &format!("tree?provider={p}")).await;
        assert_eq!(row(&tree, &vol)["parent_id"], series.as_str(), "{p}");
        let root = row(&tree, &series)["parent_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(row(&tree, &root)["name"], "mokuro-reader", "{p}");
        // Trash the series folder the way the provider's own clients do.
        match p {
            "google" => {
                let t = token(&sim.base, p, "default").await;
                let r = http()
                    .patch(format!("{}/drive/v3/files/{series}", sim.drive_api_base()))
                    .bearer_auth(&t)
                    .json(&json!({"trashed": true}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
            }
            "microsoft" => {
                let t = token(&sim.base, p, "default").await;
                let r = http()
                    .delete(format!("{}/me/drive/items/{series}", sim.graph_api_base()))
                    .bearer_auth(&t)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 204);
            }
            _ => sim
                .mega("default")
                .move_to(&series, bunko_cloudsim::mega::RUBBISH),
        }
        assert_eq!(
            get(&sim.base, &format!("files?provider={p}")).await,
            json!([]),
            "{p}"
        );
        let live = get(&sim.base, &format!("tree?provider={p}")).await;
        assert_eq!(ids(&live), std::slice::from_ref(&root), "{p}");
        let full = get(&sim.base, &format!("tree?provider={p}&include_trashed=1")).await;
        assert_eq!(full.as_array().unwrap().len(), 3, "{p}: {full}");
        assert_eq!(row(&full, &root)["trashed"], false, "{p}");
        assert_eq!(row(&full, &series)["trashed"], true, "{p}");
        assert_eq!(row(&full, &vol)["trashed"], true, "{p}");
        assert_eq!(row(&full, &root)["explicitly_trashed"], false, "{p}");
        assert_eq!(row(&full, &series)["explicitly_trashed"], true, "{p}");
        assert_eq!(row(&full, &vol)["explicitly_trashed"], false, "{p}");
    }
}

/// A node deleted for good (Drive's `files.delete`, MEGA's `d`) leaves the account, but
/// `include_deleted=1` still lists it as it last was (`deleted`, and `trashed` so a
/// filter that skips the trash skips it): a test can tell every name the account held,
/// even one a client wrote and then deleted.
#[tokio::test]
async fn nodes_deleted_for_good_show_only_with_include_deleted() {
    let sim = bunko_cloudsim::start().await;
    for p in ["google", "mega"] {
        let series = node_id(
            &sim.base,
            json!({"provider": p, "parent_path": "mokuro-reader", "name": "S", "folder": true}),
        )
        .await;
        let vol = node_id(
            &sim.base,
            json!({"provider": p, "parent_path": "/mokuro-reader/S/", "name": "v_1.mokuro",
                   "content_base64": b64(b"v")}),
        )
        .await;
        match p {
            "google" => {
                let t = token(&sim.base, p, "default").await;
                let r = http()
                    .delete(format!("{}/drive/v3/files/{series}", sim.drive_api_base()))
                    .bearer_auth(&t)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 204);
            }
            _ => sim.mega("default").delete(&series),
        }
        let full = get(&sim.base, &format!("tree?provider={p}&include_trashed=1")).await;
        assert_eq!(full.as_array().unwrap().len(), 1, "{p}: {full}");
        assert!(full[0].get("deleted").is_none(), "{p}: {full}");
        let ever = get(
            &sim.base,
            &format!("tree?provider={p}&include_trashed=1&include_deleted=1"),
        )
        .await;
        assert_eq!(ever.as_array().unwrap().len(), 3, "{p}: {ever}");
        assert_eq!(row(&ever, &vol)["name"], "v_1.mokuro", "{p}");
        assert_eq!(row(&ever, &vol)["parent_id"], series.as_str(), "{p}");
        for id in [&series, &vol] {
            assert_eq!(row(&ever, id)["deleted"], true, "{p}");
            assert_eq!(row(&ever, id)["trashed"], true, "{p}");
        }
        sim.reset();
    }
}

/// Graph refuses a second child of the same (case-folded) name, as the real one does.
#[tokio::test]
async fn microsoft_refuses_a_duplicate_name() {
    let sim = bunko_cloudsim::start().await;
    node_id(
        &sim.base,
        json!({"provider": "microsoft", "name": "mokuro-reader", "folder": true}),
    )
    .await;
    for name in ["mokuro-reader", "Mokuro-Reader"] {
        let (s, v) = node(
            &sim.base,
            json!({"provider": "microsoft", "name": name, "folder": true}),
        )
        .await;
        assert_eq!(s, 409, "{name}: {v}");
        assert_eq!(v["error"]["code"], "nameAlreadyExists", "{name}");
    }
    assert_eq!(
        get(&sim.base, "tree?provider=microsoft")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// Mistakes are the test's (400, not violations), and neither call is logged.
#[tokio::test]
async fn node_mistakes_are_refused_and_nothing_is_logged() {
    let sim = bunko_cloudsim::start().await;
    let folder = node_id(
        &sim.base,
        json!({"provider": "google", "name": "d", "folder": true}),
    )
    .await;
    let file = node_id(
        &sim.base,
        json!({"provider": "google", "parent_id": folder, "name": "f", "content_base64": b64(b"f")}),
    )
    .await;
    for (body, says) in [
        (
            json!({"provider": "google", "parent_id": "nope", "name": "x"}),
            "nope",
        ),
        (
            json!({"provider": "google", "parent_id": file, "name": "x"}),
            "not a folder",
        ),
        (
            json!({"provider": "google", "parent_id": folder, "parent_path": "d", "name": "x"}),
            "parent_id or parent_path",
        ),
        (json!({"provider": "google", "folder": true}), "name"),
        (
            json!({"provider": "google", "name": "x", "folder": true, "content_base64": b64(b"x")}),
            "folder",
        ),
        (
            json!({"provider": "google", "name": "x", "modified": "yesterday"}),
            "modified",
        ),
        (
            json!({"provider": "mega", "parent_id": "N9999999", "name": "x"}),
            "N9999999",
        ),
        (
            json!({"provider": "microsoft", "parent_id": "F404", "name": "x"}),
            "F404",
        ),
        (json!({"provider": "dropbox", "name": "x"}), "dropbox"),
    ] {
        let (s, v) = node(&sim.base, body.clone()).await;
        assert_eq!(s, 400, "{body}: {v}");
        assert!(v["error"].as_str().unwrap().contains(says), "{body}: {v}");
    }
    let r = http()
        .get(format!("{}/_sim/tree?provider=dropbox", sim.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(get(&sim.base, "log").await, json!([]));
    assert_eq!(get(&sim.base, "violations").await, json!([]));
}

/// A write is stamped on the wall clock that every response's `Date` header shows, as
/// a provider stamps it: Bunko's lease judges a marker's age as `Date` minus its
/// modified time (Drive, OneDrive; MEGA's client keeps the `Date` it last saw), so a
/// clock of its own made every marker look weeks old and no lease was ever held.
#[tokio::test]
async fn writes_are_stamped_on_the_clock_the_date_header_shows() {
    let sim = bunko_cloudsim::start().await;
    sim.mega_account("default", "d@cloudsim.test", "pw");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    for p in ["google", "microsoft", "mega"] {
        let (s, v) = post(
            &sim.base,
            "seed",
            json!({"provider": p, "account": "default",
                   "files": [{"path": "lib/a.txt", "content_base64": b64(b"a")}]}),
        )
        .await;
        assert_eq!(s, 200, "{p}: {v}");
        let tree = get(&sim.base, &format!("tree?provider={p}&account=default")).await;
        for r in tree.as_array().unwrap() {
            let at = epoch(r["modified"].as_str().unwrap());
            // Ahead by at most a second a write (stamps stay distinct), never behind.
            assert!(
                (now - 2..=now + 30).contains(&at),
                "{p}: {} stamped {at}, now is {now}",
                r["name"]
            );
        }
    }
    let r = http()
        .get(format!("{}/drive/v3/about", sim.drive_api_base()))
        .bearer_auth("tok")
        .send()
        .await
        .unwrap();
    let date = r.headers()["date"].to_str().unwrap().to_string();
    let date = time::OffsetDateTime::parse(&date, &time::format_description::well_known::Rfc2822)
        .unwrap()
        .unix_timestamp();
    assert!(
        (now - 2..=now + 5).contains(&date),
        "Date {date}, now {now}"
    );
}

fn epoch_ms(rfc3339: &str) -> i64 {
    (time::OffsetDateTime::parse(rfc3339, &time::format_description::well_known::Rfc3339)
        .unwrap()
        .unix_timestamp_nanos()
        / 1_000_000) as i64
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A burst of writes, or a node given a future time, must not push later stamps
/// ahead of the `Date` header: a marker stamped D ahead stays fresh for ttl + D, so
/// a lease handover would wait out the drift. Drive and Graph carry milliseconds, so
/// a millisecond keeps stamps distinct; MEGA's `ts` is in seconds.
#[tokio::test]
async fn bursts_and_future_nodes_keep_writes_on_the_wall_clock() {
    let sim = bunko_cloudsim::start().await;
    sim.mega_account("default", "d@cloudsim.test", "pw");
    let files: Vec<Value> = (0..20)
        .map(|i| json!({"path": format!("lib/{i:02}.txt"), "content_base64": b64(b"a")}))
        .collect();
    for p in ["google", "microsoft"] {
        let before = now_ms();
        let (s, v) = post(
            &sim.base,
            "seed",
            json!({"provider": p, "account": "default", "files": files}),
        )
        .await;
        assert_eq!(s, 200, "{p}: {v}");
        let after = now_ms();
        let tree = get(&sim.base, &format!("tree?provider={p}&account=default")).await;
        let mut stamps: Vec<i64> = tree
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["name"].as_str().unwrap().ends_with(".txt"))
            .map(|r| epoch_ms(r["modified"].as_str().unwrap()))
            .collect();
        assert_eq!(stamps.len(), 20, "{p}");
        for at in &stamps {
            assert!(
                (before..=after + 100).contains(at),
                "{p}: stamped {at}, wall {before}..{after}"
            );
        }
        stamps.sort();
        stamps.dedup();
        assert_eq!(stamps.len(), 20, "{p}: stamps stay distinct");
    }
    let future = "2036-01-01T00:00:00Z";
    for p in ["google", "microsoft", "mega"] {
        node_id(
            &sim.base,
            json!({"provider": p, "name": "ahead.cbz", "content_base64": b64(b"x"),
                   "modified": future}),
        )
        .await;
        let before = now_ms();
        let (s, v) = post(
            &sim.base,
            "seed",
            json!({"provider": p, "account": "default",
                   "files": [{"path": "later.txt", "content_base64": b64(b"b")}]}),
        )
        .await;
        assert_eq!(s, 200, "{p}: {v}");
        let tree = get(&sim.base, &format!("tree?provider={p}&account=default")).await;
        let later = tree
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "later.txt")
            .unwrap();
        let at = epoch_ms(later["modified"].as_str().unwrap());
        assert!(
            (before - 1000..=now_ms() + 2000).contains(&at),
            "{p}: a write after a future node stamped {at}, wall {before}"
        );
    }
}

/// MEGA answers its errors in a 200 body, so the log names the code: a rig that sets
/// `eagain` can see its faults fire, as it counts 503s on Drive and Graph.
#[tokio::test]
async fn the_log_names_the_error_code_mega_answered() {
    let sim = bunko_cloudsim::start().await;
    sim.mega_account("m", "m@cloudsim.test", "pw");
    let sid = mega_sid(&sim, "m@cloudsim.test").await;
    let (s, v) = post(
        &sim.base,
        "knobs",
        json!({"provider": "mega", "account": "m", "eagain": 2}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let r = http()
        .delete(format!("{}/_sim/log", sim.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let url = format!("{}cs?id=1&sid={sid}", sim.mega_origin());
    for want in ["-3", "-3"] {
        let body = http()
            .post(&url)
            .body("[{\"a\":\"ug\"}]")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, want);
    }
    // A command's own error is the batch's, when the batch itself succeeded.
    let body = http()
        .post(&url)
        .body("[{\"a\":\"d\",\"n\":\"NOSUCHNO\"}]")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let code = serde_json::from_str::<Value>(&body).unwrap()[0].as_i64();
    assert!(code.is_some_and(|c| c < 0), "{body}");
    let ok = http()
        .post(&url)
        .body("[{\"a\":\"ug\"}]")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);

    let log = get(&sim.base, "log").await;
    let errors: Vec<Value> = log
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.get("error").cloned().unwrap_or(Value::Null))
        .collect();
    assert_eq!(
        errors,
        [json!(-3), json!(-3), json!(code), Value::Null],
        "{log}"
    );
    assert!(log.as_array().unwrap().iter().all(|e| e["status"] == 200));
}

/// `/_sim/content` answers a file's bytes as the provider stores them (MEGA's
/// decrypted), by its tree id, on every provider; a folder or an unknown id is a 404.
#[tokio::test]
async fn content_answers_a_files_bytes_by_id() {
    let sim = bunko_cloudsim::start().await;
    for p in ["google", "microsoft", "mega"] {
        let folder = node_id(
            &sim.base,
            json!({"provider": p, "parent_path": "mokuro-reader", "name": "S", "folder": true}),
        )
        .await;
        let file = node_id(
            &sim.base,
            json!({"provider": p, "parent_id": folder, "name": "q.json",
                   "content_base64": b64(b"{\"done\":[]}")}),
        )
        .await;
        let r = http()
            .get(format!("{}/_sim/content?provider={p}&id={file}", sim.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{p}");
        assert_eq!(&r.bytes().await.unwrap()[..], b"{\"done\":[]}", "{p}");
        for id in [folder.as_str(), "no-such-id"] {
            let r = http()
                .get(format!("{}/_sim/content?provider={p}&id={id}", sim.base))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 404, "{p} {id}");
        }
    }
}
