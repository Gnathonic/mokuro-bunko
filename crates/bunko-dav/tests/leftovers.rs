//! What a client leaves behind: files of cut-short uploads, locks and properties.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use bunko_dav::leftovers::{self, LEFTOVER_AGE, SHOWN};
use common::{Env, request};
use futures_util::future::{Either, select};
use tokio::sync::{mpsc, oneshot};

const VOL: &str = "/mokuro-reader/series/vol1.cbz";

/// A request body that arrives when the test sends it.
struct SlowBody {
    send: mpsc::UnboundedSender<Vec<u8>>,
    /// Told once the server has asked for the body.
    asked: oneshot::Receiver<()>,
}

fn slow_body() -> (SlowBody, axum::body::Body) {
    let (send, mut rx) = mpsc::unbounded_channel();
    let (tell, asked) = oneshot::channel();
    let mut tell = Some(tell);
    let body = futures_util::stream::poll_fn(move |cx| {
        if let Some(tell) = tell.take() {
            let _ = tell.send(());
        }
        rx.poll_recv(cx).map(|b| b.map(Ok::<_, std::io::Error>))
    });
    (
        SlowBody { send, asked },
        axum::body::Body::from_stream(body),
    )
}

/// The staging file of an upload that is under way has the name the report looks for,
/// in the library and in an account's own folder; one that ends leaves none.
#[tokio::test]
async fn an_upload_under_way_has_a_name_the_report_knows() {
    let env = Env::new();
    let roots = [env.lib(""), env.base.join("users")];
    let later = SystemTime::now() + 2 * LEFTOVER_AGE;
    for (user, path) in [
        ("admin", "/mokuro-reader/series/vol2.cbz"),
        ("reader", "/mokuro-reader/volume-data.json"),
    ] {
        let (slow, body) = slow_body();
        slow.send.send(b"half".to_vec()).unwrap();
        let mut req = request("PUT", path, &[("content-length", "10")], b"");
        *req.body_mut() = body;
        let mut put = Box::pin(env.send(Some(user), req));
        let seen = async {
            loop {
                assert!(futures_util::poll!(&mut put).is_pending(), "{path}");
                let left = leftovers::find(&roots, later);
                if left.bytes == 4 {
                    break left;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let left = tokio::time::timeout(Duration::from_secs(60), seen)
            .await
            .unwrap_or_else(|_| panic!("{path}: no staging file"));
        assert_eq!(left.count, 1);
        // Young, it is an upload in progress.
        assert!(leftovers::find(&roots, SystemTime::now()).is_empty());
        drop(slow);
        put.await;
        assert!(leftovers::find(&roots, later).is_empty(), "{path}");
    }
}

/// The report counts everything, names the first [`SHOWN`], says what it could not read,
/// follows no link, and leaves every file as it is.
#[tokio::test]
async fn the_report_counts_names_and_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let later = SystemTime::now() + 2 * LEFTOVER_AGE;
    let file = |rel: String| -> PathBuf {
        // The host's own separators, as the report shows them.
        let path = dir.path().join(rel.split('/').collect::<PathBuf>());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, [0u8; 100_000]).unwrap();
        path
    };
    let first = file("library/A/.v.cbz.upload-0123456789ab.tmp".into());
    for n in 0..SHOWN {
        file(format!("library/B/C/.v{n}.cbz.upload-copy{n}.tmp"));
    }
    file("library/B/notes.tmp".into());
    file("library/B/.v.cbz.upload-notes.tmp".into());
    file("outside/.v.cbz.upload-0123456789ab.tmp".into());
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.path().join("outside"), library.join("link")).unwrap();
    let unreadable = file("a file".into());
    let missing = dir.path().join("not made yet");
    let count = || walkdir(dir.path());
    let before = count();

    let left = leftovers::find(&[library, unreadable.clone(), missing], later);
    assert_eq!((left.count, left.files.len()), (SHOWN + 1, SHOWN));
    assert_eq!(left.total(), "21 file(s) (2.1 MB)");
    let text = left.listed();
    let named = format!("{} (0.1 MB), ", first.display());
    assert!(text.starts_with(&named), "{text}");
    assert!(text.contains(", and 1 more. Could not be read: "), "{text}");
    let named = format!("{} (", unreadable.display());
    assert!(text.contains(&named), "{text}");
    assert!(!text.contains("not made yet"), "{text}");
    assert_eq!(count(), before);
}

