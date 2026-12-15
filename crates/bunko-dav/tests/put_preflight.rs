//! S11 & S12 proving tests: post-lock existence/case-variant observation and
//! pre-body `writable()` enforcement across local and mixed mounts.
//!
//! Kept in its own test binary because mounting test stores mutates the global
//! `bunko_store` mount table.

#![allow(clippy::disallowed_methods)]

mod common;

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use bunko_store::{
    Caps, File, LibraryStore, LocalPath, LocalStore, Meta, OpenOptions, Published, ReadDir,
    Version, WatchGuard, WatchSink, WriteIntent,
};
use bytes::Bytes;
use common::*;
use futures_util::Stream;
use http::Request;
use parking_lot::Mutex;

/// Minimal unrelated remote mount (`caps().remote == true`) at a disjoint root so
/// `bunko_store::mount::has_remote()` is true and mounted local stores are consulted.
struct DummyRemote {
    root: PathBuf,
}

impl LibraryStore for DummyRemote {
    fn root(&self) -> &Path {
        &self.root
    }
    fn caps(&self) -> Caps {
        Caps {
            remote: true,
            ..Caps::default()
        }
    }
    fn metadata(&self, _: &Path) -> io::Result<Meta> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn symlink_metadata(&self, _: &Path) -> io::Result<Meta> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn read_dir(&self, _: &Path) -> io::Result<ReadDir> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        Ok(p.into())
    }
    fn read_link(&self, _: &Path) -> io::Result<PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn open(&self, _: &Path) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn local_path(&self, _: &Path, _: Option<&Version>) -> io::Result<LocalPath> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn open_with(&self, _: &Path, _: &OpenOptions) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn publish(&self, _: &Path, _: &Path, _: &WriteIntent) -> io::Result<Published> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn copy(&self, _: &Path, _: &Path) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn remove_file(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn remove_dir(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn create_dir(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn create_dir_all(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn watch(&self, _: WatchSink) -> io::Result<WatchGuard> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// A local store (`caps().remote == false`) delegating to `LocalStore`, with optional
/// pre-lock race injection on `metadata(parent)` and configurable `writable()` rejection.
struct TestLocalMount {
    inner: LocalStore,
    writable_calls: AtomicUsize,
    reject_writable: AtomicBool,
    on_parent_meta: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    parent_target: Mutex<Option<PathBuf>>,
}

impl TestLocalMount {
    fn new(root: PathBuf) -> Self {
        Self {
            inner: LocalStore::new(root),
            writable_calls: AtomicUsize::new(0),
            reject_writable: AtomicBool::new(false),
            on_parent_meta: Mutex::new(None),
            parent_target: Mutex::new(None),
        }
    }

    fn arm_on_meta(&self, target: PathBuf, hook: impl FnOnce() + Send + 'static) {
        *self.parent_target.lock() = Some(target);
        *self.on_parent_meta.lock() = Some(Box::new(hook));
    }
}

impl LibraryStore for TestLocalMount {
    fn root(&self) -> &Path {
        self.inner.root()
    }
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
    fn metadata(&self, p: &Path) -> io::Result<Meta> {
        let meta = self.inner.metadata(p);
        let matches = self.parent_target.lock().as_deref().is_some_and(|t| t == p);
        if matches && let Some(hook) = self.on_parent_meta.lock().take() {
            hook();
        }
        meta
    }
    fn symlink_metadata(&self, p: &Path) -> io::Result<Meta> {
        self.inner.symlink_metadata(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<ReadDir> {
        self.inner.read_dir(p)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.inner.canonicalize(p)
    }
    fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
        self.inner.read_link(p)
    }
    fn open(&self, p: &Path) -> io::Result<File> {
        self.inner.open(p)
    }
    fn local_path(&self, p: &Path, expect: Option<&Version>) -> io::Result<LocalPath> {
        self.inner.local_path(p, expect)
    }
    fn open_with(&self, p: &Path, o: &OpenOptions) -> io::Result<File> {
        self.inner.open_with(p, o)
    }
    fn publish(&self, staged: &Path, dest: &Path, w: &WriteIntent) -> io::Result<Published> {
        self.inner.publish(staged, dest, w)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
        self.inner.copy(from, to)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.inner.remove_file(p)
    }
    fn remove_dir(&self, p: &Path) -> io::Result<()> {
        self.inner.remove_dir(p)
    }
    fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
        self.inner.remove_dir_all(p)
    }
    fn create_dir(&self, p: &Path) -> io::Result<()> {
        self.inner.create_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.inner.create_dir_all(p)
    }
    fn watch(&self, sink: WatchSink) -> io::Result<WatchGuard> {
        self.inner.watch(sink)
    }
    fn writable(&self, _p: &Path) -> io::Result<()> {
        self.writable_calls.fetch_add(1, Ordering::SeqCst);
        if self.reject_writable.load(Ordering::SeqCst) {
            Err(bunko_store::unavailable_for(
                "local mount refused write",
                Duration::from_secs(7),
            ))
        } else {
            Ok(())
        }
    }
}

/// Body stream that records how many times it is polled.
struct CountingBody {
    polls: Arc<AtomicUsize>,
    data: Option<Bytes>,
}

impl Stream for CountingBody {
    type Item = Result<Bytes, io::Error>;
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Poll::Ready(self.data.take().map(Ok))
    }
}

/// Serialize tests in this binary that touch the global mount table (for plain `cargo test`).
static MOUNT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// S11 proving test: a concurrent change between lookup and lock acquisition is observed
/// fresh under the lock: removal yields 201 + upload audit, creation of exact spelling
/// yields 204 + edit audit, and creation of a different spelling yields 409 case-variant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_observes_post_lock_removal_creation_and_case_variant() {
    let _serial = MOUNT_LOCK.lock().await;
    let env = Env::new();
    let series_dir = env.lib("series");
    let local = Arc::new(TestLocalMount::new(env.base.clone()));
    let remote = Arc::new(DummyRemote {
        root: PathBuf::from("/unrelated-remote-s11"),
    });
    let _g_local = bunko_store::mount(local.clone());
    let _g_remote = bunko_store::mount(remote);

    // 1. Existing file removed between initial lookup and lock acquisition -> 201 + upload.
    let existing = env.lib("series/vanish.txt");
    std::fs::write(&existing, b"old").unwrap();
    let existing2 = existing.clone();
    local.arm_on_meta(series_dir.clone(), move || {
        std::fs::remove_file(&existing2).unwrap();
    });
    let r = env
        .req(
            Some("admin"),
            "PUT",
            "/mokuro-reader/series/vanish.txt",
            &[],
            b"new",
        )
        .await;
    assert_eq!(
        r.code(),
        201,
        "removed before lock must be 201: {}",
        r.text()
    );
    let audit = env.hooks.audits().pop().expect("audit");
    assert_eq!(audit.action, "upload");
    assert_eq!(audit.details.unwrap()["existed_before"], false);

    // 2. Missing file created with exact spelling between lookup and lock -> 204 + edit.
    let appeared = env.lib("series/exact.txt");
    let appeared2 = appeared.clone();
    local.arm_on_meta(series_dir.clone(), move || {
        std::fs::write(&appeared2, b"racer").unwrap();
    });
    let r = env
        .req(
            Some("admin"),
            "PUT",
            "/mokuro-reader/series/exact.txt",
            &[],
            b"mine",
        )
        .await;
    assert_eq!(
        r.code(),
        204,
        "created exact before lock must be 204: {}",
        r.text()
    );
    let audit = env.hooks.audits().pop().expect("audit");
    assert_eq!(audit.action, "edit");
    assert_eq!(audit.details.unwrap()["existed_before"], true);
    assert_eq!(std::fs::read(&appeared).unwrap(), b"mine");

    // 3. Missing file gets a differently spelled sibling between lookup and lock -> 409.
    let sibling = env.lib("series/CaseRace.txt");
    let sibling2 = sibling.clone();
    local.arm_on_meta(series_dir.clone(), move || {
        std::fs::write(&sibling2, b"racer").unwrap();
    });
    let r = env
        .req(
            Some("admin"),
            "PUT",
            "/mokuro-reader/series/caserace.txt",
            &[],
            b"mine",
        )
        .await;
    assert_eq!(
        r.code(),
        409,
        "different spelling before lock must be 409: {}",
        r.text()
    );
    assert_eq!(std::fs::read(&sibling).unwrap(), b"racer");
}

/// S12 proving test: a rejecting local mount (`caps().remote == false`) alongside an
/// unrelated remote mount is still consulted before any body poll, returns 503 with
/// Retry-After, keeps history cap precedence, and matches `fs::writable` with no remote.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_consults_rejecting_local_mount_before_polling_body() {
    let _serial = MOUNT_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    std::fs::create_dir_all(base.join("library/series")).unwrap();
    std::fs::create_dir_all(base.join("users/reader/history/dev")).unwrap();
    let env = Env::with_config(
        dir,
        base,
        bunko_dav::DavConfig {
            history: bunko_dav::HistoryLimits {
                max_file_bytes: 10,
                max_total_bytes: 20,
            },
            ..Default::default()
        },
    );
    let local = Arc::new(TestLocalMount::new(env.base.clone()));
    local.reject_writable.store(true, Ordering::SeqCst);
    let remote = Arc::new(DummyRemote {
        root: PathBuf::from("/unrelated-remote-s12"),
    });
    let _g_local = bunko_store::mount(local.clone());
    let g_remote = bunko_store::mount(remote);

    // Non-history PUT on local mount: rejected 503 with Retry-After and ZERO body polls.
    let polls = Arc::new(AtomicUsize::new(0));
    let req = Request::builder()
        .method("PUT")
        .uri("/mokuro-reader/series/blocked.txt")
        .header("content-length", "5")
        .body(Body::from_stream(CountingBody {
            polls: Arc::clone(&polls),
            data: Some(Bytes::from_static(b"hello")),
        }))
        .unwrap();
    let r = env.send(Some("admin"), req).await;
    assert_eq!(r.code(), 503, "{}", r.text());
    assert_eq!(r.header("retry-after"), Some("7"));
    assert_eq!(local.writable_calls.load(Ordering::SeqCst), 1);
    assert_eq!(polls.load(Ordering::SeqCst), 0, "body must not be polled");

    // History PUT over declared file cap: 413 precedes writable().
    let polls_over = Arc::new(AtomicUsize::new(0));
    let req = Request::builder()
        .method("PUT")
        .uri("/mokuro-reader/history/dev/over.events")
        .header("content-length", "99")
        .body(Body::from_stream(CountingBody {
            polls: Arc::clone(&polls_over),
            data: Some(Bytes::from(vec![b'x'; 99])),
        }))
        .unwrap();
    let r = env.send(Some("reader"), req).await;
    assert_eq!(r.code(), 413, "cap must precede writable: {}", r.text());
    assert_eq!(local.writable_calls.load(Ordering::SeqCst), 1);
    assert_eq!(polls_over.load(Ordering::SeqCst), 0);

    // History PUT within cap: hits writable() -> 503 with Retry-After and zero body polls.
    let polls_hist = Arc::new(AtomicUsize::new(0));
    let req = Request::builder()
        .method("PUT")
        .uri("/mokuro-reader/history/dev/ok.events")
        .header("content-length", "5")
        .body(Body::from_stream(CountingBody {
            polls: Arc::clone(&polls_hist),
            data: Some(Bytes::from_static(b"hello")),
        }))
        .unwrap();
    let r = env.send(Some("reader"), req).await;
    assert_eq!(r.code(), 503, "{}", r.text());
    assert_eq!(r.header("retry-after"), Some("7"));
    assert_eq!(local.writable_calls.load(Ordering::SeqCst), 2);
    assert_eq!(polls_hist.load(Ordering::SeqCst), 0);

    // Drop the unrelated remote mount: `!has_remote()` makes both `afs::writable` and
    // `fs::writable` no-ops (Ok(())), and PUT succeeds without calling `writable()`.
    drop(g_remote);
    assert!(bunko_store::fs::writable(env.lib("series/ok.txt")).is_ok());
    assert!(
        bunko_store::afs::writable(env.lib("series/ok.txt"))
            .await
            .is_ok()
    );
    let r = env
        .req(
            Some("admin"),
            "PUT",
            "/mokuro-reader/series/ok.txt",
            &[],
            b"ok",
        )
        .await;
    assert_eq!(r.code(), 201, "{}", r.text());
    assert_eq!(local.writable_calls.load(Ordering::SeqCst), 2);
}
