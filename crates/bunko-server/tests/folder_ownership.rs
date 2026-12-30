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

/// The library of `env` on a disk that refuses to remove what is `named` so.
fn refusing(
    env: &Env,
    elsewhere: &std::path::Path,
    named: &'static str,
) -> (disk::SharedRule, [bunko_store::MountGuard; 2]) {
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, mounts) = disk::mount(&library, elsewhere, false);
    *rule.lock() = Some(Box::new(move |op, p| {
        match op == "remove" && p.ends_with(named) {
            true => Err(std::io::ErrorKind::PermissionDenied.into()),
            false => Ok(()),
        }
    }));
    (rule, mounts)
}

/// A delete that left only the correction: whoever sent it can finish it, although nothing is
/// known of the volume any more, and nobody else but an editor and the owner of the series.
/// Once somebody changed what it left, that is not the sender's either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_that_left_a_correction_is_finished_by_its_sender() {
    let (at, left) = ("/mokuro-reader/Shared/Vol 1.cbz", "Vol 1.curated.mokuro");
    for alone in [true, false] {
        for (sender, owned, changed, finishes) in [
            ("alice", false, false, "alice"),
            ("alice", false, false, "editor"),
            ("alice", false, true, "editor"),
            ("editor", false, false, "editor"),
            ("editor", true, true, "alice"),
        ] {
            let what = format!("alone: {alone}, {sender}, owned: {owned}, changed: {changed}");
            let env = Env::new();
            match owned {
                true => {
                    let r = env.mkcol("alice", "/mokuro-reader/Shared").await;
                    assert_eq!(r.status, 201, "{what}: {}", r.text());
                }
                false => std::fs::create_dir_all(env.lib("Shared")).unwrap(),
            }
            assert_eq!(env.put("alice", at, cbz(2)).await.status, 201, "{what}");
            if !alone {
                let other = "/mokuro-reader/Shared/Vol 2.cbz";
                assert_eq!(env.put("alice", other, cbz(2)).await.status, 201, "{what}");
            }
            let correction = env.lib("Shared").join(left);
            std::fs::write(&correction, b"{}").unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let (rule, _mounts) = refusing(&env, elsewhere.path(), left);
            for _ in 0..2 {
                let r = env.delete(sender, at).await;
                assert_eq!(r.status, 403, "{what}: {}", r.text());
                assert!(!env.lib("Shared/Vol 1.cbz").exists(), "{what}");
                assert!(correction.exists(), "{what}");
                assert!(known(&env.services.db, "Shared/Vol 1.cbz").is_empty());
            }
            *rule.lock() = None;
            if changed {
                std::fs::write(&correction, br#"{"pages": []}"#).unwrap();
            }
            for user in ["bob", "alice", "editor"] {
                if user == finishes {
                    break;
                }
                let may = user == "alice" && (sender == "alice" && !changed || owned);
                if !may {
                    let r = env.delete(user, at).await;
                    assert_eq!(r.status, 403, "{what}, {user}: {}", r.text());
                    assert!(correction.exists(), "{what}, {user}");
                }
            }
            let r = env.delete(finishes, at).await;
            // The correction of somebody else is no proof that the volume is gone.
            let code = if alone && changed { 404 } else { 204 };
            assert_eq!(r.status, code, "{what}, {finishes}: {}", r.text());
            assert_eq!(correction.exists(), code == 404, "{what}, {finishes}");
        }
    }
}

/// Another program puts the archive back while its DELETE goes on, and it is taken away by hand
/// later: whoever sent that DELETE finishes it, also when that was the last volume. A correction
/// that somebody else sent or changed since is not the sender's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_whose_archive_came_back_is_finished_by_its_sender() {
    let (series, at) = ("/mokuro-reader/Shared", "/mokuro-reader/Shared/Vol 1.cbz");
    for (sender, path, back_after, sent) in [
        ("alice", at, "Vol 1.cbz", "nothing"),
        ("alice", at, "Vol 1.curated.mokuro", "nothing"),
        ("alice", at, "Vol 1.cbz", "with the archive"),
        ("alice", at, "Vol 1.curated.mokuro", "later"),
        ("alice", at, "Vol 1.cbz", "beside it"),
        ("editor", series, "Vol 1.cbz", "nothing"),
    ] {
        let what = format!("{sender}, {path}, back after {back_after}, sent: {sent}");
        let env = Env::new();
        std::fs::create_dir_all(env.lib("Shared")).unwrap();
        for volume in [at, "/mokuro-reader/Shared/Vol 2.cbz"] {
            assert_eq!(env.put("alice", volume, cbz(2)).await.status, 201, "{what}");
        }
        let edit = env.lib("Shared/Vol 1.edit.mokuro");
        for left in [&env.lib("Shared/Vol 1.curated.mokuro"), &edit] {
            std::fs::write(left, b"{}").unwrap();
        }
        let elsewhere = tempfile::tempdir().unwrap();
        let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
        let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
        let with_it = (sent == "with the archive").then(|| edit.clone());
        *rule.lock() = Some(Box::new(move |op, p| {
            if op == "removed" && p.ends_with(back_after) {
                std::fs::write(p.with_file_name("Vol 1.cbz"), cbz(2))?;
                with_it.iter().try_for_each(|p| std::fs::write(p, b"{ }"))?;
            }
            Ok(())
        }));
        let r = env.delete(sender, path).await;
        assert_eq!(r.status, 503, "{what}: {}", r.text());
        *rule.lock() = None;
        assert!(known(&env.services.db, "Shared/Vol 1.cbz").is_empty());
        std::fs::remove_file(env.lib("Shared/Vol 1.cbz")).unwrap();
        match sent {
            "later" => std::fs::write(&edit, b"{ }").unwrap(),
            "beside it" => std::fs::write(env.lib("Shared/Vol 1.webp"), b"x").unwrap(),
            _ => {}
        }

        let finishes = if sent == "nothing" { sender } else { "editor" };
        for user in ["bob", "alice"]
            .into_iter()
            .filter(|user| *user != finishes)
        {
            let r = env.delete(user, at).await;
            assert_eq!(r.status, 403, "{what}, {user}: {}", r.text());
            assert!(edit.exists(), "{what}, {user}");
        }
        let r = env.delete(finishes, at).await;
        assert_eq!(r.status, 204, "{what}, {finishes}: {}", r.text());
        assert!(!edit.exists(), "{what}, {finishes}");
    }
}

/// Somebody removed an archive outside Bunko: whoever could have deleted the volume, and
/// nobody else, deletes what is left of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_left_of_a_volume_is_for_who_can_delete_the_volume() {
    // Bob's volume beside one of Alice, what is left of it, and who can delete it.
    for (volume, left, may) in [
        ("Vol 2", "Vol 2.curated.mokuro", "bob"),
        ("Vol 2", "Vol 2.webp", "bob"),
        ("Vol 1.v01", "Vol 1.v01.curated.mokuro", "bob"),
        ("Vol 1.v01", "Vol 1.v01.webp", "bob"),
        // A layer of hers, by its name.
        ("Vol 1.curated", "Vol 1.curated.webp", "alice"),
    ] {
        let what = format!("{volume} without its archive: {left}");
        let env = Env::new();
        std::fs::create_dir_all(env.lib("Shared")).unwrap();
        let at = |name: &str| format!("/mokuro-reader/Shared/{name}.cbz");
        for (user, name) in [("bob", volume), ("alice", "Vol 1")] {
            let r = env.put(user, &at(name), cbz(2)).await;
            assert_eq!(r.status, 201, "{what}: {}", r.text());
        }
        let left = env.lib("Shared").join(left);
        std::fs::write(&left, b"{}").unwrap();
        std::fs::remove_file(env.lib(&format!("Shared/{volume}.cbz"))).unwrap();

        let not = if may == "bob" { "alice" } else { "bob" };
        let r = env.delete(not, &at(volume)).await;
        assert_eq!(r.status, 403, "{what}: {}", r.text());
        assert!(left.exists(), "{what}");
        let r = env.delete(may, &at(volume)).await;
        assert_eq!(r.status, 204, "{what}: {}", r.text());
        assert!(!left.exists(), "{what}");
        assert_eq!(
            known(&env.services.db, &format!("Shared/{volume}.cbz")).len(),
            1
        );
    }
}

