//! What a client leaves behind: files of cut-short uploads, and locks.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use bunko_dav::leftovers::{self, LEFTOVER_AGE, SHOWN};
use common::{Env, request};

const VOL: &str = "/mokuro-reader/series/vol1.cbz";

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
        // Half a body, and the rest when the test ends it.
        let (half, rx) = tokio::sync::mpsc::unbounded_channel::<Result<_, std::io::Error>>();
        half.send(Ok("half")).unwrap();
        let body = futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|chunk| (chunk, rx))
        });
        let mut req = request("PUT", path, &[("content-length", "10")], b"");
        *req.body_mut() = axum::body::Body::from_stream(body);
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
        drop(half);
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
    for n in 1..=SHOWN {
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
