//! S2 & S21 proving tests for `RemoteStore::folded_child`: direct live folded-name
//! lookup on indexed remote stores with non-minimal store winners, staged files,
//! reserved root names, and post-rewrite shadowing.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::{RemoteStore, RemoteStoreConfig};
use bunko_store::{
    Durability, FoldedChild, LibraryStore, Mode, MountGuard, OpenOptions, Origin, WriteIntent, fs,
};
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(20);

fn wait_until(mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn start(fake: FakeBackend) -> (TempDir, PathBuf, Arc<RemoteStore<FakeBackend>>, MountGuard) {
    let tmp = TempDir::new().unwrap();
    let mut cfg = RemoteStoreConfig::new(
        tmp.path().join("cloud/s/library"),
        tmp.path().join("cloud/s"),
        FOLDER,
    );
    cfg.poll_active = Duration::from_secs(3600);
    cfg.poll_idle = Duration::from_secs(3600);
    cfg.mount_id = 42;
    cfg.lease = false;
    let root = cfg.root.clone();
    let store = RemoteStore::open(cfg, fake).unwrap();
    assert!(store.wait_steady(WAIT), "{:?}", store.engine_state());
    wait_until(|| store.backend().change_pages() >= 1 && store.adopted());
    let mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);
    (tmp, root, store, mount)
}

#[test]
fn remote_folded_child_handles_unique_missing_reserved_nonminimal_winner_and_staging() {
    let fake = FakeBackend::drive_like();
    fake.reader_put(&format!("{FOLDER}/Series A/Vol 1.cbz"), b"archive");
    fake.reader_put(&format!("{FOLDER}/Series A/Vol 1.webp"), b"cover");
    fake.reader_put(&format!("{FOLDER}/goals.json"), b"{}");
    // Non-minimal store winner: `vol.cbz` is created BEFORE `Vol.cbz` (byte-larger wins
    // because Drive's store winner is the oldest entry, not byte minimum).
    fake.reader_put(&format!("{FOLDER}/Mixed/vol.cbz"), b"older-winner");
    fake.reader_put(&format!("{FOLDER}/Mixed/Vol.cbz"), b"newer-loser");
    // `vol.webp` is older (wins its fold group) and belongs to winning `vol.cbz`;
    // `Vol.mokuro` has no fold sibling of its own yet is hidden by shadowed `Vol.cbz`.
    fake.reader_put(&format!("{FOLDER}/Mixed/vol.webp"), b"shown-cover");
    fake.reader_put(&format!("{FOLDER}/Mixed/Vol.webp"), b"shadowed-cover");
    fake.reader_put(&format!("{FOLDER}/Mixed/Vol.mokuro"), b"hidden-sidecar");

    let (_tmp, root, store, _mount) = start(fake);

    // 1. Unique ordinary folder & file.
    assert_eq!(
        fs::folded_child(&root, "series a", true),
        FoldedChild::Unique {
            name: "Series A".into(),
            is_dir: true,
        }
    );
    assert_eq!(
        fs::folded_child(root.join("Series A"), "vol 1.cbz", false),
        FoldedChild::Unique {
            name: "Vol 1.cbz".into(),
            is_dir: false,
        }
    );
    // 2. Definitively missing.
    assert_eq!(fs::folded_child(&root, "nope", true), FoldedChild::Missing);
    assert_eq!(
        fs::folded_child(root.join("Series A"), "missing.cbz", false),
        FoldedChild::Missing
    );
    // 3. Reserved per-user root name at library root.
    assert_eq!(
        fs::folded_child(&root, "goals.json", true),
        FoldedChild::Missing
    );
    assert_eq!(
        fs::folded_child(&root, "goals.json", false),
        FoldedChild::Unique {
            name: "goals.json".into(),
            is_dir: false,
        }
    );
    // 4. Colliding entries with non-minimal store winner: must return Fallback so
    //    PathCase consults case_winner and hidden_in.
    assert_eq!(
        fs::folded_child(root.join("Mixed"), "vol.cbz", false),
        FoldedChild::Fallback
    );
    let canon = bunko_dav::LibraryPathCanonicalizer::new(&root);
    assert_eq!(canon.canonicalize("Mixed/Vol.cbz", None), "Mixed/vol.cbz");
    assert_eq!(canon.canonicalize("Mixed/vol.cbz", None), "Mixed/vol.cbz");
    assert!(canon.reaches("Mixed/vol.cbz"));
    assert!(!canon.reaches("Mixed/Vol.cbz"));
    assert!(canon.reaches("Mixed/vol.webp"));
    assert!(!canon.reaches("Mixed/Vol.webp"));
    // `Vol.mokuro` is a unique folded entry in `Mixed`, yet because it has a sidecar suffix
    // `on_disk_name` falls back to `read_dir` + `hidden_in` and hides it!
    assert_eq!(
        fs::folded_child(root.join("Mixed"), "vol.mokuro", false),
        FoldedChild::Unique {
            name: "Vol.mokuro".into(),
            is_dir: false,
        }
    );
    assert!(!canon.reaches("Mixed/Vol.mokuro"));
    assert_eq!(
        canon.canonicalize("Mixed/Vol.mokuro", None),
        "Mixed/Vol.mokuro"
    );

    // 5. Staged file matching the fold forces Fallback so staging is never missed.
    let staged_path = root.join("Series A/Staged.cbz");
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(true);
    let _f = store.open_with(&staged_path, &o).unwrap();
    assert_eq!(
        fs::folded_child(root.join("Series A"), "staged.cbz", false),
        FoldedChild::Fallback
    );
    assert_eq!(
        canon.canonicalize("Series A/staged.cbz", None),
        "Series A/Staged.cbz"
    );
    assert!(canon.reaches("Series A/Staged.cbz"));
}