/// Whoever deleted a volume whole has no right to what others send under its name since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_sent_after_a_delete_is_not_for_who_deleted_the_volume() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let at = |name: &str| format!("/mokuro-reader/Shared/{name}");
    for name in ["Vol 1.cbz", "Vol 2.cbz"] {
        assert_eq!(env.put("alice", &at(name), cbz(2)).await.status, 201);
    }
    let v = at("Vol 1.cbz");
    for _ in 0..2 {
        assert_eq!(env.delete("alice", &v).await.status, 204);
    }
    let r = env.put("bob", &at("Vol 1.webp"), b"RIFF".to_vec()).await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(env.delete("alice", &v).await.status, 403);
    assert!(env.lib("Shared/Vol 1.webp").exists());
    assert_eq!(env.delete("editor", &v).await.status, 204);
    assert!(!env.lib("Shared/Vol 1.webp").exists());
}

/// What other accounts bring while Alice's DELETE goes on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Brought {
    /// The editor deletes the volume.
    Nothing,
    /// The editor deletes the volume, and Bob uploads one of that name with its text.
    Volume,
    /// The editor renames the series, and gives its name to one of Bob's.
    Series,
}

/// What the requests for `brought` do in the series `s`, under their write locks. Returns
/// whether they got them.
fn bring(
    db: &bunko_db::Database,
    locks: &bunko_dav::PathWriteLocks,
    library: &std::path::Path,
    s: &str,
    brought: Brought,
) -> bool {
    let (old, bobs) = (format!("{s} old"), format!("{s} bob"));
    let at = |rel: &str| library.join(rel);
    let volume = |ext: &str| format!("{s}/V.{ext}");
    let paths = match brought {
        Brought::Series => vec![at(s), at(&old), at(&bobs)],
        _ => vec![at(&volume("cbz")), at(&volume("mokuro"))],
    };
    let paths: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let Some(_held) = locks.try_lock_all(&paths) else {
        return false;
    };
    if brought == Brought::Series {
        for (from, to) in [(s, old.as_str()), (&bobs, s)] {
            std::fs::rename(at(from), at(to)).unwrap();
            for name in ["V.cbz", "V.edit.cbz", "W.cbz"] {
                db.rename_volume_upload(&format!("{from}/{name}"), &format!("{to}/{name}"))
                    .unwrap();
            }
            db.move_series_folder_owner(from, to, false, None).unwrap();
        }
        return true;
    }
    for path in &paths {
        std::fs::remove_file(path).unwrap();
    }
    db.forget_volume_upload(&volume("cbz")).unwrap();
    if brought == Brought::Volume {
        for path in &paths {
            std::fs::write(path, b"bob").unwrap();
        }
        db.record_volume_upload(&volume("cbz"), "bob").unwrap();
    }
    true
}

/// Alice's DELETE of `name` in a series, `""` for all of it, with `brought` at each of its
/// looks at that series: the answers, for as long as that was brought at all. Where the write
/// locks held it off: `None`.
async fn deletes_meanwhile(name: &str, brought: Brought) -> Vec<Option<u16>> {
    let env = Env::new();
    let db = &env.services.db;
    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
    let write = |s: &str, name: &str, of: &str| {
        std::fs::create_dir_all(env.lib(s)).unwrap();
        std::fs::write(env.lib(s).join(name), of).unwrap();
        if name.ends_with(".cbz") {
            db.record_volume_upload(&format!("{s}/{name}"), of).unwrap();
        }
    };
    write("Other", "X.cbz", "editor");
    let bobs = ["V.cbz", "V.mokuro", "V.edit.mokuro", "W.cbz"];
    let mut answers = Vec::new();
    for nth in 0.. {
        let what = format!("{name:?}, {brought:?} at look {nth}");
        assert!(nth < 200, "{what}: it looks without end");
        let s = format!("S{nth}");
        for of in ["V.cbz", "V.mokuro", "V.edit.cbz", "V.edit.mokuro"] {
            write(&s, of, "alice");
        }
        write(&s, "W.cbz", "editor");
        for of in bobs {
            write(&format!("{s} bob"), of, "bob");
        }
        db.record_series_folder_owner(&format!("{s} bob"), "bob")
            .unwrap();
        if name.is_empty() {
            db.record_series_folder_owner(&s, "alice").unwrap();
        }
        let done = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let (told, records, mut seen) = (done.clone(), db.clone(), 0);
        let locks = env.services.dav.write_locks().clone();
        let (at, series) = (library.clone(), s.clone());
        *rule.lock() = Some(Box::new(move |op, p| {
            if ["list", "stat"].contains(&op) && p.starts_with(at.join(&series)) {
                if seen == nth {
                    *told.lock() = Some(bring(&records, &locks, &at, &series, brought));
                }
                seen += 1;
            }
            Ok(())
        }));
        let path = format!("/mokuro-reader/{s}/{name}");
        let r = env.delete("alice", path.trim_end_matches('/')).await;
        *rule.lock() = None;
        let read = |s: &str, name: &str| std::fs::read(env.lib(s).join(name)).unwrap_or_default();
        let Some(brought_it) = *done.lock() else {
            assert_eq!(r.status, 204, "{what}: {}", r.text());
            break;
        };
        // What is Bob's is there, wherever it was brought.
        let (its, its_names) = match (brought, brought_it) {
            (Brought::Volume, true) => (s.clone(), &bobs[..2]),
            (Brought::Series, true) => (s.clone(), &bobs[..]),
            _ => (format!("{s} bob"), &bobs[..]),
        };
        for name in its_names {
            assert_eq!(read(&its, name), b"bob", "{what}, {name}: {}", r.status);
        }
        if !brought_it {
            assert_eq!(r.status, 204, "{what}: {}", r.text());
        }
        answers.push(brought_it.then_some(r.status));
    }
    answers
}

