//! DELETE, MKCOL, COPY and MOVE wait a moment for the write locks of another writer, and
//! then go by what is there by then.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bunko_dav::WriteLockGuard;
use common::*;
use tokio::task::JoinHandle;

/// Longer than any machine needs: a test that ends in time never waited it out.
const LONG: Duration = Duration::from_secs(600);
/// What a request that no lock holds up may take.
const SOON: Duration = Duration::from_secs(120);

/// Two series and a correction of the reader's.
fn library() -> Arc<Env> {
    let env = Env::new();
    for (rel, text) in [
        ("S/V1.cbz", "S one"),
        ("S/V1.mokuro", "S text"),
        ("S/V1.webp", "S cover"),
        ("S/Extra/V2.cbz", "S two"),
        ("T/V1.cbz", "T one"),
        ("T/V3.cbz", "T three"),
    ] {
        write(&env, rel, text);
    }
    let edits = env.base.join("users/reader/edits/S");
    std::fs::create_dir_all(&edits).unwrap();
    std::fs::write(edits.join("V1.edit.mokuro"), "mine").unwrap();
    env.dav.write_locks().set_wait(LONG);
    Arc::new(env)
}

fn write(env: &Env, rel: &str, text: &str) {
    let path = env.lib(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Every file of the storage with its text, and every folder.
fn tree(env: &Env) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut folders = vec![env.base.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(&env.base).unwrap();
            let rel = rel.to_str().unwrap().replace('\\', "/");
            let text = match path.is_dir() {
                true => "(folder)".to_string(),
                false => std::fs::read_to_string(&path).unwrap(),
            };
            out.insert(rel, text);
            if path.is_dir() {
                folders.push(path);
            }
        }
    }
    out
}

fn text(env: &Env, rel: &str) -> Option<String> {
    std::fs::read_to_string(env.lib(rel)).ok()
}

fn hold(env: &Env, path: &Path) -> WriteLockGuard {
    env.dav.write_locks().try_lock(path).expect("free")
}

/// `rel` in the library, or `~rel` in the reader's own folder.
fn place(env: &Env, rel: &str) -> std::path::PathBuf {
    match rel.strip_prefix('~') {
        Some(own) => env.base.join("users/reader").join(own),
        None => env.lib(rel),
    }
}

fn conflicts(env: &Env) -> usize {
    let audits = env.hooks.audits();
    audits
        .iter()
        .filter(|a| a.action == "lock_conflict")
        .count()
}

