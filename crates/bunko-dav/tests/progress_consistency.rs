//! I2 proving test: a cached root `Depth: infinity` PROPFIND must never combine a newer
//! `volume-data.json` version with an omitted `goals.json` that was created before that
//! `volume-data.json` update (a state trunk's per-file lookups cannot produce).
//!
//! Kept in its own test binary because mounting test stores mutates the global
//! `bunko_store` mount table.

#![allow(clippy::disallowed_methods)]

mod common;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use bunko_store::{
    Caps, File, LibraryStore, LocalPath, LocalStore, Meta, OpenOptions, Published, ReadDir,
    Version, WatchGuard, WatchSink, WriteIntent,
};
use common::*;
use parking_lot::Mutex;

struct DummyRemote(PathBuf);

impl LibraryStore for DummyRemote {
    fn root(&self) -> &Path {
        &self.0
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

struct BarrierLocalMount {
    inner: LocalStore,
    target: PathBuf,
    pause: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl BarrierLocalMount {
    fn new(root: PathBuf, target: PathBuf) -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        (
            Self {
                inner: LocalStore::new(&root),
                target,
                pause: Mutex::new(Some((reached_tx, release_rx))),
            },
            reached_rx,
            release_tx,
        )
    }
}

impl LibraryStore for BarrierLocalMount {
    fn root(&self) -> &Path {
        self.inner.root()
    }
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
    fn metadata(&self, p: &Path) -> io::Result<Meta> {
        let pair = if p == self.target {
            self.pause.lock().take()
        } else {
            None
        };
        if let Some((reached, release)) = pair {
            let _ = reached.send(());
            let _ = release.recv();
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
}

/// I2: A signed-in account starts with only `volume-data.json` (version A). Pause a cached
/// root `Depth: infinity` PROPFIND immediately before the first stat of `volume-data.json`,
/// complete two ordered PUTs (`goals.json`, then `volume-data.json` version B), and
/// resume. Once the listing observes version B, it must also include `goals.json`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cached_root_propfind_never_reports_newer_volume_data_without_prior_goals() {
    let env = Arc::new(Env::new());
    let reader_dir = std::fs::canonicalize(env.base.join("users/reader")).unwrap();
    let vol_path = reader_dir.join("volume-data.json");
    std::fs::write(&vol_path, br#"{"v":"A"}"#).unwrap();

    // Warm the shared root `Depth: infinity` cache before installing the barrier.
    let warm = env
        .req(
            None,
            "PROPFIND",
            "/mokuro-reader",
            &[("depth", "infinity")],
            b"",
        )
        .await;
    assert_eq!(warm.code(), 207);

    let (local, reached_rx, release_tx) =
        BarrierLocalMount::new(reader_dir.clone(), vol_path.clone());
    let _g_remote =
        bunko_store::mount(Arc::new(DummyRemote(PathBuf::from("/unrelated-remote-i2"))));
    let _g_local = bunko_store::mount(Arc::new(local));
    // Ensure the barrier always releases before `_g_local` drops (which acquires
    // `MOUNTS.write()` while the paused worker holds `MOUNTS.read_recursive()`).
    struct ReleaseOnDrop(Option<mpsc::Sender<()>>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    let mut release = ReleaseOnDrop(Some(release_tx));

    let env_pf = Arc::clone(&env);
    let pf_task = tokio::spawn(async move {
        env_pf
            .req(
                Some("reader"),
                "PROPFIND",
                "/mokuro-reader",
                &[("depth", "infinity")],
                b"",
            )
            .await
    });

    // Wait until the PROPFIND worker reaches `metadata(volume-data.json)`.
    tokio::task::spawn_blocking(move || {
        reached_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("PROPFIND did not reach metadata(volume-data.json) in time")
    })
    .await
    .unwrap();

    // Complete the two ordered PUTs: first create `goals.json`, then update
    // `volume-data.json` to version B (24 bytes).
    let put_goals = env
        .req(
            Some("reader"),
            "PUT",
            "/mokuro-reader/goals.json",
            &[],
            br#"{"goal":1}"#,
        )
        .await;
    assert_eq!(put_goals.code(), 201, "{}", put_goals.text());

    let body_b = br#"{"v":"BBBBBBBBBBBBBBBB"}"#;
    let put_vol = env
        .req(
            Some("reader"),
            "PUT",
            "/mokuro-reader/volume-data.json",
            &[],
            body_b,
        )
        .await;
    assert_eq!(put_vol.code(), 204, "{}", put_vol.text());

    // Release the paused stat so PROPFIND reads version B of `volume-data.json`.
    release.0.take().unwrap().send(()).unwrap();
    let pf = pf_task.await.unwrap();
    assert_eq!(pf.code(), 207, "{}", pf.text());
    let xml = pf.text();

    let expected_len = format!("<D:getcontentlength>{}</D:getcontentlength>", body_b.len());
    assert!(
        xml.contains(&expected_len),
        "expected version B length ({expected_len}) in PROPFIND XML:\n{xml}"
    );
    assert!(
        xml.contains("/mokuro-reader/goals.json"),
        "PROPFIND reported version B of volume-data.json without goals.json created before it:\n{xml}"
    );
}