/// Whether an account may delete what is there is decided while nobody can put anything else
/// there: what others bring in its place before that stays, and after that they wait.
async fn stays_during_a_delete(cases: &[(&str, Brought)]) {
    for (name, brought) in cases {
        let answers = deletes_meanwhile(name, *brought).await;
        let what = format!("{name:?}, {brought:?}: {answers:?}");
        assert!(answers.contains(&Some(403)), "{what}");
        assert!(answers.contains(&None), "{what}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_accounts_volume_stays_when_it_comes_during_a_delete() {
    stays_during_a_delete(&[("V.cbz", Brought::Volume), ("V.mokuro", Brought::Volume)]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_accounts_series_stays_when_it_comes_during_a_delete() {
    stays_during_a_delete(&[
        ("", Brought::Series),
        ("V.cbz", Brought::Series),
        ("V.mokuro", Brought::Series),
    ])
    .await;
}

/// In a series without that archive the name is one of a correction, not of the library's file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_without_its_archive_stays_when_it_comes_during_a_delete() {
    stays_during_a_delete(&[("V.edit.mokuro", Brought::Series)]).await;
}

/// The same for an upload in place of that text, when the archive goes while it is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_without_its_archive_is_not_replaced() {
    let env = Env::new();
    let (archive, text) = (env.lib("S/V.edit.cbz"), env.lib("S/V.edit.mokuro"));
    std::fs::create_dir_all(env.lib("S")).unwrap();
    std::fs::write(&archive, cbz(1)).unwrap();
    std::fs::write(&text, b"before").unwrap();
    let db = &env.services.db;
    db.record_volume_upload("S/V.edit.cbz", "alice").unwrap();
    let body = futures_util::stream::once(async move {
        std::fs::remove_file(&archive).unwrap();
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{\"pages\": []}"))
    });
    let req = Request::builder()
        .method("PUT")
        .uri("/mokuro-reader/S/V.edit.mokuro")
        .header("host", "localhost:8080")
        .header("authorization", basic("alice"))
        .body(Body::from_stream(body))
        .unwrap();
    let r = env.app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(std::fs::read(&text).unwrap(), b"before");
    assert_eq!(names(&env.lib("S")), ["V.edit.mokuro"]);
}

/// Alice's DELETE of "Vol 1.cbz", which is not there, in series after series, with `bring` at
/// each of its looks and removals in turn, until it makes no more of them. `bring` gets the
/// series folder and tells whether it did something. Then `check` gets that, the folder and the
/// answer.
async fn at_each_step(
    env: &Env,
    rule: &disk::SharedRule,
    mut before: impl AsyncFnMut(&str),
    bring: impl Fn(&std::path::Path) -> bool + Clone + Send + 'static,
    check: impl Fn(Option<bool>, &std::path::Path, Resp, &str),
) {
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    for nth in 0.. {
        assert!(nth < 200, "step {nth}: it goes on without end");
        let series = format!("Shelf n{nth}");
        before(&series).await;
        let done = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let (told, folder, bring, mut seen) =
            (done.clone(), library.join(&series), bring.clone(), 0);
        *rule.lock() = Some(Box::new(move |op, _| {
            if ["list", "stat", "remove"].contains(&op) {
                if seen == nth {
                    *told.lock() = Some(bring(&folder));
                }
                seen += 1;
            }
            Ok(())
        }));
        let r = env
            .delete("alice", &format!("/mokuro-reader/{series}/Vol 1.cbz"))
            .await;
        *rule.lock() = None;
        let brought = *done.lock();
        check(
            brought,
            &library.join(&series),
            r,
            &format!("at step {nth}"),
        );
        if brought.is_none() {
            break;
        }
    }
}

/// A series gets another letter case while a DELETE goes on in it: what others have there under
/// that name stays, as it does before and after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anothers_text_stays_when_its_series_is_renamed_during_a_delete() {
    let env = Env::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
    let locks = env.services.dav.write_locks().clone();
    let renamed = |folder: &std::path::Path| {
        let name = folder.file_name().unwrap().to_str().unwrap();
        folder.with_file_name(name.to_uppercase())
    };
    // The library is seen to be there by its other volumes.
    for series in ["Known", "Shared"] {
        std::fs::create_dir_all(env.lib(series)).unwrap();
        let other = format!("/mokuro-reader/{series}/Vol 1.cbz");
        assert_eq!(env.put("bob", &other, cbz(1)).await.status, 201);
    }
    at_each_step(
        &env,
        &rule,
        async |series| {
            std::fs::create_dir_all(env.lib(series)).unwrap();
            let v = format!("/mokuro-reader/{series}/Vol 1.cbz");
            assert_eq!(env.put("alice", &v, cbz(1)).await.status, 201);
            assert_eq!(env.delete("alice", &v).await.status, 204);
            let other = format!("/mokuro-reader/{series}/Vol 2.cbz");
            assert_eq!(env.put("alice", &other, cbz(1)).await.status, 201);
            std::fs::write(env.lib(series).join("Vol 1.mokuro"), b"bob").unwrap();
        },
        move |folder| {
            let to = renamed(folder);
            let held = locks.try_lock_all(&[folder, &to]);
            if held.is_some() {
                std::fs::rename(folder, &to).unwrap();
            }
            held.is_some()
        },
        |brought, folder, r, what| {
            let folder = match brought {
                Some(true) => renamed(folder),
                _ => folder.to_path_buf(),
            };
            let text = std::fs::read(folder.join("Vol 1.mokuro"));
            assert_eq!(
                text.ok().as_deref(),
                Some(&b"bob"[..]),
                "{what}: {}",
                r.status
            );
            assert!(!(200..300).contains(&r.status), "{what}: {}", r.status);
        },
    )
    .await;
}

const CORRECTION: &str = "Vol 1.curated.mokuro";

/// The disk does not remove that correction: a delete of its volume breaks off.
fn keeps_the_correction(op: &str, p: &std::path::Path) -> std::io::Result<()> {
    match op == "remove" && p.ends_with(CORRECTION) {
        true => Err(std::io::ErrorKind::PermissionDenied.into()),
        false => Ok(()),
    }
}

/// Whoever finishes a delete that broke off removes what that one left, and nothing that
/// another request puts in its place meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_correction_that_comes_while_a_delete_is_finished_stays() {
    let env = Env::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
    let locks = env.services.dav.write_locks().clone();
    let held_off = std::sync::atomic::AtomicUsize::new(0);
    at_each_step(
        &env,
        &rule,
        async |series| {
            std::fs::create_dir_all(env.lib(series)).unwrap();
            let v = format!("/mokuro-reader/{series}/Vol 1.cbz");
            assert_eq!(env.put("alice", &v, cbz(1)).await.status, 201);
            std::fs::write(env.lib(series).join(CORRECTION), b"{}").unwrap();
            *rule.lock() = Some(Box::new(keeps_the_correction));
            assert_eq!(env.delete("alice", &v).await.status, 403);
        },
        move |folder| {
            // As a MOVE onto it does.
            let file = folder.join(CORRECTION);
            let held = locks.try_lock(&file);
            let brings = held.is_some() && file.exists();
            if brings {
                std::fs::write(folder.join("new"), b"editor").unwrap();
                std::fs::rename(folder.join("new"), &file).unwrap();
            }
            brings
        },
        |brought, folder, r, what| {
            let left = std::fs::read(folder.join(CORRECTION)).ok();
            let what = format!("{what}: {}", r.status);
            if brought == Some(true) {
                assert_eq!(left.as_deref(), Some(&b"editor"[..]), "{what}");
            } else {
                assert_eq!((r.status, left), (204, None), "{what}");
                held_off.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        },
    )
    .await;
    assert!(held_off.into_inner() > 1);
}

/// The shapes of `/mokuro-reader/<folder>/<name>` that lead to the same file, that path first.
fn shapes(folder: &str, name: &str) -> [String; 11] {
    let (reader, rest) = ("mokuro-reader", format!("{folder}/{name}"));
    [
        format!("/{reader}/{rest}"),
        format!("//{reader}/{rest}"),
        format!("/./{reader}/{rest}"),
        format!("/%2F{reader}/{rest}"),
        format!("http://localhost:8080//{reader}/{rest}"),
        format!("/{reader}//{rest}"),
        format!("/{reader}/%2F{rest}"),
        format!("/{reader}/./{rest}"),
        format!("/{reader}/{folder}//{name}"),
        format!("/{reader}/{folder}/%2E/{name}"),
        format!("//{reader}/.//{folder}/.//{name}/."),
    ]
}

/// What is left of a volume is for who can delete the volume, and goes, however the path is
/// written and spelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_left_of_a_volume_is_the_same_in_every_shape_of_its_path() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
    // Alice had one of that name before Bob.
    let v = "/mokuro-reader/Shared/Vol 1.cbz";
    assert_eq!(env.put("alice", v, cbz(1)).await.status, 201);
    assert_eq!(env.delete("alice", v).await.status, 204);
    for folder in ["Shared", "SHARED", "Share\u{200b}d"] {
        for path in shapes(folder, "Vol 1.cbz") {
            assert_eq!(env.put("bob", v, cbz(1)).await.status, 201, "{path}");
            std::fs::write(env.lib("Shared").join(CORRECTION), b"{}").unwrap();
            *rule.lock() = Some(Box::new(keeps_the_correction));
            assert_eq!(env.delete("bob", v).await.status, 403, "{path}");
            *rule.lock() = None;
            for (user, status, left) in [("alice", 403, &[CORRECTION][..]), ("bob", 204, &[])] {
                let r = env.delete(user, &path).await;
                assert_eq!(r.status, status, "{user}, {path}: {}", r.text());
                assert_eq!(names(&env.lib("Shared")), left, "{user}, {path}");
            }
        }
    }
}

