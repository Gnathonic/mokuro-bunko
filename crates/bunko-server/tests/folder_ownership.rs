//! Series folder owners (0.8), through the whole server: the account whose MKCOL
//! creates a series folder owns it, and the record follows the folder.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

#[path = "../../bunko-dav/tests/common/disk.rs"]
mod disk;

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

/// Mokuro Reader renames a volume file by file, the cover first. The id stays with the
/// archive until that moves, and nothing is left behind under the old name.
#[tokio::test]
async fn the_id_follows_the_archive_and_not_its_cover() {
    let env = Env::new();
    let db = &env.services.db;
    let id = |rel: &str| db.remembered_volume_uuid(rel).unwrap();
    assert_eq!(env.mkcol("editor", "/mokuro-reader/S").await.status, 201);
    let r = env.put("editor", "/mokuro-reader/S/Old.cbz", cbz(2)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    std::fs::write(env.lib("S/Old.webp"), b"RIFF").unwrap();
    db.remember_volume_uuid("S/Old.cbz", "id-1").unwrap();

    let step = async |ext: &str| {
        let (from, to) = (format!("S/Old.{ext}"), format!("S/New.{ext}"));
        let r = env
            .mv(
                "editor",
                &format!("/mokuro-reader/{from}"),
                &format!("/mokuro-reader/{to}"),
            )
            .await;
        assert_eq!(r.status, 204, "{ext}: {}", r.text());
        assert!(env.lib(&to).exists() && !env.lib(&from).exists(), "{ext}");
    };
    let known = || -> Vec<String> {
        let known = db.known_volumes("S").unwrap().into_iter();
        known.map(|(volume, _)| volume).collect()
    };
    step("webp").await;
    assert_eq!(id("S/Old.cbz").as_deref(), Some("id-1"));
    assert_eq!(id("S/New.cbz"), None);
    // Nor does the cover take who uploaded the volume along.
    assert_eq!(known(), ["S/Old.cbz"]);
    step("cbz").await;
    assert_eq!(id("S/New.cbz").as_deref(), Some("id-1"));
    assert_eq!(known(), ["S/New.cbz"]);
}

/// Renames of earlier versions left the id under the old name too. It goes with the volume,
/// alone or with its whole series: nothing counts as hidden after that.
#[tokio::test]
async fn an_id_left_under_an_old_name_goes_with_the_volume() {
    let env = Env::new();
    let db = &env.services.db;
    for (rel, answer) in [("T/New.cbz", 204), ("T", 204)] {
        for folder in ["S", "T"] {
            let r = env
                .mkcol("editor", &format!("/mokuro-reader/{folder}"))
                .await;
            assert!([201, 405].contains(&r.status), "{}", r.text());
        }
        let r = env.put("editor", "/mokuro-reader/T/New.cbz", cbz(2)).await;
        assert_eq!(r.status, 201, "{}", r.text());
        for name in ["S/Old.cbz", "T/Old.cbz", "T/New.cbz"] {
            db.remember_volume_uuid(name, "id-1").unwrap();
        }
        let r = env.delete("editor", &format!("/mokuro-reader/{rel}")).await;
        assert_eq!(r.status, answer, "{rel}: {}", r.text());
        for folder in ["S", "T"] {
            assert_eq!(db.known_volumes(folder).unwrap(), [], "{rel}: {folder}");
        }
        // The folder of the old name can go.
        let r = env.delete("editor", "/mokuro-reader/S").await;
        assert_eq!(r.status, 204, "{rel}: {}", r.text());
    }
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

/// A DELETE that broke off left the archive listed: its uploader sends it again, and nobody
/// else may.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_uploader_finishes_a_delete_that_broke_off() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let v = "/mokuro-reader/Shared/Vol 1.cbz";
    let r = env.put("alice", v, cbz(2)).await;
    assert_eq!(r.status, 201, "{}", r.text());
    std::fs::write(env.lib("Shared/Vol 1.mokuro"), b"{}").unwrap();
    let uploads = || env.services.db.volume_uploads_by("alice").unwrap().len();
    assert_eq!(uploads(), 1);

    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
    *rule.lock() = Some(Box::new(|op, p| {
        match op == "remove" && p.ends_with("Vol 1.mokuro") {
            true => Err(std::io::ErrorKind::PermissionDenied.into()),
            false => Ok(()),
        }
    }));
    let r = env.delete("alice", v).await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(env.lib("Shared/Vol 1.cbz").exists());
    assert_eq!(uploads(), 1);
    *rule.lock() = None;
    assert_eq!(env.delete("bob", v).await.status, 403);
    assert!(env.lib("Shared/Vol 1.mokuro").exists());
    let r = env.delete("alice", v).await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert_eq!(std::fs::read_dir(env.lib("Shared")).unwrap().count(), 0);
    assert_eq!(uploads(), 0);
}

/// The same for a whole series, whose disk went before its last volume: the owner gets an
/// error, stays the owner although nothing of the series is listed, and sends the DELETE
/// again when the disk is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_finishes_a_series_delete_that_broke_off() {
    let env = Env::new();
    let mine = "/mokuro-reader/Mine";
    assert_eq!(env.mkcol("alice", mine).await.status, 201);
    for v in ["Vol 1.cbz", "Vol 2.cbz"] {
        let r = env.put("alice", &format!("{mine}/{v}"), cbz(2)).await;
        assert_eq!(r.status, 201, "{}", r.text());
    }
    let uploads = || env.services.db.volume_uploads_by("alice").unwrap().len();
    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let away = library.with_file_name("away");
    let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
    let at = (library.clone(), away.clone());
    *rule.lock() = Some(Box::new(move |op, p| {
        if op == "remove" && p.ends_with("Vol 2.cbz") && !at.1.exists() {
            std::fs::rename(&at.0, &at.1).unwrap();
            std::fs::create_dir(&at.0).unwrap();
        }
        Ok(())
    }));
    let r = env.delete("alice", mine).await;
    assert_eq!(r.status, 503, "{}", r.text());
    // Nothing of it is listed now, and the volume that did not go is still hers.
    let depth: &[(&str, &str)] = &[("depth", "0")];
    for (user, answer) in [("alice", 207), ("editor", 207), ("reader", 404), ("", 404)] {
        let r = env.send(user, "PROPFIND", mine, depth, vec![]).await;
        assert_eq!(r.status, answer, "{user:?}: {}", r.text());
    }
    let last = format!("{mine}/Vol 2.cbz");
    let r = env.delete("alice", &last).await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert_eq!(env.delete("bob", &last).await.status, 403);
    assert_eq!(uploads(), 1);
    assert_eq!(env.owner("Mine").as_deref(), Some("alice"));
    *rule.lock() = None;
    std::fs::remove_dir_all(&library).unwrap();
    std::fs::rename(&away, &library).unwrap();
    assert_eq!(env.delete("bob", mine).await.status, 403);
    let r = env.delete("alice", mine).await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(!env.lib("Mine").exists());
    assert_eq!((uploads(), env.owner("Mine")), (0, None));
}

