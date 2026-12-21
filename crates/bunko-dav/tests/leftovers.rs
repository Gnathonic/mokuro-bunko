//! What a client or a hard stop leaves behind: temporary files of cut-short writes,
//! locks, properties, corrections and the folders they were in.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bunko_dav::leftovers::{self, LEFTOVER_AGE};
use bunko_dav::{DavConfig, HistoryLimits, corrections_without_volume};
use common::Env;

const DAY: Duration = Duration::from_secs(24 * 3600);
const VOL: &str = "/mokuro-reader/series/vol1.cbz";
const EDIT: &str = "/mokuro-reader/series/vol1.edit.mokuro";

/// `path` with ten bytes, last written `age` ago.
fn old(path: PathBuf, age: Duration) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"0123456789").unwrap();
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
    path
}

fn start(env: &Env) {
    env.dav.overlays().start_walk(true);
    env.dav.overlays().sweep_users();
}

fn left_in(root: &Path) -> usize {
    let mut n = 0;
    leftovers::walk(root, &mut |p| {
        n += usize::from(leftovers::left(p).is_some())
    });
    n
}

#[tokio::test]
async fn a_start_removes_what_cut_short_writes_left_and_nothing_else() {
    let env = Env::new();
    let users = env.base.join("users/reader");
    let ours = |round: u8| {
        let upload = |name: &str| leftovers::upload_name(name, [round, 1, 2, 3, 4, 5]);
        [
            env.lib(&upload("top.cbz")),
            env.lib("series").join(upload("vol2.cbz")),
            env.lib("series").join(leftovers::copy_name("vol3.cbz")),
            env.lib("series")
                .join(leftovers::ocr_result_name("vol1.mokuro")),
            env.lib("series")
                .join(leftovers::ocr_rename_name("vol1.mokuro")),
            env.lib("series")
                .join(leftovers::ocr_upgrade_name("vol1.mokuro")),
            env.lib("series").join(leftovers::cover_name("vol1.webp")),
            env.lib("series/.series.json.compile-abcd1234.tmp"),
            users.join(upload("volume-data.json")),
            users.join("history/dev").join(upload("a.events")),
            users.join("edits/series").join(upload("vol1.edit.mokuro")),
        ]
    };
    let kept = [
        // In progress, or of a clock that was wrong.
        old(
            env.lib("series/.vol4.cbz.upload-0123456789ab.tmp"),
            Duration::from_secs(60),
        ),
        // The file of an interrupted case-only rename: the user's own.
        old(env.lib(".bunko-case-0123456789ab-vol.cbz"), 2 * DAY),
        old(
            env.lib("series/.bunko-case-0123456789ab-v.upload-1.tmp"),
            2 * DAY,
        ),
        // The owner's own.
        old(env.lib("series/notes.tmp"), 9 * DAY),
        old(env.lib("series/.vol1.cbz.upload-notes.tmp"), 9 * DAY),
        old(env.lib("series/vol1.webp.tmp"), 9 * DAY),
        old(env.lib("series/.vol1.part"), 9 * DAY),
    ];
    let future = old(
        env.lib("series/.vol5.cbz.upload-0123456789ab.tmp"),
        Duration::ZERO,
    );
    let file = std::fs::File::options().write(true).open(&future).unwrap();
    file.set_modified(SystemTime::now() + 9 * DAY).unwrap();
    // A folder with such a name.
    let inside = old(env.lib("series/.d.upload-0123456789ab.tmp/v.cbz"), 9 * DAY);
    #[cfg(unix)]
    let link = {
        let link = env.lib("series/.l.cbz.upload-0123456789ab.tmp");
        std::os::unix::fs::symlink(env.lib("series/vol1.cbz"), &link).unwrap();
        link
    };

    for rounds in [1, 3] {
        for round in 0..rounds {
            for path in ours(round) {
                old(path, LEFTOVER_AGE + Duration::from_secs(60));
            }
        }
        // Counting only (a cloud library, doctor) removes nothing.
        env.dav.overlays().start_walk(false);
        assert!(left_in(&env.lib("")) >= 8);
        start(&env);
        assert_eq!(left_in(&env.lib("")), 0);
        assert_eq!(left_in(&env.base.join("users")), 0);
    }
    for path in kept.iter().chain([&future, &inside]) {
        assert!(path.exists(), "{}", path.display());
    }
    #[cfg(unix)]
    assert!(link.symlink_metadata().is_ok());
    assert!(env.lib("series/vol1.cbz").exists());
    assert_eq!(env.dav.write_locks().held_count(), 0);
}

/// A writer that is there holds the write lock of the file it makes.
#[tokio::test]
async fn a_start_leaves_the_temporary_file_of_a_name_being_written() {
    let env = Env::new();
    let temp = old(env.lib("series/.vol2.cbz.upload-0123456789ab.tmp"), 2 * DAY);
    let writing = env
        .dav
        .write_locks()
        .try_lock(&env.lib("series/vol2.cbz"))
        .unwrap();
    start(&env);
    assert!(temp.exists());
    drop(writing);
    start(&env);
    assert!(!temp.exists());
}

