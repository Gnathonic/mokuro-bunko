//! Series folder owners (0.8), through the whole server: the account whose MKCOL
//! creates a series folder owns it, and the record follows the folder.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

use axum::Router;
use axum::body::Body;
use bunko_core::{Config, Role};
use bunko_db::UserStatus;
use bunko_server::app::{ServeOptions, Services, assemble};
use http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

struct Env {
    _dir: tempfile::TempDir,
    storage: PathBuf,
    services: Services,
    app: Router,
}

struct Resp {
    status: u16,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.text()))
    }
}

/// A request path as a client sends it: spaces and every non-ASCII byte
/// percent-encoded (a `%` already there is kept).
fn enc(path: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b' ');
    percent_encoding::utf8_percent_encode(path, SET).to_string()
}

/// The names `dir` lists.
fn names(dir: &std::path::Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    out.sort();
    out
}

fn basic(user: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:pass1234"))
    )
}

/// A zip with `pages` stored pages: a `.cbz` PUT is checked whole.
fn cbz(pages: usize) -> Vec<u8> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..pages {
            zw.start_file(format!("{i:03}.jpg"), opts).unwrap();
            zw.write_all(format!("page {i}").as_bytes()).unwrap();
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(storage.join("library")).unwrap();
        let mut config = Config::default();
        config.storage.base_path = storage.clone();
        config.ocr.autobench = false;
        config.ocr.local_processing = false;
        let opts = ServeOptions::default();
        let services = Services::new(config, None, &opts).unwrap();
        // As `serve` does: without the scheduler every archive PUT waits out a 1 s deadline.
        services.ocr.start(services.stop.child_token());
        for (name, role) in [
            ("alice", Role::Uploader),
            ("bob", Role::Uploader),
            ("editor", Role::Editor),
            ("reader", Role::Registered),
        ] {
            services
                .db
                .create_user(name, "pass1234", role, UserStatus::Active, "")
                .unwrap();
        }
        let app = assemble(&services, &opts);
        Env {
            _dir: dir,
            storage,
            services,
            app,
        }
    }

    fn lib(&self, rel: &str) -> PathBuf {
        self.storage.join("library").join(rel)
    }

    fn owner(&self, folder: &str) -> Option<String> {
        self.services.db.series_folder_owner(folder).unwrap()
    }

    async fn send(
        &self,
        user: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Resp {
        let uri = enc(path);
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost:8080")
            .header("content-length", body.len().to_string());
        // No account: an anonymous request.
        if !user.is_empty() {
            b = b.header("authorization", basic(user));
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let resp = self
            .app
            .clone()
            .oneshot(b.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        Resp { status, body }
    }

    async fn mkcol(&self, user: &str, path: &str) -> Resp {
        self.send(user, "MKCOL", path, &[], Vec::new()).await
    }

    async fn put(&self, user: &str, path: &str, body: Vec<u8>) -> Resp {
        self.send(user, "PUT", path, &[], body).await
    }

    async fn delete(&self, user: &str, path: &str) -> Resp {
        self.send(user, "DELETE", path, &[], Vec::new()).await
    }

    async fn mv(&self, user: &str, from: &str, to: &str) -> Resp {
        let dest = format!("http://localhost:8080{}", enc(to));
        self.send(
            user,
            "MOVE",
            from,
            &[("destination", dest.as_str())],
            Vec::new(),
        )
        .await
    }
}

#[tokio::test]
async fn the_creator_of_a_series_folder_owns_it_and_the_record_follows_it() {
    let env = Env::new();
    let r = env.mkcol("alice", "/mokuro-reader/Alice Series").await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(env.owner("alice series").as_deref(), Some("alice"));
    let r = env
        .put("alice", "/mokuro-reader/Alice Series/Vol 1.cbz", cbz(2))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    // An editor's folder is the editor's; a subfolder is no series folder.
    let r = env.mkcol("editor", "/mokuro-reader/Edited").await;
    assert_eq!(r.status, 201);
    assert_eq!(env.owner("Edited").as_deref(), Some("editor"));
    let r = env
        .mkcol("alice", "/mokuro-reader/Alice Series/Extras")
        .await;
    assert_eq!(r.status, 201);
    assert_eq!(env.owner("Extras"), None);
    // A folder that was already there (made outside the server) is nobody's.
    std::fs::create_dir_all(env.lib("Outside")).unwrap();
    let r = env.mkcol("bob", "/mokuro-reader/Outside").await;
    assert_eq!(r.status, 405);
    assert_eq!(env.owner("Outside"), None);

    // An editor's rename carries the record; a case-only one keeps it, respelled.
    let r = env
        .mv(
            "editor",
            "/mokuro-reader/Alice Series",
            "/mokuro-reader/Renamed",
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(env.owner("Alice Series"), None);
    assert_eq!(env.owner("Renamed").as_deref(), Some("alice"));
    let r = env
        .mv("editor", "/mokuro-reader/Renamed", "/mokuro-reader/RENAMED")
        .await;
    assert!(matches!(r.status, 201 | 204), "{}: {}", r.status, r.text());
    let rows = env.services.db.list_series_folder_owners().unwrap();
    let renamed = rows.iter().find(|r| r.series_key == "renamed").unwrap();
    assert_eq!(
        (renamed.folder_name.as_str(), renamed.owner.as_str()),
        ("RENAMED", "alice")
    );
    // Deleted: forgotten, so the next creator owns it.
    let r = env.delete("editor", "/mokuro-reader/RENAMED").await;
    assert_eq!(r.status, 204);
    assert_eq!(env.owner("Renamed"), None);
    let r = env.mkcol("bob", "/mokuro-reader/Renamed").await;
    assert_eq!(r.status, 201);
    assert_eq!(env.owner("renamed").as_deref(), Some("bob"));
}

#[tokio::test]
async fn nobody_else_adds_to_an_owned_series() {
    let env = Env::new();
    assert_eq!(env.mkcol("alice", "/mokuro-reader/Alice").await.status, 201);
    let r = env
        .put("alice", "/mokuro-reader/Alice/Vol 1.cbz", cbz(2))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env
        .put("bob", "/mokuro-reader/Alice/Vol 9.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert_eq!(
        r.json(),
        serde_json::json!({
            "ok": false,
            "reason": "forbidden",
            "detail": "This series belongs to another account.",
            "retry": false
        })
    );
    assert!(!env.lib("Alice/Vol 9.cbz").exists());
    // By any spelling of the path or the series.
    for path in [
        "/mokuro-reader//Alice/Vol 9.cbz",
        "/mokuro-reader/./Alice/Vol 9.cbz",
        "/mokuro-reader/Alice/Vol 1.webp",
    ] {
        let r = env.put("bob", path, b"x".to_vec()).await;
        assert_eq!(r.status, 403, "{path}: {}", r.text());
    }
    for path in ["/mokuro-reader/Alice/Extras", "/mokuro-reader/ALICE"] {
        let r = env.mkcol("bob", path).await;
        assert_eq!(r.status, 403, "{path}: {}", r.text());
        assert!(
            r.text().contains("belongs to another account"),
            "{}",
            r.text()
        );
    }
    // Bob's own correction of her volume is his.
    let r = env
        .put(
            "bob",
            "/mokuro-reader/Alice/Vol 1.edit.mokuro",
            br#"{"pages":[]}"#.to_vec(),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(
        env.storage
            .join("users/bob/edits/Alice/Vol 1.edit.mokuro")
            .exists()
    );
    // An editor adds there; the owner deletes what the editor added, then the folder.
    let r = env
        .put("editor", "/mokuro-reader/Alice/Vol 2.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env.delete("bob", "/mokuro-reader/Alice/Vol 2.cbz").await;
    assert_eq!(r.status, 403);
    let r = env.delete("alice", "/mokuro-reader/Alice/Vol 2.cbz").await;
    assert_eq!(r.status, 204, "{}", r.text());
    let r = env.delete("bob", "/mokuro-reader/Alice").await;
    assert_eq!(r.status, 403);
    let r = env.delete("alice", "/mokuro-reader/Alice").await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(!env.lib("Alice").exists());
    assert_eq!(env.owner("Alice"), None);
}

/// `/login/api/me` lists the volumes an uploader may publish the curated layer of in a
/// shared series (D1), and auth agrees: its publish lands on each one listed, and is
/// refused on every other volume there.
#[tokio::test]
async fn me_lists_the_shared_volumes_whose_curated_layer_it_may_publish() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    for (user, name) in [
        ("alice", "Vol 1.cbz"),
        ("bob", "Vol 2.cbz"),
        ("alice", "Vol 2.5.cbz"),
    ] {
        let r = env
            .put(user, &format!("/mokuro-reader/Shared/{name}"), cbz(1))
            .await;
        assert_eq!(r.status, 201, "{name}: {}", r.text());
    }
    // Her own series is `ownedSeries`, not a volume list.
    assert_eq!(env.mkcol("alice", "/mokuro-reader/Alice").await.status, 201);
    let r = env
        .put("alice", "/mokuro-reader/Alice/Vol 1.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());

    let r = env
        .send("alice", "GET", "/login/api/me", &[], Vec::new())
        .await;
    let p = &r.json()["permissions"];
    assert_eq!(
        p["curated"],
        serde_json::json!({"scope": "owned", "volumes": [
            {"series": "Shared", "volume": "Vol 1"},
            {"series": "Shared", "volume": "Vol 2.5"},
        ]})
    );
    assert_eq!(
        p["metadata"],
        serde_json::json!({"scope": "owned", "ownedSeries": ["Alice"]})
    );
    for (volume, status) in [("Vol 1", 201), ("Vol 2.5", 201), ("Vol 2", 403)] {
        let r = env
            .put(
                "alice",
                &format!("/mokuro-reader/Shared/{volume}.curated.mokuro"),
                br#"{"pages":[]}"#.to_vec(),
            )
            .await;
        assert_eq!(r.status, status, "{volume}: {}", r.text());
    }
}

/// The finding (authz-dotted-primary), in a shared folder and both upload orders: a
/// nested archive is the outer volume's, whichever came first.
#[tokio::test]
async fn a_nested_archive_is_the_outer_volumes_in_either_order() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("S")).unwrap();
    let r = env.put("alice", "/mokuro-reader/S/V.cbz", cbz(2)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    for name in [
        "V.curated.cbz",
        "V.EDIT.cbz",
        "V.Curated.cbz",
        "V.curated-2.cbz",
    ] {
        let r = env
            .put("bob", &format!("/mokuro-reader/S/{name}"), cbz(1))
            .await;
        assert_eq!(r.status, 403, "{name}: {}", r.text());
        assert_eq!(
            r.json()["detail"],
            "This file belongs to a volume this account did not upload."
        );
    }
    // A folder named like one is refused as well (and would claim nothing).
    let r = env.mkcol("bob", "/mokuro-reader/S/V.edit.cbz").await;
    assert_eq!(r.status, 403, "{}", r.text());

    // The other order: bob's nested archive was there first.
    std::fs::create_dir_all(env.lib("T")).unwrap();
    let r = env
        .put("bob", "/mokuro-reader/T/V.curated.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env
        .put(
            "bob",
            "/mokuro-reader/T/V.curated.mokuro",
            br#"{"pages":[]}"#.to_vec(),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env.put("alice", "/mokuro-reader/T/V.cbz", cbz(2)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    for path in [
        "/mokuro-reader/T/V.curated.cbz",
        "/mokuro-reader/T/V.curated.mokuro",
    ] {
        let r = env.put("bob", path, b"{}".to_vec()).await;
        assert_eq!(r.status, 403, "{path}: {}", r.text());
        let r = env.delete("bob", path).await;
        assert_eq!(r.status, 403, "{path}: {}", r.text());
    }
    // V's uploader may remove the squatter, and V's curated layer stays (C11).
    let r = env.delete("alice", "/mokuro-reader/T/V.curated.cbz").await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(!env.lib("T/V.curated.cbz").exists());
    assert!(env.lib("T/V.curated.mokuro").exists());
}

/// Owner decision, 2026-11-01: neither id is reserved, so a client's
/// `<Vol>.pre-upgrade.mokuro` or `<Vol>.previous-ocr.mokuro` is a hand-made layer, added
/// by whoever may add files to that volume and refused only for the usual ownership and
/// permission reasons.
#[tokio::test]
async fn pre_upgrade_and_previous_ocr_layers_are_hand_made() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("S")).unwrap();
    let r = env.put("alice", "/mokuro-reader/S/V.cbz", cbz(2)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let body = || br#"{"version":"0.2.1","pages":[{"blocks":[]},{"blocks":[]}]}"#.to_vec();
    // What any other hand-made layer of V gets, account by account.
    let mut hand_made = std::collections::HashMap::new();
    for user in ["bob", "reader"] {
        let r = env
            .put(user, "/mokuro-reader/S/V.mine.mokuro", body())
            .await;
        assert_eq!(r.status, 403, "{user}: {}", r.text());
        hand_made.insert(user, r.json()["detail"].clone());
    }
    for (user, name, status) in [
        ("alice", "V.pre-upgrade.mokuro", 201),
        ("alice", "V.previous-ocr.mokuro", 201),
        ("alice", "V.pre-upgrade.mokuro", 204),
        ("editor", "V.previous-ocr-2.mokuro", 201),
        ("bob", "V.pre-upgrade-2.mokuro", 403),
        ("bob", "V.previous-ocr-3.mokuro", 403),
        ("reader", "V.pre-upgrade-3.mokuro", 403),
    ] {
        let r = env
            .put(user, &format!("/mokuro-reader/S/{name}"), body())
            .await;
        assert_eq!(r.status, status, "{user} {name}: {}", r.text());
        if status == 403 {
            assert_eq!(r.json()["detail"], hand_made[user], "{user} {name}");
        }
    }
    // Overwriting one is refused like overwriting any other hand-made layer of V.
    let r = env
        .put("alice", "/mokuro-reader/S/V.other.mokuro", body())
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let other = env
        .put("bob", "/mokuro-reader/S/V.other.mokuro", body())
        .await;
    let r = env
        .put("bob", "/mokuro-reader/S/V.previous-ocr.mokuro", body())
        .await;
    assert_eq!((r.status, r.json()), (other.status, other.json()));
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(env.lib("S/V.pre-upgrade.mokuro").exists());
    assert!(env.lib("S/V.previous-ocr-2.mokuro").exists());
    assert!(!env.lib("S/V.pre-upgrade-2.mokuro").exists());
    assert!(!env.lib("S/V.pre-upgrade-3.mokuro").exists());
}

/// An archive that lands while another account's nested archive is still streaming
/// governs it by the time it would be published: the upload is refused and nothing of
/// it stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_that_lands_mid_upload_refuses_it() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("S")).unwrap();
    let body = cbz(2);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(4);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let req = Request::builder()
        .method("PUT")
        .uri("/mokuro-reader/S/V.curated.cbz")
        .header("host", "localhost:8080")
        .header("authorization", basic("bob"))
        .header("content-length", body.len().to_string())
        .body(Body::from_stream(stream))
        .unwrap();
    let app = env.app.clone();
    let slow = tokio::spawn(async move {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, body)
    });
    let (head, tail) = body.split_at(body.len() / 2);
    tx.send(Ok(axum::body::Bytes::copy_from_slice(head)))
        .await
        .unwrap();
    // Admitted and staging: the folder lists its staging file.
    let staging = || {
        std::fs::read_dir(env.lib("S"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".upload-"))
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !staging() {
        assert!(
            std::time::Instant::now() < until,
            "the upload never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let r = env.put("alice", "/mokuro-reader/S/V.cbz", cbz(2)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    tx.send(Ok(axum::body::Bytes::copy_from_slice(tail)))
        .await
        .unwrap();
    drop(tx);
    let (status, verdict) = slow.await.unwrap();
    assert_eq!(status, 403, "{}", String::from_utf8_lossy(&verdict));
    let names: Vec<String> = std::fs::read_dir(env.lib("S"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["V.cbz"]);
    assert_eq!(
        env.services.db.get_volume_owner("S/V.curated.cbz").unwrap(),
        None
    );
}

/// series.json update requests: the series' recorded owner, not its sole uploader.
#[tokio::test]
async fn the_series_owner_requests_metadata_updates() {
    let env = Env::new();
    assert_eq!(env.mkcol("alice", "/mokuro-reader/Owned").await.status, 201);
    std::fs::create_dir_all(env.lib("Sole")).unwrap();
    for series in ["Owned", "Sole"] {
        let r = env
            .put(
                "alice",
                &format!("/mokuro-reader/{series}/Vol 1.cbz"),
                cbz(1),
            )
            .await;
        assert_eq!(r.status, 201, "{}", r.text());
    }
    let update = br#"{"version":2,"series_title":"x","updated_at":"2026-10-31T00:00:00.000Z","external_ids":{},"titles":{},"synonyms":[]}"#;
    let r = env
        .put("alice", "/mokuro-reader/Sole/series.json", update.to_vec())
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
    let r = env
        .put("bob", "/mokuro-reader/Owned/series.json", update.to_vec())
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
    let r = env
        .put("alice", "/mokuro-reader/Owned/series.json", update.to_vec())
        .await;
    assert_ne!(r.status, 403, "{}", r.text());
}

/// Until the existing folders have their owners, an uploader's additions wait (C5): a
/// folder about to be someone's never becomes mixed meanwhile.
#[tokio::test]
async fn additions_wait_until_the_existing_series_have_owners() {
    let env = Env::new();
    // A library from before 0.8: alice uploaded Solo's only volume.
    std::fs::create_dir_all(env.lib("Solo")).unwrap();
    std::fs::write(env.lib("Solo/Vol 1.cbz"), cbz(1)).unwrap();
    let db = &env.services.db;
    db.record_volume_upload("Solo/Vol 1.cbz", "alice").unwrap();
    db.with_writer_connection(|c| c.execute("DELETE FROM series_folder_adoption", []))
        .unwrap();
    let r = env
        .put("bob", "/mokuro-reader/Solo/Vol 2.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    let r = env.mkcol("bob", "/mokuro-reader/Other").await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert!(!env.lib("Solo/Vol 2.cbz").exists());
    // Its own volume is still the uploader's to replace.
    let r = env
        .put("alice", "/mokuro-reader/Solo/Vol 1.cbz", cbz(2))
        .await;
    assert_eq!(r.status, 204, "{}", r.text());
    bunko_server::library::adopt_series_folder_owners(db, &env.lib("")).unwrap();
    assert_eq!(env.owner("Solo").as_deref(), Some("alice"));
    let r = env
        .put("bob", "/mokuro-reader/Solo/Vol 2.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
}

/// What review found past the finding: a later, shorter archive takes nobody's volume
/// (OWN-1); not even a volume's own uploader makes an archive that hides one of its
/// reserved layers (OWN-2); a nested id folds like a stem, NFC first (F1).
#[tokio::test]
async fn no_archive_name_takes_another_volume_or_hides_a_layer() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("S")).unwrap();
    let r = env
        .put("alice", "/mokuro-reader/S/Berserk.v01.cbz", cbz(2))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env.put("bob", "/mokuro-reader/S/Berserk.cbz", cbz(1)).await;
    assert_eq!(r.status, 201, "a new volume: {}", r.text());
    let r = env.delete("bob", "/mokuro-reader/S/Berserk.v01.cbz").await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(env.lib("S/Berserk.v01.cbz").exists());
    for path in [
        "/mokuro-reader/S/Berserk.v01.mokuro",
        "/mokuro-reader/S/Berserk.v01.curated.mokuro",
    ] {
        let r = env.put("bob", path, br#"{"pages":[]}"#.to_vec()).await;
        assert_eq!(r.status, 403, "{path}: {}", r.text());
    }

    // A Kelvin sign is a `k`: `V.<KELVIN>anji.cbz` is V's, not a volume of its own.
    let r = env.put("alice", "/mokuro-reader/S/V.cbz", cbz(2)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env
        .put("bob", "/mokuro-reader/S/V.%E2%84%AAanji.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 403, "{}", r.text());

    // Alice may not hide a correction of her own volume, and bob's stays his.
    let r = env
        .put("alice", "/mokuro-reader/S/V.edit.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert_eq!(
        r.json()["detail"],
        "This name is kept for a layer of the volume beside it."
    );
    assert!(!env.lib("S/V.edit.cbz").exists());
    let r = env
        .put(
            "bob",
            "/mokuro-reader/S/V.edit.mokuro",
            br#"{"pages":[]}"#.to_vec(),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(env.storage.join("users/bob/edits/S/V.edit.mokuro").exists());
}

/// S1's merge rule for an editor's MOVE onto another spelling of a series (OWN-5): it
/// keeps its owner when what joined it was the owner's (or nobody's volumes), and
/// loses it when another account's volume joined. (A case-only spelling is the same
/// folder to WebDAV, an overwrite; whitespace is not.)
#[tokio::test]
async fn a_folder_joining_a_series_keeps_its_owner_only_when_it_agrees() {
    let env = Env::new();
    assert_eq!(
        env.mkcol("alice", "/mokuro-reader/Two Words").await.status,
        201
    );
    std::fs::create_dir_all(env.lib("Empty")).unwrap();
    let r = env
        .mv(
            "editor",
            "/mokuro-reader/Empty",
            "/mokuro-reader/Two  Words",
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(env.lib("Two Words").is_dir() && env.lib("Two  Words").is_dir());
    assert_eq!(env.owner("Two Words").as_deref(), Some("alice"));

    std::fs::create_dir_all(env.lib("Bobs")).unwrap();
    let r = env
        .put("bob", "/mokuro-reader/Bobs/Vol 1.cbz", cbz(1))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = env
        .mv(
            "editor",
            "/mokuro-reader/Bobs",
            "/mokuro-reader/Two   Words",
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(env.owner("Two Words"), None);
}

/// Two folders whose names the series key joins but the filename fold does not (their
/// spaces differ too), each recorded for its own account under an older key: once their
/// records share the current key, neither account controls the other's volumes, and each
/// still adds to its folder and controls its own.
#[tokio::test]
async fn two_accounts_folders_that_become_one_series_stay_each_ones_own() {
    let env = Env::new();
    let (hers, his) = ("Wei\u{df} Kreuz", "WEISS  KREUZ");
    let vol = |folder: &str, n: u8| format!("/mokuro-reader/{folder}/Vol {n}.cbz");
    for (user, folder) in [("alice", hers), ("bob", his)] {
        std::fs::create_dir_all(env.lib(folder)).unwrap();
        let r = env.put(user, &vol(folder, 1), cbz(1)).await;
        assert_eq!(r.status, 201, "{folder}: {}", r.text());
    }
    env.services
        .db
        .with_writer_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO series_folder_owners VALUES \
                 ('wei\u{df} kreuz', 'Wei\u{df} Kreuz', 'alice', '2026-01-01 00:00:00'), \
                 ('weiss kreuz', 'WEISS  KREUZ', 'bob', '2026-01-02 00:00:00')",
            )
        })
        .unwrap();
    // As the next start does.
    let database = env.services.core.config.read().storage.layout().database();
    drop(bunko_db::Database::open(&database).unwrap());
    assert_eq!(env.owner(hers), None);
    for (user, own, others) in [("alice", hers, his), ("bob", his, hers)] {
        let r = env.delete(user, &vol(others, 1)).await;
        assert_eq!(r.status, 403, "{user}: {}", r.text());
        let r = env.put(user, &vol(own, 2), cbz(1)).await;
        assert_eq!(r.status, 201, "{user}: {}", r.text());
        let r = env.delete(user, &vol(own, 2)).await;
        assert_eq!(r.status, 204, "{user}: {}", r.text());
    }
}

/// A series folder's owner is found by the folder a request reaches, however it spells
/// it: `STRASSE/` reaches `Straße/` on every host, though their series keys
/// (`fold_series_title_key`) differ. (The request path takes the listed spelling before
/// auth reads it: `bunko_dav::PathCase::rewrite_request`.)
#[tokio::test]
async fn an_owned_series_is_closed_in_every_spelling_the_fold_joins() {
    let env = Env::new();
    assert_eq!(
        env.mkcol("alice", "/mokuro-reader/Stra\u{df}e")
            .await
            .status,
        201
    );
    for path in [
        "/mokuro-reader/STRASSE/Vol 9.cbz",
        "/mokuro-reader/Stra\u{17F}\u{17F}e/Vol 9.cbz",
        "/mokuro-reader/Stra\u{df}e\u{200B}/Vol 9.cbz",
    ] {
        let r = env.put("bob", path, cbz(1)).await;
        assert_eq!(r.status, 403, "{path:?}: {}", r.text());
        assert_eq!(
            r.json()["detail"],
            "This series belongs to another account."
        );
    }
    let r = env.mkcol("bob", "/mokuro-reader/STRASSE/Extras").await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(names(&env.lib("Stra\u{df}e")).is_empty());
}

/// `series.json` and `catalog.json` are recognised in every spelling the filename fold
/// joins (`ſeries.json`, `series\u{200B}.json`, `catalog\u{200B}.json`): every host makes
/// them one file with the compiled one. An account without the metadata right gets no
/// raw file of such a name; an update goes to the compiler as one to `series.json`.
#[tokio::test]
async fn compiled_files_are_recognised_in_every_spelling_the_fold_joins() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("T")).unwrap();
    let r = env.put("alice", "/mokuro-reader/T/Vol 1.cbz", cbz(1)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let update = br#"{"version":2,"series_title":"x","updated_at":"2026-10-31T00:00:00.000Z","external_ids":{},"titles":{},"synonyms":[]}"#;
    for path in [
        "/mokuro-reader/T/\u{17F}eries.json",
        "/mokuro-reader/T/series\u{200B}.json",
        "/mokuro-reader/T/SERIES\u{AD}.JSON",
    ] {
        let r = env.put("bob", path, update.to_vec()).await;
        assert_eq!(r.status, 403, "{path:?}: {}", r.text());
        assert!(
            r.text().contains("cannot submit metadata updates"),
            "{path:?}: {}",
            r.text()
        );
        // An editor's is an update request to the compiler, never a raw write.
        let r = env.put("editor", path, update.to_vec()).await;
        assert!(
            matches!(r.status, 204 | 400),
            "{path:?}: {} {}",
            r.status,
            r.text()
        );
    }
    for path in [
        "/mokuro-reader/catalog\u{200B}.json",
        "/mokuro-reader/CATALOG\u{FE0F}.json",
    ] {
        let r = env.put("bob", path, b"{}".to_vec()).await;
        assert_eq!(r.status, 403, "{path:?}: {}", r.text());
        assert!(r.text().contains("compiled by the server"), "{}", r.text());
    }
    let t = names(&env.lib("T"));
    assert!(
        t.iter().all(|n| n == "Vol 1.cbz" || n == "series.json"),
        "{t:?}"
    );
    let root = names(&env.lib(""));
    assert!(
        root.iter().all(|n| n == "T" || n == "catalog.json"),
        "{root:?}"
    );
}

/// The OCR queue file and the cloud lease marker are recognised in every spelling the
/// filename fold joins (`.MOKURO-QUEUE.JSON`, `.mokuro-queue.jſon`, a zero width space
/// in it): every host makes them one name with Bunko's file. No account, an editor
/// included, makes a file of such a name on a local library (the queue file answers
/// 405, the marker 403, as a cloud store does), and a GET of any spelling serves the
/// generated queue document, never a file a client or a hand made.
#[tokio::test]
async fn control_files_are_recognised_in_every_spelling_the_fold_joins() {
    let env = Env::new();
    let fake = br#"{"version":1,"fake":"bob"}"#.to_vec();
    let r = env.put("bob", "/mokuro-reader/x.json", fake.clone()).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let queue = [
        ".mokuro-queue.json",
        ".MOKURO-QUEUE.JSON",
        ".mokuro-queue.j\u{17F}on",
        ".mokuro\u{200B}-queue.json",
    ];
    let marker = [
        ".mokuro-bunko.json",
        ".MOKURO-BUNKO.JSON",
        ".mokuro-bunko\u{200B}.json",
    ];
    for (names, status) in [(&queue[..], 405), (&marker[..], 403)] {
        for name in names {
            let path = format!("/mokuro-reader/{name}");
            for user in ["bob", "editor"] {
                let r = env.put(user, &path, fake.clone()).await;
                assert_eq!(r.status, status, "{user} PUT {name:?}: {}", r.text());
                let r = env.mkcol(user, &path).await;
                assert_eq!(r.status, status, "{user} MKCOL {name:?}: {}", r.text());
                let r = env.mv(user, "/mokuro-reader/x.json", &path).await;
                assert_eq!(r.status, status, "{user} MOVE onto {name:?}: {}", r.text());
            }
        }
    }
    assert_eq!(names(&env.lib("")), ["x.json"]);
    // One made by hand (or by an earlier beta) is never served for the queue file.
    std::fs::write(env.lib(".MOKURO-QUEUE.JSON"), &fake).unwrap();
    for name in queue {
        let r = env
            .send(
                "reader",
                "GET",
                &format!("/mokuro-reader/{name}"),
                &[],
                Vec::new(),
            )
            .await;
        assert_eq!(r.status, 200, "GET {name:?}: {}", r.text());
        let doc = r.json();
        assert_eq!(doc["version"], 1, "{name:?}");
        assert!(doc.get("fake").is_none(), "GET {name:?}: {doc}");
        assert!(doc.get("volumes").is_some(), "GET {name:?}: {doc}");
    }
}

/// A library's marker file is Bunko's own: a request that reads it, in any folder and any
/// spelling the filename fold joins, a COPY or MOVE from it and an OPTIONS get what a
/// file that is not there gets, for every account, and no listing shows it. A write of it
/// is refused, and the stored file stays as it is.
#[tokio::test]
async fn the_marker_file_answers_like_a_file_that_is_not_there() {
    let marker = br#"{"kind":"mokuro-bunko","version":1}"#;
    let spellings = [
        ".mokuro-bunko.json",
        ".MOKURO-BUNKO.JSON",
        ".Mokuro-Bunko.j\u{17F}on",
        ".mokuro-bunko\u{200B}.json",
        "%2Emokuro%2Dbunko.json",
        "./.mokuro-bunko.json",
    ];
    let copy = ".mokuro-bunko.sync-conflict-20260101-101010-ABCDEFG.json";
    // The folder it is in, the names on disk (one file where the disk folds case) and
    // the names asked for.
    let cases: [(&str, &[&str], &[&str]); 5] = [
        ("", &[".mokuro-bunko.json"], &spellings),
        ("", &[".MOKURO-BUNKO.JSON"], &spellings),
        (
            "",
            &[".mokuro-bunko.json", ".Mokuro-Bunko.json"],
            &spellings,
        ),
        ("Old/mokuro-reader/", &[".mokuro-bunko.json"], &spellings),
        ("", &[copy], &[copy]),
    ];
    for (folder, stored, asked) in cases {
        let env = Env::new();
        std::fs::create_dir_all(env.lib("S")).unwrap();
        std::fs::write(env.lib("S/V.cbz"), cbz(1)).unwrap();
        std::fs::create_dir_all(env.lib(folder)).unwrap();
        std::fs::write(env.lib(&format!("{folder}other.json")), b"{}").unwrap();
        for name in stored {
            std::fs::write(env.lib(&format!("{folder}{name}")), marker).unwrap();
        }
        let there = names(&env.lib(folder));
        let onto = [(
            "destination",
            "http://localhost:8080/mokuro-reader/new.json",
        )];
        let requests: [(&str, &[(&str, &str)]); 9] = [
            ("GET", &[]),
            ("GET", &[("range", "bytes=0-3")]),
            ("HEAD", &[]),
            ("PROPFIND", &[("depth", "0")]),
            ("PROPFIND", &[("depth", "1")]),
            ("PROPFIND", &[]),
            ("OPTIONS", &[]),
            ("COPY", &onto),
            ("MOVE", &onto),
        ];
        for user in ["", "reader", "bob", "editor"] {
            for name in asked {
                for (method, headers) in requests {
                    let ask = |name: String| {
                        let env = &env;
                        async move {
                            let path = format!("/mokuro-reader/{folder}{name}");
                            env.send(user, method, &path, headers, Vec::new()).await
                        }
                    };
                    let got = ask(name.to_string()).await;
                    // The same request for a name nothing has.
                    let none = ask(name.replace("unko", "unk0").replace("UNKO", "UNK0")).await;
                    let what = format!("{user:?} {method} {folder}{name:?} ({stored:?} stored)");
                    assert_eq!(got.status, none.status, "{what}: {}", got.text());
                    assert_eq!(
                        got.text(),
                        none.text().replace("unk0", "unko").replace("UNK0", "UNKO"),
                        "{what}"
                    );
                    if matches!(method, "GET" | "HEAD" | "PROPFIND") {
                        assert_eq!(got.status, 404, "{what}");
                    }
                }
            }
            for path in ["/", "/mokuro-reader", &format!("/mokuro-reader/{folder}")] {
                for depth in ["0", "1", "infinity"] {
                    let r = env
                        .send(user, "PROPFIND", path, &[("depth", depth)], Vec::new())
                        .await;
                    assert_eq!(r.status, 207, "{user:?} {path} {depth}: {}", r.text());
                    let listing = r.text().to_lowercase();
                    assert!(
                        !listing.contains(".mokuro-bunko"),
                        "{user:?} {path} {listing}"
                    );
                    if depth == "infinity" {
                        assert!(listing.contains("other.json"), "{listing}");
                    }
                }
            }
        }
        for method in ["PUT", "DELETE", "MKCOL", "PROPPATCH", "LOCK"] {
            for user in ["bob", "editor"] {
                let path = format!("/mokuro-reader/{folder}{}", asked[0]);
                let r = env.send(user, method, &path, &[], Vec::new()).await;
                assert_eq!(r.status, 403, "{user} {method} {path}: {}", r.text());
            }
        }
        assert_eq!(names(&env.lib(folder)), there);
        for name in stored {
            let kept = std::fs::read(env.lib(&format!("{folder}{name}"))).unwrap();
            assert_eq!(kept, marker);
        }
    }
}

/// A folder with a marker file in it is copied, moved and deleted like any other, and the
/// file is found in none of the places.
#[tokio::test]
async fn a_folder_with_a_marker_file_in_it_is_copied_moved_and_deleted() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Old")).unwrap();
    std::fs::write(env.lib("Old/other.json"), b"{}").unwrap();
    std::fs::write(env.lib("Old/.mokuro-bunko.json"), b"{}").unwrap();
    for (method, to) in [("COPY", "Copy"), ("MOVE", "Moved")] {
        let to = format!("http://localhost:8080/mokuro-reader/{to}");
        let headers = [("destination", to.as_str())];
        let r = env
            .send("editor", method, "/mokuro-reader/Old", &headers, Vec::new())
            .await;
        assert_eq!(r.status, 201, "{method}: {}", r.text());
    }
    assert_eq!(names(&env.lib("")), ["Copy", "Moved"]);
    let r = env
        .send(
            "editor",
            "PROPFIND",
            "/mokuro-reader/",
            &[("depth", "infinity")],
            Vec::new(),
        )
        .await;
    assert_eq!(
        r.text().matches("other.json</D:href>").count(),
        2,
        "{}",
        r.text()
    );
    assert!(!r.text().contains(".mokuro-bunko"), "{}", r.text());
    for folder in ["Copy", "Moved"] {
        let path = format!("/mokuro-reader/{folder}/.mokuro-bunko.json");
        let r = env.send("editor", "GET", &path, &[], Vec::new()).await;
        assert_eq!(r.status, 404, "{path}: {}", r.text());
        let path = format!("/mokuro-reader/{folder}");
        let r = env.send("editor", "DELETE", &path, &[], Vec::new()).await;
        assert_eq!(r.status, 204, "{path}: {}", r.text());
    }
    assert!(names(&env.lib("")).is_empty());
}

/// The names `user` sees in `<folder>/`, exactly as the listing spells them, covers and
/// the compiled `series.json` left out.
async fn seen(env: &Env, user: &str, folder: &str) -> Vec<String> {
    let path = format!("/mokuro-reader/{folder}/");
    let r = env
        .send(user, "PROPFIND", &path, &[("depth", "1")], Vec::new())
        .await;
    assert_eq!(r.status, 207, "{}", r.text());
    let text = r.text();
    let mut out: Vec<String> = text
        .split("<D:href>")
        .skip(1)
        .filter_map(|rest| rest.split_once("</D:href>").map(|(href, _)| href))
        .map(|href| {
            percent_encoding::percent_decode_str(href)
                .decode_utf8_lossy()
                .into_owned()
        })
        .filter_map(|href| href.strip_prefix(path.as_str()).map(str::to_string))
        .filter(|n| !n.is_empty() && !n.contains(".webp") && n != "series.json")
        .collect();
    out.sort();
    out
}

/// A file made by hand whose name is one with a volume's correction (`X.EDIT.mokuro`,
/// `STRASSE.edit.mokuro` beside `Straße.cbz`) never lends its spelling to an account's
/// own: that is made, and listed, as `<archive stem>.edit.mokuro`, the one name Mokuro
/// Reader 1.11 and 1.12 pair with the volume too. The hand-made file stays as it was.
#[tokio::test]
async fn a_correction_is_listed_under_the_name_every_reader_pairs() {
    let env = Env::new();
    for (i, (archive, stray, want)) in [
        ("X.cbz", "X.EDIT.mokuro", "X.edit.mokuro"),
        ("X.cbz", "X.ed\u{200B}it.mokuro", "X.edit.mokuro"),
        ("X.cbz", "x.edit.MOKURO", "X.edit.mokuro"),
        (
            "Stra\u{df}e.cbz",
            "STRASSE.edit.mokuro",
            "Stra\u{df}e.edit.mokuro",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let folder = format!("F{i}");
        std::fs::create_dir_all(env.lib(&folder)).unwrap();
        std::fs::write(env.lib(&format!("{folder}/{stray}")), b"{\"by\":1}").unwrap();
        let r = env
            .put(
                "alice",
                &format!("/mokuro-reader/{folder}/{archive}"),
                cbz(1),
            )
            .await;
        assert_eq!(r.status, 201, "{stray:?}: {}", r.text());
        let path = format!("/mokuro-reader/{folder}/{want}");
        for (user, status) in [("reader", 201), ("bob", 201), ("bob", 204)] {
            let mine = format!(r#"{{"pages":[],"by":"{user}"}}"#).into_bytes();
            let r = env.put(user, &path, mine.clone()).await;
            assert_eq!(r.status, status, "{user} beside {stray:?}: {}", r.text());
            assert_eq!(seen(&env, user, &folder).await, [archive, want], "{user}");
            let r = env.send(user, "GET", &path, &[], Vec::new()).await;
            assert_eq!((r.status, r.body), (200, mine), "{user} beside {stray:?}");
        }
        assert_eq!(
            std::fs::read(env.lib(&format!("{folder}/{stray}"))).unwrap(),
            b"{\"by\":1}"
        );
    }
}

/// The shared `curated` layer is one file for everyone. While the folder lists it under
/// a name Mokuro Reader 1.11 and 1.12 do not pair with the volume, a client that asks
/// for it by the usual name does not see the listed one, nor would anyone else on such a
/// reader see what it saves: refused, naming the rename that settles it. A client that
/// writes to the listed name (rule 2) is not, nor is one beside a name both pair.
#[tokio::test]
async fn the_curated_layer_is_saved_only_where_the_client_sees_it() {
    let env = Env::new();
    let body = br#"{"pages":[]}"#.to_vec();
    for (i, (archive, stray, usual)) in [
        ("X.cbz", "X.Curated.mokuro", "X.curated.mokuro"),
        ("X.cbz", "X.cura\u{200B}ted.mokuro", "X.curated.mokuro"),
        (
            "Stra\u{df}e.cbz",
            "STRASSE.curated.mokuro",
            "Stra\u{df}e.curated.mokuro",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let folder = format!("F{i}");
        let at = |name: &str| format!("/mokuro-reader/{folder}/{name}");
        std::fs::create_dir_all(env.lib(&folder)).unwrap();
        std::fs::write(env.lib(&format!("{folder}/{stray}")), b"{\"by\":1}").unwrap();
        let r = env.put("alice", &at(archive), cbz(1)).await;
        assert_eq!(r.status, 201, "{stray:?}: {}", r.text());
        // An uploader may publish, but not rename: the answer says who can.
        let r = env.mv("alice", &at(stray), &at(usual)).await;
        assert_eq!(r.status, 403, "{stray:?}: {}", r.text());
        for user in ["alice", "editor"] {
            let r = env.put(user, &at(usual), body.clone()).await;
            assert_eq!(r.status, 409, "{user} beside {stray:?}: {}", r.text());
            let verdict = r.json();
            assert_eq!(verdict["reason"], "case-variant");
            assert_eq!(verdict["retry"], false);
            let detail = verdict["detail"].as_str().unwrap();
            assert!(
                detail.contains(&format!("{stray:?}"))
                    && detail.contains(&format!(
                        "An editor or admin can rename that file to {usual:?}"
                    )),
                "{detail}"
            );
        }
        assert_eq!(
            std::fs::read(env.lib(&format!("{folder}/{stray}"))).unwrap(),
            b"{\"by\":1}"
        );
        // It is that layer still: read by the usual name, written by the listed one.
        let r = env.send("reader", "GET", &at(usual), &[], Vec::new()).await;
        assert_eq!((r.status, r.body), (200, b"{\"by\":1}".to_vec()));
        let r = env.put("alice", &at(stray), body.clone()).await;
        assert_eq!(r.status, 204, "{stray:?}: {}", r.text());
        // Renamed as told, it is saved by every client.
        let r = env.mv("editor", &at(stray), &at(usual)).await;
        assert!(matches!(r.status, 201 | 204), "{stray:?}: {}", r.text());
        let r = env.put("alice", &at(usual), body.clone()).await;
        assert_eq!(r.status, 204, "{}", r.text());
        assert_eq!(seen(&env, "reader", &folder).await, [archive, usual]);
    }
    // Spellings both rules pair with the volume: the listed one is written.
    for (i, listed) in ["x.curated.mokuro", "X.curated.MOKURO"]
        .into_iter()
        .enumerate()
    {
        let folder = format!("G{i}");
        std::fs::create_dir_all(env.lib(&folder)).unwrap();
        std::fs::write(env.lib(&format!("{folder}/{listed}")), b"{}").unwrap();
        let at = |name: &str| format!("/mokuro-reader/{folder}/{name}");
        let r = env.put("alice", &at("X.cbz"), cbz(1)).await;
        assert_eq!(r.status, 201, "{}", r.text());
        for name in ["X.curated.mokuro", listed] {
            let r = env.put("alice", &at(name), body.clone()).await;
            assert_eq!(r.status, 204, "{name:?} onto {listed:?}: {}", r.text());
        }
        let mut want = vec!["X.cbz", listed];
        want.sort();
        assert_eq!(names(&env.lib(&folder)), want);
    }
}
