//! The OCR module over HTTP: the queue page status (levels, ETag/304, viewers), the
//! reader's queue file, and a whole remote round trip over a real WebSocket.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use bunko_core::{Config, Role};
use bunko_db::{Database, DbOptions, UserStatus};
use bunko_proto::{Event, Op};
use bunko_server::backend::DbAuthBackend;
use bunko_server::core::Core;
use bunko_server::ocr::queue_file::{self, QueueFileState};
use bunko_server::ocr::sched::{Msg, RegisterInput, RegisterOutcome};
use bunko_server::ocr::{DavLocks, FileFacts, OcrControl, OcrDeps, Waits};
use futures_util::{SinkExt, StreamExt};
use http::{Request, StatusCode, header};
use parking_lot::RwLock;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

struct Env {
    _dir: tempfile::TempDir,
    db: Arc<Database>,
    core: Core,
    ocr: OcrControl,
    stop: CancellationToken,
}

fn env(configure: impl FnOnce(&mut Config)) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.storage.base_path = dir.path().join("storage");
    config.ocr.autobench = false;
    configure(&mut config);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let db = Arc::new(
        Database::open_with(
            layout.database(),
            &DbOptions {
                bcrypt_cost: 4,
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
    let core = Core::new(Arc::new(RwLock::new(config)), None, backend);
    let ocr = OcrControl::new(OcrDeps {
        core: core.clone(),
        db: Some(db.clone()),
        facts: Arc::new(FileFacts),
        locks: Arc::new(DavLocks(bunko_dav::PathWriteLocks::new())),
        local: None,
        clock: None,
    });
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    Env {
        _dir: dir,
        db,
        core,
        ocr,
        stop,
    }
}

fn basic(user: &str, pass: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, http::HeaderMap, Vec<u8>) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

/// A fake processor registered straight with the scheduler.
async fn fake_processor(ocr: &OcrControl, name: &str) -> tokio::sync::mpsc::UnboundedReceiver<Op> {
    let (reply, rx) = tokio::sync::oneshot::channel();
    let body = json!({"protocol": 3, "name": name, "catalog": {"engines": ["hayai-nova"], "detectors": ["ppocr-manga"], "devices": [], "engine_revisions": ocr_common::current_revisions(["hayai-nova"])}, "max_sessions": 1});
    ocr.send(Msg::Register {
        input: RegisterInput {
            username: format!("acct-{name}"),
            body,
            account_stamp: None,
        },
        reply,
    });
    let RegisterOutcome::Ok(r) = rx.await.unwrap() else {
        panic!("refused")
    };
    let (tx, ops) = tokio::sync::mpsc::unbounded_channel();
    let (reply, rx) = tokio::sync::oneshot::channel();
    ocr.send(Msg::SocketOpen {
        pid: r.processor_id,
        username: format!("acct-{name}"),
        ops: tx,
        reply,
    });
    rx.await.unwrap().unwrap();
    ops
}

/// A machine's pool save answers with the pair's last finished benchmark (none here):
/// what the admin page compares a finished run with while it follows the tuning the
/// new pools may owe, whatever a read shows meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_save_says_the_pairs_last_finished_benchmark() {
    use bunko_server::admin::ocr::OcrAdmin;
    let e = env(|_| {});
    let _ops = fake_processor(&e.ocr, "box").await;
    let cfg = e.core.config.read().clone();
    let ocr = e.ocr.clone();
    let r = bunko_core::mem::spawn_blocking(move || {
        ocr.set_pools(
            &cfg,
            &ocr_common::primary(),
            "box",
            &serde_json::json!({"stage_workers": {"detect": 2}}),
        )
    })
    .await
    .unwrap()
    .expect("saved");
    assert_eq!(r["pools"]["stage_workers"]["detect"], 2, "{r}");
    assert!(r.as_object().unwrap().contains_key("bench_finished"), "{r}");
    assert_eq!(r["bench_finished"], serde_json::Value::Null, "{r}");
}

/// `POST /api/ocr/failures/retry` (the admin's "retry"): answered by this server's OCR;
/// what it clears is the scheduler's `retry_failed` (ocr_sched). Other methods: 404.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_admin_retry_endpoint_answers_with_what_it_cleared() {
    use bunko_server::admin::ocr::OcrAdmin;
    let e = env(|_| {});
    let cfg = e.core.config.read().clone();
    let path = ["ocr", "failures", "retry"];
    let ocr = e.ocr.clone();
    let cfg2 = cfg.clone();
    let r = bunko_core::mem::spawn_blocking(move || {
        ocr.other(
            &cfg2,
            &http::Method::POST,
            &path,
            "",
            &serde_json::json!({}),
        )
    })
    .await
    .unwrap();
    let (status, body) = r.expect("handled").expect("ok");
    assert_eq!(status, 200);
    assert_eq!(body, serde_json::json!({"success": true, "cleared": 0}));
    let ocr = e.ocr.clone();
    let r = bunko_core::mem::spawn_blocking(move || {
        ocr.other(&cfg, &http::Method::GET, &path, "", &serde_json::json!({}))
    })
    .await
    .unwrap();
    assert_eq!(r.expect("handled").unwrap_err().status, 404);
}

#[tokio::test]
async fn queue_status_levels_etag_and_viewers() {
    let e = env(|_| {});
    e.db.create_user(
        "boss",
        "boss-password-1",
        Role::Admin,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let lib = e.core.layout.library();
    ocr_common::write_cbz(&lib.join("Series/V1.cbz"), 3);
    ocr_common::write_cbz(&lib.join("Series/V2.cbz"), 3);
    e.ocr.archive_arrived(&lib.join("Series/V1.cbz"));
    e.ocr.archive_arrived(&lib.join("Series/V2.cbz"));
    let app = bunko_server::ocr::queue_router(e.ocr.clone());

    // Nothing connected: held for want of a processor.
    let (status, headers, body) = send(
        &app,
        Request::get("/queue/api/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["level"], "normal");
    assert_eq!(v["processing_hold"]["reason"], "no-processor");
    assert_eq!(v["pending_count"], 2);
    for key in [
        "machines",
        "pending",
        "failed",
        "failed_count",
        "skipped_missing_pages",
        "generations",
        "pending_thumbnails",
        "queue_done_at",
        "paused_for_benchmark",
    ] {
        assert!(v.get(key).is_some(), "missing {key}: {v}");
    }
    assert!(
        v.get("backend").is_none(),
        "a visitor never sees the backend"
    );
    assert!(v.get("held_rows").is_none());
    assert_eq!(v["pending"][0]["series"], "Series");
    assert_eq!(v["pending"][0]["volume"], "V1");
    assert_eq!(headers["cache-control"], "private, no-cache");
    assert_eq!(headers["vary"], "Authorization");
    let etag = headers["etag"].to_str().unwrap().to_string();
    assert!(
        etag.starts_with("\"normal-v-") && etag.len() == "\"normal-v-\"".len() + 20,
        "{etag}"
    );
    // The body is Python's `json.dumps(sort_keys=True)`.
    let text = String::from_utf8(body.clone()).unwrap();
    assert!(text.starts_with("{\"failed\": []"), "{text}");

    // Same version: 304, no body.
    let req = Request::get("/queue/api/status")
        .header(header::IF_NONE_MATCH, etag.clone())
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(headers["etag"].to_str().unwrap(), etag);

    // A processor connects: a machine card, and the hold lifts.
    let mut ops = fake_processor(&e.ocr, "tower").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (_, _, body) = send(
        &app,
        Request::get("/queue/api/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["processing_hold"].is_null(), "{v}");
    assert_eq!(
        v["machines"][0]["name"], "machine 1",
        "a visitor sees an alias: {v}"
    );
    assert_eq!(v["machines"][0]["jobs"].as_array().unwrap().len(), 1, "{v}");
    assert!(matches!(ops.recv().await, Some(Op::OpenSession { .. })));

    // An admin sees real names and the admin-only fields.
    let req = Request::get("/queue/api/status")
        .header(header::AUTHORIZATION, basic("boss", "boss-password-1"))
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send(&app, req).await;
    assert_eq!(status, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["machines"][0]["name"], "tower");
    assert!(v.get("backend").is_some() && v.get("held_rows").is_some());
    assert!(headers["etag"].to_str().unwrap().starts_with("\"normal-a-"));

    // A bad password: the visitor body, flagged.
    let req = Request::get("/queue/api/status")
        .header(header::AUTHORIZATION, basic("boss", "wrong-password"))
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = send(&app, req).await;
    assert_eq!(status, 200);
    assert_eq!(headers["x-queue-auth"], "failed");

    // Minimal level: compact machines, the first pending items only.
    e.core.config.write().queue.display = "minimal".into();
    let (_, _, body) = send(
        &app,
        Request::get("/queue/api/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["level"], "minimal");
    assert!(v.get("failed").is_none());
    let job = &v["machines"][0]["jobs"][0];
    assert_eq!(
        job.as_object().unwrap().keys().cloned().collect::<Vec<_>>(),
        vec![
            "eta_at",
            "generation",
            "percent",
            "series",
            "state",
            "volume"
        ]
    );

    // Private queue: a visitor is refused.
    e.core.config.write().queue.public_access = false;
    let (status, _, body) = send(
        &app,
        Request::get("/queue/api/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"error": "Authentication required"})
    );
    let (status, _, body) = send(
        &app,
        Request::get("/queue/api/config")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"show_in_nav": false, "public_access": false, "display": "minimal"})
    );
    e.stop.cancel();
    e.ocr.stop().await;
}

#[tokio::test]
async fn queue_file_document_etag_gzip_and_refusals() {
    let e = env(|_| {});
    let lib = e.core.layout.library();
    ocr_common::write_cbz(&lib.join("Series A/V1.cbz"), 3);
    e.ocr.archive_arrived(&lib.join("Series A/V1.cbz"));
    let app = Router::new()
        .fallback(|| async { (StatusCode::IM_A_TEAPOT, "dav") })
        .layer(axum::middleware::from_fn_with_state(
            QueueFileState {
                core: e.core.clone(),
                ocr: Some(e.ocr.clone()),
            },
            queue_file::middleware,
        ));
    let get = || {
        Request::get(queue_file::QUEUE_FILE_PATH)
            .body(Body::empty())
            .unwrap()
    };
    let (status, headers, body) = send(&app, get()).await;
    assert_eq!(status, 200);
    let doc: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["held"], json!({"reason": "no-processor"}));
    assert_eq!(doc["pending_volumes"], 1);
    let vol = &doc["volumes"][0];
    assert_eq!(vol["path"], "/mokuro-reader/Series%20A/V1.cbz");
    assert_eq!(
        vol["manifest"],
        "/catalog/api/manifest?series=Series%20A&volume=V1"
    );
    assert_eq!(
        vol["jobs"][0],
        json!({"kind": "ocr", "id": "hayai-nova",
               "parts": [{"role": "recognizer", "name": "Hayai Nova", "version": "2.5"},
                         {"role": "detector", "name": "PP-OCR Manga", "version": "0.3"}],
               "state": "held", "eta": null, "progress": null})
    );
    let etag = headers["etag"].to_str().unwrap().to_string();
    assert_eq!(etag.len(), 34, "{etag}");
    assert_eq!(headers["cache-control"], "no-cache");
    assert_eq!(headers["vary"], "Accept-Encoding");
    // A rebuild of the same queue keeps the ETag (generated_at is outside it).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (_, headers2, _) = send(&app, get()).await;
    assert_eq!(headers2["etag"].to_str().unwrap(), etag);
    let req = Request::get(queue_file::QUEUE_FILE_PATH)
        .header(header::IF_NONE_MATCH, etag.clone())
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&app, req).await;
    assert_eq!(status, 304);
    assert!(body.is_empty());
    // The gzip representation has its own tag.
    let req = Request::get(queue_file::QUEUE_FILE_PATH)
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send(&app, req).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(
        headers["etag"].to_str().unwrap(),
        format!("{}-gz\"", &etag[..etag.len() - 1])
    );
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&body[..]), &mut text).unwrap();
    assert!(text.starts_with("{\"version\":1,"));
    // Writes are refused; OPTIONS and other paths pass through.
    let (status, headers, body) = send(
        &app,
        Request::put(queue_file::QUEUE_FILE_PATH)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "GET, HEAD, OPTIONS");
    assert_eq!(
        body,
        b"The OCR queue file is generated by the server and cannot be written."
    );
    let mv = Request::builder()
        .method("MOVE")
        .uri("/mokuro-reader/x.json")
        .header("destination", "http://h/mokuro-reader/.mokuro-queue.json")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, mv).await.0, 405);
    let opt = Request::builder()
        .method("OPTIONS")
        .uri(queue_file::QUEUE_FILE_PATH)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, opt).await.0, StatusCode::IM_A_TEAPOT);
    e.stop.cancel();
    e.ocr.stop().await;
}