/// A series folder whose volumes were moved away over WebDAV goes. One whose volume was
/// taken out by hand is refused: nobody can tell that from a disk that is away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_emptied_series_folder_can_be_deleted() {
    let env = Env::new();
    let db = &env.services.db;
    for s in ["From", "To"] {
        let r = env.mkcol("editor", &format!("/mokuro-reader/{s}")).await;
        assert_eq!(r.status, 201, "{}", r.text());
    }
    let (from, to) = ("/mokuro-reader/From/V.cbz", "/mokuro-reader/To/V.cbz");
    assert_eq!(env.put("editor", from, cbz(2)).await.status, 201);
    db.remember_volume_uuid("From/V.cbz", "id-1").unwrap();
    let r = env.mv("editor", from, to).await;
    assert!(matches!(r.status, 201 | 204), "{}", r.text());
    let r = env.delete("editor", "/mokuro-reader/From").await;
    assert_eq!(r.status, 204, "{}", r.text());

    std::fs::remove_file(env.lib("To/V.cbz")).unwrap();
    assert_eq!(env.delete("editor", to).await.status, 503);
    let r = env.delete("editor", "/mokuro-reader/To").await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(r.text().contains("1 volume of this series"), "{}", r.text());
    assert!(env.lib("To").exists());
    let id = db.remembered_volume_uuid("To/V.cbz").unwrap();
    assert_eq!(id.as_deref(), Some("id-1"));
    // It is back.
    std::fs::write(env.lib("To/V.cbz"), cbz(2)).unwrap();
    let r = env.delete("editor", "/mokuro-reader/To").await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(db.remembered_volume_uuid("To/V.cbz").unwrap().is_none());
    assert!(db.volume_uploads_by("editor").unwrap().is_empty());
}

