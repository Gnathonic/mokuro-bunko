//! The automatic case merge (0.8 §5.9) through the whole server: a cloud library on
//! the Drive-like `FakeBackend` holds `Kingdom/` and a younger `kingdom/`. The merge
//! moves the loser's volumes into the oldest spelling with the per-volume DB renames
//! (upload owner, OCR rows, volume id), holds the OCR queue for both spellings while
//! it is open, is audited and listed under "Recent merges"; a group it cannot join is
//! a `case-merge-blocked` conflict the admin resolves with "Keep that copy".

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use bunko_core::config::LibraryBackend;
use bunko_core::{Config, Role};
use bunko_db::{TokenKind, UserStatus};
use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_server::app::{ServeOptions, Services, assemble};
use http::Request;
use parking_lot::Mutex;
use serde_json::Value;
use tower::ServiceExt;

const ROOT: &str = "mokuro-reader";

fn tune(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    // Long enough for the test to seed the DB rows before the first merge pass.
    c.quiet = Duration::from_millis(1500);
    c.merge_interval = Duration::from_millis(50);
}

struct Env {
    _dir: tempfile::TempDir,
    services: Services,
    app: Router,
    token: String,
}

async fn env(fake: Arc<FakeBackend>) -> Env {
    env_with(fake, |_| {}).await
}

async fn env_with(fake: Arc<FakeBackend>, configure: impl FnOnce(&mut Config)) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    bunko_server::storage::testing::register_tuned(&base, fake.clone(), Some(tune));
    let mut config = Config::default();
    config.storage.base_path = base;
    config.storage.library.backend = LibraryBackend::GDrive;
    config.catalog.enrich_community = false;
    configure(&mut config);
    let opts = ServeOptions::default();
    let services = Services::new(config, None, &opts).unwrap();
    services
        .db
        .create_user("boss", "pass1234", Role::Admin, UserStatus::Active, "")
        .unwrap();
    let token = services
        .db
        .create_auth_token("boss", TokenKind::Web, "test", None)
        .unwrap()
        .0;
    let app = assemble(&services, &opts);
    Env {
        _dir: dir,
        services,
        app,
        token,
    }
}

