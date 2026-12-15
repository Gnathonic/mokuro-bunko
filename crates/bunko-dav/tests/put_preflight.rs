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

/// I1: A non-history PUT started with no remote mounted must still consult `fs::writable`
/// after awaiting post-lock metadata if a remote mount arrives during that await,
/// answering 503 with Retry-After and never polling the body.
#[tokio::test]
async fn put_rejects_when_remote_mount_added_during_post_lock_stat() {
    let _serial = MOUNT_LOCK.lock().await;
    let env = Env::new();
    let local = Arc::new(TestLocalMount::new(env.base.clone()));
    local.reject_writable.store(true, Ordering::SeqCst);
    let _g_local = bunko_store::mount(local.clone());

    // On a current_thread runtime, every blocking hop yields a deterministic `Poll::Pending`.
    // Mount the unrelated remote at each pending boundary before staging begins: at the exact
    // boundary where `put` is awaiting `afs::metadata(&dest)` (after entering the `!has_remote`
    // branch), the live mount table must be rechecked so the rejecting local store answers 503.
    let mut saw_metadata_boundary = false;
    for mount_at_pending in 1usize..=8 {
        let name = format!("race-{mount_at_pending}.txt");
        let uri = format!("/mokuro-reader/series/{name}");
        let polls = Arc::new(AtomicUsize::new(0));
        let req = Request::builder()
            .method("PUT")
            .uri(&uri)
            .header("content-length", "5")
            .body(Body::from_stream(CountingBody {
                polls: Arc::clone(&polls),
                data: Some(Bytes::from_static(b"hello")),
            }))
            .unwrap();

        let fut = env.send(Some("admin"), req);
        tokio::pin!(fut);
        let mut pending_count = 0usize;
        let mut g_remote: Option<bunko_store::MountGuard> = None;
        let resp = std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
            Poll::Ready(r) => Poll::Ready(r),
            Poll::Pending => {
                pending_count += 1;
                if pending_count == mount_at_pending && g_remote.is_none() {
                    g_remote = Some(bunko_store::mount(Arc::new(DummyRemote {
                        root: PathBuf::from(format!("/unrelated-remote-i1-{mount_at_pending}")),
                    })));
                    if pending_count == 8 {
                        saw_metadata_boundary = true;
                    }
                }
                Poll::Pending
            }
        })
        .await;
        drop(g_remote);

        assert_eq!(
            resp.code(),
            503,
            "mount at pending #{mount_at_pending} bypassed rejecting mount: {}",
            resp.text()
        );
        assert_eq!(resp.header("retry-after"), Some("7"));
        assert_eq!(
            polls.load(Ordering::SeqCst),
            0,
            "mount at pending #{mount_at_pending} polled body despite rejecting mount"
        );
        assert!(
            !env.lib(&format!("series/{name}")).exists(),
            "mount at pending #{mount_at_pending} committed file despite rejecting mount"
        );
    }
    assert!(
        saw_metadata_boundary,
        "expected PUT to reach the post-lock metadata await boundary"
    );
}

/// Remote store that covers `root` and returns fixed metadata (for M1) or injects a panic
/// on `metadata` / `writable` (for M2).
struct FaultRemote {
    root: PathBuf,
    inner: LocalStore,
    panic_on_meta_for: Mutex<Option<PathBuf>>,
    panic_on_writable: AtomicBool,
    reject_writable: AtomicBool,
    fixed_meta: Mutex<Option<Meta>>,
}

impl FaultRemote {
    fn new(root: PathBuf) -> Self {
        Self {
            inner: LocalStore::new(&root),
            root,
            panic_on_meta_for: Mutex::new(None),
            panic_on_writable: AtomicBool::new(false),
            reject_writable: AtomicBool::new(false),
            fixed_meta: Mutex::new(None),
        }
    }
}

impl LibraryStore for FaultRemote {
    fn root(&self) -> &Path {
        &self.root
    }
    fn caps(&self) -> Caps {
        Caps {
            remote: true,
            ..self.inner.caps()
        }
    }
    fn metadata(&self, p: &Path) -> io::Result<Meta> {
        if let Some(target) = self.panic_on_meta_for.lock().as_ref()
            && target == p
        {
            panic!("injected metadata panic");
        }
        if let Some(m) = self.fixed_meta.lock().clone() {
            return Ok(m);
        }
        self.inner.metadata(p)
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
    fn local_path(&self, p: &Path, v: Option<&Version>) -> io::Result<LocalPath> {
        self.inner.local_path(p, v)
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
        if self.panic_on_writable.load(Ordering::SeqCst) {
            panic!("injected writable panic");
        }
        if self.reject_writable.load(Ordering::SeqCst) {
            Err(bunko_store::unavailable_for(
                "remote refused write",
                Duration::from_secs(7),
            ))
        } else {
            Ok(())
        }
    }
}

/// M1: PUT must choose the ETag backend *after* `after_commit` hooks run, so if a hook
/// installs a remote mount covering the destination, the response ETag comes from that
/// remote store rather than the underlying local path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_chooses_etag_backend_after_hook_mounts_remote() {
    struct MountingHook {
        remote: Arc<FaultRemote>,
        guard: Mutex<Option<bunko_store::MountGuard>>,
    }
    impl bunko_dav::DavHooks for MountingHook {
        fn archive_arrived(&self, _cbz: &Path) {
            *self.guard.lock() = Some(bunko_store::mount(self.remote.clone()));
        }
    }