/// What an upload left counted against the account's reading history for good.
#[tokio::test]
async fn a_start_gives_the_history_its_room_back() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let config = DavConfig {
        history: HistoryLimits {
            max_file_bytes: 100,
            max_total_bytes: 15,
        },
        ..Default::default()
    };
    let env = Env::with_config(dir, base, config);
    old(
        env.base
            .join("users/reader/history/dev/.a.events.upload-0123456789ab.tmp"),
        2 * DAY,
    );
    let put = || {
        env.req(
            Some("reader"),
            "PUT",
            "/mokuro-reader/history/dev/b.events",
            &[],
            b"0123456789",
        )
    };
    assert_eq!(put().await.code(), 507);
    start(&env);
    assert_eq!(put().await.code(), 201);
}

const LOCK: &str = r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>OWNER</D:owner></D:lockinfo>"#;

#[tokio::test]
async fn a_lock_ends_and_no_account_takes_every_place() {
    let env = Env::new();
    let lock = |user: &'static str, owner: String| {
        let body = LOCK.replace("OWNER", &owner);
        let env = &env;
        async move {
            let headers = [("depth", "0"), ("timeout", "Infinite")];
            env.req(Some(user), "LOCK", VOL, &headers, body.as_bytes())
                .await
        }
    };
    let long = lock("admin", "&amp;".repeat(2000)).await;
    assert_eq!(long.code(), 400, "{}", long.text());
    for n in 0..100 {
        let r = lock("admin", "me".into()).await;
        assert_eq!(r.code(), 200, "{n}: {}", r.text());
        assert!(!r.text().contains("Infinite"), "{}", r.text());
    }
    assert_eq!(lock("admin", "me".into()).await.code(), 507);
    assert_eq!(lock("editor", "me".into()).await.code(), 200);
}

fn note(value: &str) -> String {
    format!(
        r#"<D:propertyupdate xmlns:D="DAV:" xmlns:x="urn:x"><D:set><D:prop><x:note>{value}</x:note></D:prop></D:set></D:propertyupdate>"#
    )
}

#[tokio::test]
async fn a_property_is_short_and_leaves_with_its_file() {
    let env = Env::new();
    let set = |value: String| {
        let env = &env;
        async move {
            env.req(
                Some("admin"),
                "PROPPATCH",
                VOL,
                &[],
                note(&value).as_bytes(),
            )
            .await
            .text()
        }
    };
    let long = set("x".repeat(5000)).await;
    assert!(long.contains("507"), "{long}");
    let short = set("mine".into()).await;
    assert!(short.contains("200 OK"), "{short}");

    let to = [("destination", "/mokuro-reader/series/vol9.cbz")];
    let moved = env.req(Some("admin"), "MOVE", VOL, &to, b"").await;
    assert_eq!(moved.code(), 204, "{}", moved.text());
    std::fs::write(env.lib("series/vol1.cbz"), b"another").unwrap();
    let ask =
        br#"<D:propfind xmlns:D="DAV:" xmlns:x="urn:x"><D:prop><x:note/></D:prop></D:propfind>"#;
    let found = env
        .req(Some("admin"), "PROPFIND", VOL, &[("depth", "0")], ask)
        .await
        .text();
    assert!(!found.contains("mine"), "{found}");
}

fn layer(len: usize) -> Vec<u8> {
    let mut body = br#"{"pages":[],"t":""#.to_vec();
    body.resize(len - 2, b'x');
    body.extend_from_slice(b"\"}");
    body
}