impl Env {
    fn library(&self) -> PathBuf {
        self.services.core.layout.library()
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:8080")
            .header("authorization", format!("Bearer {}", self.token));
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(b.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

impl Env {
    /// `GET path` as `user` (an uploader made on first use): status and body.
    async fn get_as(&self, user: &str, path: &str) -> (u16, Vec<u8>) {
        let db = &self.services.db;
        if db.get_user(user).ok().flatten().is_none() {
            db.create_user(user, "pass1234", Role::Uploader, UserStatus::Active, "")
                .unwrap();
        }
        let token = db
            .create_auth_token(user, TokenKind::Web, "test", None)
            .unwrap()
            .0;
        let req = Request::builder()
            .method("GET")
            .uri(path)
            .header("host", "localhost:8080")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }
}

/// The one overlay folder that folds like `name` (the correction folder of a merged
/// series keeps the spelling it had: a disk under `users/` that folds names could not
/// hold a second one beside it), and what it lists.
fn overlay_folder(overlays: &std::path::Path, name: &str) -> Vec<String> {
    let folders: Vec<String> = listed(overlays)
        .into_iter()
        .filter(|n| n.eq_ignore_ascii_case(name))
        .collect();
    assert_eq!(folders.len(), 1, "{folders:?}");
    listed(&overlays.join(&folders[0]))
}

/// The names in a local folder, sorted.
fn listed(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = bunko_store::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|d| d.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_case_merge_carries_the_db_rows_per_volume_and_holds_the_queue() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.cbz"), b"one");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 2.cbz"), b"two");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 2.mokuro"), b"{\"pages\":[]}");
    let e = env(fake.clone()).await;
    let db = e.services.db.clone();
    db.record_volume_upload("kingdom/Vol 2.cbz", "alice")
        .unwrap();
    db.remember_volume_uuid("kingdom/Vol 2.cbz", "uuid-2")
        .unwrap();
    db.record_ocr_sidecar(&bunko_db::OcrSidecar {
        sidecar_path: "kingdom/Vol 2.mokuro".into(),
        volume_key: "kingdom/Vol 2.cbz".into(),
        generation_id: "g-1".into(),
        generation_name: "Primary".into(),
        machine: "local".into(),
        ..Default::default()
    })
    .unwrap();
    // A bridge account's correction of the loser's volume (B3.4).
    let overlays = e.services.core.layout.users().join("alice/edits");
    bunko_store::fs::create_dir_all(overlays.join("kingdom")).unwrap();
    bunko_store::fs::write(overlays.join("kingdom/Vol 2.edit.mokuro"), b"{}").unwrap();
    // While the merge moves things, the scheduler's claim check says "not now" for
    // the volume under either spelling.
    let held: Arc<Mutex<Vec<bool>>> = Arc::default();
    let (h2, library) = (held.clone(), e.library());
    let row = bunko_core::generations::default_generation("g-1");
    fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update {
            for rel in ["kingdom/Vol 2.cbz", "Kingdom/Vol 1.cbz"] {
                h2.lock().push(bunko_server::ocr::owed::still_owed(
                    &library, rel, &row, false,
                ));
            }
        }
    })));
    // Finished as the admin sees it: "done" under Recent merges. The loser folder
    // leaves the provider in the group's last step, before the group closes.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, st) = e.call("GET", "/_admin/api/storage", None).await;
        if st["recent_merges"][0]["state"] == "done" {
            break;
        }
        assert!(
            Instant::now() < until,
            "timed out waiting for the merge: {st}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(fake.node_at(&format!("{ROOT}/kingdom")).is_none());
    fake.set_call_hook(None);
    assert!(!held.lock().is_empty());
    assert!(held.lock().iter().all(|owed| !owed), "{:?}", held.lock());

    let names = |dir: &str| {
        let mut v: Vec<String> = bunko_store::fs::read_dir(e.library().join(dir))
            .unwrap()
            .flatten()
            .map(|d| d.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let kingdom = names("Kingdom");
    for n in ["Vol 1.cbz", "Vol 2.cbz", "Vol 2.mokuro"] {
        assert!(kingdom.contains(&n.to_string()), "{kingdom:?}");
    }
    // The account's correction follows its volume into the winning spelling, the
    // same on every host: while both folders were listed it stayed in the loser's
    // overlay folder (never mixed into the winner's), which, the loser gone, is the
    // winner's. Checked by listing (a lookup by name folds on a case-insensitive
    // disk) and through WebDAV as its account.
    assert_eq!(overlay_folder(&overlays, "kingdom"), ["Vol 2.edit.mokuro"]);
    assert_eq!(
        e.get_as("alice", "/mokuro-reader/Kingdom/Vol%202.edit.mokuro")
            .await,
        (200, b"{}".to_vec())
    );
    // Per volume: the owner, the OCR row and the volume id follow the archive.
    assert_eq!(
        db.get_volume_owner("Kingdom/Vol 2.cbz").unwrap().as_deref(),
        Some("alice")
    );
    // The row itself moved (a lookup by the old spelling folds to the new one).
    assert_eq!(
        db.get_volume_owner_exact("kingdom/Vol 2.cbz").unwrap(),
        None
    );
    let row = db.get_ocr_sidecar("Kingdom/Vol 2.mokuro").unwrap().unwrap();
    assert_eq!(row.volume_key, "Kingdom/Vol 2.cbz");
    assert!(
        db.get_ocr_sidecar("kingdom/Vol 2.mokuro")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        db.remembered_volume_uuid("Kingdom/Vol 2.cbz")
            .unwrap()
            .as_deref(),
        Some("uuid-2")
    );
    // Audited by the time it shows done, and listed in the Storage tab.
    let audits = db.list_audit_events(100, None).unwrap();
    let a = audits
        .iter()
        .find(|a| a.action == "library_case_merged")
        .expect("audited");
    assert_eq!(a.target_path.as_deref(), Some("Kingdom"));
    let (status, st) = e.call("GET", "/_admin/api/storage", None).await;
    assert_eq!(status, 200, "{st}");
    let m = &st["recent_merges"][0];
    assert_eq!(m["winner"], "Kingdom", "{st}");
    assert_eq!(m["losers"][0], "kingdom");
    assert_eq!(m["state"], "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_that_copy_resolves_a_blocked_merge_through_the_admin_api() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.cbz"), b"winner");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 1.cbz"), b"loser!");
    let e = env(fake.clone()).await;
    let mut conflict = Value::Null;
    let until = Instant::now() + Duration::from_secs(30);
    while conflict.is_null() {
        assert!(Instant::now() < until, "no case-merge-blocked conflict");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_, st) = e.call("GET", "/_admin/api/storage", None).await;
        if let Some(c) = st["conflicts"]
            .as_array()
            .and_then(|a| a.iter().find(|c| c["kind"] == "case-merge-blocked"))
        {
            conflict = c.clone();
        }
    }
    assert_eq!(conflict["resolvable"], true, "{conflict}");
    assert_eq!(conflict["this"][0], "kingdom/Vol 1.cbz");
    assert_eq!(conflict["that"][0], "Kingdom/Vol 1.cbz");
    let id = conflict["id"].as_i64().unwrap();
    let (status, body) = e
        .call(
            "POST",
            &format!("/_admin/api/storage/conflicts/{id}/resolve"),
            Some(serde_json::json!({"choice": "sideways"})),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = e
        .call(
            "POST",
            &format!("/_admin/api/storage/conflicts/{id}/resolve"),
            Some(serde_json::json!({"choice": "that"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let f2 = fake.clone();
    eventually("the loser folder goes", || {
        f2.node_at(&format!("{ROOT}/kingdom")).is_none()
    })
    .await;
    let w = fake.node_at(&format!("{ROOT}/Kingdom/Vol 1.cbz")).unwrap();
    assert_eq!(fake.content(&w.pid).unwrap(), b"winner");
    let (_, st) = e.call("GET", "/_admin/api/storage", None).await;
    assert!(
        st["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["kind"] != "case-merge-blocked"),
        "{st}"
    );
}

/// Differing main sidecars beside identical archives: the server's policy keeps the
/// one whose recipe matches the primary row at its engine's current revision (here the
/// winner's, stamped by Bunko), and the loser's stock mokuro file goes to the provider's
/// trash, with no layer written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_main_sidecar_matching_the_primary_recipe_is_kept() {
    let primary = bunko_core::generations::default_generation("g-1");
    let (engine, detector, budget) = primary.output_affecting();
    let revision = bunko_layout::sidecar::engine_revision(&engine);
    let stamped = serde_json::to_vec(&serde_json::json!({
        "version": "0.2.1", "pages": [],
        "ocr_engine": {"id": engine, "revision": revision, "detector": detector, "patch_budget": budget},
    }))
    .unwrap();
    let stock =
        serde_json::to_vec(&serde_json::json!({"version": "0.2.1", "pages": [], "x": 1})).unwrap();
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.cbz"), b"same");
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.mokuro"), &stamped);
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 1.cbz"), b"same");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 1.mokuro"), &stock);
    let loser = fake
        .node_at(&format!("{ROOT}/kingdom/Vol 1.mokuro"))
        .unwrap()
        .pid;
    let _e = env_with(fake.clone(), move |c| {
        c.ocr.upgrade.enabled = true;
        c.ocr.generations = vec![primary];
    })
    .await;
    let f2 = fake.clone();
    eventually("the merge", || {
        f2.node_at(&format!("{ROOT}/kingdom")).is_none()
    })
    .await;
    let bytes = |rel: &str| {
        let n = fake.node_at(&format!("{ROOT}/{rel}")).unwrap();
        fake.content(&n.pid).unwrap()
    };
    assert_eq!(bytes("Kingdom/Vol 1.mokuro"), stamped);
    assert_no_layer_written(&fake);
    assert!(
        fake.trashed_log().contains(&loser),
        "the loser's main is trashed"
    );
    assert!(
        !fake.deleted_log().contains(&loser),
        "never deleted for good"
    );
}

/// No layer of `Vol 1` was written: the only `Vol 1.*.mokuro` upload is none at all.
fn assert_no_layer_written(fake: &FakeBackend) {
    let layers: Vec<String> = fake
        .upload_log()
        .into_iter()
        .filter(|n| n.starts_with("Vol 1.") && n.ends_with(".mokuro") && n != "Vol 1.mokuro")
        .collect();
    assert!(layers.is_empty(), "no layer written: {layers:?}");
}

/// The cloud root's `history/` is its owner's reading history (0.8), not a spelling of
/// a library series: a `History/` series beside it is neither merged with it nor
/// blocked against it, while a real pair beside them merges as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_history_series_is_never_merged_with_the_reading_history() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/History/Vol 1.cbz"), b"series");
    fake.reader_put(&format!("{ROOT}/history/dev-1/2026-10.events"), b"events");
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.cbz"), b"one");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 2.cbz"), b"two");
    let e = env(fake.clone()).await;
    let f2 = fake.clone();
    eventually("the Kingdom merge", || {
        f2.node_at(&format!("{ROOT}/kingdom")).is_none()
    })
    .await;
    // A few more passes, with both history spellings long quiet.
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(fake.node_at(&format!("{ROOT}/History/Vol 1.cbz")).is_some());
    let events = fake
        .node_at(&format!("{ROOT}/history/dev-1/2026-10.events"))
        .expect("the history stays where it is");
    assert_eq!(fake.content(&events.pid).unwrap(), b"events");
    assert!(
        fake.node_at(&format!("{ROOT}/History/dev-1")).is_none()
            && fake.node_at(&format!("{ROOT}/history/Vol 1.cbz")).is_none()
    );
    let (_, st) = e.call("GET", "/_admin/api/storage", None).await;
    let merges = st["recent_merges"].as_array().unwrap();
    assert_eq!(merges.len(), 1, "{st}");
    assert_eq!(merges[0]["winner"], "Kingdom");
    assert!(
        st["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["kind"] != "case-merge-blocked"),
        "{st}"
    );
}

/// Two main sidecars of the primary's own recipe: the engine's current revision wins
/// over the one before it, which goes to the provider's trash with no layer written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lower_revision_main_sidecar_loses_a_case_merge() {
    let primary = bunko_core::generations::default_generation("g-1");
    let (engine, detector, budget) = primary.output_affecting();
    let at = |revision: u32| {
        serde_json::to_vec(&serde_json::json!({
            "version": "0.2.1", "pages": [],
            "ocr_engine": {"id": engine, "revision": revision, "detector": detector, "patch_budget": budget},
        }))
        .unwrap()
    };
    let now = bunko_layout::sidecar::engine_revision(&engine);
    let (current, older) = (at(now), at(now - 1));
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.cbz"), b"same");
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.mokuro"), &older);
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 1.cbz"), b"same");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 1.mokuro"), &current);
    let _e = env_with(fake.clone(), move |c| {
        c.ocr.upgrade.enabled = true;
        c.ocr.generations = vec![primary];
    })
    .await;
    let f2 = fake.clone();
    eventually("the merge", || {
        f2.node_at(&format!("{ROOT}/kingdom")).is_none()
    })
    .await;
    let bytes = |rel: &str| {
        let n = fake.node_at(&format!("{ROOT}/{rel}")).unwrap();
        fake.content(&n.pid).unwrap()
    };
    assert_eq!(bytes("Kingdom/Vol 1.mokuro"), current);
    assert_no_layer_written(&fake);
    assert!(fake.deleted_log().is_empty(), "nothing deleted for good");
}

