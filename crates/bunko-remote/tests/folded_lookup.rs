//! S2 & S21 proving tests for `RemoteStore::folded_child`: direct live folded-name
//! lookup on indexed remote stores with non-minimal store winners, staged files,
//! reserved root names, and post-rewrite shadowing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bunko_remote::fake::FakeBackend;
use bunko_remote::{RemoteStore, RemoteStoreConfig};
use bunko_store::{FoldedChild, LibraryStore, MountGuard, OpenOptions, fs};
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