/// Mokuro Reader looks for the series folder, makes it when it is not there (404), and sends
/// the volume. That works in a library that was emptied, whatever the server has records of.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_emptied_library_takes_uploads() {
    let env = Env::new();
    let upload = async |series: &str| {
        let folder = format!("/mokuro-reader/{series}");
        let depth: &[(&str, &str)] = &[("depth", "0")];
        let found = env.send("editor", "PROPFIND", &folder, depth, vec![]).await;
        if found.status == 404 {
            let made = env.mkcol("editor", &folder).await;
            assert_eq!(made.status, 201, "{}", made.text());
        }
        let v = format!("{folder}/1.cbz");
        // An error is the end of the upload.
        assert!([207, 404].contains(&found.status), "{}", found.text());
        (found.status, env.put("editor", &v, cbz(2)).await.status)
    };
    for series in ["A", "B"] {
        assert_eq!(upload(series).await, (404, 201), "{series}");
        std::fs::remove_dir_all(env.lib(series)).unwrap();
    }
    for (series, found) in [("A", 207), ("New", 404), ("B", 207)] {
        assert_eq!(upload(series).await, (found, 201), "{series}");
        assert!(env.lib(series).join("1.cbz").exists(), "{series}");
    }
}

/// A volume that is not listed can be on a disk that is away. Whoever uploads another file of
/// its name does not become its uploader, nor the owner of its series when the upload makes
/// the folder: only the first uploader, an editor or an admin deletes it, before the first
/// file is back and after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_sent_in_place_of_an_unlisted_volume_stays_its_uploaders() {
    // What is away, and is there an empty folder in its place? One volume; the series; the
    // whole library.
    for (away, left) in [
        ("Shared/Vol 1.cbz", false),
        ("Shared", false),
        ("Shared", true),
        ("", true),
    ] {
        for (by, made) in [("alice", "PUT"), ("editor", "PUT"), ("alice", "MKCOL")] {
            let what = format!("{away:?} away, a folder left: {left}, {by}, {made}");
            let env = Env::new();
            std::fs::create_dir_all(env.lib("Shared")).unwrap();
            let series = "/mokuro-reader/Shared";
            let (v, w) = (format!("{series}/Vol 1.cbz"), format!("{series}/Vol 2.cbz"));
            for path in [&v, &w] {
                let r = env.put("alice", path, cbz(2)).await;
                assert_eq!(r.status, 201, "{what}: {}", r.text());
            }
            assert_eq!(env.owner("Shared"), None, "{what}");
            let (place, aside) = (env.lib(away), env.storage.join("away"));
            std::fs::rename(&place, &aside).unwrap();
            if left {
                std::fs::create_dir(&place).unwrap();
            }

            if made == "MKCOL" {
                let there = env.lib("Shared").exists();
                let r = env.mkcol("bob", series).await;
                assert_eq!(r.status, if there { 405 } else { 201 }, "{what}");
            }
            let r = env.put("bob", &v, cbz(3)).await;
            assert_eq!(r.status, 201, "{what}: {}", r.text());
            let uploads = |user: &str| env.services.db.volume_uploads_by(user).unwrap();
            let refused = async |when: &str| {
                assert_eq!(env.owner("Shared"), None, "{what}, {when}");
                assert_eq!(
                    uploads("alice"),
                    ["Shared/Vol 1.cbz", "Shared/Vol 2.cbz"],
                    "{what}, {when}"
                );
                assert!(uploads("bob").is_empty(), "{what}, {when}");
                for path in [v.as_str(), w.as_str(), series] {
                    let r = env.delete("bob", path).await;
                    assert_eq!(r.status, 403, "{what}, {when}, {path}: {}", r.text());
                }
            };
            refused("meanwhile").await;

            if place.is_dir() {
                std::fs::remove_dir_all(&place).unwrap();
            }
            std::fs::rename(&aside, &place).unwrap();
            assert_eq!(std::fs::read(env.lib("Shared/Vol 1.cbz")).unwrap(), cbz(2));
            refused("back").await;
            let r = env.delete(by, &v).await;
            assert_eq!(r.status, 204, "{what}: {}", r.text());
            assert_eq!(uploads("alice"), ["Shared/Vol 2.cbz"], "{what}");
        }
    }
}