/// C1: A pending deferred sidecar whose index row was concurrently replaced by a
/// provider directory of the same exact name must fall back to `read_dir` (which sees
/// the live deferred file via `meta(c)`), never short-circuit as `Unique { is_dir: true }`
/// and bypass archive shadowing.
#[test]
fn remote_folded_child_falls_back_for_pending_sidecar_under_same_named_dir() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_mkdir(FOLDER);
    fake.reader_mkdir(&format!("{FOLDER}/S"));
    // Older `V.cbz` wins over newer `v.cbz` (Drive's store winner is the oldest entry).
    fake.reader_put(&format!("{FOLDER}/S/V.cbz"), b"older-winner");
    fake.reader_put(&format!("{FOLDER}/S/v.cbz"), b"newer-loser");

    let tmp = TempDir::new().unwrap();
    let mut cfg = RemoteStoreConfig::new(
        tmp.path().join("cloud/s/library"),
        tmp.path().join("cloud/s"),
        FOLDER,
    );
    cfg.poll_active = Duration::from_secs(3600);
    cfg.poll_idle = Duration::from_secs(3600);
    cfg.mount_id = 43;
    cfg.lease = false;
    cfg.case_merge = false;
    let root = cfg.root.clone();
    let store = RemoteStore::open_shared(cfg, fake.clone()).unwrap();
    let open = Arc::new(AtomicBool::new(false));
    let open_gate = open.clone();
    store.set_lease_gate(Arc::new(move || open_gate.load(Ordering::Acquire)));
    assert!(store.wait_steady(WAIT), "{:?}", store.engine_state());
    wait_until(|| store.backend().change_pages() >= 1 && store.adopted());
    // Settle initial steady poll before deferred write.
    for _ in 0..2 {
        let n = fake.calls(FakeOp::Changes);
        store.feed().poll_now();
        wait_until(|| fake.calls(FakeOp::Changes) > n);
    }
    let _mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);

    // Publish a deferred write of `S/v.webp` (owned by shadowed `v.cbz`) while the gate
    // holds it in the outbox so `entry.pending_op` stays live and the staging key is gone.
    let staged = tmp.path().join("staged-v.webp");
    std::fs::write(&staged, b"hidden-cover-bytes").unwrap();
    store
        .publish(
            &staged,
            &root.join("S/v.webp"),
            &WriteIntent::new(
                Mode::CreateNew,
                Origin::Ocr { claim: "c1".into() },
                Durability::Deferred,
            ),
        )
        .unwrap();
    wait_until(|| store.outbox().first().is_some_and(|op| op.state == "HELD"));

    // Provider concurrently adds a directory with the exact same name `S/v.webp`.
    // Recomputing the row sets `entry.kind = KIND_DIR` while `pending_op` stays live.
    fake.reader_mkdir(&format!("{FOLDER}/S/v.webp"));
    for _ in 0..2 {
        let n = fake.calls(FakeOp::Changes);
        store.feed().poll_now();
        wait_until(|| fake.calls(FakeOp::Changes) > n);
    }

    // Live metadata still reports the pending deferred write as a file.
    assert!(fs::metadata(root.join("S/v.webp")).unwrap().is_file());
    // `folded_child` must fall back instead of returning `Unique { is_dir: true }`.
    assert_eq!(
        fs::folded_child(root.join("S"), "v.webp", false),
        FoldedChild::Fallback
    );
    // And `LibraryPathCanonicalizer::reaches` must hide `S/v.webp` (shadowed by `V.cbz`).
    let canon = bunko_dav::LibraryPathCanonicalizer::new(&root);
    assert!(canon.reaches("S/V.cbz"));
    assert!(!canon.reaches("S/v.cbz"));
    assert!(
        !canon.reaches("S/v.webp"),
        "pending remote sidecar shadowed by V.cbz must stay hidden"
    );
}
