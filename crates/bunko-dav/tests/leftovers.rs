//! What a client or a hard stop leaves behind: temporary files of cut-short writes,
//! locks, properties, corrections and the folders they were in.

#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bunko_dav::leftovers::{self, Inventory, LEFTOVER_AGE};
use bunko_dav::{DavConfig, HistoryLimits, corrections_without_volume};
use common::Env;
use futures_util::StreamExt;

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

/// As if Bunko had been writing `temp` when it stopped.
fn on_record(env: &Env, temp: &Path) {
    let users = env.base.join("users");
    Inventory::new(env.base.join("unfinished"), env.lib(""), users)
        .record(temp)
        .keep();
}

fn records(env: &Env) -> usize {
    std::fs::read_dir(env.base.join("unfinished")).map_or(0, |d| d.count())
}

/// A PUT whose body stops half way, and then the whole server: its future is never
/// polled nor dropped again. The new server, and the staging file left.
async fn hard_stop(env: Env, user: &str, path: &str) -> (Env, PathBuf) {
    let before = files(&env.base);
    let body = futures_util::stream::iter([Ok::<_, std::io::Error>("half")])
        .chain(futures_util::stream::pending());
    let req = http::Request::builder()
        .method("PUT")
        .uri(path)
        .header("host", "localhost")
        .header("content-length", "10")
        .body(axum::body::Body::from_stream(body))
        .unwrap();
    let ctx = env.ctx(Some(user));
    let mut put = Box::pin(async { env.dav.handle(req, ctx).await });
    let temp = loop {
        assert!(futures_util::poll!(&mut put).is_pending(), "{path}");
        let new = files(&env.base);
        if let Some((temp, _)) = new
            .iter()
            .find(|(p, bytes)| !before.contains_key(*p) && *bytes == b"half")
        {
            break temp.clone();
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    std::mem::forget(put);
    let Env { dir, base, .. } = env;
    let env = Env::with_base(dir, base);
    let file = std::fs::File::options().write(true).open(&temp).unwrap();
    file.set_modified(SystemTime::now() - 2 * DAY).unwrap();
    (env, temp)
}

fn start(env: &Env) {
    env.dav.overlays().start_walk(true);
    env.dav.overlays().sweep_users();
}

/// Every file below `root` (a link as such), with its bytes.
fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let meta = path.symlink_metadata().unwrap();
        if meta.is_symlink() {
            out.insert(path.clone(), b"a link".to_vec());
        } else if meta.is_dir() {
            out.extend(files(&path));
        } else {
            out.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    out
}

/// What each writer left, where it writes, goes; every other file stays as it is.
#[tokio::test]
async fn a_start_removes_what_cut_short_writes_left_and_nothing_else() {
    let env = Env::new();
    let users = env.base.join("users/reader");
    let series = env.lib("series");
    let upload = |name: &str, round: u8| leftovers::upload_name(name, [round, 1, 2, 3, 4, 5]);
    let ours = |round: u8| {
        [
            env.lib(&upload("top.cbz", round)),
            env.lib(".catalog.json.compile-abcd1234.tmp"),
            series.join(upload("vol2.cbz", round)),
            series.join(leftovers::cover_name([round; 8])),
            series.join(".series.json.compile-abcd1234.tmp"),
            users.join(upload("volume-data.json", round)),
            users.join("history/dev").join(upload("a.events", round)),
            users
                .join("edits/series")
                .join(upload("vol1.edit.mokuro", round)),
        ]
    };
    // Not on record: Bunko cannot know that it made them.
    old(series.join(upload("vol2.cbz", 99)), 9 * DAY);
    old(users.join(upload("volume-data.json", 99)), 9 * DAY);
    old(
        series.join(leftovers::ocr_rename_name("vol1.mokuro")),
        9 * DAY,
    );
    old(
        series.join(leftovers::ocr_upgrade_name("vol1.mokuro")),
        9 * DAY,
    );
    // In progress: a minute old, or a copy that carries the time of its source.
    let young = upload("vol4.cbz", 0);
    on_record(&env, &old(series.join(young), Duration::from_secs(60)));
    let copy = leftovers::copy_name("vol3.cbz");
    on_record(&env, &old(series.join(copy), 9 * DAY));
    old(
        series.join(leftovers::ocr_result_name("vol1.mokuro")),
        9 * DAY,
    );
    // From a clock that was wrong.
    let future = old(series.join(upload("vol5.cbz", 0)), Duration::ZERO);
    let file = std::fs::File::options().write(true).open(&future).unwrap();
    file.set_modified(SystemTime::now() + 9 * DAY).unwrap();
    // The files of interrupted case-only renames, and the owner's own.
    for name in [
        ".bunko-case-0123456789ab-vol.cbz",
        ".bunko-case-0123456789ab-v.upload-0123456789ab.tmp",
        "notes.tmp",
        ".vol1.cbz.upload-notes.tmp",
        "vol1.webp.tmp",
        ".vol1.part",
        ".d.upload-0123456789ab.tmp/v.cbz",
    ] {
        old(series.join(name), 9 * DAY);
    }
    // Bunko's names in folders where it makes no such file: the root's reserved names,
    // a compiled file one level off, an account's folder beside its own files.
    let elsewhere = [
        env.lib("history/dev").join(upload("a.events", 0)),
        env.lib(&upload("goals.json", 0)),
        env.lib(".series.json.compile-abcd1234.tmp"),
        series.join(".catalog.json.compile-abcd1234.tmp"),
        env.base.join("users").join(upload("goals.json", 0)),
        users.join(upload("vol1.cbz", 0)),
        users.join("photos").join(upload("goals.json", 0)),
        users.join("history").join(upload("a.events", 0)),
        users.join("history/dev/more").join(upload("a.events", 0)),
        users.join("edits/series").join(upload("vol1.cbz", 0)),
        users
            .join("edits/series")
            .join(leftovers::cover_name([0; 8])),
        users
            .join("edits/series")
            .join(leftovers::ocr_upgrade_name("vol1.edit.mokuro")),
    ];
    for path in elsewhere {
        on_record(&env, &old(path, 9 * DAY));
    }
    // A record that names a file of the owner's, or one outside.
    on_record(&env, &series.join("vol1.cbz"));
    let unfinished = env.base.join("unfinished");
    let entry = |n: u8| unfinished.join(format!("{n:016x}"));
    std::fs::write(entry(1), "library/../library/manga1.cbz\n").unwrap();
    std::fs::write(entry(2), "users/../../elsewhere\n").unwrap();
    std::fs::write(unfinished.join("notes.txt"), "mine").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = env.dir.path().join("outside");
        old(outside.join(upload("vol1.cbz", 0)), 9 * DAY);
        symlink(&outside, env.lib("linked")).unwrap();
        symlink(&outside, users.join("edits/linked")).unwrap();
        let target = outside.join(upload("vol1.cbz", 0));
        symlink(&target, series.join(upload("linked.cbz", 0))).unwrap();
        symlink(&target, users.join(upload("goals.json", 0))).unwrap();
    }
    let kept = files(env.dir.path());

    for rounds in [1, 3] {
        let (mut made, mut recorded) = (0, 0);
        for round in 1..=rounds {
            for path in ours(round) {
                made += usize::from(!path.exists());
                let path = old(path, LEFTOVER_AGE + Duration::from_secs(60));
                let name = path.file_name().unwrap().to_string_lossy();
                if name.contains(".upload-") {
                    on_record(&env, &path);
                    recorded += 1;
                }
            }
        }
        // A walk that only counts (a cloud library, doctor) removes nothing.
        env.dav.overlays().start_walk(false);
        assert_eq!(files(env.dir.path()).len(), kept.len() + made + recorded);
        start(&env);
        assert_eq!(files(env.dir.path()), kept);
    }
    assert_eq!(env.dav.write_locks().held_count(), 0);
}

/// An upload the server was stopped in the middle of, in each place that takes one: the
/// next start removes its file and its record, and nothing without one.
#[tokio::test]
async fn a_start_removes_the_uploads_a_hard_stop_cut_short() {
    let mut env = Env::new();
    std::fs::create_dir_all(env.base.join("users/reader/history/dev")).unwrap();
    let kept = files(&env.base);
    let paths = [
        ("admin", "/mokuro-reader/top.cbz"),
        ("admin", "/mokuro-reader/series/vol2.cbz"),
        ("reader", "/mokuro-reader/volume-data.json"),
        ("reader", "/mokuro-reader/history/dev/a.events"),
        ("reader", EDIT),
    ];
    for rounds in [1, 3] {
        let mut temps = Vec::new();
        for _ in 0..rounds {
            for (user, path) in paths {
                let (next, temp) = hard_stop(env, user, path).await;
                env = next;
                temps.push(temp);
            }
        }
        assert_eq!(records(&env), temps.len());
        start(&env);
        assert_eq!(files(&env.base), kept);
    }
}

/// Uploads and copies that end, well or not, leave neither a file nor a record.
#[tokio::test]
async fn a_write_that_ends_leaves_no_record() {
    let env = Env::new();
    let to = [("destination", "/mokuro-reader/series/copy.cbz")];
    for rounds in [1, 3] {
        for _ in 0..rounds {
            let send = |method: &'static str, path: &'static str, headers, body: Vec<u8>| {
                let env = &env;
                async move { env.req(Some("admin"), method, path, headers, &body).await }
            };
            let ok = send("PUT", "/mokuro-reader/series/n.cbz", &[], common::cbz_ab());
            assert_eq!(ok.await.code() / 100, 2);
            let bad = send(
                "PUT",
                "/mokuro-reader/series/m.cbz",
                &[],
                b"no zip".to_vec(),
            );
            assert_eq!(bad.await.code(), 422);
            let copied = send("COPY", VOL, &to, vec![]);
            assert_eq!(copied.await.code() / 100, 2);
            assert_eq!(records(&env), 0);
        }
    }
    let dots = [env.lib(""), env.base.join("users")]
        .iter()
        .flat_map(|root| files(root).into_keys())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .count();
    assert_eq!(dots, 0);
}

/// Nothing is removed from a case-variant group, which is frozen until the owner has
/// settled it: neither inside a folder of one, nor beside an archive of one.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_start_leaves_a_frozen_group_alone() {
    let env = Env::new();
    for name in ["Two/v.cbz", "two/v.cbz", "series/W.cbz", "series/w.cbz"] {
        old(env.lib(name), Duration::ZERO);
    }
    let temp = |dir: &str, name: &str| {
        let name = leftovers::upload_name(name, [7; 6]);
        let path = old(env.lib(dir).join(name), 9 * DAY);
        on_record(&env, &path);
        path
    };
    temp("Two", "x.cbz");
    temp("two", "x.cbz");
    temp("series", "W.cbz");
    let kept = files(&env.lib(""));
    temp("series", "x.cbz");
    start(&env);
    assert_eq!(files(&env.lib("")), kept);
}