/// A series without an owner has none either when its folder is made again in another
/// spelling, or when an editor moves another account's folder or volume to its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_that_is_away_is_nobodys_to_take() {
    for how in ["SHARED", "Shared  Words", "a folder", "a volume"] {
        let env = Env::new();
        let name = if how == "Shared  Words" {
            "Shared Words"
        } else {
            "Shared"
        };
        let series = format!("/mokuro-reader/{name}");
        std::fs::create_dir_all(env.lib(name)).unwrap();
        let v = format!("{series}/Vol 1.cbz");
        assert_eq!(env.put("alice", &v, cbz(2)).await.status, 201, "{how}");
        let his = "/mokuro-reader/His";
        assert_eq!(env.mkcol("bob", his).await.status, 201, "{how}");
        for n in [1, 9] {
            let r = env.put("bob", &format!("{his}/Vol {n}.cbz"), cbz(3)).await;
            assert_eq!(r.status, 201, "{how}: {}", r.text());
        }
        let aside = env.storage.join("away");
        std::fs::rename(env.lib(name), &aside).unwrap();

        let r = match how {
            "a folder" => env.mv("editor", his, &series).await,
            "a volume" => {
                assert_eq!(env.mkcol("editor", &series).await.status, 201);
                let r = env.mv("editor", &format!("{his}/Vol 1.cbz"), &v).await;
                assert_eq!(r.status, 204, "{}", r.text());
                assert_eq!(env.owner("His").as_deref(), Some("bob"));
                r
            }
            other => env.mkcol("bob", &format!("/mokuro-reader/{other}")).await,
        };
        assert!([201, 204].contains(&r.status), "{how}: {}", r.text());
        assert_eq!(env.owner(name), None, "{how}");

        for made in [name, how] {
            if env.lib(made).is_dir() {
                std::fs::remove_dir_all(env.lib(made)).unwrap();
            }
        }
        std::fs::rename(&aside, env.lib(name)).unwrap();
        for path in [&v, &series] {
            let r = env.delete("bob", path).await;
            assert_eq!(r.status, 403, "{how}, {path}: {}", r.text());
        }
        assert_eq!(env.delete("alice", &v).await.status, 204, "{how}");
    }
}

/// A folder that is moved to the name of a series whose volumes are away joins it: the
/// series keeps its owner when the folder was that account's too, as a listed one does.
#[tokio::test]
async fn a_folder_moved_to_a_series_that_is_away_joins_it() {
    for (user, owner) in [("alice", Some("alice")), ("bob", None)] {
        let env = Env::new();
        let v = |series: &str| format!("/mokuro-reader/{series}/Vol 1.cbz");
        for (by, series) in [("alice", "Hers"), (user, "Other")] {
            let folder = format!("/mokuro-reader/{series}");
            assert_eq!(env.mkcol(by, &folder).await.status, 201, "{user}");
            assert_eq!(env.put(by, &v(series), cbz(2)).await.status, 201, "{user}");
        }
        std::fs::remove_dir_all(env.lib("Hers")).unwrap();
        let r = env
            .mv("editor", "/mokuro-reader/Other", "/mokuro-reader/Hers")
            .await;
        assert_eq!(r.status, 201, "{user}: {}", r.text());
        assert_eq!(env.owner("Hers").as_deref(), owner, "{user}");
        assert_eq!(env.owner("Other"), None, "{user}");
        // A series with a volume that was removed by hand takes its owner along.
        let r = env.mkcol(user, "/mokuro-reader/Part").await;
        assert_eq!(r.status, 201, "{user}: {}", r.text());
        assert_eq!(env.put(user, &v("Part"), cbz(2)).await.status, 201);
        env.services
            .db
            .remember_volume_uuid("Part/Vol 0.cbz", "id-0")
            .unwrap();
        let r = env
            .mv("editor", "/mokuro-reader/Part", "/mokuro-reader/Parts")
            .await;
        assert_eq!(r.status, 201, "{user}: {}", r.text());
        assert_eq!(env.owner("Parts").as_deref(), Some(user));
    }
}