/// The queue file v2 of each series over HTTP (`docs/design/queue-file-v2.md` §7):
/// every job the series owes, `live` with the hold, a strong ETag and 304, a gzip form
/// with its own tag for a long body, every spelling of the name, 404 for a folder the
/// library does not show, an empty file for one that owes nothing, 405 for every
/// write, 404 for a PROPFIND.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn series_queue_file_over_http() {
    let e = env(|_| {});
    let lib = e.core.layout.library();
    ocr_common::write_cbz(&lib.join("Series A/V1.cbz"), 3);
    e.ocr.archive_arrived(&lib.join("Series A/V1.cbz"));
    for i in 0..40 {
        let p = lib.join(format!(
            "Long Example Series/Long Example Series Volume {i:03}.cbz"
        ));
        ocr_common::write_cbz(&p, 2);
        e.ocr.archive_arrived(&p);
    }
    std::fs::create_dir_all(lib.join("Series B")).unwrap();
    std::fs::write(lib.join("Series B/notes.txt"), b"x").unwrap();
    std::fs::create_dir_all(lib.join("history")).unwrap();
    std::fs::write(lib.join("loose.txt"), b"x").unwrap();
    let app = Router::new()
        .fallback(|| async { (StatusCode::IM_A_TEAPOT, "dav") })
        .layer(axum::middleware::from_fn_with_state(
            QueueFileState {
                core: e.core.clone(),
                ocr: Some(e.ocr.clone()),
            },
            queue_file::middleware,
        ));
    let path = "/mokuro-reader/Series%20A/.mokuro-series-queue.json";
    let req = |method: &str, path: &str| {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    };
    let (status, headers, body) = send(&app, req("GET", path)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let doc: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(doc["v"], 2);
    assert_eq!(doc["series"], "Series A");
    assert_eq!(doc["instance_id"], e.ocr.series_queue_state().instance_id(),);
    assert!(
        doc["rev"].as_u64().unwrap() > 1_000_000_000_000,
        "time-based"
    );
    assert_eq!(
        doc["rows"],
        json!([{"kind": "ocr", "id": "hayai-nova",
                "parts": [{"role": "recognizer", "name": "Hayai Nova", "version": "2.5"},
                          {"role": "detector", "name": "PP-OCR Manga", "version": "0.3"}]}])
    );
    assert_eq!(doc["vols"], json!({"V1": [[0, "q", null]]}));
    assert_eq!(doc["done"], json!({}));
    assert_eq!(doc["live"]["held"], json!({"reason": "no-processor"}));
    assert_eq!(doc["live"]["held_rows"], json!([]));
    assert_eq!(doc["live"]["batch_s"], 5);
    assert_eq!(doc["live"]["clock"].as_array().unwrap().len(), 2);
    assert_eq!(doc["clock_at"], doc["live"]["clock_at"]);
    let text = String::from_utf8_lossy(&body);
    assert!(text.starts_with("{\"v\":2,\"instance_id\":"), "{text}");
    let etag = headers["etag"].to_str().unwrap().to_string();
    assert_eq!(etag.len(), 34, "{etag}");
    assert_eq!(headers["cache-control"], "no-cache");
    assert_eq!(headers["vary"], "Accept-Encoding");
    assert_eq!(headers["content-type"], "application/json");
    assert!(
        headers.get("content-encoding").is_none(),
        "a short body is never gzipped"
    );
    // The same queue, rebuilt: the same tag; 304 for any tag in the list.
    e.ocr.series_queue_state().expire();
    let get_if = |tag: &str| {
        Request::get(path)
            .header(header::IF_NONE_MATCH, tag)
            .body(Body::empty())
            .unwrap()
    };
    let (status, headers2, body) = send(&app, get_if(&format!("\"other\", {etag}"))).await;
    assert_eq!(status, 304);
    assert!(body.is_empty());
    assert_eq!(headers2["etag"].to_str().unwrap(), etag);
    // HEAD: the headers, no body.
    let (status, headers3, body) = send(&app, req("HEAD", path)).await;
    assert_eq!(status, 200);
    assert!(body.is_empty());
    assert_eq!(headers3["etag"].to_str().unwrap(), etag);
    // Every spelling of the name and of the folder is the same file.
    for other in [
        "/mokuro-reader/series%20a/.MOKURO-SERIES-QUEUE.JSON",
        "/mokuro-reader/Series%20A/.mokuro-%C5%BFeries-queue.json",
        "/mokuro-reader/./Series%20A/.mokuro-series-queue.json",
    ] {
        let (status, h, _) = send(&app, req("GET", other)).await;
        assert_eq!(status, 200, "{other}");
        assert_eq!(h["etag"].to_str().unwrap(), etag, "{other}");
    }
    // A folder the library does not show: 404. One that owes nothing: an empty file.
    for missing in [
        "/mokuro-reader/No%20Such/.mokuro-series-queue.json",
        "/mokuro-reader/history/.mokuro-series-queue.json",
        "/mokuro-reader/loose.txt/.mokuro-series-queue.json",
    ] {
        assert_eq!(send(&app, req("GET", missing)).await.0, 404, "{missing}");
    }
    let (status, _, body) = send(
        &app,
        req("GET", "/mokuro-reader/Series%20B/.mokuro-series-queue.json"),
    )
    .await;
    assert_eq!(status, 200);
    let empty: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(empty["series"], "Series B");
    assert_eq!(empty["vols"], json!({}));
    assert_eq!(empty["rows"], json!([]));
    // A long body: gzipped on request, with its own tag; either tag is "not modified".
    let long = "/mokuro-reader/Long%20Example%20Series/.mokuro-series-queue.json";
    let (_, plain_h, plain) = send(&app, req("GET", long)).await;
    assert!(plain.len() >= 1024, "{}", plain.len());
    let plain_tag = plain_h["etag"].to_str().unwrap().to_string();
    let gz = Request::get(long)
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .body(Body::empty())
        .unwrap();
    let (status, gz_h, packed) = send(&app, gz).await;
    assert_eq!(status, 200);
    assert_eq!(gz_h["content-encoding"], "gzip");
    let gz_tag = gz_h["etag"].to_str().unwrap().to_string();
    assert_eq!(
        gz_tag,
        format!("{}-gz\"", &plain_tag[..plain_tag.len() - 1])
    );
    let mut text = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&packed[..]), &mut text).unwrap();
    assert_eq!(text, plain);
    for tag in [&plain_tag, &gz_tag] {
        let r = Request::get(long)
            .header(header::ACCEPT_ENCODING, "gzip")
            .header(header::IF_NONE_MATCH, tag.as_str())
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, r).await.0, 304, "{tag}");
    }
    // Writes: 405, in every spelling, onto it as well; PROPFIND: in no listing.
    for method in [
        "PUT",
        "DELETE",
        "PROPPATCH",
        "LOCK",
        "UNLOCK",
        "MKCOL",
        "POST",
        "MOVE",
        "COPY",
    ] {
        let r = Request::builder()
            .method(method)
            .uri("/mokuro-reader/Series%20A/.Mokuro-Series-Queue.json")
            .header("destination", "http://h/mokuro-reader/Series%20A/x.json")
            .body(Body::empty())
            .unwrap();
        let (status, h, _) = send(&app, r).await;
        assert_eq!(status, 405, "{method}");
        assert_eq!(h["allow"], "GET, HEAD, OPTIONS");
    }
    for method in ["MOVE", "COPY"] {
        let r = Request::builder()
            .method(method)
            .uri("/mokuro-reader/Series%20A/x.json")
            .header(
                "destination",
                "http://h/mokuro-reader/Series%20A/.MOKURO-series-queue.json",
            )
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, r).await.0, 405, "{method} onto it");
    }
    assert_eq!(send(&app, req("PROPFIND", path)).await.0, 404);
    assert_eq!(
        send(&app, req("OPTIONS", path)).await.0,
        StatusCode::IM_A_TEAPOT
    );
    // Other files of the folder are WebDAV's.
    assert_eq!(
        send(&app, req("GET", "/mokuro-reader/Series%20A/V1.cbz"))
            .await
            .0,
        StatusCode::IM_A_TEAPOT
    );
    e.stop.cancel();
    e.ocr.stop().await;
}

/// The read gate is a GET of a file in the series folder: with anonymous downloads off,
/// a visitor is asked to sign in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn series_queue_file_has_the_read_gate_of_its_folder() {
    let e = env(|c| c.registration.allow_anonymous_download = false);
    let lib = e.core.layout.library();
    ocr_common::write_cbz(&lib.join("Series A/V1.cbz"), 3);
    let app = Router::new()
        .fallback(|| async { (StatusCode::IM_A_TEAPOT, "dav") })
        .layer(axum::middleware::from_fn_with_state(
            QueueFileState {
                core: e.core.clone(),
                ocr: Some(e.ocr.clone()),
            },
            queue_file::middleware,
        ));
    let r = Request::get("/mokuro-reader/Series%20A/.mokuro-series-queue.json")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, r).await.0, 401);
    e.stop.cancel();
    e.ocr.stop().await;
}

#[test]
fn queue_file_eta_hysteresis() {
    let doc = |eta: &str| {
        queue_file::build_document(
            None,
            vec![
                json!({"series": "S", "volume": "V", "jobs": [{"kind": "ocr", "id": "main", "state": "queued", "eta": eta, "progress": null}]}),
            ],
            1,
            1_000_000.0,
        )
    };
    let published = doc("2026-10-01T12:00:00Z");
    let mut close = doc("2026-10-01T12:00:45Z");
    queue_file::keep_close_etas(&mut close, &published);
    assert_eq!(
        close["volumes"][0]["jobs"][0]["eta"], "2026-10-01T12:00:00Z",
        "within 60 s: the published ETA stays"
    );
    assert_eq!(queue_file::etag(&close), queue_file::etag(&published));
    let mut far = doc("2026-10-01T12:01:30Z");
    queue_file::keep_close_etas(&mut far, &published);
    assert_eq!(far["volumes"][0]["jobs"][0]["eta"], "2026-10-01T12:01:30Z");
    assert_ne!(queue_file::etag(&far), queue_file::etag(&published));
    // generated_at is never part of the tag.
    let mut later = published.clone();
    later.insert("generated_at".into(), json!("2030-01-01T00:00:00Z"));
    assert_eq!(queue_file::etag(&later), queue_file::etag(&published));
}

// --- a whole remote round trip over a real WebSocket ----------------------------------------

async fn ws_send(
    ws: &mut (
             impl SinkExt<
        tokio_tungstenite::tungstenite::Message,
        Error = tokio_tungstenite::tungstenite::Error,
    > + Unpin
         ),
    e: &Event,
) {
    let text = serde_json::to_string(e).unwrap();
    ws.send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
        .await
        .unwrap();
}