/// The library itself is never deleted, locked or changed, and nothing outside it is, whatever
/// the path of the request looks like.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_stays_in_the_library_in_every_shape_of_its_path() {
    let env = Env::new();
    let v = "/mokuro-reader/Shared/Vol 1.cbz";
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    assert_eq!(env.put("alice", v, cbz(1)).await.status, 201);
    for path in [
        "/mokuro-reader",
        "/mokuro-reader/.",
        "/mokuro-reader/./",
        "/mokuro-reader/%2E",
        "/mokuro-reader//",
        "//mokuro-reader/.",
        "/./mokuro-reader/./.",
    ] {
        for (method, body) in [("DELETE", ""), ("LOCK", LOCK), ("PROPPATCH", PROPS)] {
            let r = env.send("editor", method, path, &[], body.into()).await;
            assert_eq!(r.status, 403, "{method} {path}: {}", r.text());
        }
        for method in ["MOVE", "COPY"] {
            let onto = [("destination", path)];
            let r = env.send("editor", method, "/mokuro-reader/Shared", &onto, vec![]);
            let r = r.await;
            assert_eq!(r.status, 403, "{method} onto {path}: {}", r.text());
        }
        assert_eq!(names(&env.lib("Shared")), ["Vol 1.cbz"], "{path}");
    }

    // The correction of another account, and a file of no library.
    let edit = "/mokuro-reader/Shared/Vol 1.edit.mokuro";
    let r = env.put("reader", edit, br#"{"pages": []}"#.to_vec()).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("Vol 1.mokuro"), b"{}").unwrap();
    for folder in [
        env.storage.join("users/reader/edits/Shared"),
        outside.path().to_path_buf(),
    ] {
        let folder = std::fs::canonicalize(folder).unwrap();
        let there = names(&folder);
        assert_eq!(there.len(), 1);
        let path = folder.to_string_lossy().replace('\\', "/");
        for path in shapes(path.trim_start_matches('/'), "Vol 1.cbz") {
            for user in ["editor", "alice"] {
                let r = env.delete(user, &path).await;
                assert_eq!(names(&folder), there, "{user}, {path}: {}", r.status);
            }
        }
    }
}

const LOCK: &str = r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
const PROPS: &str = r#"<D:propertyupdate xmlns:D="DAV:"><D:set><D:prop><p xmlns="urn:x">1</p></D:prop></D:set></D:propertyupdate>"#;

/// A correction of one's own, and who makes a series, in every shape of the path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_is_the_same_in_every_shape_of_its_path() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let v = "/mokuro-reader/Shared/Vol 1.cbz";
    assert_eq!(env.put("alice", v, cbz(1)).await.status, 201);
    let edit = "Vol 1.edit.mokuro";
    let own = env.storage.join("users/reader/edits/Shared").join(edit);
    for path in shapes("Shared", edit).iter().chain(&shapes("SHARED", edit)) {
        let r = env.put("reader", path, br#"{"pages": []}"#.to_vec()).await;
        assert_eq!(r.status, 201, "{path}: {}", r.text());
        assert!(own.exists(), "{path}");
        let r = env.delete("reader", path).await;
        assert_eq!(r.status, 204, "{path}: {}", r.text());
        assert!(!own.exists(), "{path}");
    }
    for (nth, path) in [
        "/mokuro-reader/New0",
        "/mokuro-reader/./New1",
        "/mokuro-reader//New2",
        "/mokuro-reader/%2E/New3/",
        "//mokuro-reader/./New4/.",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(env.mkcol("bob", path).await.status, 201, "{path}");
        assert_eq!(env.owner(&format!("New{nth}")).as_deref(), Some("bob"));
    }
}

/// The lock of a file, or of its folder, holds in every shape of the path, that of a
/// `Destination` too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_holds_in_every_shape_of_a_path() {
    for locked in ["/mokuro-reader/Shared/Vol 1.cbz", "/mokuro-reader/Shared"] {
        let env = Env::new();
        std::fs::create_dir_all(env.lib("Shared")).unwrap();
        let from = "/mokuro-reader/Shared/Vol 2.cbz";
        for path in ["/mokuro-reader/Shared/Vol 1.cbz", from] {
            assert_eq!(env.put("alice", path, cbz(1)).await.status, 201);
        }
        let r = env.send("editor", "LOCK", locked, &[], LOCK.into()).await;
        assert_eq!(r.status, 200, "{}", r.text());
        for path in shapes("Shared", "Vol 1.cbz") {
            let to = enc(&path);
            let to = [("destination", to.as_str())];
            for r in [
                env.put("editor", &path, cbz(2)).await,
                env.delete("alice", &path).await,
                env.send("editor", "MOVE", from, &to, vec![]).await,
                env.send("editor", "COPY", from, &to, vec![]).await,
            ] {
                assert_eq!(r.status, 423, "{locked}, {path}: {}", r.text());
            }
        }
        assert_eq!(std::fs::read(env.lib("Shared/Vol 1.cbz")).unwrap(), cbz(1));
    }
}

/// Once its DELETE was let through, a volume that somebody else deletes meanwhile is gone for
/// its uploader, too: that is no question of who may delete it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_goes_during_its_delete_is_gone() {
    for name in ["V.cbz", "V.mokuro"] {
        let answers = deletes_meanwhile(name, Brought::Nothing).await;
        let mut went = answers.iter().flatten().skip_while(|code| **code == 403);
        assert!(went.clone().count() > 1, "{name}: {answers:?}");
        assert!(went.all(|code| *code == 204), "{name}: {answers:?}");
    }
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