/// A new series is its maker's, and stays so when it was removed by hand and is uploaded
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_uploaded_again_is_still_its_makers() {
    let env = Env::new();
    let series = "/mokuro-reader/Mine";
    let v = format!("{series}/Vol 1.cbz");
    assert_eq!(env.mkcol("alice", series).await.status, 201);
    assert_eq!(env.put("alice", &v, cbz(2)).await.status, 201);
    assert_eq!(env.owner("Mine").as_deref(), Some("alice"));
    std::fs::remove_dir_all(env.lib("Mine")).unwrap();
    assert_eq!(env.put("bob", &v, cbz(2)).await.status, 403);
    assert_eq!(env.put("alice", &v, cbz(3)).await.status, 201);
    assert_eq!(env.owner("Mine").as_deref(), Some("alice"));
    assert_eq!(env.delete("bob", series).await.status, 403);
    assert_eq!(env.delete("alice", series).await.status, 204);
}

/// While a disk is away, its series are not anybody's to take: the folder that an upload
/// makes in its place, in whatever letter case, leaves the owner as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_during_an_outage_does_not_take_over_a_series() {
    for sent in ["Kingdom", "KINGDOM"] {
        let env = Env::new();
        let folder = "/mokuro-reader/Kingdom";
        assert_eq!(env.mkcol("alice", folder).await.status, 201);
        let v = format!("{folder}/1.cbz");
        assert_eq!(env.put("alice", &v, cbz(2)).await.status, 201);
        let away = env.storage.join("away");
        std::fs::rename(env.lib(""), &away).unwrap();
        std::fs::create_dir(env.lib("")).unwrap();

        let meanwhile = format!("/mokuro-reader/{sent}");
        // Not another uploader's, as before.
        for r in [
            env.mkcol("bob", &meanwhile).await,
            env.put("bob", &format!("{meanwhile}/2.cbz"), cbz(2)).await,
        ] {
            assert_eq!(r.status, 403, "{sent}: {}", r.text());
        }
        // A look finds the records by the name they have. Either way the folder can be made.
        let depth: &[(&str, &str)] = &[("depth", "0")];
        let r = env
            .send("editor", "PROPFIND", &meanwhile, depth, vec![])
            .await;
        let found = if sent == "Kingdom" { 207 } else { 404 };
        assert_eq!(r.status, found, "{sent}: {}", r.text());
        let r = env.mkcol("editor", &meanwhile).await;
        assert_eq!(r.status, 201, "{sent}: {}", r.text());
        let r = env
            .put("editor", &format!("{meanwhile}/2.cbz"), cbz(2))
            .await;
        assert_eq!(r.status, 201, "{sent}: {}", r.text());
        assert_eq!(env.owner("Kingdom").as_deref(), Some("alice"), "{sent}");
        let r = env.delete("editor", &format!("{meanwhile}/2.cbz")).await;
        assert_eq!(r.status, 204, "{sent}: {}", r.text());

        std::fs::remove_dir_all(env.lib("")).unwrap();
        std::fs::rename(&away, env.lib("")).unwrap();
        assert_eq!(env.delete("bob", &v).await.status, 403, "{sent}");
        let r = env.delete("alice", folder).await;
        assert_eq!(r.status, 204, "{sent}: {}", r.text());
        // Deleted, it is anybody's to make.
        assert_eq!(env.mkcol("bob", folder).await.status, 201, "{sent}");
        assert_eq!(env.owner("Kingdom").as_deref(), Some("bob"), "{sent}");
    }
}

/// Something of the library that is away: on a disk that is not there, say.
struct Away {
    place: PathBuf,
    aside: PathBuf,
}

impl Away {
    fn go(env: &Env, rel: &str) -> Away {
        let (place, aside) = (env.lib(rel), env.storage.join("away"));
        std::fs::rename(&place, &aside).unwrap();
        Away { place, aside }
    }

    /// It is there again, in place of what was put there meanwhile.
    fn back(self) {
        if self.place.is_dir() {
            std::fs::remove_dir_all(&self.place).unwrap();
        } else {
            let _ = std::fs::remove_file(&self.place);
        }
        std::fs::rename(&self.aside, &self.place).unwrap();
    }
}