fn walkdir(dir: &std::path::Path) -> usize {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    entries
        .map(|e| match e.file_type().unwrap() {
            t if t.is_dir() => walkdir(&e.path()),
            _ => 1,
        })
        .sum()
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

/// `PROPPATCH` of [`VOL`]: `ops` are `set` or `remove`, a name and a value.
async fn patch(env: &Env, ops: &[(&str, &str, String)]) -> String {
    let body = property_update(ops);
    let r = env.req(Some("admin"), "PROPPATCH", VOL, &[], body.as_bytes());
    r.await.text()
}

fn property_update(ops: &[(&str, &str, String)]) -> String {
    let ops = ops.iter().map(|(op, name, value)| {
        format!("<D:{op}><D:prop><x:{name}>{value}</x:{name}></D:prop></D:{op}>")
    });
    format!(
        r#"<D:propertyupdate xmlns:D="DAV:" xmlns:x="urn:x">{}</D:propertyupdate>"#,
        ops.collect::<String>()
    )
}

/// The properties `one` and `two` of [`VOL`], as a client sees them.
async fn properties(env: &Env) -> String {
    let ask = br#"<D:propfind xmlns:D="DAV:" xmlns:x="urn:x"><D:prop><x:one/><x:two/></D:prop></D:propfind>"#;
    let r = env.req(Some("admin"), "PROPFIND", VOL, &[("depth", "0")], ask);
    r.await.text()
}

#[tokio::test]
async fn a_property_is_short_and_leaves_with_its_file() {
    let env = Env::new();
    let long = patch(&env, &[("set", "one", "x".repeat(5000))]).await;
    assert!(long.contains("507"), "{long}");
    let short = patch(&env, &[("set", "one", "mine".into())]).await;
    assert!(short.contains("200 OK"), "{short}");
    assert!(properties(&env).await.contains("mine"));

    let to = [("destination", "/mokuro-reader/series/vol9.cbz")];
    let moved = env.req(Some("admin"), "MOVE", VOL, &to, b"").await;
    assert_eq!(moved.code(), 204, "{}", moved.text());
    std::fs::write(env.lib("series/vol1.cbz"), b"another").unwrap();
    let found = properties(&env).await;
    assert!(!found.contains("mine"), "{found}");
}

/// Two values that fit one by one and not together: the whole request is refused, and
/// what it would have removed or replaced first is still there.
#[tokio::test]
async fn a_refused_property_update_changes_nothing() {
    let env = Env::new();
    let first = [("set", "one", "mine".into()), ("set", "two", "too".into())];
    assert!(patch(&env, &first).await.contains("200 OK"));
    let refused = patch(
        &env,
        &[
            ("remove", "one", String::new()),
            ("set", "two", "y".repeat(3000)),
            ("set", "three", "z".repeat(3000)),
        ],
    )
    .await;
    let at = |what: &str| {
        refused
            .find(what)
            .unwrap_or_else(|| panic!("{what}: {refused}"))
    };
    assert!(!refused.contains("200 OK"), "{refused}");
    // The two before failed with the one there was no room for.
    assert!(at("two") < at("424") && at("424") < at("three") && at("three") < at("507"));
    let still = properties(&env).await;
    assert!(still.contains("mine") && still.contains("too"), "{still}");
}

/// A PROPPATCH whose body takes longer than a MOVE of its file leaves nothing at the old
/// name for the next file there.
#[tokio::test]
async fn a_property_update_that_a_move_overtakes_leaves_nothing() {
    let env = Env::new();
    let (slow, body) = slow_body();
    let mut req = request("PROPPATCH", VOL, &[("transfer-encoding", "chunked")], b"");
    *req.body_mut() = body;
    let mut update = Box::pin(env.send(Some("admin"), req));
    let asked = select(&mut update, slow.asked);
    let asked = tokio::time::timeout(Duration::from_secs(60), asked).await;
    assert!(
        matches!(asked, Ok(Either::Right(_))),
        "its body is not read"
    );
    let to = [("destination", "/mokuro-reader/series/vol9.cbz")];
    let moved = env.req(Some("admin"), "MOVE", VOL, &to, b"").await;
    assert_eq!(moved.code(), 204, "{}", moved.text());
    let value = property_update(&[("set", "one", "mine".into())]);
    slow.send.send(value.into_bytes()).unwrap();
    drop(slow.send);
    let late = update.await;
    assert_eq!(late.code(), 404, "{}", late.text());
    std::fs::write(env.lib("series/vol1.cbz"), b"another").unwrap();
    let found = properties(&env).await;
    assert!(!found.contains("mine"), "{found}");
}