async fn next_op(
    ws: &mut (
             impl StreamExt<
        Item = Result<
            tokio_tungstenite::tungstenite::Message,
            tokio_tungstenite::tungstenite::Error,
        >,
    > + Unpin
         ),
) -> Op {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("an op in time")
            .expect("socket open")
            .unwrap();
        if let tokio_tungstenite::tungstenite::Message::Text(t) = msg {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}

#[tokio::test]
async fn remote_round_trip_over_a_websocket() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let e = env(|_| {});
    e.db.create_user(
        "tower-acct",
        "processor-pass-1",
        Role::Processor,
        UserStatus::Active,
        "",
    )
    .unwrap();
    e.db.create_user(
        "reader",
        "reader-pass-12",
        Role::Registered,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let lib = e.core.layout.library();
    let cbz = lib.join("Series/Vol 1.cbz");
    ocr_common::write_cbz(&cbz, 3);
    e.ocr.archive_arrived(&cbz);

    let app = bunko_server::ocr::processor_router(e.ocr.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}");
    let auth = basic("tower-acct", "processor-pass-1");
    let http = reqwest::Client::new();

    // The setup wizard's probe: protocol 0 is answered with the protocols spoken.
    let probe = http
        .post(format!("{base}/_processor/register"))
        .header("authorization", &auth)
        .json(&json!({"protocol": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), 400);
    let body: Value = probe.json().await.unwrap();
    assert_eq!(body["protocols"], json!([3]));
    assert_eq!(body["error"], "this server speaks protocol 3, not 0");
    // Not a processor account.
    let other = http
        .post(format!("{base}/_processor/register"))
        .header("authorization", basic("reader", "reader-pass-12"))
        .json(&json!({"protocol": 3}))
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), 403);

    let reg = http
        .post(format!("{base}/_processor/register"))
        .header("authorization", &auth)
        .json(&json!({"protocol": 3, "name": "tower", "host": {"gpu": "RTX 4090", "version": "0.6.0"}, "catalog": {"engines": ["hayai-nova"], "detectors": ["ppocr-manga"], "devices": [{"id": "gpu:0", "label": "GPU 0"}], "engine_revisions": ocr_common::current_revisions(["hayai-nova"])}, "max_sessions": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), 200);
    let reg: Value = reg.json().await.unwrap();
    let pid = reg["processor_id"].as_str().unwrap().to_string();
    assert_eq!(reg["socket"], format!("/_processor/{pid}/socket"));
    assert_eq!(
        reg["results"],
        format!("/_processor/{pid}/results/{{sid}}/{{claim}}")
    );
    assert_eq!(reg["archives"], "/mokuro-reader/");
    // 0.7: the library compares the registered version with its own and says so.
    let ours = bunko_core::VERSION;
    assert_eq!(
        reg["version_mismatch"],
        json!({"library_version": ours, "processor_version": "0.6.0", "relation": "library_newer"})
    );
    // 0.7: the engines of the enabled generations, for the processor's model downloads.
    let mut want: Vec<Value> = Vec::new();
    for g in bunko_core::Config::default()
        .ocr
        .generations
        .iter()
        .filter(|g| g.runnable())
    {
        let w = json!({"engine": g.engine, "precision": g.precision});
        if !want.contains(&w) {
            want.push(w);
        }
    }
    assert!(!want.is_empty());
    assert_eq!(reg["engines"], Value::Array(want));

    let mut req = format!("ws://{addr}/_processor/{pid}/socket")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let (mut tx, mut rx) = ws.split();

    let Op::OpenSession { sid, generation } = next_op(&mut rx).await else {
        panic!("expected open_session")
    };
    assert_eq!(generation.engine, "hayai-nova");
    let Op::Volume(vol) = next_op(&mut rx).await else {
        panic!("expected a volume")
    };
    assert_eq!(vol.archive, "/mokuro-reader/Series/Vol 1.cbz");
    assert_eq!(vol.sidecar_name, "Vol 1.mokuro");
    assert_eq!(vol.title, "Series");
    assert_eq!(vol.size, Some(std::fs::metadata(&cbz).unwrap().len()));
    // Where its automatic update stands reaches the admin's processor list.
    ws_send(
        &mut tx,
        &Event::UpdateStatus(bunko_proto::UpdateReport {
            state: "waiting".into(),
            version: Some(ours.into()),
            message: None,
            action: None,
        }),
    )
    .await;
    let mut listed = Value::Null;
    for _ in 0..50 {
        listed = e
            .ocr
            .ask(|s| {
                s.machines
                    .values()
                    .find(|m| m.name == "tower")
                    .map(|m| m.to_value(0))
            })
            .await
            .flatten()
            .unwrap_or(Value::Null);
        if listed["update"]["state"] == "waiting" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(listed["update"]["state"], "waiting", "{listed}");
    assert_eq!(listed["version_mismatch"]["relation"], "library_newer");
    ws_send(
        &mut tx,
        &Event::Ready {
            sid: sid.clone(),
            startup_seconds: 2.5,
            weights: Default::default(),
            stage_workers: Default::default(),
            queue_capacity: Default::default(),
            stage_device: Default::default(),
            pipeline: "detect -> engine".into(),
            precision: None,
        },
    )
    .await;
    let mut detail = std::collections::BTreeMap::new();
    detail.insert("bytes".to_string(), json!(100));
    detail.insert("requests".to_string(), json!(1));
    ws_send(
        &mut tx,
        &Event::Fetch {
            sid: sid.clone(),
            id: vol.claim.clone(),
            state: "ready".into(),
            detail,
        },
    )
    .await;
    ws_send(
        &mut tx,
        &Event::VolumeStarted {
            sid: sid.clone(),
            id: vol.claim.clone(),
            pages: 3,
        },
    )
    .await;
    ws_send(
        &mut tx,
        &Event::Page {
            sid: sid.clone(),
            id: vol.claim.clone(),
            done: 3,
            total: 3,
        },
    )
    .await;

    // The result goes up as a PUT, before its volume_done.
    let sidecar = br#"{"version":"0.2.5","title":"whatever","volume":"whatever","ocr_engine":{"id":"hayai-nova","detector":"ppocr-manga"},"pages":[{"img_path":"001.jpg","blocks":[]},{"img_path":"002.jpg","blocks":[]},{"img_path":"003.jpg","blocks":[]}]}"#;
    use sha2::Digest;
    let sha = hex::encode(sha2::Sha256::digest(sidecar));
    let put_url = format!("{base}/_processor/{pid}/results/{sid}/{}", vol.claim);
    // A wrong hash is refused and nothing is stored.
    let bad = http
        .put(&put_url)
        .header("authorization", &auth)
        .header("x-mokuro-sidecar-name", "Vol 1.mokuro")
        .header("x-mokuro-sha256", "0".repeat(64))
        .body(sidecar.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
    let put = http
        .put(&put_url)
        .header("authorization", &auth)
        .header("x-mokuro-sidecar-name", "Vol%201.mokuro")
        .header("x-mokuro-sha256", &sha)
        .body(sidecar.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 200, "{}", put.text().await.unwrap());
    ws_send(
        &mut tx,
        &Event::VolumeDone {
            sid: sid.clone(),
            id: vol.claim.clone(),
            pages: 3,
            failed_pages: 0,
            seconds: 1.5,
            stats: Value::Null,
            cpu_pressure: None,
            other_cpu: None,
            sidecar_sha256: Some(sha.clone()),
        },
    )
    .await;

    // The session has nothing more: it is closed, and the processor says exit.
    let Op::CloseSession { sid: closed } = next_op(&mut rx).await else {
        panic!("expected close_session")
    };
    assert_eq!(closed, sid);
    ws_send(
        &mut tx,
        &Event::Exit {
            sid: sid.clone(),
            returncode: Some(0),
            unfinished: None,
        },
    )
    .await;

    // Installed beside the archive, normalised, with provenance.
    let installed = lib.join("Series/Vol 1.mokuro");
    for _ in 0..50 {
        if installed.is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = std::fs::read_to_string(&installed).expect("sidecar installed beside the archive");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["title"], "Series");
    assert_eq!(v["volume"], "Vol 1");
    assert!(v["volume_uuid"].is_string());
    // Written after the file is in place: wait for it.
    let mut row = None;
    for _ in 0..100 {
        row = e.db.get_ocr_sidecar("Series/Vol 1.mokuro").unwrap();
        if row.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = row.expect("provenance row");
    assert_eq!(row.machine, "tower");
    assert_eq!(row.account.as_deref(), Some("tower-acct"));
    assert_eq!(row.pages, Some(3));
    assert_eq!(row.volume_key, "Series/Vol 1.cbz");
    // The machine's speed was learned under its own key, the run counted in its profile.
    let prof = bunko_server::ocr::profiles::Profiles::new(&e.core.layout.base);
    assert_eq!(prof.row("tower", "g-1", None).unwrap().runs["volumes"], 1);
    let processors = e.ocr.ask(|s| s.processors()).await.unwrap();
    assert_eq!(processors[0]["label"], "tower (RTX 4090)");
    assert_eq!(processors[0]["transfer"]["volumes"], 1);

    // The account is disabled: its processor is cut off, the socket closes.
    e.ocr.drop_account("tower-acct", "the account was disabled");
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.next().await {
                None
                | Some(Err(_))
                | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => break,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the socket of a dropped processor closes");
    // Registered again: a second socket for the same registration is a ghost (409).
    let reg: Value = http
        .post(format!("{base}/_processor/register"))
        .header("authorization", &auth)
        .json(&json!({"protocol": 3, "name": "tower", "catalog": {"engines": ["hayai-nova"], "detectors": ["ppocr-manga"], "engine_revisions": ocr_common::current_revisions(["hayai-nova"])}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = reg["processor_id"].as_str().unwrap().to_string();
    let mut req1 = format!("ws://{addr}/_processor/{pid}/socket")
        .into_client_request()
        .unwrap();
    req1.headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let (_ws1, _) = tokio_tungstenite::connect_async(req1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut req2 = format!("ws://{addr}/_processor/{pid}/socket")
        .into_client_request()
        .unwrap();
    req2.headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let err = tokio_tungstenite::connect_async(req2).await.unwrap_err();
    assert!(err.to_string().contains("409"), "{err}");
    e.stop.cancel();
    e.ocr.stop().await;
}

/// One remote claim of `Series/<stem>.cbz` over a real socket, answered with a result
/// named `sent` (percent-encoded as a processor sends it). The upload's status, and the
/// installed sidecar's text when the library took it.
async fn answer_one_claim(stem: &str, sent: &str) -> (u16, Option<String>) {
    answer_after(stem, sent, None).await
}

/// [`answer_one_claim`], after a first upload whose body fails with `first` half way:
/// answered 408, which a processor takes for one to send again, and nothing kept.
async fn answer_after(
    stem: &str,
    sent: &str,
    first: Option<bunko_core::BodyStalled>,
) -> (u16, Option<String>) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let e = env(|_| {});
    e.db.create_user(
        "proc-acct",
        "processor-pass-1",
        Role::Processor,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let lib = e.core.layout.library();
    let cbz = lib.join("Series").join(format!("{stem}.cbz"));
    ocr_common::write_cbz(&cbz, 2);
    e.ocr.archive_arrived(&cbz);
    let app = bunko_server::ocr::processor_router(e.ocr.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}");
    let auth = basic("proc-acct", "processor-pass-1");
    let http = reqwest::Client::new();
    let reg: Value = http
        .post(format!("{base}/_processor/register"))
        .header("authorization", &auth)
        .json(&json!({"protocol": 3, "name": "box", "catalog": {"engines": ["hayai-nova"], "detectors": ["ppocr-manga"], "devices": [], "engine_revisions": ocr_common::current_revisions(["hayai-nova"])}, "max_sessions": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = reg["processor_id"].as_str().unwrap().to_string();
    let mut req = format!("ws://{addr}/_processor/{pid}/socket")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let (mut tx, mut rx) = ws.split();
    let Op::OpenSession { sid, .. } = next_op(&mut rx).await else {
        panic!("expected open_session")
    };
    let Op::Volume(vol) = next_op(&mut rx).await else {
        panic!("expected a volume")
    };
    assert_eq!(vol.sidecar_name, format!("{stem}.mokuro"));
    ws_send(
        &mut tx,
        &Event::Ready {
            sid: sid.clone(),
            startup_seconds: 1.0,
            weights: Default::default(),
            stage_workers: Default::default(),
            queue_capacity: Default::default(),
            stage_device: Default::default(),
            pipeline: "detect -> engine".into(),
            precision: None,
        },
    )
    .await;
    ws_send(
        &mut tx,
        &Event::VolumeStarted {
            sid: sid.clone(),
            id: vol.claim.clone(),
            pages: 2,
        },
    )
    .await;
    let sidecar = br#"{"version":"0.2.5","title":"x","volume":"x","ocr_engine":{"id":"hayai-nova","detector":"ppocr-manga"},"pages":[{"img_path":"001.jpg","blocks":[]},{"img_path":"002.jpg","blocks":[]}]}"#;
    use sha2::Digest;
    let sha = hex::encode(sha2::Sha256::digest(sidecar));
    if let Some(stalled) = first {
        let half = bytes::Bytes::copy_from_slice(&sidecar[..40]);
        let body = futures_util::stream::iter([Ok::<_, axum::BoxError>(half), Err(stalled.into())]);
        let put = Request::put(format!("/_processor/{pid}/results/{sid}/{}", vol.claim))
            .header("authorization", &auth)
            .header("x-mokuro-sidecar-name", sent)
            .header("x-mokuro-sha256", &sha)
            .body(Body::from_stream(body))
            .unwrap();
        let r = router.oneshot(put).await.unwrap();
        assert_eq!(r.status(), StatusCode::REQUEST_TIMEOUT);
        let claim = lib.parent().unwrap().join(".processing").join(&sid);
        let claim = claim.join(&vol.claim);
        assert!(claim.is_dir());
        assert_eq!(walk(&claim), Vec::<std::path::PathBuf>::new());
    }
    let put = http
        .put(format!(
            "{base}/_processor/{pid}/results/{sid}/{}",
            vol.claim
        ))
        .header("authorization", &auth)
        .header(
            "x-mokuro-sidecar-name",
            percent_encoding::utf8_percent_encode(sent, percent_encoding::NON_ALPHANUMERIC)
                .to_string(),
        )
        .header("x-mokuro-sha256", &sha)
        .body(sidecar.to_vec())
        .send()
        .await
        .unwrap();
    let status = put.status().as_u16();
    let mut installed = None;
    if status == 200 {
        ws_send(
            &mut tx,
            &Event::VolumeDone {
                sid: sid.clone(),
                id: vol.claim.clone(),
                pages: 2,
                failed_pages: 0,
                seconds: 1.0,
                stats: Value::Null,
                cpu_pressure: None,
                other_cpu: None,
                sidecar_sha256: Some(sha.clone()),
            },
        )
        .await;
        let path = lib.join("Series").join(format!("{stem}.mokuro"));
        for _ in 0..50 {
            if path.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        installed = std::fs::read_to_string(&path).ok();
    }
    // Nothing the upload carried was ever written outside `.processing/`.
    let stray: Vec<_> = walk(&lib)
        .into_iter()
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().into_owned();
            n != format!("{stem}.cbz") && n != format!("{stem}.mokuro")
        })
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
    e.stop.cancel();
    e.ocr.stop().await;
    (status, installed)
}

/// The listener's limit on a silent request body and this route's own are equally long.
/// Whichever ends an upload, the processor sends the result again.
#[tokio::test]
async fn a_result_that_stalled_is_sent_again() {
    let stalled = bunko_core::BodyStalled(Duration::from_secs(120));
    let (status, installed) = answer_after("Vol1", "Vol1.mokuro", Some(stalled)).await;
    assert_eq!(status, 200);
    assert!(installed.is_some());
}

/// Regression (upgrade test): a processor's result for a volume named with a character
/// Windows refuses (`? : * " < > |`) or with a Windows device name was refused with
/// `400 x-mokuro-sidecar-name must be a sidecar file name`, so such volumes never got
/// OCR from a processor. The name is the library's own choice; it only has to match.
#[cfg(unix)]
#[tokio::test]
async fn results_for_volumes_with_names_windows_refuses_are_installed() {
    for stem in [
        "Who Is Ann? 1",
        "Re:Zero 1",
        "Vol *1*",
        "\"Quoted\" 1",
        "<Tag> 1",
        "A|B 1",
        "CON",
    ] {
        let (status, installed) = answer_one_claim(stem, &format!("{stem}.mokuro")).await;
        assert_eq!(status, 200, "{stem}");
        let v: Value = serde_json::from_str(&installed.expect(stem)).unwrap();
        assert_eq!(v["volume"], stem);
        assert_eq!(v["title"], "Series");
    }
}

/// A name that could leave the claim's folder is still refused on sight, and one that is
/// plain but not the library's choice is refused as a mismatch; neither is installed.
#[tokio::test]
async fn results_with_other_or_traversing_names_are_refused() {
    for sent in [
        "../Vol 1.mokuro",
        "../../Series/Vol 1.mokuro",
        "..\\Vol 1.mokuro",
        "/tmp/Vol 1.mokuro",
        "..",
    ] {
        let (status, installed) = answer_one_claim("Vol 1", sent).await;
        assert_eq!(status, 400, "{sent}");
        assert!(installed.is_none(), "{sent}");
    }
    let (status, installed) = answer_one_claim("Vol 1", "Vol 2.mokuro").await;
    assert_eq!(status, 409);
    assert!(installed.is_none());
}

#[tokio::test]
async fn a_closed_socket_returns_the_claims() {
    let e = env(|_| {});
    let lib = e.core.layout.library();
    ocr_common::write_cbz(&lib.join("S/V.cbz"), 2);
    e.ocr.archive_arrived(&lib.join("S/V.cbz"));
    let ops = fake_processor(&e.ocr, "tower").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let claims = e.ocr.ask(|s| s.claims.len()).await.unwrap();
    assert_eq!(claims, 1);
    drop(ops);
    let pid = e
        .ocr
        .ask(|s| s.machines.keys().next().cloned())
        .await
        .unwrap()
        .unwrap();
    e.ocr.send(Msg::Drop {
        pid,
        reason: "the socket closed".into(),
    });
    let (claims, failures, hold) = e
        .ocr
        .ask(|s| (s.claims.len(), s.failures.len(), s.processing_hold()))
        .await
        .unwrap();
    assert_eq!((claims, failures), (0, 0));
    assert_eq!(hold.unwrap()["last"]["name"], "tower");
    e.stop.cancel();
    e.ocr.stop().await;
}

// --- the full build: this server's own in-process processor ------------------------------

struct FakeLocal(bunko_processor::FakePipeline);

impl bunko_server::ocr::LocalProcessorFactory for FakeLocal {
    fn start(
        &self,
        results_dir: &std::path::Path,
        _cancel: CancellationToken,
    ) -> bunko_server::ocr::LocalStart {
        let fake = self.0.clone();
        let results_dir = results_dir.to_path_buf();
        Box::pin(async move {
            use bunko_processor::PagePipeline;
            let info = fake.describe();
            let mut link = bunko_processor::LocalProcessor::spawn(
                Arc::new(fake),
                bunko_processor::LocalConfig { results_dir },
            );
            let finished = link.take_finished();
            let ops = link.ops;
            let events = link.events;
            Ok(bunko_server::ocr::LocalChannels {
                ops,
                events,
                catalog: info.catalog,
                host: info.host,
                finished,
                changed: None,
            })
        })
    }
}

#[tokio::test]
async fn local_lanes_run_the_in_process_processor() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.storage.base_path = dir.path().join("storage");
    config.ocr.autobench = false;
    config.ocr.local_processing = true;
    config.ocr.concurrency = 2;
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let db = Arc::new(
        Database::open_with(
            layout.database(),
            &DbOptions {
                bcrypt_cost: 4,
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
    let core = Core::new(Arc::new(RwLock::new(config)), None, backend);
    let fake = bunko_processor::FakePipeline::new(bunko_processor::FakeConfig {
        engines: vec!["hayai-nova".into()],
        page_delay: Duration::from_millis(5),
        overlap: 1,
        ..Default::default()
    });
    let lib = layout.library();
    for v in ["A/V1.cbz", "A/V2.cbz", "B/V1.cbz"] {
        ocr_common::write_cbz(&lib.join(v), 3);
    }
    let ocr = OcrControl::new(OcrDeps {
        core,
        db: Some(db.clone()),
        facts: Arc::new(FileFacts),
        locks: Arc::new(DavLocks(bunko_dav::PathWriteLocks::new())),
        local: Some(Arc::new(FakeLocal(fake.clone()))),
        clock: None,
    });
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    let want = [
        lib.join("A/V1.mokuro"),
        lib.join("A/V2.mokuro"),
        lib.join("B/V1.mokuro"),
    ];
    for _ in 0..100 {
        if want.iter().all(|p| p.is_file()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for p in &want {
        assert!(p.is_file(), "{} was not installed", p.display());
    }
    // The provenance row is written after the file is in place: wait for it (a fixed
    // 200 ms was too short on a slow Windows CI runner).
    let mut row = None;
    for _ in 0..100 {
        row = db.get_ocr_sidecar("A/V1.mokuro").unwrap();
        if row.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = row.expect("provenance");
    assert_eq!(row.machine, "local");
    assert!(row.account.is_none());
    let (lanes, failures, hold) = ocr
        .ask(|s| (s.lanes.len(), s.failures.len(), s.processing_hold()))
        .await
        .unwrap();
    assert_eq!(lanes, 2, "ocr.concurrency local lanes");
    assert_eq!(failures, 0);
    assert!(hold.is_none());
    // Nothing is left behind in the workspace.
    let leftovers: Vec<_> = walk(&dir.path().join("storage/.processing"));
    assert!(leftovers.is_empty(), "{leftovers:?}");
    stop.cancel();
    ocr.stop().await;
}

/// The background OCR backend install of the binary, faked: a view and a counter.
struct FakeInstall {
    view: parking_lot::Mutex<Option<bunko_proto::OcrInstall>>,
    finished: tokio::sync::watch::Sender<u64>,
    /// A backend is in place ([`bunko_server::ocr::BackgroundInstall::backend_ready`]).
    ready: std::sync::atomic::AtomicBool,
}

impl FakeInstall {
    fn new(view: Option<bunko_proto::OcrInstall>) -> Arc<FakeInstall> {
        Arc::new(FakeInstall {
            view: parking_lot::Mutex::new(view),
            finished: tokio::sync::watch::channel(0).0,
            ready: std::sync::atomic::AtomicBool::new(true),
        })
    }

    /// The install ends in `state`, leaving a backend in place or not.
    fn end(&self, state: &str, ready: bool) {
        *self.view.lock() = Some(bunko_proto::OcrInstall {
            state: state.into(),
            stage: state.into(),
            ..Default::default()
        });
        self.ready.store(ready, std::sync::atomic::Ordering::SeqCst);
        self.finished.send_modify(|n| *n += 1);
    }
}

impl bunko_server::ocr::BackgroundInstall for FakeInstall {
    fn view(&self) -> Option<bunko_proto::OcrInstall> {
        self.view.lock().clone()
    }
    fn start(&self) -> Result<bool, String> {
        Ok(self.running())
    }
    fn finished(&self) -> tokio::sync::watch::Receiver<u64> {
        self.finished.subscribe()
    }
    fn backend_ready(&self) -> bool {
        self.ready.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// What a start of this server's OCR opens: the pipeline in place then (a test swaps
/// it when an install brings a GPU backend).
struct InstallingLocal {
    inner: parking_lot::Mutex<FakeLocal>,
    install: Arc<FakeInstall>,
    starts: std::sync::atomic::AtomicUsize,
}

impl bunko_server::ocr::LocalProcessorFactory for InstallingLocal {
    fn start(
        &self,
        results_dir: &std::path::Path,
        cancel: CancellationToken,
    ) -> bunko_server::ocr::LocalStart {
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.lock().start(results_dir, cancel)
    }
    fn installer(&self) -> Option<Arc<dyn bunko_server::ocr::BackgroundInstall>> {
        Some(self.install.clone())
    }
}

/// This server's OCR waits while its backend installs in the background, starts by
/// itself when the install ends, and restarts (with the new backend) after a later one.
#[tokio::test]
async fn local_ocr_waits_for_the_background_install_then_starts_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.storage.base_path = dir.path().join("storage");
    config.ocr.autobench = false;
    config.ocr.local_processing = true;
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let db = Arc::new(
        Database::open_with(
            layout.database(),
            &DbOptions {
                bcrypt_cost: 4,
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
    let core = Core::new(Arc::new(RwLock::new(config)), None, backend);
    let fake = bunko_processor::FakePipeline::new(bunko_processor::FakeConfig {
        engines: vec!["hayai-nova".into()],
        page_delay: Duration::from_millis(5),
        ..Default::default()
    });
    let lib = layout.library();
    ocr_common::write_cbz(&lib.join("A/V1.cbz"), 2);
    let install = FakeInstall::new(Some(bunko_proto::OcrInstall {
        state: "running".into(),
        stage: "downloading".into(),
        percent: Some(10),
        ..Default::default()
    }));
    let factory = Arc::new(InstallingLocal {
        inner: parking_lot::Mutex::new(FakeLocal(fake)),
        install: install.clone(),
        starts: std::sync::atomic::AtomicUsize::new(0),
    });
    let ocr = OcrControl::new(OcrDeps {
        core,
        db: Some(db.clone()),
        facts: Arc::new(FileFacts),
        locks: Arc::new(DavLocks(bunko_dav::PathWriteLocks::new())),
        local: Some(factory.clone()),
        clock: None,
    });
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    let local_up = |ocr: OcrControl| async move {
        ocr.ask(|s| s.machines.contains_key("local")).await.unwrap()
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !local_up(ocr.clone()).await,
        "no local OCR while installing"
    );
    assert_eq!(factory.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(!lib.join("A/V1.mokuro").exists());
    assert_eq!(ocr.install_view().unwrap().percent, Some(10));

    // The install ends: the local OCR starts by itself and reads the volume.
    *install.view.lock() = Some(bunko_proto::OcrInstall {
        state: "done".into(),
        ..Default::default()
    });
    install.finished.send_modify(|n| *n += 1);
    for _ in 0..100 {
        if lib.join("A/V1.mokuro").is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(lib.join("A/V1.mokuro").is_file(), "read after the install");
    assert!(local_up(ocr.clone()).await);
    assert_eq!(factory.starts.load(std::sync::atomic::Ordering::SeqCst), 1);

    // A later install (a retry, another pack): a restart, and it stays up.
    install.finished.send_modify(|n| *n += 1);
    for _ in 0..50 {
        if factory.starts.load(std::sync::atomic::Ordering::SeqCst) == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(factory.starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        local_up(ocr.clone()).await,
        "the restarted processor is not dropped by its predecessor's end"
    );
    stop.cancel();
    ocr.stop().await;
}

/// This server's OCR with a background install, as `serve` runs it (autobench off).
struct InstallEnv {
    _dir: tempfile::TempDir,
    core: Core,
    db: Arc<Database>,
    lib: std::path::PathBuf,
    ocr: OcrControl,
    install: Arc<FakeInstall>,
    factory: Arc<InstallingLocal>,
    stop: CancellationToken,
}

fn fake_pipeline(gpu: bool) -> bunko_processor::FakePipeline {
    bunko_processor::FakePipeline::new(bunko_processor::FakeConfig {
        engines: vec!["hayai-nova".into()],
        page_delay: Duration::from_millis(5),
        gpu_formats: gpu.then(|| vec!["fp32".into(), "fp16".into(), "bf16".into()]),
        ..Default::default()
    })
}

fn install_env(view: Option<bunko_proto::OcrInstall>, gpu: bool) -> InstallEnv {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.storage.base_path = dir.path().join("storage");
    config.ocr.autobench = false;
    config.ocr.local_processing = true;
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let db = Arc::new(
        Database::open_with(
            layout.database(),
            &DbOptions {
                bcrypt_cost: 4,
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
    let core = Core::new(Arc::new(RwLock::new(config)), None, backend);
    let install = FakeInstall::new(view);
    let factory = Arc::new(InstallingLocal {
        inner: parking_lot::Mutex::new(FakeLocal(fake_pipeline(gpu))),
        install: install.clone(),
        starts: std::sync::atomic::AtomicUsize::new(0),
    });
    let ocr = OcrControl::new(OcrDeps {
        core: core.clone(),
        db: Some(db.clone()),
        facts: Arc::new(FileFacts),
        locks: Arc::new(DavLocks(bunko_dav::PathWriteLocks::new())),
        local: Some(factory.clone()),
        clock: None,
    });
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    InstallEnv {
        _dir: dir,
        core,
        db,
        lib: layout.library(),
        ocr,
        install,
        factory,
        stop,
    }
}

impl InstallEnv {
    fn starts(&self) -> usize {
        self.factory
            .starts
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn local_up(&self) -> bool {
        self.ocr
            .ask(|s| s.machines.contains_key("local"))
            .await
            .unwrap()
    }

    async fn wait_starts(&self, n: usize) {
        for _ in 0..100 {
            if self.starts() >= n && self.local_up().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("this server's OCR did not start {n} time(s)");
    }

    /// The admin panel's generations list, as the page reads it.
    async fn generations(&self) -> Value {
        use bunko_server::admin::OcrAdmin;
        let ocr = self.ocr.clone();
        let config = self.core.config.read().clone();
        bunko_core::mem::spawn_blocking(move || ocr.generations_payload(&config))
            .await
            .unwrap()
    }
}

fn installing() -> Option<bunko_proto::OcrInstall> {
    Some(bunko_proto::OcrInstall {
        state: "running".into(),
        stage: "downloading".into(),
        percent: Some(10),
        ..Default::default()
    })
}

/// Regression (a fresh desktop install whose first try failed): the install's end was
/// taken for an installed backend, and the log said "Starting this server's OCR: its
/// OCR backend is installed" right under "OCR install failed". A failed install with no
/// backend in place leaves this server's OCR waiting (the failure shows with a retry);
/// the retry that succeeds starts it; a failure with a backend in place starts that
/// one; a failed install never restarts OCR that runs.
#[tokio::test]
async fn a_failed_install_leaves_this_servers_ocr_waiting_for_the_backend() {
    let e = install_env(installing(), true);
    ocr_common::write_cbz(&e.lib.join("A/V1.cbz"), 2);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!e.local_up().await, "no local OCR while installing");

    e.install.end("failed", false);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!e.local_up().await, "a failed install starts nothing");
    assert_eq!(e.starts(), 0);
    assert!(!e.lib.join("A/V1.mokuro").exists());
    assert!(e.ocr.install_view().unwrap().failed(), "the failure shows");

    // The retry succeeds: this server's OCR starts by itself and reads the volume.
    e.install.end("done", true);
    e.wait_starts(1).await;
    for _ in 0..100 {
        if e.lib.join("A/V1.mokuro").is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(e.lib.join("A/V1.mokuro").is_file(), "read after the retry");

    // A later install that fails (another pack) leaves the running OCR alone.
    e.install.end("failed", true);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(e.starts(), 1, "nothing changed: no restart");
    assert!(e.local_up().await);
    e.stop.cancel();
    e.ocr.stop().await;

    // A failed install with a backend still in place (the setup asked for another
    // variant): this server's OCR starts with the one there.
    let e = install_env(installing(), false);
    tokio::time::sleep(Duration::from_millis(200)).await;
    e.install.end("failed", true);
    e.wait_starts(1).await;
    e.stop.cancel();
    e.ocr.stop().await;
}

/// Regression (a fresh desktop install): the GPU backend arrived in the background and
/// the volumes were read on gpu:0, yet the admin panel's pools table said the engine
/// runs on the CPU ("Auto → CPU"), whatever the machines reported. The table reads the
/// devices live: what `auto` resolves to follows this server's catalog as each start of
/// its OCR registers it, with no restart of the server.
#[tokio::test]
async fn the_pools_table_follows_the_backend_installed_in_the_background() {
    let e = install_env(installing(), false);
    let stage = |v: &Value, key: &str| -> Value {
        v["generations"][0]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == key)
            .cloned()
            .unwrap()
    };
    let labels = |s: &Value| -> Vec<String> {
        s["device_options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["label"].as_str().unwrap().to_string())
            .collect()
    };
    // Installing: nothing reported a card yet.
    let before = e.generations().await;
    let engine = stage(&before, "engine");
    assert_eq!(engine["device"], "cpu");
    assert_eq!(labels(&engine)[0], "Auto → CPU");
    assert_eq!(before["catalog"]["devices"][0]["label"], "Auto — CPU");

    // The install brings a GPU backend: the next start of this server's OCR reports it.
    *e.factory.inner.lock() = FakeLocal(fake_pipeline(true));
    e.install.end("done", true);
    e.wait_starts(1).await;
    let after = e.generations().await;
    let engine = stage(&after, "engine");
    assert_eq!(engine["device"], "gpu:0", "{engine:#}");
    assert_eq!(labels(&engine)[0], "Auto → GPU 0");
    assert_eq!(engine["workers_means"], "copies");
    assert!(
        engine["devices_allowed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "gpu:0")
    );
    assert_eq!(after["catalog"]["devices"][0]["label"], "Auto — GPU 0");
    assert_eq!(after["catalog"]["devices"][0]["resolves"], "gpu:0");
    // The detector stays on the CPU: it is locked there, auto or not.
    let detect = stage(&after, "detect");
    assert_eq!(detect["device"], "cpu");
    assert_eq!(labels(&detect)[0], "Auto → CPU");
    e.stop.cancel();
    e.ocr.stop().await;
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Finding: a manifest whose OCR queue is too busy to answer within its second must not
/// say `pending: []` (a reader takes it as finished) nor fail (a deep link then imports
/// the volume without its layers): it names the jobs the volume owes, as the scheduler
/// last published them, with no finishing time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_queue_still_names_the_jobs_a_volume_owes() {
    use bunko_server::library::OutlookSource;
    let e = env(|_| {});
    let lib = e.core.layout.library();
    let cbz = lib.join("Series A/V1.cbz");
    ocr_common::write_cbz(&cbz, 3);
    e.ocr.archive_arrived(&cbz);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !e
        .ocr
        .owed_pending("Series A/V1.cbz")
        .is_some_and(|p| !p.is_empty())
    {
        assert!(std::time::Instant::now() < deadline, "never published");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let glue = bunko_server::glue::OcrGlue(e.ocr.clone());
    let answered = glue.volume_outlook(&cbz, "Series A", "V1");
    assert!(!answered.busy);
    let ids = |pending: &[Value]| -> Vec<(Value, Value)> {
        pending
            .iter()
            .map(|p| (p["kind"].clone(), p["id"].clone()))
            .collect()
    };
    assert!(!answered.pending.is_empty());

    // The scheduler thread is busy for 3 s: the 1 s ask times out.
    e.ocr.send(Msg::Query(Box::new(|_| {
        std::thread::sleep(Duration::from_secs(3))
    })));
    let asked = std::time::Instant::now();
    let busy = glue.volume_outlook(&cbz, "Series A", "V1");
    assert!(
        asked.elapsed() >= Duration::from_millis(900),
        "the ask timed out"
    );
    assert!(!busy.busy, "answered from the published board, not 503");
    assert_eq!(ids(&busy.pending), ids(&answered.pending));
    assert!(
        busy.pending.iter().all(|p| p["eta"].is_null()),
        "{:?}",
        busy.pending
    );
    assert_eq!(busy.recheck_after, Some(json!(300)));
    e.stop.cancel();
}

/// Finding: the owed board is rebuilt at most every 5 s, so a volume that arrived after
/// it was built is not on it. Asked about while the scheduler is too busy to answer,
/// that volume was answered `pending: []` (a reader takes it as finished and stops
/// watching it). It is busy (503) until the board has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_newer_than_the_owed_board_is_busy_not_finished() {
    use bunko_server::library::OutlookSource;
    let e = env(|_| {});
    let lib = e.core.layout.library();
    let v1 = lib.join("Series A/V1.cbz");
    ocr_common::write_cbz(&v1, 3);
    e.ocr.archive_arrived(&v1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !e
        .ocr
        .owed_pending("Series A/V1.cbz")
        .is_some_and(|p| !p.is_empty())
    {
        assert!(std::time::Instant::now() < deadline, "never published");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The board was just built: the next one is at least 5 s away.
    let v2 = lib.join("Series A/V2.cbz");
    ocr_common::write_cbz(&v2, 3);
    e.ocr.archive_arrived(&v2);
    let block = |ocr: &OcrControl| {
        ocr.send(Msg::Query(Box::new(|_| {
            std::thread::sleep(Duration::from_secs(2))
        })))
    };
    block(&e.ocr);
    let glue = bunko_server::glue::OcrGlue(e.ocr.clone());
    let asked = std::time::Instant::now();
    let answer = glue.volume_outlook(&v2, "Series A", "V2");
    assert!(asked.elapsed() >= Duration::from_millis(900), "timed out");
    assert!(
        answer.busy,
        "a volume the board has not seen is unknown, not finished: {:?}",
        answer.pending
    );
    // A volume the board knows is still answered from it.
    block(&e.ocr);
    let known = glue.volume_outlook(&v1, "Series A", "V1");
    assert!(!known.busy);
    assert!(!known.pending.is_empty());

    // Once the board has it, it names its jobs.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !e
        .ocr
        .owed_pending("Series A/V2.cbz")
        .is_some_and(|p| !p.is_empty())
    {
        assert!(std::time::Instant::now() < deadline, "never published");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    block(&e.ocr);
    let later = glue.volume_outlook(&v2, "Series A", "V2");
    assert!(!later.busy);
    assert!(!later.pending.is_empty());
    assert!(later.pending.iter().all(|p| p["eta"].is_null()));
    e.stop.cancel();
}

#[tokio::test]
async fn put_follow_up_names_the_manifest_and_when_to_look_again() {
    use bunko_dav::DavHooks;
    let e = env(|_| {});
    let lib = e.core.layout.library();
    let cbz = lib.join("My Series/Vol 2.cbz");
    ocr_common::write_cbz(&cbz, 3);
    let _ops = fake_processor(&e.ocr, "tower").await;
    let ocr = e.ocr.clone();
    let c2 = cbz.clone();
    let follow = bunko_core::mem::spawn_blocking(move || {
        DavHooks::archive_arrived(&ocr, &c2);
        DavHooks::put_follow_up(&ocr, &c2, "My Series", "Vol 2")
    })
    .await
    .unwrap()
    .expect("OCR is owed");
    assert_eq!(
        follow.manifest,
        "/catalog/api/manifest?series=My%20Series&volume=Vol%202"
    );
    assert!(
        (30..=3600).contains(&follow.recheck_after),
        "{}",
        follow.recheck_after
    );
    let (pending, _) = e.ocr.volume_outlook(&cbz).await.unwrap();
    assert_eq!(pending[0]["kind"], "ocr");
    assert_eq!(pending[0]["id"], "hayai-nova");
    // A volume with every sidecar owes nothing: no headers.
    std::fs::write(lib.join("My Series/Vol 3.mokuro"), "{}").unwrap();
    ocr_common::write_cbz(&lib.join("My Series/Vol 3.cbz"), 3);
    let ocr = e.ocr.clone();
    let c3 = lib.join("My Series/Vol 3.cbz");
    let none = bunko_core::mem::spawn_blocking(move || {
        DavHooks::archive_arrived(&ocr, &c3);
        DavHooks::put_follow_up(&ocr, &c3, "My Series", "Vol 3")
    })
    .await
    .unwrap();
    assert!(none.is_none());
    let health = bunko_core::mem::spawn_blocking({
        let o = e.ocr.clone();
        move || o.health()
    })
    .await
    .unwrap();
    assert_eq!(health["worker_alive"], true);
    assert_eq!(health["failed"], 0);
    e.stop.cancel();
    e.ocr.stop().await;
}

#[tokio::test]
async fn bench_sample_is_served_with_ranges_to_its_processor_only() {
    let e = env(|_| {});
    e.db.create_user(
        "acct-bench",
        "processor-pass-1",
        Role::Processor,
        UserStatus::Active,
        "",
    )
    .unwrap();
    e.db.create_user(
        "acct-other",
        "processor-pass-2",
        Role::Processor,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let lib = e.core.layout.library();
    ocr_common::write_cbz(&lib.join("S/V1.cbz"), 12);
    let mut ops = fake_processor(&e.ocr, "bench").await;
    let req = bunko_server::ocr::BenchRequest {
        key: "g-1".into(),
        processor: "bench".into(),
        pages: Some(json!(8)),
        ..Default::default()
    };
    let queued = e
        .ocr
        .ask(move |s| s.bench_enqueue(req))
        .await
        .unwrap()
        .expect("queued");
    // The sample is packed on a helper thread; the op follows it.
    assert_eq!(queued["state"], "running");
    let bench = loop {
        match tokio::time::timeout(Duration::from_secs(5), ops.recv())
            .await
            .unwrap()
            .unwrap()
        {
            Op::Bench(b) => break b,
            _ => continue,
        }
    };
    assert_eq!(bench.pages, 8);
    let now = e.ocr.ask(|s| s.bench_get("g-1", "bench")).await.unwrap();
    assert_eq!(now["sample"]["pages"], 8);
    let app = bunko_server::ocr::processor_router(e.ocr.clone());
    let req = |auth: &str, range: Option<&str>, method: &str| {
        let mut r = Request::builder()
            .method(method)
            .uri(bench.sample.clone())
            .header(header::AUTHORIZATION, auth);
        if let Some(range) = range {
            r = r.header(header::RANGE, range);
        }
        r.body(Body::empty()).unwrap()
    };
    let own = basic("acct-bench", "processor-pass-1");
    let (status, headers, body) = send(&app, req(&own, None, "GET")).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/vnd.comicbook+zip");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(&body[..2], b"PK");
    let size = body.len();
    let (status, headers, part) = send(&app, req(&own, Some("bytes=0-9"), "GET")).await;
    assert_eq!(status, 206);
    assert_eq!(part.len(), 10);
    assert_eq!(
        headers["content-range"].to_str().unwrap(),
        format!("bytes 0-9/{size}")
    );
    assert_eq!(send(&app, req(&own, Some("bytes=a-b"), "GET")).await.0, 400);
    assert_eq!(
        send(&app, req(&own, Some(&format!("bytes={size}-")), "GET"))
            .await
            .0,
        416
    );
    let (status, headers, body) = send(&app, req(&own, None, "HEAD")).await;
    assert_eq!(status, 200);
    assert!(body.is_empty());
    assert_eq!(
        headers["content-length"].to_str().unwrap(),
        size.to_string()
    );
    // Another processor account gets nothing.
    let other = basic("acct-other", "processor-pass-2");
    assert_eq!(send(&app, req(&other, None, "GET")).await.0, 404);
    e.stop.cancel();
    e.ocr.stop().await;
}

/// The next benchmark op a processor is sent within `wait`.
async fn next_bench(
    ops: &mut tokio::sync::mpsc::UnboundedReceiver<Op>,
    wait: Duration,
) -> Option<bunko_proto::BenchOp> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, ops.recv()).await {
            Ok(Some(Op::Bench(b))) => return Some(b),
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return None,
        }
    }
}

/// While an update holds new OCR work (its switch must not find an OCR worker woken
/// under it), a benchmark asked for waits in the queue and is handed to its machine
/// only once the hold ends.
#[tokio::test]
async fn a_benchmark_waits_while_an_update_holds_new_work() {
    let e = env(|_| {});
    ocr_common::write_cbz(&e.core.layout.library().join("S/V1.cbz"), 12);
    let mut ops = fake_processor(&e.ocr, "bench").await;
    e.ocr.set_update_drain(true).await;
    let req = bunko_server::ocr::BenchRequest {
        key: "g-1".into(),
        processor: "bench".into(),
        pages: Some(json!(8)),
        ..Default::default()
    };
    let queued = e
        .ocr
        .ask(move |s| s.bench_enqueue(req))
        .await
        .unwrap()
        .expect("queued");
    assert_eq!(queued["state"], "queued", "{queued}");
    assert!(
        next_bench(&mut ops, Duration::from_millis(1500))
            .await
            .is_none(),
        "a benchmark was sent while the update held new work"
    );
    e.ocr.set_update_drain(false).await;
    let bench = next_bench(&mut ops, Duration::from_secs(10))
        .await
        .expect("the benchmark is sent once the hold ends");
    assert_eq!(bench.pages, 8);
    e.stop.cancel();
    e.ocr.stop().await;
}

#[tokio::test]
async fn the_admin_panel_reads_the_scheduler() {
    use bunko_server::admin::OcrAdmin;
    let e = env(|_| {});
    let lib = e.core.layout.library();
    ocr_common::write_cbz(&lib.join("S/V1.cbz"), 3);
    e.ocr.archive_arrived(&lib.join("S/V1.cbz"));
    let _ops = fake_processor(&e.ocr, "tower").await;
    let ocr = e.ocr.clone();
    let config = e.core.config.read().clone();
    let (procs, payload, stats, census, outcome) = bunko_core::mem::spawn_blocking(move || {
        let procs = ocr.processors(&config);
        let stats = ocr.generation_stats(&config);
        let payload = ocr.generations_payload(&config);
        let census = ocr.other(
            &config,
            &http::Method::GET,
            &["ocr", "upgrade"],
            "",
            &json!({}),
        );
        let outcome = OcrAdmin::apply(&ocr, &config);
        (procs, payload, stats, census, outcome)
    })
    .await
    .unwrap();
    assert_eq!(procs["processors"][0]["name"], "tower");
    assert_eq!(procs["processors"][0]["local"], false);
    assert!(procs["processing_hold"].is_null());
    assert_eq!(stats["generations"]["g-1"]["volumes_total"], 1);
    assert_eq!(stats["generations"]["g-1"]["volumes_done"], 0);
    assert_eq!(payload["generations"][0]["id"], "g-1");
    assert_eq!(payload["generations"][0]["volumes_total"], 1);
    assert_eq!(payload["processors"][0]["name"], "tower");
    assert!(payload["catalog"]["engines"].is_array());
    let census = census.unwrap().unwrap();
    assert_eq!(census.0, 200);
    assert_eq!(census.1["enabled"], false);
    let outcome = outcome.unwrap();
    assert_eq!(outcome["applied"], true);
    e.stop.cancel();
    e.ocr.stop().await;
}

/// Regression (upgrade test): after a 0.5 library's `mokuro` primary was retired, the
/// generations page showed its sidecar as `<Volume>.mokuro.mokuro` and 0 volumes done
/// (its files are the bare `<Volume>.mokuro` it left), and the totals counted loose
/// archives at the library root (0.5.3 counted the library index's series volumes).
#[tokio::test]
async fn generations_stats_count_series_volumes_and_a_retired_primarys_files() {
    use bunko_server::admin::OcrAdmin;
    // As saved by 0.7 after the migration: the retired row is no longer `primary`.
    let first = bunko_core::generations::parse_generation_list(&json!([
        {"id": "g-1", "name": "mokuro", "engine": "mokuro", "primary": true, "enabled": true},
        {"id": "g-2", "name": "hayai", "engine": "hayai-nova", "primary": false, "enabled": true}
    ]))
    .unwrap();
    let saved: Vec<Value> = first.rows.iter().map(|g| g.to_value()).collect();
    assert_eq!(saved[0]["primary"], false);
    let rows = bunko_core::generations::parse_generation_list(&Value::Array(saved))
        .unwrap()
        .rows;
    let e = env(move |c| c.ocr.generations = rows);
    let lib = e.core.layout.library();
    for rel in [
        "S/V1.cbz",
        "S/V2.cbz",
        "T/U/W1.cbz",
        "loose.cbz",
        ".hidden/H1.cbz",
    ] {
        ocr_common::write_cbz(&lib.join(rel), 1);
    }
    std::fs::write(lib.join("S/V1.mokuro"), b"{}").unwrap();
    std::fs::write(lib.join("loose.mokuro"), b"{}").unwrap();
    std::fs::write(lib.join("S/V2.hayai.mokuro"), b"{}").unwrap();
    let ocr = e.ocr.clone();
    let config = e.core.config.read().clone();
    let (stats, payload) = bunko_core::mem::spawn_blocking(move || {
        let stats = ocr.generation_stats(&config);
        let payload = ocr.generations_payload(&config);
        (stats, payload)
    })
    .await
    .unwrap();
    let rows: Vec<(&str, &str)> = payload["generations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["name"].as_str().unwrap(), g["sidecar"].as_str().unwrap()))
        .collect();
    assert_eq!(
        rows,
        [("mokuro", "<Volume>.mokuro"), ("hayai", "<Volume>.mokuro")]
    );
    // Three volumes in series folders; `loose.cbz` and `.hidden/H1.cbz` are not counted.
    let g = &stats["generations"];
    assert_eq!(g["g-1"]["volumes_total"], 3, "{stats}");
    assert_eq!(
        g["g-1"]["volumes_done"], 1,
        "the retired row's bare file: {stats}"
    );
    assert_eq!(g["g-2"]["volumes_total"], 3);
    assert_eq!(
        g["g-2"]["volumes_done"], 1,
        "the primary's bare file: {stats}"
    );
    e.stop.cancel();
    e.ocr.stop().await;
}

/// Regression (review finding): a processor socket accepted 64 MiB messages (a 60 MB
/// fragmented message was buffered whole) and binary frames. Messages and frames are now
/// capped at 1 MiB and a binary message closes the socket with 1008 (policy).
#[tokio::test]
async fn oversized_and_binary_messages_close_the_socket() {
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let e = env(|_| {});
    e.db.create_user(
        "tower-acct",
        "processor-pass-1",
        Role::Processor,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let app = bunko_server::ocr::processor_router(e.ocr.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let auth = basic("tower-acct", "processor-pass-1");
    let http = reqwest::Client::new();
    let connect = || async {
        let reg: Value = http
            .post(format!("http://{addr}/_processor/register"))
            .header("authorization", &auth)
            .json(&json!({"protocol": 3, "name": "tower", "catalog": {"engines": ["hayai-nova"], "detectors": ["ppocr-manga"], "engine_revisions": ocr_common::current_revisions(["hayai-nova"])}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pid = reg["processor_id"].as_str().unwrap().to_string();
        let mut req = format!("ws://{addr}/_processor/{pid}/socket")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", auth.parse().unwrap());
        tokio_tungstenite::connect_async(req).await.unwrap().0
    };
    // Waits for the server to end the socket; the close frame it sent, if any.
    async fn closed_by_server(
        rx: &mut (
                 impl futures_util::Stream<
            Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
        > + Unpin
             ),
    ) -> Option<u16> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.next().await {
                    Some(Ok(WsMessage::Close(frame))) => return frame.map(|f| u16::from(f.code)),
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => return None,
                }
            }
        })
        .await
        .expect("the server closes the socket")
    }

    // A legitimate event well under the cap is read.
    let ws = connect().await;
    let (mut tx, mut rx) = ws.split();
    let stats = json!({"event": "stats", "sid": "nope", "pipeline": {"pad": "x".repeat(200_000)}});
    tx.send(WsMessage::Text(stats.to_string().into()))
        .await
        .unwrap();
    // Over 1 MiB: refused while it arrives, the socket ends.
    let big = format!(
        r#"{{"event":"stats","sid":"x","pipeline":"{}"}}"#,
        "0".repeat(2 << 20)
    );
    let _ = tx.send(WsMessage::Text(big.into())).await;
    let _ = closed_by_server(&mut rx).await;

    // A binary message: closed with 1008.
    let ws = connect().await;
    let (mut tx, mut rx) = ws.split();
    tx.send(WsMessage::Binary(vec![0u8; 16].into()))
        .await
        .unwrap();
    assert_eq!(closed_by_server(&mut rx).await, Some(1008));
    e.stop.cancel();
    e.ocr.stop().await;
}

/// Regression: a benchmark asked of this server while its OCR backend was still being
/// installed answered "this server runs no OCR of its own (ocr.local_processing is
/// off)". It says the install is under way, and works once it is done.
#[tokio::test]
async fn a_benchmark_during_the_install_says_the_ocr_is_still_being_set_up() {
    use bunko_server::admin::OcrAdmin;
    use bunko_server::admin::ocr::BenchRequest;
    let e = install_env(installing(), true);
    ocr_common::write_cbz(&e.lib.join("A/V1.cbz"), 2);
    let gens = e.generations().await;
    let row = &gens["generations"][0];
    let key = row["id"]
        .as_str()
        .or(row["key"].as_str())
        .unwrap()
        .to_string();
    let bench = |e: &InstallEnv| {
        let (ocr, config, key) = (e.ocr.clone(), e.core.config.read().clone(), key.clone());
        bunko_core::mem::spawn_blocking(move || {
            ocr.bench(
                &config,
                &key,
                BenchRequest::Enqueue {
                    spec: None,
                    pages: None,
                    processor: "local".into(),
                },
            )
        })
    };
    let err = bench(&e).await.unwrap().unwrap_err();
    assert_eq!(err.status, 409, "{:?}", err.body);
    let msg = err.body["error"].as_str().unwrap();
    assert!(msg.contains("still being set up"), "{msg}");
    assert!(msg.contains("installing OCR backend: 10%"), "{msg}");
    assert!(!msg.contains("local_processing"), "{msg}");

    e.install.end("done", true);
    e.wait_starts(1).await;
    match bench(&e).await.unwrap() {
        Err(err) => {
            let msg = err.body["error"].as_str().unwrap_or_default().to_string();
            assert!(
                !msg.contains("still being set up") && !msg.contains("local_processing"),
                "{msg}"
            );
        }
        // Its sample is packed on a helper thread the server's stop does not wait for:
        // packed before the temp dir goes, or that thread makes `.processing` again in
        // a temp dir already removed.
        Ok(_) => {
            eventually("the benchmark's sample is packed", 10, || {
                let (ocr, key) = (e.ocr.clone(), key.clone());
                async move {
                    let now = ocr
                        .ask(move |s| s.bench_get(&key, "local"))
                        .await
                        .unwrap_or_default();
                    !now["sample"].is_null()
                        || !matches!(now["state"].as_str(), Some("queued" | "running"))
                }
            })
            .await;
        }
    }
    e.stop.cancel();
    e.ocr.stop().await;
}

/// Regression: a machine paired again under a new processor account (the old one
/// deleted) was refused for good: "the name ... belongs to another processor account".
/// The name stays with an account only while it is a processor.
#[tokio::test]
async fn a_machine_paired_again_under_a_new_account_takes_its_name_back() {
    let e = env(|_| {});
    for (user, pass) in [
        ("old-acct", "processor-pass-1"),
        ("new-acct", "processor-pass-2"),
    ] {
        e.db.create_user(user, pass, Role::Processor, UserStatus::Active, "")
            .unwrap();
    }
    let app = bunko_server::ocr::processor_router(e.ocr.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let register = |user: &'static str, pass: &'static str| {
        let http = http.clone();
        async move {
            let r = http
                .post(format!("http://{addr}/_processor/register"))
                .header("authorization", basic(user, pass))
                .json(&json!({"protocol": 3, "name": "tower", "catalog": {"engines": ["hayai-nova"], "detectors": ["ppocr-manga"], "engine_revisions": ocr_common::current_revisions(["hayai-nova"])}}))
                .send()
                .await
                .unwrap();
            let status = r.status().as_u16();
            (status, r.json::<Value>().await.unwrap())
        }
    };
    let (status, first) = register("old-acct", "processor-pass-1").await;
    assert_eq!(status, 200, "{first}");
    // While the first account is a processor, the name is its own.
    let (status, body) = register("new-acct", "processor-pass-2").await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("belongs to another processor account"),
        "{body}"
    );
    // Deleted: the machine pairs under the new account, and the old entry is gone.
    assert!(e.db.delete_user("old-acct").unwrap());
    let (status, body) = register("new-acct", "processor-pass-2").await;
    assert_eq!(status, 200, "{body}");
    let names: Vec<(String, Option<String>)> = e
        .ocr
        .ask(|s| {
            s.machines
                .values()
                .filter(|m| !m.local)
                .map(|m| (m.name.clone(), m.username.clone()))
                .collect()
        })
        .await
        .unwrap();
    assert_eq!(
        names,
        vec![("tower".to_string(), Some("new-acct".to_string()))]
    );
}

/// Regression: while this server's OCR backend (a GPU pack) was still being installed,
/// the queue page said "Backend: CPU" (what its own machine runs until the pack is
/// in). It names the pack's backend, as installing.
#[tokio::test]
async fn the_queue_names_the_backend_being_installed() {
    let mut view = installing().unwrap();
    view.variant = Some("rocm7.1".into());
    let e = install_env(Some(view), true);
    e.db.create_user(
        "boss",
        "boss-password-1",
        Role::Admin,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let app = bunko_server::ocr::queue_router(e.ocr.clone());
    let status = || {
        Request::get("/queue/api/status")
            .header(header::AUTHORIZATION, basic("boss", "boss-password-1"))
            .body(Body::empty())
            .unwrap()
    };
    let (code, _, body) = send(&app, status()).await;
    assert_eq!(code, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["backend"], "rocm", "{v}");
    assert_eq!(v["backend_installing"], true, "{v}");
    // Done: what runs is reported again, and nothing says installing.
    e.install.end("done", true);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (_, _, body) = send(&app, status()).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("backend_installing").is_none(), "{v}");
    assert_ne!(v["backend"], "rocm", "{v}");
    // The install's end started this server's OCR: stopped before the temp dir goes.
    e.stop.cancel();
    e.ocr.stop().await;
}

/// Regression: Settings → OCR said "Auto — install state not reported" whatever the
/// install did: the runtime status never said whether the backend is in place, nor
/// which one runs.
#[tokio::test]
async fn the_ocr_runtime_says_whether_the_backend_is_installed_and_which() {
    use bunko_server::admin::OcrAdmin;
    let e = install_env(installing(), true);
    let runtime = |e: &InstallEnv| {
        let (ocr, config) = (e.ocr.clone(), e.core.config.read().clone());
        bunko_core::mem::spawn_blocking(move || ocr.runtime_status(&config))
    };
    let r = runtime(&e).await.unwrap();
    assert_eq!(r["installed"], false, "{r}");
    assert_eq!(r["install"]["state"], "running", "{r}");
    assert_eq!(r["installed_backend"], Value::Null, "{r}");
    e.install.end("done", true);
    let mut up = false;
    for _ in 0..50 {
        if e.local_up().await {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "the local OCR starts once the install is done");
    let r = runtime(&e).await.unwrap();
    assert_eq!(r["installed"], true, "{r}");
    // The fake pipeline runs on the CPU.
    assert_eq!(r["installed_backend"], "cpu", "{r}");
    e.stop.cancel();
    e.ocr.stop().await;
}

/// A testing build tells its admin how many library walks have finished (`walks`), so
/// the interop rig can wait for "two passes after X" instead of a fixed time; a
/// visitor never sees it.
#[tokio::test]
async fn a_testing_build_counts_the_walks_for_its_admin() {
    let e = env(|c| c.ocr.poll_interval = 1);
    e.db.create_user(
        "boss",
        "boss-password-1",
        Role::Admin,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let app = bunko_server::ocr::queue_router(e.ocr.clone());
    let walks = |admin: bool| {
        let app = app.clone();
        async move {
            let mut req = Request::get("/queue/api/status");
            if admin {
                req = req.header(header::AUTHORIZATION, basic("boss", "boss-password-1"));
            }
            let (status, _, body) = send(&app, req.body(Body::empty()).unwrap()).await;
            assert_eq!(status, 200);
            serde_json::from_slice::<Value>(&body).unwrap()["walks"].clone()
        }
    };
    assert_eq!(walks(false).await, Value::Null, "a visitor never sees it");
    let first = walks(true).await.as_u64().expect("an admin sees walks");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let now = walks(true).await.as_u64().unwrap();
        if now >= first + 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "walks stayed at {now}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    e.stop.cancel();
}

/// A processor waits 90 s for its socket to open, because a library busy with a large
/// queue answers late. The socket's opening asks the scheduler, and that ask gave up
/// after 30 s and refused the socket with 503: the processor registered again, which
/// only added to the scheduler's queue. A scheduler 35 s behind now still opens it.
/// Here the waits are scaled down (an ask gives up after 300 ms, the socket's opening
/// waits 2.5 s) and the scheduler is 800 ms behind; the production waits (30 s and
/// 85 s) are pinned by `the_socket_precheck_outlasts_an_ask_and_ends_before_a_processor_gives_up`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_socket_opens_when_the_scheduler_answers_after_the_ask_deadline() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let e = env(|_| {});
    e.ocr.set_waits(Waits {
        ask: Duration::from_millis(300),
        socket_precheck: Duration::from_millis(2500),
    });
    e.db.create_user(
        "tower-acct",
        "processor-pass-1",
        Role::Processor,
        UserStatus::Active,
        "",
    )
    .unwrap();
    let app = bunko_server::ocr::processor_router(e.ocr.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let auth = basic("tower-acct", "processor-pass-1");
    let reg: Value = reqwest::Client::new()
        .post(format!("http://{addr}/_processor/register"))
        .header("authorization", &auth)
        .json(&json!({"protocol": 3, "name": "tower", "catalog": {"engines": ["hayai-nova"], "detectors": ["ppocr-manga"], "engine_revisions": ocr_common::current_revisions(["hayai-nova"])}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = reg["processor_id"].as_str().unwrap().to_string();
    // The scheduler is busy for longer than an ask waits.
    assert!(
        e.ocr
            .send(bunko_server::ocr::sched::Msg::Query(Box::new(|_| {
                std::thread::sleep(Duration::from_millis(800));
            })))
    );
    let mut req = format!("ws://{addr}/_processor/{pid}/socket")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let started = std::time::Instant::now();
    let opened = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async(req),
    )
    .await
    .expect("the socket's opening took longer than this test's 5 s timeout");
    assert!(
        opened.is_ok(),
        "refused after {:?}: {:?}",
        started.elapsed(),
        opened.err()
    );
    assert!(started.elapsed() >= Duration::from_millis(300));
}

// --- this server's OCR turned off mid-queue ------------------------------------------------

/// This server's OCR as `serve` runs it (a background install), counting its starts and
/// its processor's ends: an end is every session wound down, its models freed.
struct CountedLocal {
    fake: bunko_processor::FakePipeline,
    install: Arc<FakeInstall>,
    starts: std::sync::atomic::AtomicUsize,
    ended: Arc<std::sync::atomic::AtomicUsize>,
    /// How much longer than its sessions its end takes (ms): a processor slow to free
    /// its models.
    end_delay_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl bunko_server::ocr::LocalProcessorFactory for CountedLocal {
    fn start(
        &self,
        results_dir: &std::path::Path,
        cancel: CancellationToken,
    ) -> bunko_server::ocr::LocalStart {
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let start = FakeLocal(self.fake.clone()).start(results_dir, cancel);
        let ended = self.ended.clone();
        let delay = self.end_delay_ms.clone();
        Box::pin(async move {
            let mut channels = start.await?;
            channels.finished = channels.finished.map(|f| {
                tokio::spawn(async move {
                    let _ = f.await;
                    let ms = delay.load(std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    ended.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
            });
            Ok(channels)
        })
    }
    fn installer(&self) -> Option<Arc<dyn bunko_server::ocr::BackgroundInstall>> {
        Some(self.install.clone())
    }
}

/// Wait up to `secs` for `f` to hold.
async fn eventually<F: std::future::Future<Output = bool>>(
    what: &str,
    secs: u64,
    mut f: impl FnMut() -> F,
) {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}: not within {secs}s");
}

/// The archives of the next `n` volume ops a processor is sent (within 10 s), sorted.
async fn next_volumes(ops: &mut tokio::sync::mpsc::UnboundedReceiver<Op>, n: usize) -> Vec<String> {
    let mut out = Vec::new();
    while out.len() < n {
        let op = tokio::time::timeout(Duration::from_secs(10), ops.recv())
            .await
            .expect("a volume in time")
            .expect("the link open");
        if let Op::Volume(v) = op {
            out.push(v.archive);
        }
    }
    out.sort();
    out
}

/// This server's OCR (one lane) reading `A/V1` (held before its last page until
/// `hold` is cleared) with `A/V2` queued behind it in its session.
struct LocalRun {
    dir: tempfile::TempDir,
    core: Core,
    lib: std::path::PathBuf,
    ocr: OcrControl,
    fake: bunko_processor::FakePipeline,
    factory: Arc<CountedLocal>,
    hold: Arc<std::sync::atomic::AtomicBool>,
    stop: CancellationToken,
}

impl LocalRun {
    async fn start() -> LocalRun {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.storage.base_path = dir.path().join("storage");
        config.ocr.autobench = false;
        config.ocr.local_processing = true;
        config.ocr.concurrency = 1;
        let layout = config.storage.layout();
        layout.ensure_directories().unwrap();
        let db = Arc::new(
            Database::open_with(
                layout.database(),
                &DbOptions {
                    bcrypt_cost: 4,
                    ..DbOptions::default()
                },
            )
            .unwrap(),
        );
        let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
        let core = Core::new(Arc::new(RwLock::new(config)), None, backend);
        let hold = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fake = bunko_processor::FakePipeline::new(bunko_processor::FakeConfig {
            engines: vec!["hayai-nova".into()],
            page_delay: Duration::from_millis(5),
            overlap: 1,
            hold: Some(hold.clone()),
            ..Default::default()
        });
        let lib = layout.library();
        for v in ["A/V1.cbz", "A/V2.cbz"] {
            ocr_common::write_cbz(&lib.join(v), 3);
        }
        let factory = Arc::new(CountedLocal {
            fake: fake.clone(),
            install: FakeInstall::new(None),
            starts: std::sync::atomic::AtomicUsize::new(0),
            ended: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            end_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        });
        let ocr = OcrControl::new(OcrDeps {
            core: core.clone(),
            db: Some(db),
            facts: Arc::new(FileFacts),
            locks: Arc::new(DavLocks(bunko_dav::PathWriteLocks::new())),
            local: Some(factory.clone()),
            clock: None,
        });
        let stop = CancellationToken::new();
        ocr.start(stop.clone());
        let run = LocalRun {
            dir,
            core,
            lib,
            ocr,
            fake,
            factory,
            hold,
            stop,
        };
        eventually("this server reads a volume", 20, || {
            let ocr = run.ocr.clone();
            let ran = run.fake.ran().len();
            async move { ran >= 1 && ocr.ask(|s| s.claims.len()).await == Some(2) }
        })
        .await;
        run
    }

    /// `ocr.local_processing` saved and applied, as the settings pages do.
    async fn set_local(&self, on: bool) -> Value {
        self.core.config.write().ocr.local_processing = on;
        let config = self.core.config.read().clone();
        let ocr = self.ocr.clone();
        bunko_core::mem::spawn_blocking(move || ocr.apply_config(&config))
            .await
            .unwrap()
    }

    /// Turned off: at once no machine, lane, session or claim of this server is left but
    /// a claim whose finished result is being installed, which completes by itself
    /// (`local_off`); then none at all.
    async fn assert_local_off(&self) {
        let unsettled = self
            .ocr
            .ask(|s| {
                (
                    s.machines.contains_key("local"),
                    s.lanes.iter().any(|l| l.pid == "local"),
                    s.sessions.values().any(|x| x.local),
                    s.claims.values().any(|c| c.pid == "local" && !c.settling),
                )
            })
            .await
            .unwrap();
        assert_eq!(unsettled, (false, false, false, false));
        eventually("its results being installed are in place", 20, || {
            let st = self.local_state();
            async move { st.await == (false, false, false, false) }
        })
        .await;
    }

    /// Whether this server is a machine, has a lane, a session, a claim.
    async fn local_state(&self) -> (bool, bool, bool, bool) {
        self.ocr
            .ask(|s| {
                (
                    s.machines.contains_key("local"),
                    s.lanes.iter().any(|l| l.pid == "local"),
                    s.sessions.values().any(|x| x.local),
                    s.claims.values().any(|c| c.pid == "local"),
                )
            })
            .await
            .unwrap()
    }

    fn starts(&self) -> usize {
        self.factory
            .starts
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn ended(&self) -> usize {
        self.factory.ended.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn scratch(&self) -> Vec<std::path::PathBuf> {
        walk(&self.dir.path().join("storage/.processing"))
    }
}

/// Regression (owner report: "I changed settings to remove this machine's OCR backend,
/// but it still keeps processing OCR tasks"). Turning this server's OCR off mid-queue
/// stops it at once: the volume it was reading is cancelled, what it held goes back to
/// the queue and on to the processor that is connected, its in-process processor ends
/// (its engine freed), nothing it ran is installed, its scratch directory is empty, and
/// it is no machine any more. Nothing starts it again while it is off (an install that
/// ends, time passing). Turned on again it starts by itself and reads volumes; turned
/// off again it stops again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_this_servers_ocr_off_mid_queue_stops_it_at_once() {
    let run = LocalRun::start().await;
    // A processor connects with nothing left to take.
    let mut remote = fake_processor(&run.ocr, "tower").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !std::iter::from_fn(|| remote.try_recv().ok()).any(|o| matches!(o, Op::Volume(_))),
        "nothing was left for it"
    );

    run.set_local(false).await;

    // At once: no machine, lane, session or claim of this server is left (but a result
    // being installed, which completes).
    run.assert_local_off().await;
    // What it held went to the processor that is connected.
    assert_eq!(
        next_volumes(&mut remote, 2).await,
        ["/mokuro-reader/A/V1.cbz", "/mokuro-reader/A/V2.cbz"]
    );
    // Its in-process processor ended: its sessions wound down, the engine freed.
    eventually("the processor ends", 20, || {
        let n = run.ended();
        async move { n == 1 }
    })
    .await;
    // Nothing it ran was installed; nothing is left in its scratch directory.
    eventually("an empty scratch directory", 10, || {
        let left = run.scratch();
        async move { left.is_empty() }
    })
    .await;
    assert!(!run.lib.join("A/V1.mokuro").exists());
    assert!(!run.lib.join("A/V2.mokuro").exists());
    // It is no machine of the status.
    let (connected, processors) = run
        .ocr
        .ask(|s| (s.connected_machines(), s.processors()))
        .await
        .unwrap();
    assert!(
        connected.iter().all(|m| m["machine"] != "local"),
        "{connected:?}"
    );
    assert!(
        processors.iter().all(|m| m["local"] != true),
        "{processors:?}"
    );
    // Nothing starts it while it is off: an install that ends, time passing.
    let opened = run.fake.opened();
    run.factory.install.end("done", true);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(run.starts(), 1);
    assert_eq!(run.fake.opened(), opened);
    assert_eq!(run.local_state().await, (false, false, false, false));
    assert!(
        run.ocr
            .running_jobs()
            .iter()
            .all(|j| j.get("machine") != Some(&json!("local"))),
        "{:?}",
        run.ocr.running_jobs()
    );

    // On again: it starts by itself and reads what arrives.
    run.hold.store(false, std::sync::atomic::Ordering::SeqCst);
    run.set_local(true).await;
    eventually("this server's OCR starts again", 20, || {
        let n = run.starts();
        let up = run.local_state();
        async move { n == 2 && up.await.0 }
    })
    .await;
    ocr_common::write_cbz(&run.lib.join("B/V1.cbz"), 3);
    run.ocr.archive_arrived(&run.lib.join("B/V1.cbz"));
    eventually("B/V1 read by this server", 30, || {
        let done = run.lib.join("B/V1.mokuro").is_file();
        async move { done }
    })
    .await;

    // Off again: it stops again.
    run.set_local(false).await;
    run.assert_local_off().await;
    eventually("the second processor ends", 20, || {
        let n = run.ended();
        async move { n == 2 }
    })
    .await;
    run.stop.cancel();
    run.ocr.stop().await;
}

/// A backend change while this server's OCR runs restarts it cleanly: the old processor
/// has ended before the new one starts, what it held goes back to the queue and to the
/// new one, and nothing of the old one is left in its scratch directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_change_restarts_this_servers_ocr_cleanly() {
    let run = LocalRun::start().await;
    let old = run
        .ocr
        .ask(|s| s.sessions.keys().cloned().collect::<Vec<_>>())
        .await
        .unwrap();
    assert_eq!(old.len(), 1);

    run.ocr
        .restart_local("the OCR backend preference changed")
        .await;

    assert_eq!(
        (run.ended(), run.starts()),
        (1, 2),
        "ended before the start"
    );
    assert!(run.local_state().await.0);
    let processing = run.dir.path().join("storage/.processing");
    assert!(
        !processing.join(&old[0]).exists(),
        "the old session's scratch"
    );
    run.hold.store(false, std::sync::atomic::Ordering::SeqCst);
    eventually("both volumes read by the new processor", 30, || {
        let done = ["A/V1.mokuro", "A/V2.mokuro"]
            .iter()
            .all(|v| run.lib.join(v).is_file());
        async move { done }
    })
    .await;
    eventually("an empty scratch directory", 10, || {
        let left = run.scratch();
        async move { left.is_empty() }
    })
    .await;
    run.stop.cancel();
    run.ocr.stop().await;
}

/// The server stopping right after this server's OCR was turned off waits for the old
/// processor's wind-down: the stop that turning it off spawned had taken the
/// processor's end, so the server's stop found nothing to wait for and returned while
/// the processor and its engine were still being torn down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_right_after_turning_this_servers_ocr_off_waits_for_its_wind_down() {
    let run = LocalRun::start().await;
    run.factory
        .end_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    run.set_local(false).await;
    // The wind-down that turning it off started is under way.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(run.ended(), 0, "still winding down");

    run.stop.cancel();
    run.ocr.stop().await;

    assert_eq!(
        run.ended(),
        1,
        "the server's stop returned before its OCR ended"
    );
    // Nothing starts it again once stopped.
    run.ocr.restart_local("an install ended").await;
    assert_eq!(run.starts(), 1);
}

/// Removing this machine's OCR backend turns OCR on this machine off and waits for it
/// to have stopped before its files go: turning it off says how many volumes went back
/// to the queue, and the wait returns only once its processor has ended (its engine
/// freed) and its scratch directory is empty, however slow that is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_off_to_remove_the_backend_waits_until_this_servers_ocr_stopped() {
    let run = LocalRun::start().await;
    run.factory
        .end_delay_ms
        .store(1000, std::sync::atomic::Ordering::SeqCst);
    let applied = run.set_local(false).await;
    assert_eq!(applied["returned"], 2, "{applied}");
    assert_eq!(run.ended(), 0, "still winding down");

    let ocr = run.ocr.clone();
    bunko_core::mem::spawn_blocking(move || {
        ocr.wait_local_stopped("its OCR backend is being removed")
    })
    .await
    .unwrap();

    assert_eq!(run.ended(), 1, "returned before this server's OCR ended");
    assert!(run.scratch().is_empty(), "{:?}", run.scratch());
    assert_eq!(run.local_state().await, (false, false, false, false));
    run.stop.cancel();
    run.ocr.stop().await;
}

// --- a start of this server's OCR that is slow, or fails -------------------------------------

/// An OCR control whose local processor comes from `factory`, local processing on.
fn local_ocr(
    dir: &std::path::Path,
    factory: Arc<dyn bunko_server::ocr::LocalProcessorFactory>,
) -> (Core, OcrControl) {
    let mut config = Config::default();
    config.storage.base_path = dir.join("storage");
    config.ocr.autobench = false;
    config.ocr.local_processing = true;
    config.ocr.concurrency = 1;
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let db = Arc::new(
        Database::open_with(
            layout.database(),
            &DbOptions {
                bcrypt_cost: 4,
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
    let core = Core::new(Arc::new(RwLock::new(config)), None, backend);
    let ocr = OcrControl::new(OcrDeps {
        core: core.clone(),
        db: Some(db),
        facts: Arc::new(FileFacts),
        locks: Arc::new(DavLocks(bunko_dav::PathWriteLocks::new())),
        local: Some(factory),
        clock: None,
    });
    (core, ocr)
}

/// `ocr.local_processing` saved and applied, as the settings pages do.
async fn apply_local(core: &Core, ocr: &OcrControl, on: bool) -> Value {
    core.config.write().ocr.local_processing = on;
    let config = core.config.read().clone();
    let ocr = ocr.clone();
    bunko_core::mem::spawn_blocking(move || ocr.apply_config(&config))
        .await
        .unwrap()
}

/// A start of this server's OCR that takes 30 s (a backend pack loading, a driver that
/// hangs) unless it is called off, when it ends at once, as a start must (the factory's
/// contract). It counts the starts whose token was cancelled.
struct SlowLocal {
    inner: FakeLocal,
    starts: std::sync::atomic::AtomicUsize,
    cancelled: Arc<std::sync::atomic::AtomicUsize>,
}

impl bunko_server::ocr::LocalProcessorFactory for SlowLocal {
    fn start(
        &self,
        results_dir: &std::path::Path,
        cancel: CancellationToken,
    ) -> bunko_server::ocr::LocalStart {
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let cancelled = self.cancelled.clone();
        let token = cancel.clone();
        tokio::spawn(async move {
            token.cancelled().await;
            cancelled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let start = self.inner.start(results_dir, cancel.clone());
        Box::pin(async move {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => start.await,
                _ = cancel.cancelled() => Err("called off".to_string()),
            }
        })
    }
}

/// Turning this server's OCR off while it is still starting calls the start off at
/// once: the stop does not wait the 30 s start out, the start is told to stop, and this
/// server never comes up as a machine. The server stopping during a start does not wait
/// it out either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_this_servers_ocr_off_while_it_starts_calls_the_start_off() {
    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(SlowLocal {
        inner: FakeLocal(bunko_processor::FakePipeline::new(
            bunko_processor::FakeConfig {
                engines: vec!["hayai-nova".into()],
                ..Default::default()
            },
        )),
        starts: std::sync::atomic::AtomicUsize::new(0),
        cancelled: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    let starts = || factory.starts.load(std::sync::atomic::Ordering::SeqCst);
    let cancelled = || factory.cancelled.load(std::sync::atomic::Ordering::SeqCst);
    eventually("its start is under way", 10, || {
        let n = starts();
        async move { n == 1 }
    })
    .await;

    apply_local(&core, &ocr, false).await;
    let began = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(1),
        ocr.stop_local("local processing was turned off"),
    )
    .await
    .expect("stop_local waited for the start");
    assert!(began.elapsed() < Duration::from_secs(1));
    eventually("the start is told to stop", 1, || {
        let n = cancelled();
        async move { n == 1 }
    })
    .await;
    let (was_up, machine) = ocr
        .ask(|s| (s.local_was_up, s.machines.contains_key("local")))
        .await
        .unwrap();
    assert_eq!((was_up, machine), (false, false), "no LocalUp");

    // On again; the server stops while it starts.
    apply_local(&core, &ocr, true).await;
    eventually("its second start is under way", 10, || {
        let n = starts();
        async move { n == 2 }
    })
    .await;
    stop.cancel();
    let began = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(2), ocr.stop())
        .await
        .expect("the server's stop waited for the start");
    assert!(began.elapsed() < Duration::from_secs(2));
    eventually("the second start is told to stop", 1, || {
        let n = cancelled();
        async move { n == 2 }
    })
    .await;
    assert_eq!(starts(), 2);
}

/// A start of this server's OCR that fails the first `fails` times (a backend pack
/// that does not load), then works. It notes when each start began.
struct FlakyLocal {
    inner: FakeLocal,
    fails: parking_lot::Mutex<usize>,
    began: parking_lot::Mutex<Vec<std::time::Instant>>,
}

impl bunko_server::ocr::LocalProcessorFactory for FlakyLocal {
    fn start(
        &self,
        results_dir: &std::path::Path,
        cancel: CancellationToken,
    ) -> bunko_server::ocr::LocalStart {
        self.began.lock().push(std::time::Instant::now());
        let failing = {
            let mut left = self.fails.lock();
            let failing = *left > 0;
            *left = left.saturating_sub(1);
            failing
        };
        if failing {
            return Box::pin(async { Err("the OCR backend did not load".to_string()) });
        }
        self.inner.start(results_dir, cancel)
    }
}

/// A start of this server's OCR that fails is tried again by itself while local
/// processing is on, each wait longer than the last (the steps shortened here): after
/// two failures the third start brings it up, and no further start follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_of_this_servers_ocr_that_fails_is_tried_again_later() {
    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(FlakyLocal {
        inner: FakeLocal(bunko_processor::FakePipeline::new(
            bunko_processor::FakeConfig {
                engines: vec!["hayai-nova".into()],
                page_delay: Duration::from_millis(5),
                ..Default::default()
            },
        )),
        fails: parking_lot::Mutex::new(2),
        began: parking_lot::Mutex::new(Vec::new()),
    });
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    ocr.set_local_retry_steps(&[
        Duration::from_millis(200),
        Duration::from_secs(1),
        Duration::from_secs(60),
    ]);
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("this server's OCR is up", 10, || {
        let ocr = ocr.clone();
        async move { ocr.ask(|s| s.machines.contains_key("local")).await == Some(true) }
    })
    .await;
    let began = factory.began.lock().clone();
    assert_eq!(began.len(), 3, "two failures, then the start that worked");
    let first = began[1] - began[0];
    let second = began[2] - began[1];
    assert!(
        first >= Duration::from_millis(200) && first < Duration::from_secs(1),
        "first wait {first:?}"
    );
    assert!(
        second >= Duration::from_secs(1) && second < Duration::from_secs(10),
        "second wait {second:?}"
    );
    // Up, it reads what arrives; nothing starts it again.
    let lib = core.layout.library();
    ocr_common::write_cbz(&lib.join("A/V1.cbz"), 2);
    ocr.archive_arrived(&lib.join("A/V1.cbz"));
    eventually("A/V1 read by this server", 20, || {
        let done = lib.join("A/V1.mokuro").is_file();
        async move { done }
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(factory.began.lock().len(), 3);
    stop.cancel();
    ocr.stop().await;
}

/// Benchmarks of both rows written to `box`'s profile at `rates` (pages a second); the
/// scheduler is told only when `tell`.
fn bench_box(
    rates: Vec<(&'static str, f64)>,
    tell: bool,
) -> impl FnOnce(&mut bunko_server::ocr::sched::Scheduler) + Send + 'static {
    move |s| {
        for (id, pps) in rates {
            let row = s.row(id).unwrap().clone();
            let bench = json!({"pages_per_second": pps, "precision": "fp32"});
            s.profiles.set_bench(
                "box",
                id,
                bench.as_object().unwrap(),
                Some(&row.output_affecting()),
            );
        }
        if tell {
            s.run_order_changed();
        }
    }
}

fn light_pair() -> Vec<bunko_core::generations::Generation> {
    vec![
        bunko_core::generations::default_generation("g-1"),
        bunko_core::presets::layer_row("ppocr-manga", "g-2", "ppocr-manga", false),
    ]
}

/// A placement saved for one processor (its pools) has the run order decided again,
/// from what its profile holds now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_placement_saved_for_a_processor_decides_the_run_order_again() {
    use bunko_core::presets::RunOrderReason;
    use bunko_server::admin::ocr::OcrAdmin;
    let rows = light_pair();
    let e = env(|c| {
        c.ocr.generations = rows.clone();
        c.ocr.preset = "light-pair".into();
    });
    let _ops = fake_processor(&e.ocr, "box").await;
    // Written without a word to the scheduler: its order stays as decided.
    e.ocr
        .ask(bench_box(vec![("g-1", 1.0), ("g-2", 2.0)], false))
        .await;
    assert_eq!(
        e.ocr.ask(|s| s.run_order_reason()).await,
        Some(RunOrderReason::Waiting)
    );
    let ocr = e.ocr.clone();
    let config = e.core.config.read().clone();
    let row = rows[0].clone();
    tokio::task::spawn_blocking(move || {
        ocr.set_pools(
            &config,
            &row,
            "box",
            &json!({"stage_device": {"engine": "cpu"}}),
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(
        e.ocr.ask(|s| s.run_order_reason()).await,
        Some(RunOrderReason::Measured)
    );
    e.stop.cancel();
    e.ocr.stop().await;
}

/// The admin reads the run order in one request: the rates and the order decided from
/// them, as the scheduler runs it (within a tenth, the order in force stays).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_admin_reads_the_order_in_force() {
    use bunko_core::presets::RunOrderReason;
    use bunko_server::admin::ocr::OcrAdmin;
    let e = env(|c| {
        c.ocr.generations = light_pair();
        c.ocr.preset = "light-pair".into();
    });
    let _ops = fake_processor(&e.ocr, "box").await;
    e.ocr
        .ask(bench_box(vec![("g-1", 1.0), ("g-2", 2.0)], true))
        .await;
    // Within a tenth of g-2: the order in force stays, where a fresh one would turn.
    e.ocr.ask(bench_box(vec![("g-1", 2.1)], true)).await;
    let ocr = e.ocr.clone();
    let config = e.core.config.read().clone();
    let facts = tokio::task::spawn_blocking(move || ocr.run_order(&config))
        .await
        .unwrap();
    assert_eq!(
        facts.decided,
        Some((
            vec!["g-2".to_string(), "g-1".to_string()],
            RunOrderReason::Measured
        ))
    );
    let rate = |id: &str| {
        facts
            .rates
            .iter()
            .find(|m| m.machine == "box")
            .and_then(|m| m.rates.get(id))
            .map(|r| r.pages_per_second)
    };
    assert_eq!((rate("g-1"), rate("g-2")), (Some(2.1), Some(2.0)));
    e.stop.cancel();
    e.ocr.stop().await;
}

/// The assembled server while a processor reads a volume: the catalog's OCR status is that
/// volume and its progress.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_catalogs_ocr_status_while_a_volume_is_read() {
    use bunko_server::app::{ServeOptions, Services, assemble};
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.storage.base_path = dir.path().join("storage");
    config.catalog.enabled = true;
    config.ocr.autobench = false;
    let archive = config.storage.layout().library().join("Series/V1.cbz");
    ocr_common::write_cbz(&archive, 3);
    let opts = ServeOptions {
        bcrypt_cost: Some(4),
        ..Default::default()
    };
    let services = Services::new(config, Some(dir.path().join("config.yaml")), &opts).unwrap();
    services
        .db
        .create_user(
            "boss",
            "boss-password-1",
            Role::Admin,
            UserStatus::Active,
            "",
        )
        .unwrap();
    services.library.recompile_all_now().await;
    let app = assemble(&services, &opts);
    let stop = services.stop.clone();
    services.ocr.start(stop.child_token());
    services.ocr.archive_arrived(&archive);
    let _ops = fake_processor(&services.ocr, "p1").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while services.ocr.running_jobs().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "no job started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let req = Request::builder()
        .uri("/catalog/api/ocr-status")
        .header(header::HOST, "localhost:8080")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&app, req).await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"active": true, "series": "Series", "volume": "V1", "percent": 0,
               "eta_seconds": null})
    );
    assert_eq!(services.ocr.running_jobs().len(), 1, "it ran all the while");
    stop.cancel();
    services.ocr.stop().await;
}