/// A volume that is away stays its uploader's when another account sends files under its name
/// in other letter cases, also when Bunko recorded it in another one than the library lists.
/// The files are its uploader's too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_in_another_letter_case_belongs_to_the_uploader_of_a_volume_that_is_away() {
    for away in ["Shared", "Shared/VOL 1.cbz", "Shared/Vol 1.cbz"] {
        for sent in ["VOl 1", "vOL 1", "Vol 1"] {
            let what = format!("{away} away, {sent}");
            let env = Env::new();
            std::fs::create_dir_all(env.lib("Shared")).unwrap();
            let at = |name: &str| format!("/mokuro-reader/Shared/{name}");
            for name in ["Vol 1.cbz", "Vol 2.cbz"] {
                let r = env.put("alice", &at(name), cbz(2)).await;
                assert_eq!(r.status, 201, "{what}: {}", r.text());
            }
            let listed = if away.ends_with("Vol 1.cbz") {
                "Vol 1.cbz"
            } else {
                "VOL 1.cbz"
            };
            let place = env.lib("Shared").join(listed);
            std::fs::rename(env.lib("Shared/Vol 1.cbz"), &place).unwrap();
            assert_eq!(env.delete("bob", &at(listed)).await.status, 403, "{what}");
            let disk = Away::go(&env, away);

            // The text comes first, and once more after the book.
            let sends = [
                "vol 1.mokuro".into(),
                format!("{sent}.cbz"),
                "vol 1.mokuro".into(),
            ];
            for (name, status) in sends.iter().zip([201, 201, 403]) {
                let r = env.put("bob", &at(name), cbz(3)).await;
                assert_eq!(r.status, status, "{what}, {name}: {}", r.text());
            }
            let uploads = |user: &str| env.services.db.volume_uploads_by(user).unwrap();
            let hers = ["Shared/Vol 1.cbz", "Shared/Vol 2.cbz"];
            assert_eq!(uploads("alice"), hers, "{what}");
            assert!(uploads("bob").is_empty(), "{what}");
            let r = env.delete("bob", &at(&sends[1])).await;
            assert_eq!(r.status, 403, "{what}: {}", r.text());

            for name in &sends {
                let _ = std::fs::remove_file(env.lib("Shared").join(name));
            }
            disk.back();
            let r = env.delete("bob", &at(listed)).await;
            assert_eq!(r.status, 403, "{what}: {}", r.text());
            assert_eq!(std::fs::read(&place).unwrap(), cbz(2), "{what}");
            let r = env.delete("alice", &at(listed)).await;
            assert_eq!(r.status, 204, "{what}: {}", r.text());
        }
    }
}

/// The uploader of a volume that is away sends it again, in the same or in another letter case:
/// it is still that account's to replace and to delete, and nobody else's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_is_away_can_be_sent_again_replaced_and_deleted_by_its_uploader() {
    for away in ["Shared", "Shared/Vol 1.cbz"] {
        for sent in ["Shared/Vol 1.cbz", "Shared/VOL 1.cbz", "SHARED/vol 1.cbz"] {
            if away != "Shared" && sent.starts_with("SHARED") {
                continue;
            }
            for delete in [false, true] {
                let what = format!("{away} away, {sent}, deleted: {delete}");
                let env = Env::new();
                let db = &env.services.db;
                std::fs::create_dir_all(env.lib("Shared")).unwrap();
                let at = |rel: &str| format!("/mokuro-reader/{rel}");
                let first = "Shared/Vol 1.cbz";
                assert_eq!(env.put("alice", &at(first), cbz(2)).await.status, 201);
                db.remember_volume_uuid(first, "id-1").unwrap();
                let disk = Away::go(&env, away);

                if sent.starts_with("SHARED") {
                    let r = env.mkcol("alice", "/mokuro-reader/SHARED").await;
                    assert_eq!(r.status, 201, "{what}: {}", r.text());
                }
                for (user, pages, status) in [("alice", 3, 201), ("bob", 4, 403), ("alice", 5, 204)]
                {
                    let r = env.put(user, &at(sent), cbz(pages)).await;
                    assert_eq!(r.status, status, "{what}, {user}: {}", r.text());
                }
                assert_eq!(std::fs::read(env.lib(sent)).unwrap(), cbz(5), "{what}");
                assert_eq!(db.volume_uploads_by("alice").unwrap().len(), 1, "{what}");
                let r = env.delete("bob", &at(sent)).await;
                assert_eq!(r.status, 403, "{what}: {}", r.text());
                if delete {
                    let r = env.delete("alice", &at(sent)).await;
                    assert_eq!(r.status, 204, "{what}: {}", r.text());
                    assert!(!env.lib(sent).exists(), "{what}");
                }

                // With the sent one gone, the volume that is there again is still its
                // uploader's, unless that account had deleted it.
                if sent.starts_with("SHARED") {
                    std::fs::remove_dir_all(env.lib("SHARED")).unwrap();
                } else if !delete {
                    std::fs::remove_file(env.lib(sent)).unwrap();
                }
                disk.back();
                let r = env.delete("bob", &at(first)).await;
                assert_eq!(r.status, 403, "{what}: {}", r.text());
                let status = if delete { 403 } else { 204 };
                let r = env.delete("alice", &at(first)).await;
                assert_eq!(r.status, status, "{what}: {}", r.text());
            }
        }
    }
}