/// `METHOD path [-> destination]`, in the library.
#[derive(Clone, Copy)]
struct Ask(&'static str, &'static str, Option<&'static str>);

impl Ask {
    async fn send(self, env: &Env, headers: &[(&str, &str)]) -> Resp {
        let Ask(method, path, to) = self;
        let to = to.map(|to| format!("http://localhost:8080/mokuro-reader/{to}"));
        let mut headers = headers.to_vec();
        headers.extend(to.as_deref().map(|to| ("destination", to)));
        // The correction is the reader's own.
        let user = if path.contains(".edit.") {
            "reader"
        } else {
            "admin"
        };
        let path = format!("/mokuro-reader/{path}");
        env.req(Some(user), method, &path, &headers, b"").await
    }

    /// Sent, and by now waiting for a lock (or answered, when it does not wait).
    async fn start(
        self,
        env: &Arc<Env>,
        headers: &'static [(&'static str, &'static str)],
    ) -> JoinHandle<Resp> {
        let locks = env.dav.write_locks().clone();
        let before = locks.waiting_count();
        let env = env.clone();
        let task = tokio::spawn(async move { self.send(&env, headers).await });
        while locks.waiting_count() == before && !task.is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        task
    }
}

async fn done(task: JoinHandle<Resp>) -> Resp {
    tokio::time::timeout(SOON, task)
        .await
        .expect("the request is answered")
        .unwrap()
}

/// Each request, the name another writer holds, the answer once that is free, and what is
/// there afterwards.
type Case = (Ask, &'static str, u16, &'static [(&'static str, bool)]);

const CASES: &[Case] = &[
    (
        Ask("DELETE", "S/V1.cbz", None),
        "S/V1.cbz",
        204,
        &[("S/V1.cbz", false), ("S/V1.webp", false), ("S", true)],
    ),
    (
        Ask("DELETE", "S/V1.edit.mokuro", None),
        "~edits/S/V1.edit.mokuro",
        204,
        &[("~edits/S/V1.edit.mokuro", false), ("S/V1.mokuro", true)],
    ),
    (Ask("DELETE", "S", None), "S/V1.webp", 204, &[("S", false)]),
    (
        Ask("MOVE", "S/V1.cbz", Some("S/V9.cbz")),
        "S/V1.cbz",
        204,
        &[("S/V1.cbz", false), ("S/V9.cbz", true)],
    ),
    (
        Ask("MOVE", "S/V1.cbz", Some("T/V1.cbz")),
        "T/V1.cbz",
        204,
        &[("S/V1.cbz", false), ("T/V1.cbz", true)],
    ),
    (
        Ask("MOVE", "S/V1.edit.mokuro", Some("S/V9.edit.mokuro")),
        "~edits/S/V1.edit.mokuro",
        204,
        &[
            ("~edits/S/V1.edit.mokuro", false),
            ("~edits/S/V9.edit.mokuro", true),
        ],
    ),
    (
        Ask("MOVE", "S", Some("New")),
        "S/V1.webp",
        201,
        &[("S", false), ("New/V1.cbz", true), ("New/V1.webp", true)],
    ),
    (
        Ask("MOVE", "S", Some("T")),
        "T/V3.webp",
        204,
        &[("S", false), ("T/V1.cbz", true), ("T/V3.cbz", false)],
    ),
    (
        Ask("COPY", "S/V1.cbz", Some("T/V9.cbz")),
        "T/V9.cbz",
        201,
        &[("S/V1.cbz", true), ("T/V9.cbz", true)],
    ),
    (
        Ask("COPY", "S/V1.cbz", Some("T/V1.cbz")),
        "T/V1.cbz",
        204,
        &[("S/V1.cbz", true), ("T/V1.cbz", true)],
    ),
    (
        Ask("COPY", "S", Some("New")),
        "New/V1.webp",
        201,
        &[("S/V1.cbz", true), ("New/Extra/V2.cbz", true)],
    ),
    (
        Ask("COPY", "S", Some("T")),
        "T/V3.webp",
        204,
        &[
            ("S/V1.cbz", true),
            ("T/Extra/V2.cbz", true),
            ("T/V3.cbz", false),
        ],
    ),
    (Ask("MKCOL", "New", None), "New", 201, &[("New", true)]),
    (
        Ask("MKCOL", "S/Deep", None),
        "S/Deep",
        201,
        &[("S/Deep", true)],
    ),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_is_held_for_a_moment_does_not_fail_the_request() {
    for &(ask, held, code, after) in CASES {
        let case = format!("{} {} -> {:?}, {held} held", ask.0, ask.1, ask.2);
        let env = library();
        let other = hold(&env, &place(&env, held));
        let task = ask.start(&env, &[]).await;
        // What Bunko writes beside a volume and in its folder is no reason to stop.
        write(&env, "S/V1.webp", "S new cover");
        write(&env, "S/V1.mokuro", "S new text");
        write(&env, "S/series.json", "{}");
        write(&env, "T/V3.webp", "T cover");
        drop(other);
        let r = done(task).await;
        assert_eq!(r.code(), code, "{case}: {}", r.text());
        for (rel, there) in after {
            assert_eq!(place(&env, rel).exists(), *there, "{case}: {rel}");
        }
        assert_eq!(conflicts(&env), 0, "{case}");
        assert_eq!(env.dav.write_locks().held_count(), 0, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_stays_held_is_refused_after_the_wait_and_nothing_changes() {
    let wait = Duration::from_millis(120);
    for &(ask, held, ..) in CASES {
        let case = format!("{} {} -> {:?}, {held} held", ask.0, ask.1, ask.2);
        let env = library();
        env.dav.write_locks().set_wait(wait);
        let before = tree(&env);
        let _other = hold(&env, &place(&env, held));
        let sent = Instant::now();
        let r = ask.send(&env, &[]).await;
        assert_eq!(r.code(), 423, "{case}: {}", r.text());
        assert!(sent.elapsed() >= wait, "{case}");
        assert_eq!(tree(&env), before, "{case}");
        assert_eq!(conflicts(&env), 1, "{case}");
        assert_eq!(env.dav.write_locks().waiting_count(), 0, "{case}");
        assert_eq!(env.dav.write_locks().held_count(), 1, "{case}");
    }
}

/// An upload is told at once to come back: its answer says so, and its client does.
#[tokio::test]
async fn an_upload_does_not_wait() {
    let env = library();
    let _other = hold(&env, &env.lib("S/V1.cbz"));
    let body = cbz_bytes(2);
    let put = env.req(Some("admin"), "PUT", "/mokuro-reader/S/V1.cbz", &[], &body);
    let r = tokio::time::timeout(SOON, put).await.expect("answered");
    assert_eq!(r.code(), 423);
    assert_eq!(r.json()["retry"], true);
}

/// What came or was replaced while the request waited stays: it is not what the request
/// was sent for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_comes_while_a_request_waits_is_never_removed_by_it() {
    let cases = [
        (Ask("DELETE", "S/V1.cbz", None), "S/V1.cbz"),
        // Nor a correction that somebody shares of a volume meanwhile.
        (Ask("DELETE", "S/V1.cbz", None), "S/V1.curated.mokuro"),
        (Ask("DELETE", "S", None), "S/V1.cbz"),
        (Ask("DELETE", "S", None), "S/V7.cbz"),
        (Ask("DELETE", "S", None), "S/Extra/V7.cbz"),
        (Ask("DELETE", "S", None), "S/V1.curated.mokuro"),
        // The text of a volume that is on its way.
        (Ask("DELETE", "S", None), "S/V7.mokuro"),
        (Ask("DELETE", "S", None), "S/V7.webp"),
        (Ask("DELETE", "S", None), "S/notes.txt"),
        (Ask("MOVE", "S/V1.cbz", Some("T/V1.cbz")), "T/V1.cbz"),
        (Ask("MOVE", "S/V1.cbz", Some("T/V7.cbz")), "T/V7.cbz"),
        (Ask("MOVE", "S", Some("T")), "T/V7.cbz"),
        (Ask("MOVE", "S", Some("New")), "New/V7.cbz"),
        (Ask("COPY", "S/V1.cbz", Some("T/V1.cbz")), "T/V1.cbz"),
        (Ask("COPY", "S/V1.cbz", Some("T/V7.cbz")), "T/V7.cbz"),
        (Ask("COPY", "S", Some("T")), "T/V7.cbz"),
        (Ask("COPY", "S", Some("T")), "T/V1.cbz"),
    ];
    for (ask, comes) in cases {
        let case = format!("{} {} -> {:?}, {comes} comes", ask.0, ask.1, ask.2);
        let env = library();
        // Whoever writes it holds it and all that the request asks for.
        let other = hold(&env, &env.lib(""));
        let task = ask.start(&env, &[]).await;
        write(&env, comes, "uploaded meanwhile");
        let before = tree(&env);
        drop(other);
        let r = done(task).await;
        assert_eq!(r.code(), 423, "{case}: {}", r.text());
        assert_eq!(tree(&env), before, "{case}");
        assert_eq!(conflicts(&env), 1, "{case}");
        assert_eq!(env.dav.write_locks().held_count(), 0, "{case}");
        // Sent again, it is meant for what is there now.
        let r = ask.send(&env, &[]).await;
        assert_eq!(r.code(), 204, "{case}: {}", r.text());
    }
}

/// The conditions and the names of a request count for what is there after the wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_waited_is_judged_by_what_is_there_then() {
    // A volume moved away meanwhile: nothing to delete, nothing to move.
    for ask in [
        Ask("DELETE", "S/V1.cbz", None),
        Ask("DELETE", "S", None),
        Ask("MOVE", "S/V1.cbz", Some("T/V1.cbz")),
        Ask("MOVE", "S", Some("T")),
        Ask("COPY", "S", Some("T")),
    ] {
        let env = library();
        let other = hold(&env, &env.lib(""));
        let task = ask.start(&env, &[]).await;
        std::fs::rename(env.lib("S"), env.lib("Elsewhere")).unwrap();
        let before = tree(&env);
        drop(other);
        let r = done(task).await;
        assert_eq!(r.code(), 404, "{} {}: {}", ask.0, ask.1, r.text());
        assert_eq!(tree(&env), before, "{} {}", ask.0, ask.1);
    }

    // A volume that is replaced and then moved: the new one moves.
    let env = library();
    let other = hold(&env, &env.lib("S/V1.cbz"));
    let mv = Ask("MOVE", "S/V1.cbz", Some("T/V9.cbz"));
    let task = mv.start(&env, &[]).await;
    write(&env, "S/V1.cbz", "uploaded meanwhile");
    drop(other);
    assert_eq!(done(task).await.code(), 204);
    assert_eq!(text(&env, "T/V9.cbz").unwrap(), "uploaded meanwhile");

    // `Overwrite: F`, `If-Match` and a folder that is there by now.
    let env = library();
    let other = hold(&env, &env.lib(""));
    let mv = Ask("MOVE", "S/V1.cbz", Some("T/V9.cbz"));
    let mv = mv.start(&env, &[("overwrite", "F")]).await;
    write(&env, "T/V9.cbz", "uploaded meanwhile");
    let mkcol = Ask("MKCOL", "New", None).start(&env, &[]).await;
    std::fs::create_dir(env.lib("New")).unwrap();
    drop(other);
    assert_eq!(done(mv).await.code(), 412);
    assert_eq!(done(mkcol).await.code(), 405);
    assert_eq!(text(&env, "S/V1.cbz").unwrap(), "S one");
    assert_eq!(text(&env, "T/V9.cbz").unwrap(), "uploaded meanwhile");
}

/// Two MOVEs in opposite directions wait for the same two names, and neither keeps one
/// while it waits for the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_opposite_moves_both_end() {
    for (a, b) in [("S/V1.cbz", "T/V1.cbz"), ("S", "T")] {
        let env = library();
        let volume = |of: &str| match of.contains('/') {
            true => of.to_string(),
            false => format!("{of}/V1.cbz"),
        };
        let other = hold(&env, &env.lib(""));
        let there = Ask("MOVE", a, Some(b)).start(&env, &[]).await;
        let back = Ask("MOVE", b, Some(a)).start(&env, &[]).await;
        assert_eq!(env.dav.write_locks().held_count(), 1, "only the other's");
        drop(other);
        for r in [done(there).await, done(back).await] {
            assert!(r.status.is_success(), "{a}: {} {}", r.code(), r.text());
        }
        let left = [text(&env, &volume(a)), text(&env, &volume(b))];
        assert_eq!(left.iter().flatten().count(), 1, "{left:?}");
        assert_eq!(env.dav.write_locks().held_count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_hangs_up_ends_its_wait() {
    let env = library();
    let other = hold(&env, &env.lib("S/V1.webp"));
    let task = Ask("DELETE", "S", None).start(&env, &[]).await;
    assert_eq!(env.dav.write_locks().waiting_count(), 1);
    task.abort();
    assert!(task.await.is_err_and(|e| e.is_cancelled()));
    assert_eq!(env.dav.write_locks().waiting_count(), 0);
    drop(other);
    assert_eq!(env.dav.write_locks().held_count(), 0);
    assert_eq!(text(&env, "S/V1.cbz").unwrap(), "S one");
}

/// Many waiting requests take no thread from the write they wait for, nor from others.
#[test]
fn waiting_requests_keep_no_thread() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = library();
        let other = hold(&env, &env.lib("S"));
        let mut tasks = Vec::new();
        for _ in 0..16 {
            tasks.push(Ask("DELETE", "S/V1.webp", None).start(&env, &[]).await);
        }
        assert_eq!(env.dav.write_locks().waiting_count(), tasks.len());
        let body = cbz_bytes(2);
        let put = env.req(Some("admin"), "PUT", "/mokuro-reader/T/V9.cbz", &[], &body);
        let r = tokio::time::timeout(SOON, put).await.expect("answered");
        assert_eq!(r.code(), 201, "{}", r.text());
        drop(other);
        let mut codes = Vec::new();
        for task in tasks {
            codes.push(done(task).await.code());
        }
        codes.sort();
        assert_eq!(codes[0], 204, "{codes:?}");
        assert!(codes[1..].iter().all(|c| *c == 404), "{codes:?}");
    });
}

/// A folder is not moved or copied onto the one it is in, which would have to go first:
/// refused at once, with nothing gone.
#[tokio::test]
async fn a_folder_does_not_go_onto_its_own_parent() {
    for method in ["MOVE", "COPY"] {
        let env = library();
        let before = tree(&env);
        let ask = Ask(method, "S/Extra", Some("S"));
        let r = tokio::time::timeout(SOON, ask.send(&env, &[]))
            .await
            .expect("answered");
        assert_eq!(r.code(), 403, "{method}: {}", r.text());
        assert_eq!(tree(&env), before, "{method}");
    }
}

/// Mokuro Reader deletes a volume's text and cover before the volume. One that Bunko makes
/// again while the delete waits goes with it.
#[tokio::test]
async fn a_text_or_cover_made_again_meanwhile_is_deleted_all_the_same() {
    for name in ["S/V1.mokuro", "S/V1.webp"] {
        let env = library();
        write(&env, name, "before");
        let guard = hold(&env, &place(&env, name));
        let task = Ask("DELETE", name, None).start(&env, &[]).await;
        write(&env, name, "made again");
        drop(guard);
        let r = done(task).await;
        assert_eq!(r.code(), 204, "{name}: {}", r.text());
        assert_eq!(text(&env, name), None, "{name}");
        assert!(text(&env, "S/V1.cbz").is_some());
    }
}