/// A writer that is there holds the write lock of the file it makes.
#[tokio::test]
async fn a_start_leaves_the_temporary_file_of_a_name_being_written() {
    let path = "/mokuro-reader/series/vol2.cbz";
    let (env, temp) = hard_stop(Env::new(), "admin", path).await;
    let writing = env
        .dav
        .write_locks()
        .try_lock(&env.lib("series/vol2.cbz"))
        .unwrap();
    start(&env);
    assert!(temp.exists());
    assert_eq!(records(&env), 1);
    drop(writing);
    start(&env);
    assert!(!temp.exists());
    assert_eq!(records(&env), 0);
}

/// What an upload left counted against the account's reading history for good.
#[tokio::test]
async fn a_start_gives_the_history_its_room_back() {
    let env = Env::new();
    std::fs::create_dir_all(env.base.join("users/reader/history/dev")).unwrap();
    let cut = "/mokuro-reader/history/dev/a.events";
    let (env, _) = hard_stop(env, "reader", cut).await;
    let config = DavConfig {
        history: HistoryLimits {
            max_file_bytes: 100,
            max_total_bytes: 12,
        },
        ..Default::default()
    };
    let Env { dir, base, .. } = env;
    let env = Env::with_config(dir, base, config);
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
    let ask =
        br#"<D:propfind xmlns:D="DAV:" xmlns:x="urn:x"><D:prop><x:note/></D:prop></D:propfind>"#;
    let depth = [("depth", "0")];
    // One refused leaves the one that is there.
    assert!(set("x".repeat(5000)).await.contains("507"));
    let still = env.req(Some("admin"), "PROPFIND", VOL, &depth, ask).await;
    assert!(still.text().contains("mine"), "{}", still.text());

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

    // An account over the limit from before there was one keeps all it has, and can
    // still correct it: only more is refused.
    let big = edits.join("vol1.edit-5.mokuro");
    std::fs::write(&big, layer(900)).unwrap();
    assert_eq!(put("reader", 6, &[], 60).await.0, 507);
    assert_eq!(put("reader", 5, &[], 901).await.0, 507);
    assert_eq!(std::fs::read(&big).unwrap(), layer(900));
    assert_eq!(put("reader", 5, &[], 890).await.0, 204);
    assert_eq!(std::fs::read(&big).unwrap(), layer(890));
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