/// The same for a series that Bunko knows only by who uploaded its volumes: a folder made in
/// another letter case, and a volume sent there, leave it without an owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_in_another_letter_case_leaves_a_series_that_is_away_without_an_owner() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let (series, spelled) = ("/mokuro-reader/Shared", "/mokuro-reader/SHARED");
    let r = env
        .put("alice", &format!("{series}/Vol 1.cbz"), cbz(2))
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let disk = Away::go(&env, "Shared");

    let sent = format!("{spelled}/Vol 1.cbz");
    assert_eq!(env.mkcol("bob", spelled).await.status, 201);
    assert_eq!(env.put("bob", &sent, cbz(3)).await.status, 201);
    assert_eq!(env.delete("bob", &sent).await.status, 403);
    std::fs::remove_dir_all(env.lib("SHARED")).unwrap();
    assert_eq!(env.mkcol("bob", series).await.status, 201);
    assert_eq!(env.owner("Shared"), None);

    disk.back();
    let r = env.delete("bob", series).await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(env.lib("Shared/Vol 1.cbz").exists());
}

/// Any account can send a text with the id of another volume. That gives it no rights over a
/// series that is away, whether that has an owner or none, and whether anybody is known to
/// have uploaded its volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_id_of_a_volume_gives_no_rights_over_its_series_that_is_away() {
    for (owned, uploaded) in [(true, true), (true, false), (false, true), (false, false)] {
        let what = format!("owned: {owned}, uploaded: {uploaded}");
        let env = Env::new();
        let (hers, his) = ("/mokuro-reader/Hers", "/mokuro-reader/His");
        if owned {
            assert_eq!(env.mkcol("alice", hers).await.status, 201, "{what}");
        } else {
            std::fs::create_dir_all(env.lib("Hers")).unwrap();
        }
        if uploaded {
            let r = env.put("alice", &format!("{hers}/Vol 1.cbz"), cbz(2)).await;
            assert_eq!(r.status, 201, "{what}: {}", r.text());
        } else {
            std::fs::write(env.lib("Hers/Vol 1.cbz"), cbz(2)).unwrap();
        }
        assert_eq!(env.mkcol("bob", his).await.status, 201, "{what}");
        let r = env.put("bob", &format!("{his}/A.cbz"), cbz(3)).await;
        assert_eq!(r.status, 201, "{what}: {}", r.text());
        for volume in ["Hers/Vol 1.cbz", "His/A.cbz"] {
            let db = &env.services.db;
            db.remember_volume_uuid(volume, "id-1").unwrap();
        }
        let disk = Away::go(&env, "Hers");

        let r = env.mkcol("bob", hers).await;
        let made = if owned { 403 } else { 201 };
        assert_eq!(r.status, made, "{what}: {}", r.text());
        let owner = owned.then_some("alice");
        assert_eq!(env.owner("Hers").as_deref(), owner, "{what}");

        disk.back();
        let r = env.delete("bob", hers).await;
        assert_eq!(r.status, 403, "{what}: {}", r.text());
        assert!(env.lib("Hers/Vol 1.cbz").exists(), "{what}");
    }
}