/// What somebody removed by hand counts as deleted while the rest of the library is there, a
/// volume and then its series, as often as it is asked for. Bunko did not see it go: its
/// uploader, its id and the series' owner stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_removed_by_hand_counts_as_deleted() {
    let env = Env::new();
    let db = &env.services.db;
    for (series, volumes) in [("Mine", &["V1", "V2", "V3"][..]), ("Other", &["V1"])] {
        let folder = format!("/mokuro-reader/{series}");
        assert_eq!(env.mkcol("alice", &folder).await.status, 201);
        for v in volumes {
            let r = env.put("alice", &format!("{folder}/{v}.cbz"), cbz(2)).await;
            assert_eq!(r.status, 201, "{}", r.text());
            db.remember_volume_uuid(&format!("{series}/{v}.cbz"), &format!("{series}-{v}"))
                .unwrap();
        }
    }
    let uploads = || {
        let mut all = db.volume_uploads_by("alice").unwrap();
        all.sort();
        all
    };
    let (v1, v2) = ("/mokuro-reader/Mine/V1.cbz", "/mokuro-reader/Mine/V2.cbz");

    std::fs::remove_file(env.lib("Mine/V1.cbz")).unwrap();
    for user in ["alice", "editor"] {
        for path in [v1, "/mokuro-reader/Mine/V1.mokuro"] {
            let r = env.delete(user, path).await;
            assert_eq!(r.status, 204, "{user}, {path}: {}", r.text());
        }
    }
    assert_eq!(env.delete("bob", v1).await.status, 403);
    assert_eq!(uploads().len(), 4);

    // The series, with two volumes that are there.
    let r = env.delete("alice", "/mokuro-reader/Mine").await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(!env.lib("Mine").exists());
    assert_eq!(uploads(), ["Mine/V1.cbz", "Other/V1.cbz"]);
    // The folder is gone too now.
    let series = "/mokuro-reader/Mine/";
    for user in ["alice", "editor"] {
        for path in [series, "/mokuro-reader/Mine", v1, v2] {
            let r = env.delete(user, path).await;
            assert_eq!(r.status, 204, "{user}, {path}: {}", r.text());
        }
    }
    for path in [series, "/mokuro-reader/Mine", v1, v2] {
        assert_eq!(env.delete("bob", path).await.status, 403, "{path}");
    }
    assert_eq!(uploads(), ["Mine/V1.cbz", "Other/V1.cbz"]);
    let id = |rel| db.remembered_volume_uuid(rel).unwrap();
    assert_eq!(id("Mine/V1.cbz").as_deref(), Some("Mine-V1"));
    assert_eq!(id("Mine/V2.cbz"), None);
    assert_eq!(env.owner("Mine").as_deref(), Some("alice"));

    // Without the rest of the library nobody can say.
    let disk = Away::go(&env, "Other");
    for (user, path) in [("editor", v1), ("editor", series), ("alice", series)] {
        let r = env.delete(user, path).await;
        assert_eq!(r.status, 503, "{user}, {path}: {}", r.text());
    }
    disk.back();
    // A file of the series' name is not the series.
    std::fs::write(env.lib("Mine"), b"x").unwrap();
    assert_eq!(env.delete("alice", "/mokuro-reader/Mine").await.status, 403);
    assert!(env.lib("Mine").exists());
}

/// A volume that somebody renamed by hand, in letter case only or in how its letters are
/// written, is still the one Bunko knows, as is its series by any spelling: deleting it while
/// its disk is away is an error. When it is gone the delete counts, for the owner of the
/// series as for an editor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_was_renamed_by_hand_is_known_in_any_spelling() {
    for (recorded, listed) in [("Vol 1", "vol 1"), ("\u{304c} 1", "\u{304b}\u{3099} 1")] {
        let env = Env::new();
        for series in ["Mine", "Other"] {
            let folder = format!("/mokuro-reader/{series}");
            assert_eq!(env.mkcol("alice", &folder).await.status, 201);
            let r = env
                .put("alice", &format!("{folder}/{recorded}.cbz"), cbz(2))
                .await;
            assert_eq!(r.status, 201, "{}", r.text());
        }
        let file = |name: &str| env.lib(&format!("Mine/{name}.cbz"));
        std::fs::rename(file(recorded), file(listed)).unwrap();
        let answer = async |path: &str, status: u16| {
            for (user, status) in [("editor", status), ("alice", status), ("bob", 403)] {
                let r = env.delete(user, &format!("/mokuro-reader/{path}")).await;
                assert_eq!(r.status, status, "{user}, {path}: {}", r.text());
            }
        };

        let _disk = Away::go(&env, "Mine");
        std::fs::create_dir(env.lib("Mine")).unwrap();
        for name in [recorded, listed] {
            for suffix in ["cbz", "mokuro", "webp"] {
                answer(&format!("Mine/{name}.{suffix}"), 503).await;
            }
        }
        // The folder is gone too.
        std::fs::remove_dir(env.lib("Mine")).unwrap();
        let paths = ["Mine/", "mine/", "MINE", &format!("mine/{listed}.cbz")];
        for path in paths {
            answer(path, 204).await;
        }
        std::fs::rename(env.lib("Other"), env.storage.join("other")).unwrap();
        for path in paths {
            answer(path, 503).await;
        }
        // So Mokuro Reader asks before it deletes a series.
        for path in ["/mokuro-reader/Mine/", "/mokuro-reader/mine/"] {
            let depth = [("depth", "0")];
            let r = env
                .send("editor", "PROPFIND", path, &depth, Vec::new())
                .await;
            assert_eq!(r.status, 207, "{path}: {}", r.text());
        }
    }
}

/// With such a volume goes what Bunko recorded of it before it was renamed: its text and cover,
/// which Mokuro Reader asks for after the archive, are gone then, and so is the series.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_was_renamed_by_hand_goes_with_its_records() {
    for whole in [false, true] {
        let env = Env::new();
        let db = &env.services.db;
        let r = env.mkcol("editor", "/mokuro-reader/Mine").await;
        assert_eq!(r.status, 201, "{}", r.text());
        let r = env
            .put("editor", "/mokuro-reader/Mine/Vol 1.cbz", cbz(2))
            .await;
        assert_eq!(r.status, 201, "{}", r.text());
        db.remember_volume_uuid("Mine/Vol 1.cbz", "id-1").unwrap();
        db.record_ocr_sidecar(&bunko_db::OcrSidecar {
            sidecar_path: "Mine/Vol 1.mokuro".into(),
            volume_key: "Mine/Vol 1.cbz".into(),
            ..Default::default()
        })
        .unwrap();
        std::fs::rename(env.lib("Mine/Vol 1.cbz"), env.lib("Mine/vol 1.cbz")).unwrap();
        std::fs::rename(env.lib("Mine"), env.lib("mine")).unwrap();

        let files = ["mine/vol 1.cbz", "mine/vol 1.mokuro", "mine/vol 1.webp"];
        for path in if whole { &["mine"] } else { &files[..] } {
            let r = env
                .delete("editor", &format!("/mokuro-reader/{path}"))
                .await;
            assert_eq!(r.status, 204, "{path}: {}", r.text());
        }
        for series in ["Mine", "mine"] {
            assert_eq!(db.known_volumes(series).unwrap(), [], "whole: {whole}");
        }
    }
}

/// `volume` as another account's upload, with an id, an OCR record and a compiled entry.
fn record_all(db: &bunko_db::Database, volume: &str, user: &str) {
    db.record_volume_upload(volume, user).unwrap();
    db.remember_volume_uuid(volume, &format!("id of {volume}"))
        .unwrap();
    db.record_ocr_sidecar(&bunko_db::OcrSidecar {
        sidecar_path: volume.replace(".cbz", ".mokuro"),
        volume_key: volume.into(),
        ..Default::default()
    })
    .unwrap();
    db.put_cached_volume_entry(volume, "s", &Default::default(), 1, 2.0, "")
        .unwrap();
}

fn known(db: &bunko_db::Database, rel: &str) -> Vec<String> {
    let volumes = db.known_volumes(rel).unwrap().into_iter();
    volumes.map(|(volume, _)| volume).collect()
}

/// A volume that two accounts are recorded as the uploaders of, in two spellings, is one
/// volume: deleting it takes both records, and what is asked for after it is gone, whoever
/// deletes and whatever else is in the series.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_with_two_uploaders_goes_with_both_records() {
    let files = ["vol 1.cbz", "vol 1.mokuro", "vol 1.webp"];
    for user in ["editor", "bob"] {
        for (owned, more, whole) in [
            (true, false, false),
            (true, true, false),
            (true, true, true),
            (false, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let what = format!("{user}, bob's: {owned}, more: {more}, whole: {whole}");
            let env = Env::new();
            let db = &env.services.db;
            let series = "/mokuro-reader/mine";
            if owned {
                assert_eq!(env.mkcol("bob", series).await.status, 201, "{what}");
            } else {
                std::fs::create_dir(env.lib("mine")).unwrap();
            }
            for file in files.iter().chain(&["vol 2.cbz"][..usize::from(more)]) {
                std::fs::write(env.lib("mine").join(file), cbz(2)).unwrap();
            }
            record_all(db, "Mine/Vol 1.cbz", "alice");
            for volume in &["mine/vol 1.cbz", "mine/vol 2.cbz"][..1 + usize::from(more)] {
                record_all(db, volume, "bob");
            }

            for file in &files[..if whole { 0 } else { 3 }] {
                let r = env.delete(user, &format!("{series}/{file}")).await;
                assert_eq!(r.status, 204, "{what}, {file}: {}", r.text());
            }
            if !whole {
                assert_eq!(known(db, "Mine"), [""; 0], "{what}");
                assert_eq!(known(db, "mine").len(), usize::from(more), "{what}");
            }
            // Whoever does not own the series cannot delete it.
            let mut user = user;
            if user == "bob" && !owned {
                assert_eq!(env.delete(user, series).await.status, 403, "{what}");
                user = "editor";
            }
            let r = env.delete(user, series).await;
            assert_eq!(r.status, 204, "{what}: {}", r.text());
            assert!(!env.lib("mine").exists(), "{what}");
            for series in ["Mine", "mine"] {
                assert_eq!(known(db, series), [""; 0], "{what}, {series}");
            }
        }
    }
}