    let _serial = MOUNT_LOCK.lock().await;
    let env = Env::new();
    let remote_meta = Meta::Remote(bunko_store::RemoteMeta {
        size: 987_654,
        mtime_ns: 1_700_000_000_123_456_789,
        ctime_s: 1_700_000_000,
        is_dir: false,
        dev: 99,
        ino: 12345,
        cver: Some(Version::new("remote-hook-etag-v1")),
        own: true,
        sha256: None,
    });
    let remote = Arc::new(FaultRemote::new(env.lib("")));
    *remote.fixed_meta.lock() = Some(remote_meta);

    let hook = Arc::new(MountingHook {
        remote,
        guard: Mutex::new(None),
    });
    let mut ctx = env.ctx(Some("admin"));
    ctx.hooks = hook.clone();
    let body = cbz_bytes(1);
    let req = Request::builder()
        .method("PUT")
        .uri("/mokuro-reader/series/hookmount.cbz")
        .body(Body::from(body))
        .unwrap();
    let r = env.send_ctx(ctx, req).await;
    assert_eq!(r.code(), 201, "{}", r.text());
    // Must match the remote mount's metadata, not the underlying local file's ETag.
    let expected_local_etag = {
        let m = std::fs::metadata(env.lib("series/hookmount.cbz")).unwrap();
        let mtime_ms = m
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        format!("\"{}-{}\"", m.len(), mtime_ms)
    };
    let got_etag = r.header("etag").expect("etag header").to_string();
    assert_ne!(
        got_etag, expected_local_etag,
        "ETag must come from the remote mount installed by the hook, not the local file"
    );
    assert!(
        got_etag.contains("987654"),
        "expected remote metadata size in ETag, got {got_etag}"
    );
    drop(hook.guard.lock().take());
}

/// M2: Preflight must preserve trunk's separate panic boundaries:
/// - a panic in remote post-lock `metadata()` is treated as absent so `writable()` still
///   runs and answers 503 with Retry-After;
/// - a panic in history `writable()` goes through the DAV blocking error path (500
///   "internal error"), not `Rejection::from_io`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_preserves_panic_error_boundaries_in_preflight() {
    let _serial = MOUNT_LOCK.lock().await;
    let env = Env::new();
    std::fs::create_dir_all(env.base.join("users/reader/history/dev")).unwrap();

    let remote = Arc::new(FaultRemote::new(env.base.clone()));
    let _g = bunko_store::mount(remote.clone());

    // 1. Non-history PUT: panic on post-lock metadata + 503 on writable -> must answer 503
    //    with Retry-After: 7 (not 500 from an unwound fused job).
    let dest = env.lib("series/meta-panic.txt");
    *remote.panic_on_meta_for.lock() = Some(dest);
    remote.reject_writable.store(true, Ordering::SeqCst);
    let r = env
        .req(
            Some("admin"),
            "PUT",
            "/mokuro-reader/series/meta-panic.txt",
            &[],
            b"data",
        )
        .await;
    assert_eq!(
        r.code(),
        503,
        "metadata panic must not bypass writable refusal: {}",
        r.text()
    );
    assert_eq!(r.header("retry-after"), Some("7"));

    // 2. History PUT: panic on writable -> DAV blocking error path (500 "internal error"),
    //    NOT `Rejection::from_io` ("accepting the upload").
    *remote.panic_on_meta_for.lock() = None;
    remote.reject_writable.store(false, Ordering::SeqCst);
    remote.panic_on_writable.store(true, Ordering::SeqCst);
    let r = env
        .req(
            Some("reader"),
            "PUT",
            "/mokuro-reader/history/dev/writable-panic.events",
            &[],
            b"hello",
        )
        .await;
    assert_eq!(r.code(), 500, "{}", r.text());
    let body = r.json();
    assert_eq!(
        body["reason"], "server-error",
        "expected DAV blocking error verdict, got: {body}"
    );
    assert_eq!(
        body["detail"], "The server could not store the upload (500).",
        "expected DAV blocking error detail, got: {body}"
    );
    assert!(
        !r.text().contains("accepting the upload"),
        "writable panic must not be converted through Rejection::from_io: {}",
        r.text()
    );
}