/// A byte-identical copy of an archive in the younger spelling goes to the trash; the
/// volume lives on in the older one, and so do an account's corrections of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrections_of_a_trashed_identical_copy_move_to_the_kept_one() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.cbz"), b"same");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 1.cbz"), b"same");
    let e = env(fake.clone()).await;
    let overlays = e.services.core.layout.users().join("alice/edits");
    bunko_store::fs::create_dir_all(overlays.join("kingdom")).unwrap();
    bunko_store::fs::write(
        overlays.join("kingdom/Vol 1.edit.mokuro"),
        b"{\"pages\":[]}",
    )
    .unwrap();
    let f2 = fake.clone();
    eventually("the younger spelling goes", || {
        f2.node_at(&format!("{ROOT}/kingdom")).is_none()
    })
    .await;
    assert_eq!(overlay_folder(&overlays, "kingdom"), ["Vol 1.edit.mokuro"]);
    assert_eq!(
        e.get_as("alice", "/mokuro-reader/Kingdom/Vol%201.edit.mokuro")
            .await,
        (200, b"{\"pages\":[]}".to_vec())
    );
}

/// The admin's side of refused writes and reports: a refused upload can be sent again, a
/// report that was read can go, one or all of them, and the list has an end. Only the
/// choice between two copies had a way out; every other report stayed for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_are_dismissed_and_refused_uploads_sent_again_through_the_admin_api() {
    use bunko_store::{Durability, Mode, Origin, WriteIntent};
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Aria/Vol 1.cbz"), b"no archive");
    fake.refuse_uploads(".webp", Some(bunko_remote::BErr::Fatal("no".into())));
    let env = env_with(fake.clone(), |_| {}).await;
    let store = env
        .services
        .storage
        .as_ref()
        .unwrap()
        .fake_store()
        .unwrap()
        .clone();
    let until = Instant::now() + Duration::from_secs(20);
    while bunko_store::fs::read_dir(env.library().join("Aria")).is_err() {
        assert!(Instant::now() < until, "the library is listed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // More refusals than one page lists.
    let dir = env.library().join("Aria");
    let covers = 103;
    let put = dir.clone();
    bunko_core::mem::spawn_blocking(move || {
        let cover = tempfile::tempdir().unwrap();
        let cover = cover.path().join("cover");
        for i in 0..covers {
            // Not in the library: the file a publish moves in.
            #[allow(clippy::disallowed_methods)]
            std::fs::write(&cover, b"cover").unwrap();
            let intent = WriteIntent::new(Mode::CreateNew, Origin::Thumbs, Durability::Deferred);
            bunko_store::fs::publish(&cover, put.join(format!("c{i}.webp")), &intent).unwrap();
        }
    })
    .await
    .unwrap();
    eventually("every refusal on record", || {
        store.conflicts().len() == covers
    })
    .await;

    let (_, st) = env.call("GET", "/_admin/api/storage", None).await;
    let listed = st["conflicts"].as_array().unwrap();
    assert_eq!(
        (listed.len(), st["conflicts_total"].as_u64()),
        (100, Some(103))
    );
    let first = &listed[0];
    assert_eq!(first["retryable"], true, "{first}");
    assert_eq!(first["dismissable"], true, "{first}");
    assert_eq!(first["resolvable"], false, "{first}");
    let act = |id: &Value, what: &str| format!("/_admin/api/storage/conflicts/{id}/{what}");
    let empty = || Some(serde_json::json!({}));

    // Sent again: it lands, and its report goes.
    fake.refuse_uploads(".webp", None);
    let (code, body) = env.call("POST", &act(&first["id"], "retry"), empty()).await;
    assert_eq!(code, 200, "{body}");
    eventually("it lands", || {
        fake.node_at(&format!("{ROOT}/{}", first["path"].as_str().unwrap()))
            .is_some()
            && store.conflicts().len() == covers - 1
    })
    .await;
    // One read, and a second time there is nothing.
    let second = &listed[1];
    for code in [200, 409] {
        let (got, body) = env
            .call("POST", &act(&second["id"], "dismiss"), empty())
            .await;
        assert_eq!(got, code, "{body}");
    }
    assert_eq!(store.conflicts().len(), covers - 2);
    let (code, body) = env
        .call("POST", "/_admin/api/storage/conflicts/all/dismiss", empty())
        .await;
    assert_eq!(
        (code, body["dismissed"].as_u64()),
        (200, Some(101)),
        "{body}"
    );
    let (_, st) = env.call("GET", "/_admin/api/storage", None).await;
    assert_eq!(st["conflicts"], serde_json::json!([]));
    assert_eq!(st["conflicts_total"], 0);
    let refused = store.outbox().into_iter().filter(|o| o.state == "FAILED");
    assert_eq!(refused.count(), 0);
    let (code, _) = env
        .call("POST", "/_admin/api/storage/conflicts/x/dismiss", empty())
        .await;
    assert_eq!(code, 400);
}