/// A volume that replaces such a one is its uploader's when that was moved there, and nobody's
/// when it was copied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_left_of_two_uploaders_when_their_volume_is_replaced() {
    for (method, owner) in [("MOVE", Some("bob")), ("COPY", None)] {
        let env = Env::new();
        let db = &env.services.db;
        for volume in ["mine/vol 1.cbz", "new/vol 1.cbz", "other/v.cbz"] {
            let file = env.lib(volume);
            std::fs::create_dir(file.parent().unwrap()).unwrap();
            std::fs::write(file, cbz(2)).unwrap();
        }
        record_all(db, "Mine/Vol 1.cbz", "alice");
        record_all(db, "mine/vol 1.cbz", "editor");
        record_all(db, "new/vol 1.cbz", "bob");
        let to = [("destination", "http://localhost:8080/mokuro-reader/mine")];
        let from = "/mokuro-reader/new";
        let r = env.send("editor", method, from, &to, Vec::new()).await;
        assert_eq!(r.status, 204, "{method}: {}", r.text());
        assert_eq!(known(db, "Mine"), [""; 0], "{method}");
        let uploader = db.get_volume_owner("mine/vol 1.cbz").unwrap();
        assert_eq!(uploader.as_deref(), owner, "{method}");
    }
}

/// Of a volume that was not deleted, or that somebody had removed by hand, no record goes,
/// whatever its spelling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_records_of_a_volume_stay_when_it_was_not_deleted() {
    let env = Env::new();
    let db = &env.services.db;
    for volume in ["mine/vol 1.cbz", "mine/vol 2.cbz", "other/v.cbz"] {
        let file = env.lib(volume);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, cbz(2)).unwrap();
        record_all(db, volume, "bob");
    }
    record_all(db, "Mine/Vol 1.cbz", "alice");
    let volume = "/mokuro-reader/mine/vol 1.cbz";
    let both = || {
        for volume in ["Mine/Vol 1.cbz", "mine/vol 1.cbz"] {
            assert_eq!(known(db, volume), [volume]);
            assert!(db.get_volume_owner_exact(volume).unwrap().is_some());
            assert!(db.remembered_volume_uuid(volume).unwrap().is_some());
        }
    };

    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, mounts) = disk::mount(&library, elsewhere.path(), false);
    *rule.lock() = Some(Box::new(|op, p| {
        match op == "remove" && p.ends_with("vol 1.cbz") {
            true => Err(std::io::ErrorKind::PermissionDenied.into()),
            false => Ok(()),
        }
    }));
    for user in ["editor", "bob"] {
        let r = env.delete(user, volume).await;
        assert!(r.status >= 400, "{user}: {} {}", r.status, r.text());
        both();
    }
    drop((rule, mounts));

    std::fs::remove_file(env.lib("mine/vol 1.cbz")).unwrap();
    for user in ["editor", "bob"] {
        let r = env.delete(user, volume).await;
        assert_eq!(r.status, 204, "{user}: {}", r.text());
        both();
    }
}

/// Every volume that Bunko has a record of, but for the one in `other`.
fn all_known(db: &bunko_db::Database) -> Vec<String> {
    let series = db.known_series().unwrap();
    let mut volumes: Vec<String> = series.iter().flat_map(|s| known(db, s)).collect();
    volumes.retain(|volume| volume != "other/v.cbz");
    volumes.sort();
    volumes
}

/// A library with `mine/vol 1.cbz`, which two accounts are recorded as the uploaders of in two
/// spellings, and others: one in that series, one in another, and two that are away.
fn with_two_uploaders() -> Env {
    let env = Env::new();
    let db = &env.services.db;
    for volume in ["mine/vol 1.cbz", "mine/vol 2.cbz", "other/v.cbz"] {
        let file = env.lib(volume);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, cbz(2)).unwrap();
    }
    for (volume, user) in [
        ("Mine/Vol 1.cbz", "alice"),
        ("mine/vol 1.cbz", "bob"),
        ("mine/vol 2.cbz", "editor"),
        ("Mine/Vol 9.cbz", "alice"),
        ("Away/Vol 7.cbz", "alice"),
    ] {
        record_all(db, volume, user);
    }
    env
}

/// A volume that has another name now is known by that one only: nothing stays under any
/// spelling of the old one. Every other volume keeps its records, one that is away too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renamed_volume_leaves_nothing_under_another_spelling() {
    let (one, two) = ("mine/vol 1.cbz", "mine/vol 2.cbz");
    for (from, to, volumes, uploader) in [
        (
            one,
            "mine/vol 1.digital.cbz",
            ["mine/vol 1.digital.cbz", two],
            "bob",
        ),
        (one, "other/vol 1.cbz", [two, "other/vol 1.cbz"], "bob"),
        // Onto another volume, which stays its uploader's.
        (one, two, [two, two], "editor"),
        // In letter case only.
        (one, "mine/VOL 1.cbz", ["mine/VOL 1.cbz", two], "bob"),
        ("mine", "MINE", ["MINE/vol 1.cbz", "MINE/vol 2.cbz"], "bob"),
        // The whole series: a new name, and that of one whose volume is away.
        ("mine", "new", ["new/vol 1.cbz", "new/vol 2.cbz"], "bob"),
        ("mine", "away", ["away/vol 1.cbz", "away/vol 2.cbz"], "bob"),
    ] {
        let env = with_two_uploaders();
        let db = &env.services.db;
        let at = |rel: &str| format!("/mokuro-reader/{rel}");
        let r = env.mv("editor", &at(from), &at(to)).await;
        assert!(matches!(r.status, 201 | 204), "{to}: {}", r.text());

        let mut left: Vec<&str> = volumes.to_vec();
        left.extend(["Away/Vol 7.cbz", "Mine/Vol 9.cbz"]);
        left.sort();
        left.dedup();
        assert_eq!(all_known(db), left, "{from} to {to}");
        let moved = volumes
            .iter()
            .find(|v| !v.contains("vol 2"))
            .unwrap_or(&two);
        let owner = db.get_volume_owner_exact(moved).unwrap();
        assert_eq!(owner.as_deref(), Some(uploader), "{from} to {to}");
        for volume in ["Away/Vol 7.cbz", "Mine/Vol 9.cbz"] {
            let owner = db.get_volume_owner_exact(volume).unwrap();
            assert_eq!(owner.as_deref(), Some("alice"), "{from} to {to}: {volume}");
        }
    }
}