/// A volume that nobody is known to have uploaded stays so while it is away. A file that is
/// sent or moved to its name, in any spelling, has no uploader either: an editor deletes it,
/// the sender does not, before the volume is back and after. Any other name is the sender's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_sent_in_place_of_a_volume_without_an_uploader_has_none() {
    let (series, his) = ("/mokuro-reader/Copied", "/mokuro-reader/His");
    for how in ["PUT", "PUT, other case", "MOVE", "MOVE of the folder"] {
        for late in [false, true] {
            let what = format!("{how}, deleted late: {late}");
            let env = Env::new();
            let db = &env.services.db;
            std::fs::create_dir_all(env.lib("Copied")).unwrap();
            std::fs::write(env.lib("Copied/Vol 1.cbz"), cbz(2)).unwrap();
            db.remember_volume_uuid("Copied/Vol 1.cbz", "id-1").unwrap();
            let v = format!("{series}/Vol 1.cbz");
            assert_eq!(env.delete("bob", &v).await.status, 403, "{what}");
            let disk = Away::go(&env, "Copied");

            let mut sent = v.clone();
            let r = match how {
                "PUT" => env.put("bob", &v, cbz(3)).await,
                "PUT, other case" => {
                    let spelled = "/mokuro-reader/COPIED";
                    assert_eq!(env.mkcol("bob", spelled).await.status, 201);
                    sent = format!("{spelled}/VOL 1.cbz");
                    env.put("bob", &sent, cbz(3)).await
                }
                _ => {
                    assert_eq!(env.mkcol("bob", his).await.status, 201);
                    let mine = format!("{his}/Vol 1.cbz");
                    assert_eq!(env.put("bob", &mine, cbz(3)).await.status, 201);
                    if how == "MOVE" {
                        assert_eq!(env.mkcol("bob", series).await.status, 201);
                        env.mv("editor", &mine, &v).await
                    } else {
                        env.mv("editor", his, series).await
                    }
                }
            };
            assert!([201, 204].contains(&r.status), "{what}: {}", r.text());
            let uploads = || db.volume_uploads_by("bob").unwrap();
            assert!(uploads().is_empty(), "{what}");
            assert_eq!(env.owner("Copied"), None, "{what}");
            let r = env.delete("bob", &sent).await;
            assert_eq!(r.status, 403, "{what}: {}", r.text());
            // A name that Bunko does not know is the sender's.
            let other = sent.replace("1.cbz", "2.cbz");
            let r = env.put("bob", &other, cbz(3)).await;
            assert_eq!(r.status, 201, "{what}: {}", r.text());
            assert_eq!(uploads().len(), 1, "{what}");
            assert_eq!(env.delete("bob", &other).await.status, 204, "{what}");

            if late {
                if how == "PUT, other case" {
                    std::fs::remove_dir_all(env.lib("COPIED")).unwrap();
                }
                disk.back();
                let r = env.delete("bob", &v).await;
                assert_eq!(r.status, 403, "{what}: {}", r.text());
                assert_eq!(std::fs::read(env.lib("Copied/Vol 1.cbz")).unwrap(), cbz(2));
                sent = v.clone();
            }
            let r = env.delete("editor", &sent).await;
            assert_eq!(r.status, 204, "{what}: {}", r.text());
        }
    }
}

/// A new volume is its sender's, also when its text and cover arrive first, the text twice,
/// and when the volume was deleted before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_volume_is_its_senders_whatever_arrives_first() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let at = |name: &str| format!("/mokuro-reader/Shared/Vol 1.{name}");
    let text = |pages: &str| {
        format!(
            r#"{{"version":"0.2.1","title":"Shared","title_uuid":"t","volume":"Vol 1","volume_uuid":"id-1","pages":[{pages}]}}"#
        )
        .into_bytes()
    };
    for round in ["new", "deleted before"] {
        for body in [text(""), text("{}")] {
            let r = env.put("editor", &at("mokuro"), body).await;
            assert!([201, 204].contains(&r.status), "{round}: {}", r.text());
        }
        let r = env.put("bob", &at("webp"), b"RIFF".to_vec()).await;
        assert_eq!(r.status, 201, "{round}: {}", r.text());
        let r = env.put("bob", &at("cbz"), cbz(2)).await;
        assert_eq!(r.status, 201, "{round}: {}", r.text());
        let his = env.services.db.volume_uploads_by("bob").unwrap();
        assert_eq!(his, ["Shared/Vol 1.cbz"], "{round}");
        for name in ["cbz", "mokuro", "webp"] {
            let r = env.delete("bob", &at(name)).await;
            assert!([204, 403].contains(&r.status), "{round}: {}", r.text());
        }
        assert!(names(&env.lib("Shared")).is_empty(), "{round}");
    }
}