#[tokio::test]
async fn one_accounts_corrections_have_a_limit_together() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let config = DavConfig {
        max_edits_bytes: 250,
        ..Default::default()
    };
    let env = Env::with_config(dir, base, config);
    std::fs::create_dir_all(env.lib("series")).unwrap();
    std::fs::write(env.lib("series/vol1.cbz"), b"volume").unwrap();
    let put = |user: &'static str, n: u32, headers: &'static [(&str, &str)], len: usize| {
        let env = &env;
        async move {
            let path = format!("/mokuro-reader/series/vol1.edit-{n}.mokuro");
            let r = env
                .req(Some(user), "PUT", &path, headers, &layer(len))
                .await;
            (r.code(), r.text())
        }
    };
    assert_eq!(put("reader", 2, &[], 100).await.0, 201);
    assert_eq!(put("reader", 3, &[], 100).await.0, 201);
    let (code, text) = put("reader", 4, &[], 100).await;
    assert_eq!(code, 507, "{text}");
    assert!(
        text.contains("corrections are limited to 250 bytes"),
        "{text}"
    );
    // Without a stated length, from the body.
    assert_eq!(
        put("reader", 4, &[("content-length", "")], 100).await.0,
        507
    );
    // Replacing one counts the difference; another account has its own room.
    assert_eq!(put("reader", 3, &[], 150).await.0, 204);
    assert_eq!(put("editor", 2, &[], 100).await.0, 201);

    // A copy counts as an upload does, and one refused leaves what was there.
    let copy = |to: &'static str| {
        let env = &env;
        async move {
            let from = "/mokuro-reader/series/vol1.edit-3.mokuro";
            env.req(Some("reader"), "COPY", from, &[("destination", to)], b"")
                .await
        }
    };
    let refused = copy("/mokuro-reader/series/vol1.edit-9.mokuro").await;
    assert_eq!(refused.code(), 507, "{}", refused.text());
    let refused = copy("/mokuro-reader/series/vol1.edit-2.mokuro").await;
    assert_eq!(refused.code(), 507, "{}", refused.text());
    let edits = env.base.join("users/reader/edits/series");
    assert_eq!(
        std::fs::read(edits.join("vol1.edit-2.mokuro")).unwrap(),
        layer(100)
    );
    assert_eq!(std::fs::read_dir(&edits).unwrap().count(), 2);
    // A smaller file makes the room.
    assert_eq!(put("reader", 3, &[], 60).await.0, 204);
    let copied = copy("/mokuro-reader/series/vol1.edit-9.mokuro").await;
    assert_eq!(copied.code(), 201, "{}", copied.text());
}

/// The folders corrections were in go with the last of them, up to `edits` itself.
#[tokio::test]
async fn a_correction_takes_its_emptied_folders_with_it() {
    let env = Env::new();
    let edits = env.base.join("users/reader/edits");
    let prepare = |rel: &str| {
        std::fs::create_dir_all(env.lib(rel)).unwrap();
        std::fs::write(env.lib(rel).join("v.cbz"), b"volume").unwrap();
        old(edits.join(rel).join("v.edit.mokuro"), Duration::ZERO);
    };
    let count = || std::fs::read_dir(&edits).unwrap().count();
    let admin = |method: &'static str, path: &'static str, to: &'static str| {
        let env = &env;
        async move {
            let to = [("destination", to)];
            let headers = if to[0].1.is_empty() {
                &to[..0]
            } else {
                &to[..]
            };
            let r = env.req(Some("admin"), method, path, headers, b"").await;
            assert_eq!(r.code() / 100, 2, "{method} {path}: {}", r.text());
        }
    };
    for rounds in [1, 3] {
        for _ in 0..rounds {
            // The volume, its folder, and the correction itself are deleted.
            prepare("A/B/C");
            admin("DELETE", "/mokuro-reader/A/B/C/v.cbz", "").await;
            assert_eq!(count(), 0);
            prepare("A/B/C");
            admin("DELETE", "/mokuro-reader/A/B/C/", "").await;
            assert_eq!(count(), 0);
            prepare("A/B/C");
            let own = "/mokuro-reader/A/B/C/v.edit.mokuro";
            let r = env.req(Some("reader"), "DELETE", own, &[], b"").await;
            assert_eq!(r.code(), 204, "{}", r.text());
            assert_eq!(count(), 0);
            // Moved: the old place goes, the new one stays.
            prepare("A/B/C");
            admin(
                "MOVE",
                "/mokuro-reader/A/B/C/v.cbz",
                "/mokuro-reader/series/w.cbz",
            )
            .await;
            assert!(edits.join("series/w.edit.mokuro").exists());
            assert_eq!(count(), 1);
            admin("DELETE", "/mokuro-reader/series/w.cbz", "").await;
            assert_eq!(count(), 0);
        }
    }
}

#[tokio::test]
async fn corrections_of_a_volume_that_is_gone_are_reported() {
    let env = Env::new();
    let (library, users) = (env.lib(""), env.base.join("users"));
    let r = env.req(Some("reader"), "PUT", EDIT, &[], &layer(50)).await;
    assert_eq!(r.code(), 201, "{}", r.text());
    assert_eq!(corrections_without_volume(&library, &users), []);
    std::fs::rename(env.lib("series/vol1.cbz"), env.lib("series/x.cbz")).unwrap();
    let gone = [("reader".to_string(), "series/vol1.edit.mokuro".to_string())];
    assert_eq!(corrections_without_volume(&library, &users), gone);
    std::fs::remove_dir_all(env.lib("series")).unwrap();
    assert_eq!(corrections_without_volume(&library, &users), gone);
    // Nothing is gone from a library that is not there.
    for name in ["manga1.cbz", "manga2.cbz"] {
        std::fs::remove_file(env.lib(name)).unwrap();
    }
    assert_eq!(corrections_without_volume(&library, &users), []);
    start(&env);
    assert!(users.join("reader/edits/series/vol1.edit.mokuro").exists());
}