/// So the series that its last volume was moved out of can go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_can_go_when_its_last_volume_was_moved_away() {
    let env = with_two_uploaders();
    let db = &env.services.db;
    std::fs::remove_file(env.lib("mine/vol 2.cbz")).unwrap();
    for volume in ["mine/vol 2.cbz", "Mine/Vol 9.cbz", "Away/Vol 7.cbz"] {
        db.forget_volume_upload(volume).unwrap();
        db.forget_volume_uuid(volume).unwrap();
        db.forget_ocr_sidecars_of_volume(volume).unwrap();
    }
    let (from, to) = (
        "/mokuro-reader/mine/vol 1.cbz",
        "/mokuro-reader/other/vol 1.cbz",
    );
    assert_eq!(env.mv("editor", from, to).await.status, 204);
    let r = env.delete("editor", "/mokuro-reader/mine").await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(!env.lib("mine").exists());
}

/// A rename that the disk refuses changes nothing: every record of the volume stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_records_of_a_volume_stay_when_it_was_not_renamed() {
    let env = with_two_uploaders();
    let db = &env.services.db;
    let before = all_known(db);
    let elsewhere = tempfile::tempdir().unwrap();
    let library = std::fs::canonicalize(env.storage.join("library")).unwrap();
    let (rule, _mounts) = disk::mount(&library, elsewhere.path(), false);
    *rule.lock() = Some(Box::new(|op, _| match op {
        "rename" => Err(std::io::ErrorKind::PermissionDenied.into()),
        _ => Ok(()),
    }));
    for (from, to) in [
        ("mine/vol 1.cbz", "mine/vol 3.cbz"),
        ("mine/vol 1.cbz", "mine/VOL 1.cbz"),
        ("mine", "new"),
        ("mine", "MINE"),
    ] {
        let at = |rel: &str| format!("/mokuro-reader/{rel}");
        let r = env.mv("editor", &at(from), &at(to)).await;
        assert!(r.status >= 400, "{to}: {} {}", r.status, r.text());
        assert_eq!(all_known(db), before, "{to}");
        for (volume, user) in [("Mine/Vol 1.cbz", "alice"), ("mine/vol 1.cbz", "bob")] {
            let owner = db.get_volume_owner_exact(volume).unwrap();
            assert_eq!(owner.as_deref(), Some(user), "{to}: {volume}");
        }
    }
}

/// `Vol 1.digital.mokuro` can be the text of `Vol 1.digital.cbz` or a layer of `Vol 1.cbz`.
/// While the disk of either is away, nobody hears that it was deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_text_of_a_volume_with_a_dotted_name_is_known_while_it_is_away() {
    for volume in ["Vol 1.digital", "Vol.one", "Vol 1", "vol 1.DIGITAL"] {
        let env = Env::new();
        for series in ["Mine", "Other", "Third"] {
            let folder = format!("/mokuro-reader/{series}");
            assert_eq!(env.mkcol("alice", &folder).await.status, 201);
            let r = env
                .put("alice", &format!("{folder}/{volume}.cbz"), cbz(2))
                .await;
            assert_eq!(r.status, 201, "{}", r.text());
        }
        let stem = if volume == "Vol.one" {
            volume
        } else {
            "Vol 1.digital"
        };
        let away = async |when: &str| {
            for user in ["editor", "alice"] {
                for suffix in ["mokuro", "mokuro.gz"] {
                    let path = format!("/mokuro-reader/Mine/{stem}.{suffix}");
                    let r = env.delete(user, &path).await;
                    let what = format!("{volume}, {when}: {user}, {path}");
                    assert_eq!(r.status, 503, "{what}: {}", r.text());
                }
            }
        };
        let disk = Away::go(&env, "Mine");
        std::fs::create_dir(env.lib("Mine")).unwrap();
        away("the series away").await;
        disk.back();
        let disk = Away::go(&env, "");
        std::fs::create_dir(env.lib("")).unwrap();
        away("the library away").await;
        disk.back();
        assert!(env.lib(&format!("Mine/{volume}.cbz")).exists());
    }
}

/// Having deleted a volume with a dotted name says nothing about somebody else's of that name,
/// nor about the volume whose layer its text could be.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_volume_with_a_dotted_name_gives_no_right_over_anothers() {
    for his in ["V1.digital", "V1"] {
        let env = Env::new();
        std::fs::create_dir_all(env.lib("Shared")).unwrap();
        let path = |file: &str| format!("/mokuro-reader/Shared/{file}");
        for (user, v) in [("alice", "V1.digital"), ("alice", "V2")] {
            let r = env.put(user, &path(&format!("{v}.cbz")), cbz(2)).await;
            assert_eq!(r.status, 201, "{}", r.text());
        }
        for suffix in ["cbz", "mokuro", "webp"] {
            let r = env
                .delete("alice", &path(&format!("V1.digital.{suffix}")))
                .await;
            assert_eq!(r.status, 204, "{suffix}: {}", r.text());
        }
        let file = format!("{his}.cbz");
        assert_eq!(env.put("bob", &path(&file), cbz(3)).await.status, 201);
        let disk = Away::go(&env, &format!("Shared/{file}"));
        for suffix in ["mokuro", "mokuro.gz"] {
            let r = env
                .delete("alice", &path(&format!("V1.digital.{suffix}")))
                .await;
            assert_eq!(r.status, 403, "{his}, {suffix}: {}", r.text());
        }
        disk.back();
        assert_eq!(env.delete("bob", &path(&file)).await.status, 204);
    }
}

/// `Vol 1.cbz` and `Vol 1.digital.cbz` are two volumes: deleting one leaves the other, its
/// files and its records, whether that is listed or away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_leaves_the_one_with_a_longer_or_shorter_name() {
    let both = ["Vol 1", "Vol 1.digital"];
    for (gone, stays) in [(both[0], both[1]), (both[1], both[0])] {
        for away in [false, true] {
            let what = format!("{gone} deleted, the other away: {away}");
            let env = Env::new();
            let db = &env.services.db;
            assert_eq!(env.mkcol("editor", "/mokuro-reader/Mine").await.status, 201);
            for v in both {
                for suffix in ["cbz", "mokuro", "webp"] {
                    std::fs::write(env.lib(&format!("Mine/{v}.{suffix}")), cbz(2)).unwrap();
                }
                record_all(db, &format!("Mine/{v}.cbz"), "editor");
                // A record in another spelling.
                record_all(db, &format!("mine/{v}.cbz"), "alice");
            }
            let disk = away.then(|| Away::go(&env, &format!("Mine/{stays}.cbz")));
            let r = env
                .delete("editor", &format!("/mokuro-reader/Mine/{gone}.cbz"))
                .await;
            assert_eq!(r.status, 204, "{what}: {}", r.text());
            for series in ["Mine", "mine"] {
                let volume = format!("{series}/{stays}.cbz");
                assert_eq!(known(db, series), [volume.as_str()], "{what}");
                assert!(db.get_volume_owner_exact(&volume).unwrap().is_some());
                assert!(db.remembered_volume_uuid(&volume).unwrap().is_some());
            }
            if let Some(disk) = disk {
                disk.back();
            } else {
                let mut left = ["cbz", "mokuro", "webp"].map(|s| format!("{stays}.{s}"));
                left.sort();
                assert_eq!(names(&env.lib("Mine")), left, "{what}");
            }
        }
    }
}

/// In a series that nobody owns, whoever uploaded a volume deletes it as long as Bunko has a
/// record of that, also when somebody removed its archive by hand and left its text and cover.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_uploader_deletes_a_volume_that_was_removed_by_hand() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let path = |file: &str| format!("/mokuro-reader/Shared/{file}");
    for (user, v) in [("alice", "V1"), ("alice", "V2"), ("bob", "V3")] {
        let r = env.put(user, &path(&format!("{v}.cbz")), cbz(2)).await;
        assert_eq!(r.status, 201, "{}", r.text());
    }
    assert_eq!(env.owner("Shared"), None);
    std::fs::remove_file(env.lib("Shared/V1.cbz")).unwrap();
    let left = ["V1.mokuro", "V1.webp"];
    for name in left {
        std::fs::write(env.lib(&format!("Shared/{name}")), b"{}").unwrap();
    }
    // What nobody uploaded is nobody's.
    for (user, files) in [
        ("bob", &["V1.cbz", "V1.mokuro", "V1.webp", "V2.cbz"][..]),
        ("alice", &["V3.cbz", "V4.cbz", "V4.mokuro", "notes.txt"]),
    ] {
        for file in files {
            let r = env.delete(user, &path(file)).await;
            assert_eq!(r.status, 403, "{user}, {file}: {}", r.text());
        }
    }
    // As Mokuro Reader sends them; the second time nothing is there any more.
    for time in ["first", "second"] {
        for file in ["V1.mokuro", "V1.webp", "V1.cbz"] {
            let r = env.delete("alice", &path(file)).await;
            assert_eq!(r.status, 204, "{file}, {time} time: {}", r.text());
        }
    }
    assert_eq!(names(&env.lib("Shared")), ["V2.cbz", "V3.cbz"]);
    assert_eq!(
        env.services.db.volume_uploads_by("alice").unwrap().len(),
        2,
        "nothing is forgotten"
    );
    // Not when nobody can say whether it is gone.
    std::fs::remove_file(env.lib("Shared/V2.cbz")).unwrap();
    std::fs::remove_file(env.lib("Shared/V3.cbz")).unwrap();
    for file in ["V1.cbz", "V2.cbz"] {
        let r = env.delete("alice", &path(file)).await;
        assert_eq!(r.status, 503, "{file}: {}", r.text());
    }
}

/// A text that can be of another volume, which Bunko knows and the library does not list now,
/// stays when the volume with the shorter name goes. That one's uploader is done all the same,
/// also when the DELETE broke off first, and hears so again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_uploader_deletes_a_volume_beside_the_text_of_one_that_is_away() {
    let (at, text) = ("/mokuro-reader/Shared/V1.cbz", "V1.digital.mokuro");
    for breaks_off in [false, true] {
        let env = Env::new();
        std::fs::create_dir_all(env.lib("Shared")).unwrap();
        for volume in [at, "/mokuro-reader/Shared/V2.cbz"] {
            assert_eq!(env.put("alice", volume, cbz(2)).await.status, 201);
        }
        let db = &env.services.db;
        db.record_volume_upload("Shared/V1.digital.cbz", "bob")
            .unwrap();
        for name in [text, "V1.curated.mokuro"] {
            std::fs::write(env.lib("Shared").join(name), b"{}").unwrap();
        }
        if breaks_off {
            let elsewhere = tempfile::tempdir().unwrap();
            let _refusing = refusing(&env, elsewhere.path(), "V1.curated.mokuro");
            assert_eq!(env.delete("alice", at).await.status, 403);
            assert!(!env.lib("Shared/V1.cbz").exists());
        }
        for time in ["first", "second"] {
            let r = env.delete("alice", at).await;
            assert_eq!(r.status, 204, "{breaks_off}, {time} time: {}", r.text());
            assert_eq!(names(&env.lib("Shared")), [text, "V2.cbz"], "{breaks_off}");
        }
        assert_eq!(env.delete("bob", at).await.status, 403, "{breaks_off}");
        assert_eq!(known(db, "Shared/V1.digital.cbz").len(), 1, "{breaks_off}");
    }
}

/// Mokuro Reader deletes a volume's archive and then its text and cover, which went with it.
/// Whoever uploaded the volume to a series of somebody else's hears of all three that they are
/// gone, and gets no right over what others have or put there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_uploader_deletes_a_volume_archive_first() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib("Shared")).unwrap();
    let path = |file: &str| format!("/mokuro-reader/Shared/{file}");
    let upload = async |user: &str, v: &str| {
        let r = env.put(user, &path(&format!("{v}.cbz")), cbz(2)).await;
        assert_eq!(r.status, 201, "{}", r.text());
    };
    let refused = async |user: &str, files: &[&str]| {
        for file in files {
            let r = env.delete(user, &path(file)).await;
            assert_eq!(r.status, 403, "{user}, {file}: {}", r.text());
        }
    };
    for (user, v) in [("alice", "V1"), ("alice", "V2"), ("bob", "V3")] {
        upload(user, v).await;
    }
    std::fs::write(env.lib("Shared/V1.webp"), b"x").unwrap();
    for file in ["V1.cbz", "V1.mokuro", "V1.webp", "V1.mokuro.gz", "v1.cbz"] {
        let r = env.delete("alice", &path(file)).await;
        assert_eq!(r.status, 204, "{file}: {}", r.text());
    }
    assert_eq!(names(&env.lib("Shared")), ["V2.cbz", "V3.cbz"]);
    refused("bob", &["V1.cbz", "V1.mokuro", "V1.webp"]).await;
    refused(
        "alice",
        &["V3.mokuro", "V4.mokuro", "V1", "V1.txt", "V1.hayai.mokuro"],
    )
    .await;
    // Somebody else's text of that name.
    std::fs::write(env.lib("Shared/V1.mokuro"), b"{}").unwrap();
    refused("alice", &["V1.mokuro"]).await;
    std::fs::remove_file(env.lib("Shared/V1.mokuro")).unwrap();
    // Somebody else's volume of that name, there or removed by hand.
    upload("bob", "V1").await;
    refused("alice", &["V1.cbz", "V1.mokuro", "V1.webp"]).await;
    std::fs::remove_file(env.lib("Shared/V1.cbz")).unwrap();
    let every = ["V1.cbz", "V1.mokuro", "V1.webp", "v1.cbz", "v1.mokuro"];
    refused("alice", &every).await;
    // Whatever other volume has its id.
    for v in ["V1", "V3"] {
        let db = &env.services.db;
        db.remember_volume_uuid(&format!("Shared/{v}.cbz"), "id-1")
            .unwrap();
    }
    refused("alice", &every).await;
    assert_eq!(env.delete("bob", &path("V1.mokuro")).await.status, 204);
    // Nor what somebody else deleted, although the account uploaded it.
    upload("alice", "V5").await;
    assert_eq!(env.delete("editor", &path("V5.cbz")).await.status, 204);
    refused("alice", &["V5.cbz", "V5.mokuro", "V5.webp"]).await;
}

/// Mokuro Reader deletes a series that does not go whole file by file, each archive first.
/// What belongs to the last volume is no error then, in the only series there is, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_goes_file_by_file_to_the_last_one() {
    let env = Env::new();
    assert_eq!(env.mkcol("editor", "/mokuro-reader/S").await.status, 201);
    let path = |file: &str| format!("/mokuro-reader/S/{file}");
    for v in ["V1", "V2"] {
        let r = env.put("editor", &path(&format!("{v}.cbz")), cbz(2)).await;
        assert_eq!(r.status, 201, "{}", r.text());
        for suffix in ["mokuro", "webp"] {
            std::fs::write(env.lib(&format!("S/{v}.{suffix}")), b"{}").unwrap();
        }
    }
    for v in ["V1", "V2"] {
        for suffix in ["cbz", "mokuro", "webp"] {
            let file = format!("{v}.{suffix}");
            let r = env.delete("editor", &path(&file)).await;
            assert_eq!(r.status, 204, "{file}: {}", r.text());
        }
    }
    assert_eq!(names(&env.lib("S")), Vec::<String>::new());
}

/// A series folder whose volumes were moved away over WebDAV goes. One whose only volume was
/// taken out by hand is refused: an empty folder can be where a disk belongs.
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
        // A look finds the series by any spelling. The folder can be made all the same.
        let depth: &[(&str, &str)] = &[("depth", "0")];
        let r = env
            .send("editor", "PROPFIND", &meanwhile, depth, vec![])
            .await;
        assert_eq!(r.status, 207, "{sent}: {}", r.text());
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
