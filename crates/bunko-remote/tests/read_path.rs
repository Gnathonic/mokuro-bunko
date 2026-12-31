//! The RemoteStore read path (plan M2 task 4; spec §3.1, §5.2, §5.5, §5.6, D24):
//! a store over FakeBackend, mounted, driven through `bunko_store::fs` from std
//! threads, with real temp dirs.

use std::io::{Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, mpsc};
use std::time::{Duration, Instant};

use bunko_library::archive::zipdir::{open_member, read_central_directory};
use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::{BErr, RemoteStore, RemoteStoreConfig};
use bunko_store::{LibraryStore, Meta, MountGuard, WatchEvent, fs};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const MOUNT_ID: u64 = 7;
const WAIT: Duration = Duration::from_secs(20);

struct T {
    _tmp: TempDir,
    root: PathBuf,
    store: Arc<RemoteStore<FakeBackend>>,
    _mount: MountGuard,
}

impl T {
    fn fake(&self) -> &FakeBackend {
        self.store.backend()
    }

    fn abs(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for s in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(s);
        }
        p
    }

    /// The reader writes `rel` (under the root folder); the feed polls and the index
    /// shows the new version.
    fn reader_replace(&self, rel: &str, bytes: &[u8]) {
        let n = self.fake().reader_put(&format!("{FOLDER}/{rel}"), bytes);
        self.sync_to(rel, &n.cver);
    }

    fn sync_to(&self, rel: &str, cver: &str) {
        let p = self.abs(rel);
        self.store.feed().poll_now();
        wait_until(|| {
            fs::metadata(&p)
                .ok()
                .is_some_and(|m| m.version().map(|v| v.as_str()) == Some(cver))
        });
    }
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn config(tmp: &TempDir) -> RemoteStoreConfig {
    let mut cfg = RemoteStoreConfig::new(
        tmp.path().join("cloud/s/library"),
        tmp.path().join("cloud/s"),
        FOLDER,
    );
    // The feed polls only when asked to.
    cfg.poll_active = Duration::from_secs(3600);
    cfg.poll_idle = Duration::from_secs(3600);
    cfg.mount_id = MOUNT_ID;
    cfg.lease = false;
    // No test depends on the real disk: a roomy one unless a test sets its own.
    cfg.disk = bunko_remote::disk::DiskProbe::roomy();
    cfg
}

fn start(
    fake: FakeBackend,
    files: &[(&str, &[u8])],
    tune: impl FnOnce(&mut RemoteStoreConfig),
) -> T {
    for (rel, bytes) in files {
        fake.reader_put(&format!("{FOLDER}/{rel}"), bytes);
    }
    let tmp = TempDir::new().unwrap();
    let mut cfg = config(&tmp);
    tune(&mut cfg);
    let root = cfg.root.clone();
    let upkeep = cfg.upkeep;
    let store = RemoteStore::open(cfg, fake).unwrap();
    assert!(store.wait_steady(WAIT), "{:?}", store.engine_state());
    // The engine reports Steady before its first poll and before the first adoption.
    // A change made now could still be in that poll's page, and health is Syncing
    // while the adoption runs: wait until that page is cut and the adoption is done.
    wait_until(|| store.backend().change_pages() >= 1 && store.adopted());
    // The index upkeep runs in the background from open and ends with a truncating
    // checkpoint that shrinks the store's folder. The fake disks measure free space
    // by that folder's size, so a test starts once the upkeep has stopped: a
    // checkpoint after `set_free` would lift a disk set just under the floor above it.
    if upkeep {
        use bunko_remote::upkeep::IndexUpkeep;
        wait_until(|| {
            matches!(
                store.index_stats().upkeep,
                IndexUpkeep::Done | IndexUpkeep::WaitingForRoom { .. } | IndexUpkeep::Retrying
            )
        });
    }
    let mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);
    T {
        _tmp: tmp,
        root,
        store,
        _mount: mount,
    }
}

/// Deterministic incompressible bytes.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// A stored zip of `n` members of `each` bytes: `(bytes, members)`.
fn archive(n: usize, each: usize, seed: u64) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let members: Vec<(String, Vec<u8>)> = (0..n)
        .map(|i| (format!("{i:03}.jpg"), noise(each, seed + i as u64)))
        .collect();
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in &members {
        w.start_file(name.as_str(), opts).unwrap();
        w.write_all(data).unwrap();
    }
    (w.finish().unwrap().into_inner(), members)
}

const SIDECAR: &[u8] = br#"{"version":"0.2.1","pages":[]}"#;

fn tree(zip: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("Series A/vol1.cbz", zip.to_vec()),
        ("Series A/vol1.mokuro", SIDECAR.to_vec()),
        ("Series A/cover.webp", noise(70_000, 1)),
        ("Series B/vol2.mokuro", br#"{"pages":[1]}"#.to_vec()),
        ("series.txt", b"top".to_vec()),
    ]
}

fn start_tree(fake: FakeBackend, zip: &[u8]) -> T {
    let files = tree(zip);
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (*p, b.as_slice())).collect();
    start(fake, &refs, |_| {})
}

type Profile = fn() -> FakeBackend;

fn profiles() -> [(&'static str, Profile); 2] {
    [
        ("drive_like", FakeBackend::drive_like as Profile),
        ("webdav_cas", FakeBackend::webdav_cas),
    ]
}

fn remote(m: &Meta) -> &bunko_store::RemoteMeta {
    match m {
        Meta::Remote(r) => r,
        Meta::Std(_) => panic!("a local Meta from the remote store"),
    }
}

fn berr(e: &std::io::Error) -> Option<&BErr> {
    e.get_ref().and_then(|x| x.downcast_ref::<BErr>())
}

#[test]
fn metadata_and_read_dir_match_the_fake_tree() {
    let (zip, _) = archive(3, 2 << 20, 10);
    for (name, mk) in profiles() {
        let t = start_tree(mk(), &zip);
        let root = fs::metadata(&t.root).unwrap();
        assert!(root.is_dir(), "{name}");
        let mut inos = std::collections::HashSet::new();
        for (rel, bytes) in tree(&zip) {
            let p = t.abs(rel);
            let node = t.fake().node_at(&format!("{FOLDER}/{rel}")).unwrap();
            let m = fs::metadata(&p).unwrap();
            let r = remote(&m);
            assert!(
                m.is_file() && !m.is_dir() && !m.is_symlink(),
                "{name} {rel}"
            );
            assert_eq!(m.len(), bytes.len() as u64, "{name} {rel}");
            assert_eq!(r.dev, MOUNT_ID);
            assert!(inos.insert(r.ino), "{name}: ino reused");
            assert_eq!(m.version().map(|v| v.as_str()), Some(node.cver.as_str()));
            assert!(!m.own());
            // D3: the listed seconds are what the reader compares.
            let (secs, _) = m.unix_mtime().unwrap();
            assert_eq!(secs, node.base_mtime_ms.div_euclid(1000), "{name} {rel}");
            assert_eq!(remote(&fs::symlink_metadata(&p).unwrap()), r);
            assert_eq!(fs::canonicalize(&p).unwrap(), p);
            let link = fs::read_link(&p).unwrap_err();
            assert_eq!(link.kind(), std::io::ErrorKind::InvalidInput);
        }
        // The root lists its folders and files by name, with their metadata.
        let top: Vec<(String, bool)> = fs::read_dir(&t.root)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().into_string().unwrap(),
                    e.file_type().unwrap().is_dir(),
                )
            })
            .collect();
        assert_eq!(
            top,
            vec![
                ("Series A".to_string(), true),
                ("Series B".to_string(), true),
                ("series.txt".to_string(), false)
            ],
            "{name}"
        );
        let a: Vec<(String, u64, PathBuf, u64)> = fs::read_dir(t.abs("Series A"))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                let ino = remote(&m).ino;
                (e.file_name().into_string().unwrap(), m.len(), e.path(), ino)
            })
            .collect();
        let names: Vec<&str> = a.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(names, ["cover.webp", "vol1.cbz", "vol1.mokuro"], "{name}");
        for (n, len, path, ino) in &a {
            assert_eq!(*path, t.abs(&format!("Series A/{n}")));
            let m = fs::metadata(path).unwrap();
            assert_eq!((m.len(), remote(&m).ino), (*len, *ino));
        }
        let dir = fs::metadata(t.abs("Series A")).unwrap();
        assert!(dir.is_dir() && remote(&dir).dev == MOUNT_ID);
        assert_eq!(
            fs::read_dir(t.abs("series.txt")).err().unwrap().kind(),
            std::io::ErrorKind::NotADirectory
        );
        // Lookup is byte-exact; the case winner answers a folded request.
        assert!(!fs::exists(t.abs("series a")));
        assert_eq!(
            t.store.case_winner(&t.root, "series a").as_deref(),
            Some("Series A")
        );
        assert_eq!(t.store.case_winner(&t.root, "nothing"), None);
        // An indexed folder already exists (no network); a write is one Sync publish.
        t.fake().reset_calls();
        fs::create_dir_all(t.abs("Series A")).unwrap();
        assert_eq!(t.fake().calls(FakeOp::Mkdir), 0);
        fs::write(t.abs("Series A/x.txt"), b"x").unwrap();
        assert_eq!(fs::read(t.abs("Series A/x.txt")).unwrap(), b"x");
        assert!(t.store.caps().remote);
        assert!(!t.store.caps().local_paths && !t.store.caps().symlinks);
        assert_eq!(t.store.health(), bunko_store::Health::Online);
    }
}

#[test]
fn paths_outside_the_root_are_not_found() {
    let t = start(FakeBackend::webdav_cas(), &[("S/a.mokuro", b"{}")], |_| {});
    let nf = std::io::ErrorKind::NotFound;
    for p in [
        PathBuf::from("/elsewhere/a.mokuro"),
        t.root.join("..").join("library").join("S"),
        t.root.join("S").join("..").join("S"),
        t.root.join("missing"),
        t.root.join("S/a.mokuro/deeper"),
        t.root.parent().unwrap().join("library2/S"),
    ] {
        assert_eq!(
            t.store.metadata(&p).unwrap_err().kind(),
            nf,
            "{}",
            p.display()
        );
        assert_eq!(t.store.open(&p).unwrap_err().kind(), nf, "{}", p.display());
        assert!(t.store.read_dir(&p).is_err(), "{}", p.display());
    }
    // The synthetic root never exists on disk.
    assert!(!t.root.exists());
}

#[test]
fn small_file_hits_the_backend_once_then_the_cache() {
    for (name, mk) in profiles() {
        let t = start(mk(), &[("S/vol.mokuro", SIDECAR)], |_| {});
        let p = t.abs("S/vol.mokuro");
        t.fake().reset_calls();
        assert_eq!(fs::read(&p).unwrap(), SIDECAR, "{name}");
        assert_eq!(t.fake().calls(FakeOp::Read), 1, "{name}");
        assert_eq!(fs::read_to_string(&p).unwrap().as_bytes(), SIDECAR);
        let mut f = fs::File::open(&p).unwrap();
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        assert_eq!(s.as_bytes(), SIDECAR);
        let node = t.fake().node_at(&format!("{FOLDER}/S/vol.mokuro")).unwrap();
        assert_eq!(
            f.metadata().unwrap().version().map(|v| v.as_str()),
            Some(node.cver.as_str())
        );
        let sha: [u8; 32] = Sha256::digest(SIDECAR).into();
        assert_eq!(t.store.content_sha256(&p).unwrap(), Some(sha));
        assert_eq!(
            t.fake().calls(FakeOp::Read),
            1,
            "{name}: served from the cache"
        );
        assert_eq!(t.store.cache_stats().blobs, 1);

        // A reader replace: the next read fetches the new version, once.
        let v2 = br#"{"version":"0.2.1","pages":[{"img_width":1}]}"#;
        t.reader_replace("S/vol.mokuro", v2);
        assert_eq!(fs::read(&p).unwrap(), v2, "{name}");
        assert_eq!(fs::read(&p).unwrap(), v2, "{name}");
        assert_eq!(t.fake().calls(FakeOp::Read), 2, "{name}");
        // The old file's version-bound handle keeps its metadata.
        assert_eq!(
            f.metadata().unwrap().version().map(|v| v.as_str()),
            Some(node.cver.as_str())
        );
    }
}

#[test]
fn archive_reads_are_ranged_and_pinned_and_reuse_the_zipdir() {
    let (zip, members) = archive(4, (3 << 20) / 2, 20);
    assert!(zip.len() > 4 << 20);
    for (name, mk) in profiles() {
        let t = start(mk(), &[("S/v.cbz", &zip)], |_| {});
        let p = t.abs("S/v.cbz");
        let node = t.fake().node_at(&format!("{FOLDER}/S/v.cbz")).unwrap();
        t.fake().reset_calls();
        let mut f = fs::File::open(&p).unwrap();
        assert_eq!(
            t.fake().calls(FakeOp::Read),
            0,
            "{name}: opening reads nothing"
        );
        let entries = read_central_directory(&mut f).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.filename.as_str()).collect();
        let want: Vec<&str> = members.iter().map(|m| m.0.as_str()).collect();
        assert_eq!(names, want, "{name}");
        let cd_reads = t.fake().read_log();
        assert_eq!(cd_reads.len(), 1, "{name}: one tail read: {cd_reads:?}");
        assert!(
            cd_reads
                .iter()
                .all(|r| r.range.is_some() && r.pin == node.pin)
        );

        // One member: ranged reads only, far less than the archive.
        let e = &entries[2];
        let mut got = Vec::new();
        open_member(&p, e).unwrap().read_to_end(&mut got).unwrap();
        assert_eq!(got, members[2].1, "{name}");
        let log = t.fake().read_log();
        let member_reads = &log[cd_reads.len()..];
        assert!(!member_reads.is_empty());
        let mut fetched = 0u64;
        for r in member_reads {
            let (first, last) = r
                .range
                .unwrap_or_else(|| panic!("{name}: a full read: {r:?}"));
            assert_eq!(r.pin, node.pin);
            fetched += last.unwrap() + 1 - first;
        }
        assert!(
            fetched < (zip.len() as u64) / 2,
            "{name}: fetched {fetched}"
        );
        assert_eq!(t.store.cache_stats().spools, 0, "{name}: no download");

        // Reading it again costs nothing; so does listing the archive again.
        t.fake().reset_calls();
        let mut again = Vec::new();
        open_member(&p, e).unwrap().read_to_end(&mut again).unwrap();
        assert_eq!(again, members[2].1);
        let mut f2 = fs::File::open(&p).unwrap();
        assert_eq!(
            read_central_directory(&mut f2).unwrap().len(),
            members.len()
        );
        assert_eq!(t.fake().calls(FakeOp::Read), 0, "{name}: caches reused");
        assert_eq!(t.store.cache_stats().zipdirs, 1);
    }
}

/// One read at offset 0 (a magic sniff) is a ranged read of the block it covers, not
/// a whole-file download.
#[test]
fn a_single_read_at_zero_starts_no_download() {
    let (zip, _) = archive(4, 2 << 20, 21);
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    t.fake().reset_calls();
    let mut f = fs::File::open(t.abs("S/v.cbz")).unwrap();
    let mut magic = [0u8; 4];
    assert_eq!(f.read(&mut magic).unwrap(), 4);
    assert_eq!(&magic[..2], b"PK");
    let log = t.fake().read_log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].range, Some((0, Some((256 << 10) - 1))), "one block");
    drop(f);
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

/// The `zip` crate reads every member's local header while opening an archive: each
/// such scattered read fetches only the block it lands in (no read-ahead, no spool).
#[test]
fn scattered_reads_fetch_only_their_blocks() {
    let (zip, members) = archive(24, 1 << 20, 22);
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    t.fake().reset_calls();
    let f = fs::File::open(t.abs("S/v.cbz")).unwrap();
    let mut z = zip::ZipArchive::new(std::io::BufReader::new(f)).unwrap();
    assert_eq!(z.len(), members.len());
    let mut got = Vec::new();
    z.by_name(&members[5].0)
        .unwrap()
        .read_to_end(&mut got)
        .unwrap();
    assert!(got == members[5].1);
    let log = t.fake().read_log();
    let mut total = 0u64;
    for r in &log {
        let (first, last) = r.range.unwrap_or_else(|| panic!("a full read: {log:?}"));
        let n = last.unwrap() + 1 - first;
        assert!(n <= 256 << 10, "one block at a time: {r:?}");
        total += n;
    }
    // The tail, one block per local header, the member's own blocks.
    assert!(
        total <= (1 + members.len() as u64 + 5) * (256 << 10),
        "{total} bytes in {} reads",
        log.len()
    );
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

#[test]
fn zipdir_cache_survives_a_restart() {
    let (zip, members) = archive(3, 2 << 20, 30);
    let fake = FakeBackend::webdav_cas();
    fake.reader_put(&format!("{FOLDER}/S/v.cbz"), &zip);
    let tmp = TempDir::new().unwrap();
    {
        let store = RemoteStore::open(config(&tmp), fake).unwrap();
        assert!(store.wait_steady(WAIT));
        let p = store.root().join("S/v.cbz");
        let mut f = store.open(&p).unwrap();
        assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
    }
    // Same dir, a fresh provider with the same bytes and versions.
    let fake = FakeBackend::webdav_cas();
    fake.reader_put(&format!("{FOLDER}/S/v.cbz"), &zip);
    let store = RemoteStore::open(config(&tmp), fake).unwrap();
    assert!(store.wait_steady(WAIT));
    store.backend().reset_calls();
    let mut f = store.open(&store.root().join("S/v.cbz")).unwrap();
    assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
    assert_eq!(store.backend().calls(FakeOp::Read), 0);
}

#[test]
fn replace_between_directory_and_member_read_is_caught() {
    let (zip, members) = archive(3, 2 << 20, 40);
    let (zip2, members2) = archive(3, 2 << 20, 50);
    for (name, mk) in profiles() {
        let t = start(mk(), &[("S/v.cbz", &zip)], |_| {});
        let p = t.abs("S/v.cbz");
        let mut f = fs::File::open(&p).unwrap();
        let entries = read_central_directory(&mut f).unwrap();
        let before = t.store.cache_stats();
        // The reader replaces the archive; the index has not seen it yet.
        let n2 = t.fake().reader_put(&format!("{FOLDER}/S/v.cbz"), &zip2);
        let r = open_member(&p, &entries[1]).and_then(|mut m| {
            let mut v = Vec::new();
            m.read_to_end(&mut v)?;
            Ok(v)
        });
        match name {
            // Drive keeps the old revision readable by its pin: still consistent.
            "drive_like" => assert_eq!(r.unwrap(), members[1].1),
            _ => {
                let e = match r.unwrap_err() {
                    bunko_library::archive::zipdir::ZipError::Io(e) => e,
                    other => panic!("{name}: {other:?}"),
                };
                assert_eq!(e.kind(), std::io::ErrorKind::Other);
                assert_eq!(berr(&e), Some(&BErr::PreconditionFailed), "{name}: {e}");
                assert_eq!(t.store.cache_stats(), before, "{name}: caches untouched");
            }
        }
        // Once the feed sees the new version, reads follow it.
        t.sync_to("S/v.cbz", &n2.cver);
        let mut f = fs::File::open(&p).unwrap();
        let entries = read_central_directory(&mut f).unwrap();
        let mut v = Vec::new();
        open_member(&p, &entries[1])
            .unwrap()
            .read_to_end(&mut v)
            .unwrap();
        assert_eq!(v, members2[1].1, "{name}");
    }
}

#[test]
fn unpinned_reads_recheck_the_version() {
    let (zip, _) = archive(3, 2 << 20, 60);
    let t = start(
        FakeBackend::webdav_plain(),
        &[("S/v.cbz", &zip), ("S/a.mokuro", SIDECAR)],
        |_| {},
    );
    let p = t.abs("S/v.cbz");
    let mut f = fs::File::open(&p).unwrap();
    let entries = read_central_directory(&mut f).unwrap();
    assert!(
        t.fake().calls(FakeOp::Stat) >= 1,
        "the tail read was re-checked"
    );
    // A small file replaced behind the index's back.
    let n = t.fake().reader_put(&format!("{FOLDER}/S/a.mokuro"), b"{}");
    let e = fs::read(t.abs("S/a.mokuro")).unwrap_err();
    assert_eq!(berr(&e), Some(&BErr::PreconditionFailed));
    t.sync_to("S/a.mokuro", &n.cver);
    assert_eq!(fs::read(t.abs("S/a.mokuro")).unwrap(), b"{}");
    // An archive member.
    let before = t.store.cache_stats();
    t.fake()
        .reader_put(&format!("{FOLDER}/S/v.cbz"), &archive(3, 2 << 20, 61).0);
    let e = open_member(&p, &entries[0]).map(|_| ()).unwrap_err();
    let bunko_library::archive::zipdir::ZipError::Io(e) = e else {
        panic!("{e:?}")
    };
    assert_eq!(berr(&e), Some(&BErr::PreconditionFailed));
    assert_eq!(t.store.cache_stats(), before);
}

#[test]
fn local_path_spools_once_for_concurrent_callers() {
    let (zip, members) = archive(3, 2 << 20, 70);
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().set_latency(Duration::from_millis(150));
    t.fake().reset_calls();
    let go = Arc::new(Barrier::new(2));
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let (store, p, go) = (t.store.clone(), p.clone(), go.clone());
            std::thread::spawn(move || {
                go.wait();
                store.local_path(&p, None).unwrap()
            })
        })
        .collect();
    let pins: Vec<_> = callers.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(t.fake().calls(FakeOp::Read), 1, "one download");
    assert_eq!(t.fake().read_log()[0].range, None);
    assert_eq!(pins[0].path(), pins[1].path());
    let on_disk = std::fs::read(pins[0].path()).unwrap();
    assert_eq!(on_disk.len(), zip.len());
    assert_eq!(on_disk, zip, "verified bytes");
    assert_eq!(
        t.store.content_sha256(&p).unwrap(),
        Some(Sha256::digest(&zip).into())
    );
    let stats = t.store.cache_stats();
    assert_eq!((stats.spools, stats.spool_bytes), (1, zip.len() as u64));

    // A zip reader now uses the spool: no network at all.
    t.fake().set_latency(Duration::ZERO);
    t.fake().reset_calls();
    let mut f = fs::File::open(&p).unwrap();
    let entries = read_central_directory(&mut f).unwrap();
    let mut v = Vec::new();
    open_member(&p, &entries[2])
        .unwrap()
        .read_to_end(&mut v)
        .unwrap();
    assert_eq!(v, members[2].1);
    assert_eq!(t.fake().calls(FakeOp::Read), 0);

    // The pin keeps the file while held.
    let path = pins[0].path().to_path_buf();
    drop(pins);
    let held = t.store.local_path(&p, None).unwrap();
    assert_eq!(held.path(), path);
    assert!(path.exists());
    assert_eq!(t.fake().calls(FakeOp::Read), 0, "reused");

    // An expected version that is not the indexed one.
    let e = t
        .store
        .local_path(&p, Some(&bunko_store::Version::new("c-other")))
        .err()
        .unwrap();
    assert_eq!(berr(&e), Some(&BErr::PreconditionFailed));
}

#[test]
fn sequential_reader_streams_through_one_download() {
    let (zip, _) = archive(3, 2 << 20, 80);
    let t = start(FakeBackend::webdav_cas(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let p = p.clone();
            std::thread::spawn(move || {
                let mut v = Vec::new();
                fs::File::open(&p).unwrap().read_to_end(&mut v).unwrap();
                v
            })
        })
        .collect();
    for r in readers {
        assert_eq!(r.join().unwrap(), zip);
    }
    let log = t.fake().read_log();
    assert_eq!(
        log.iter().filter(|r| r.range.is_none()).count(),
        1,
        "{log:?}"
    );
}

#[test]
fn spool_budget_admission() {
    let (a, _) = archive(3, 2 << 20, 90);
    let (b, _) = archive(3, 2 << 20, 91);
    let (big, _) = archive(5, 2 << 20, 92);
    let budget = a.len().max(b.len()) as u64 + 1024;
    let t = start(
        FakeBackend::webdav_cas(),
        &[("S/a.cbz", &a), ("S/b.cbz", &b), ("S/big.cbz", &big)],
        |cfg| {
            cfg.spool_bytes = Some(budget);
            cfg.spool_wait = Duration::from_millis(300);
        },
    );
    let pa = t.store.local_path(&t.abs("S/a.cbz"), None).unwrap();
    // No room while `a` is pinned: the second spool waits, then gives up.
    let t0 = Instant::now();
    let e = t.store.local_path(&t.abs("S/b.cbz"), None).err().unwrap();
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "{e}");
    assert!(t0.elapsed() >= Duration::from_millis(250));
    // Larger than the whole budget: refused at once.
    let t0 = Instant::now();
    let e = t.store.local_path(&t.abs("S/big.cbz"), None).err().unwrap();
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull);
    assert!(t0.elapsed() < Duration::from_millis(250));
    // Released while a waiter waits: it is admitted, evicting `a`.
    let waiter = {
        let (store, p) = (t.store.clone(), t.abs("S/b.cbz"));
        std::thread::spawn(move || store.local_path(&p, None).map(|lp| lp.path().to_path_buf()))
    };
    std::thread::sleep(Duration::from_millis(50));
    let a_path = pa.path().to_path_buf();
    drop(pa);
    let b_path = waiter.join().unwrap().unwrap();
    assert_eq!(std::fs::read(&b_path).unwrap(), b);
    assert!(!a_path.exists(), "a was evicted");
    assert_eq!(t.store.cache_stats().spools, 1);
    // A whole-file reader falls back to ranged reads while the spool is full.
    let held = t.store.local_path(&t.abs("S/b.cbz"), None).unwrap();
    t.fake().reset_calls();
    let mut v = Vec::new();
    fs::File::open(t.abs("S/a.cbz"))
        .unwrap()
        .read_to_end(&mut v)
        .unwrap();
    assert_eq!(v, a);
    assert!(t.fake().read_log().iter().all(|r| r.range.is_some()));
    drop(held);
}

const BLOCK: u64 = 256 << 10;

/// `len` bytes of `p` from `start`, streamed as the WebDAV GET streams a body
/// (`afs::File::into_stream`, on a runtime of its own).
fn stream(p: &Path, start: u64, len: u64) -> Vec<u8> {
    use futures_util::StreamExt;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let p = p.to_path_buf();
    rt.block_on(async move {
        let f = bunko_store::afs::File::open(&p).await.unwrap();
        assert!(matches!(f, bunko_store::afs::File::Stream(_)));
        let mut s = f.into_stream(start, len);
        let mut out = Vec::new();
        while let Some(chunk) = s.next().await {
            out.extend_from_slice(&chunk.unwrap());
        }
        out
    })
}

/// The bytes of a ranged read in the log (`size`: the file's).
fn ranged_bytes(log: &[bunko_remote::fake::FakeRead], size: u64) -> u64 {
    log.iter()
        .map(|r| match r.range {
            Some((first, Some(last))) => last + 1 - first,
            Some((first, None)) => size - first,
            None => panic!("a whole-file read: {log:?}"),
        })
        .sum()
}

/// A whole-file GET of an archive (a remote OCR processor's fetch) is one download
/// from its first read, not sixteen one-block reads proving it sequential first: on
/// Drive each of those is a round trip, seconds per archive before bytes flow.
#[test]
fn a_whole_file_stream_is_one_download_from_its_first_read() {
    let (zip, _) = archive(3, 2 << 20, 23);
    let size = zip.len() as u64;
    assert!(size > 16 * BLOCK);
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    let got = stream(&p, 0, size);
    assert!(got == zip, "the archive's bytes");
    let log = t.fake().read_log();
    assert_eq!(log.len(), 1, "one provider read: {log:?}");
    assert_eq!(log[0].range, None, "the whole file: {log:?}");
    assert_eq!(t.store.cache_stats().spools, 1);
}

/// One page by Range (a short span in the middle) fetches just its blocks: no
/// download, no read-ahead past it.
#[test]
fn a_short_range_stream_fetches_only_its_blocks() {
    let (zip, _) = archive(3, 2 << 20, 24);
    let size = zip.len() as u64;
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    let (at, len) = (12 * BLOCK + (100 << 10), 300 << 10);
    let got = stream(&p, at, len);
    assert!(got == zip[at as usize..(at + len) as usize]);
    let log = t.fake().read_log();
    let fetched = ranged_bytes(&log, size);
    assert!(fetched <= 2 * BLOCK, "{fetched} bytes in {log:?}");
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

/// A long span that does not start at 0 reads ahead from its first read (no spool:
/// that downloads from offset 0), and no further than its end.
#[test]
fn a_long_range_stream_reads_ahead_at_once_within_its_span() {
    let (zip, _) = archive(6, 2 << 20, 25);
    let size = zip.len() as u64;
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    let (at, len) = ((1 << 20) + 5, 5 << 20);
    let got = stream(&p, at, len);
    assert!(got == zip[at as usize..(at + len) as usize]);
    let log = t.fake().read_log();
    // 512 KiB, 1, 2, 4 MiB: doubling from the first read, not 16 single blocks.
    assert!(log.len() <= 5, "{log:?}");
    let fetched = ranged_bytes(&log, size);
    assert!(fetched <= len + 2 * BLOCK, "{fetched} bytes in {log:?}");
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

/// A long span from offset 0 that stops short of the end reads ahead within itself:
/// it does not download the whole file.
#[test]
fn a_long_range_stream_from_zero_downloads_no_more_than_it_asked() {
    let (zip, _) = archive(6, 2 << 20, 28);
    let size = zip.len() as u64;
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    let len = 6 << 20;
    let got = stream(&p, 0, len);
    assert!(got == zip[..len as usize]);
    let log = t.fake().read_log();
    assert!(log.len() <= 5, "{log:?}");
    let fetched = ranged_bytes(&log, size);
    assert!(fetched <= len + BLOCK, "{fetched} bytes in {log:?}");
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

/// With no room in the spool budget, a whole-file stream falls back to ranged reads,
/// reading ahead (doubling) from its first read.
#[test]
fn a_whole_file_stream_without_spool_room_reads_ahead_at_once() {
    let (zip, _) = archive(3, 2 << 20, 26);
    let size = zip.len() as u64;
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |cfg| {
        cfg.spool_bytes = Some(1 << 20);
    });
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    let got = stream(&p, 0, size);
    assert!(got == zip);
    let log = t.fake().read_log();
    // 512 KiB, 1, 2, 4 MiB (to the end), and the zip tail cached for later readers.
    assert!(log.len() <= 5, "{log:?}");
    let fetched = ranged_bytes(&log, size);
    assert!(fetched <= size + BLOCK, "{fetched} bytes in {log:?}");
    assert_eq!(t.store.cache_stats().spools, 0);
}

/// A broken download resumed by Range from the middle to the end (the processor's
/// Range + If-Range) reads ahead from its first read, within the span: no whole-file
/// download (that would start from offset 0) and no run of single blocks first.
#[test]
fn a_resumed_stream_to_the_end_reads_ahead_at_once() {
    let (zip, _) = archive(6, 2 << 20, 29);
    let size = zip.len() as u64;
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    let at = (3 << 20) + 7;
    let got = stream(&p, at, size - at);
    assert!(got == zip[at as usize..]);
    let log = t.fake().read_log();
    // 512 KiB, 1, 2, 4, 4 MiB, and the zip tail.
    assert!(log.len() <= 6, "{log:?}");
    let fetched = ranged_bytes(&log, size);
    assert!(
        fetched <= size - at + 2 * BLOCK,
        "{fetched} bytes in {log:?}"
    );
    assert!(log.iter().all(|r| r.range.unwrap().0 >= at - at % BLOCK));
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

/// Two whole-file streams of one archive at once share one download.
#[test]
fn two_whole_file_streams_share_one_download() {
    let (zip, _) = archive(3, 2 << 20, 30);
    let size = zip.len() as u64;
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().set_latency(Duration::from_millis(100));
    t.fake().reset_calls();
    let go = Arc::new(Barrier::new(2));
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let (p, go) = (p.clone(), go.clone());
            std::thread::spawn(move || {
                go.wait();
                stream(&p, 0, size)
            })
        })
        .collect();
    for r in readers {
        assert!(r.join().unwrap() == zip);
    }
    let log = t.fake().read_log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].range, None);
}

/// Without pinned reads a download's bytes reach readers only once all of it is
/// fetched and re-checked: started on the first read, it would hold a GET's headers
/// that long (a processor gives up on silent headers, and its retry waits on the same
/// download). A whole-file stream there reads ahead from its first read and starts the
/// download where an undeclared reader does, so its first bytes do not wait for it. A
/// file replaced behind the index still fails the first read (the GET's 503).
#[test]
fn a_whole_file_stream_on_an_unpinned_provider_reads_ahead_before_it_downloads() {
    let (zip, _) = archive(3, 2 << 20, 31);
    let size = zip.len() as u64;
    let t = start(FakeBackend::webdav_plain(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    t.fake().reset_calls();
    assert!(stream(&p, 0, size) == zip);
    let log = t.fake().read_log();
    assert!(
        log[0].range.is_some(),
        "the first bytes are ranged: {log:?}"
    );
    let whole = log.iter().filter(|r| r.range.is_none()).count();
    assert!(whole <= 1, "{log:?}");
    // 512 KiB, 1, 2, 4 MiB, not sixteen single blocks.
    assert!(log.len() - whole <= 5, "{log:?}");

    let (other, _) = archive(3, 2 << 20, 32);
    let p2 = t.abs("S/w.cbz");
    t.reader_replace("S/w.cbz", &zip);
    t.fake().reader_put(&format!("{FOLDER}/S/w.cbz"), &other);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let e = rt.block_on(async move {
        use futures_util::StreamExt;
        let f = bunko_store::afs::File::open(&p2).await.unwrap();
        let mut s = f.into_stream(0, size);
        s.next().await.unwrap().unwrap_err()
    });
    assert_eq!(berr(&e), Some(&BErr::PreconditionFailed), "{e:?}");
}

/// `fs::read` declares the whole file too: one download.
#[test]
fn fs_read_of_an_archive_is_one_download() {
    let (zip, _) = archive(3, 2 << 20, 27);
    let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &zip)], |_| {});
    t.fake().reset_calls();
    assert!(fs::read(t.abs("S/v.cbz")).unwrap() == zip);
    let log = t.fake().read_log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].range, None);
}

#[test]
fn watch_events_arrive_for_a_reader_upload() {
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.mokuro", SIDECAR)],
        |_| {},
    );
    let (tx, rx) = mpsc::channel();
    let guard = t
        .store
        .watch(Arc::new(move |ev: WatchEvent| {
            // Sinks run off the store runtime: they may read through the shim.
            let read = ev.path().filter(|p| p.extension().is_some()).map(fs::read);
            let _ = tx.send((ev, read.map(|r| r.map_err(|e| e.to_string()))));
        }))
        .unwrap();
    t.fake()
        .reader_put(&format!("{FOLDER}/S/new.mokuro"), b"{\"n\":1}");
    t.store.feed().poll_now();
    let want = t.abs("S/new.mokuro");
    let t0 = Instant::now();
    loop {
        let (ev, read) = rx.recv_timeout(WAIT - t0.elapsed()).expect("an event");
        if ev
            == (WatchEvent::Added {
                path: want.clone(),
                is_dir: false,
            })
        {
            assert_eq!(read, Some(Ok(b"{\"n\":1}".to_vec())));
            break;
        }
    }
    // After the guard is gone, nothing more arrives.
    drop(guard);
    while rx.try_recv().is_ok() {}
    t.fake()
        .reader_put(&format!("{FOLDER}/S/later.mokuro"), b"{}");
    t.store.feed().poll_now();
    wait_until(|| fs::exists(t.abs("S/later.mokuro")));
    std::thread::sleep(Duration::from_millis(100));
    assert!(rx.try_recv().is_err());
}

#[test]
fn content_methods_inside_an_async_task_fail_clearly() {
    let t = start(
        FakeBackend::webdav_cas(),
        &[("S/a.mokuro", SIDECAR), ("S/b.mokuro", SIDECAR)],
        |_| {},
    );
    let (a, b) = (t.abs("S/a.mokuro"), t.abs("S/b.mokuro"));
    // `a` is cached, so reading it would not need the network: debug builds still
    // refuse it at once. `b` needs the network, which tokio refuses in any build.
    assert_eq!(fs::read(&a).unwrap(), SIDECAR);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let in_task = |p: &Path| {
        let p = p.to_path_buf();
        rt.block_on(async move {
            let r = std::panic::catch_unwind(move || fs::read(&p));
            let payload = r.expect_err("a content call inside a task must panic");
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap()
        })
    };
    let mut cases = vec![in_task(&b)];
    if cfg!(debug_assertions) {
        cases.push(in_task(&a));
    }
    for msg in cases {
        assert!(msg.contains("inside an async task"), "{msg}");
        assert!(msg.contains("spawn_blocking"), "{msg}");
    }
    // From spawn_blocking it is fine; so are metadata calls inside the task.
    let got = rt.block_on(async {
        assert!(fs::metadata(&b).unwrap().is_file());
        let b = b.clone();
        bunko_core::mem::spawn_blocking(move || fs::read(&b))
            .await
            .unwrap()
    });
    assert_eq!(got.unwrap(), SIDECAR);
}

struct Hooks(mpsc::Sender<(String, PathBuf, PathBuf)>);

impl bunko_remote::CloudHooks for Hooks {
    fn moved(&self, from: &Path, to: &Path, _is_dir: bool) {
        let thread = std::thread::current().name().unwrap_or("").to_string();
        let _ = self.0.send((thread, from.to_path_buf(), to.to_path_buf()));
    }
    fn removed(&self, _path: &Path, _is_dir: bool) {}
    fn sidecar_overwritten(&self, _path: &Path) {}
    fn series_submission(&self, _dir: &Path, _bytes: &[u8]) -> bunko_remote::SubmissionResult {
        bunko_remote::SubmissionResult::Applied
    }
    fn ocr_discarded(&self, _path: &Path) {}
}

#[test]
fn cloud_hooks_installed_late_get_earlier_notifications_on_the_events_thread() {
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.mokuro", SIDECAR)],
        |_| {},
    );
    t.fake()
        .reader_rename(&format!("{FOLDER}/S"), &format!("{FOLDER}/S2"));
    t.store.feed().poll_now();
    wait_until(|| fs::exists(t.abs("S2/a.mokuro")));
    // What Bunko knows of it is under the old name until then.
    assert_eq!(bunko_store::moving_in(&t.root, ""), ["S"]);
    let (tx, rx) = mpsc::channel();
    t.store.set_hooks(Arc::new(Hooks(tx)));
    wait_until(|| bunko_store::moving_in(&t.root, "").is_empty());
    let got = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(
        got,
        ("bunko-store-events".to_string(), t.abs("S"), t.abs("S2"))
    );
    t.fake()
        .reader_rename(&format!("{FOLDER}/S2"), &format!("{FOLDER}/S3"));
    t.store.feed().poll_now();
    let got = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(
        got,
        ("bunko-store-events".to_string(), t.abs("S2"), t.abs("S3"))
    );
}

#[test]
fn store_dir_layout() {
    let t = start(
        FakeBackend::webdav_cas(),
        &[("S/a.mokuro", SIDECAR)],
        |_| {},
    );
    fs::read(t.abs("S/a.mokuro")).unwrap();
    let dir: &Path = &t.store.config().dir;
    assert!(dir.join("index.sqlite").is_file());
    assert!(dir.join("blobs").is_dir() && dir.join("spool").is_dir());
    let blob = hex::encode(Sha256::digest(SIDECAR));
    assert_eq!(
        std::fs::read(dir.join("blobs").join(&blob[..2]).join(&blob)).unwrap(),
        SIDECAR
    );
}

// ---- untrusted sizes (resource bounds) ------------------------------------------

#[test]
fn an_oversize_stream_on_a_small_node_is_refused() {
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.mokuro", SIDECAR)],
        |_| {},
    );
    let pid = t
        .fake()
        .node_at(&format!("{FOLDER}/S/a.mokuro"))
        .unwrap()
        .pid;
    // The node lists 30 bytes; the provider streams 10 MiB.
    t.fake().serve_instead(&pid, Some(noise(10 << 20, 3)));
    let e = fs::read(t.abs("S/a.mokuro")).unwrap_err();
    let msg = e.to_string();
    assert!(
        matches!(berr(&e), Some(BErr::Transient(_))) && msg.contains("longer than"),
        "{msg}"
    );
    assert_eq!(t.store.cache_stats().blobs, 0);
    // Short is refused too.
    t.fake().serve_instead(&pid, Some(b"{}".to_vec()));
    assert!(fs::read(t.abs("S/a.mokuro")).is_err());
    t.fake().serve_instead(&pid, None);
    assert_eq!(fs::read(t.abs("S/a.mokuro")).unwrap(), SIDECAR);
}

#[test]
fn a_spool_whose_bytes_do_not_match_the_listed_size_fails() {
    let (zip, _) = archive(3, 2 << 20, 100);
    let t = start(FakeBackend::webdav_cas(), &[("S/v.cbz", &zip)], |_| {});
    let p = t.abs("S/v.cbz");
    let pid = t.fake().node_at(&format!("{FOLDER}/S/v.cbz")).unwrap().pid;
    let spool_dir = t.store.config().dir.join("spool");
    for lie in [noise(zip.len() + (2 << 20), 4), noise(zip.len() - 1000, 5)] {
        t.fake().serve_instead(&pid, Some(lie));
        let e = t.store.local_path(&p, None).err().unwrap();
        assert!(matches!(berr(&e), Some(BErr::Transient(_))), "{e}");
        assert_eq!(t.store.cache_stats().spools, 0);
        assert_eq!(std::fs::read_dir(&spool_dir).unwrap().count(), 0);
        // A ranged read of the same node is bounded the same way.
        let mut f = fs::File::open(&p).unwrap();
        let mut b = [0u8; 16];
        f.seek(std::io::SeekFrom::Start(1000)).unwrap();
        assert!(f.read(&mut b).is_err());
    }
    t.fake().serve_instead(&pid, None);
    let lp = t.store.local_path(&p, None).unwrap();
    assert_eq!(std::fs::read(lp.path()).unwrap(), zip);
}

/// `len` bytes of noise ending in `tail`.
fn ending_in(len: usize, tail: &[u8]) -> Vec<u8> {
    let mut v = noise(len - tail.len(), 6);
    v.extend_from_slice(tail);
    v
}

fn eocd(entries: u16, size_cd: u32, offset_cd: u32) -> Vec<u8> {
    let mut r = b"PK\x05\x06".to_vec();
    r.extend_from_slice(&[0; 4]);
    r.extend_from_slice(&entries.to_le_bytes());
    r.extend_from_slice(&entries.to_le_bytes());
    r.extend_from_slice(&size_cd.to_le_bytes());
    r.extend_from_slice(&offset_cd.to_le_bytes());
    r.extend_from_slice(&[0, 0]);
    r
}

#[test]
fn a_hostile_zip_tail_costs_one_bounded_read() {
    // A central directory larger than the file.
    let huge = ending_in(6 << 20, &eocd(9, 0xFFFF_FF00, 0));
    // One inside the file but beyond MAX_CD.
    let big_cd = ending_in(20 << 20, &eocd(9, 17 << 20, 1));
    // A zip64 record claiming 2^62 bytes of directory.
    let mut z64 = b"PK\x06\x06".to_vec();
    z64.extend_from_slice(&44u64.to_le_bytes());
    z64.extend_from_slice(&[0; 28]);
    z64.extend_from_slice(&(1u64 << 62).to_le_bytes()); // dirsize at +40
    z64.extend_from_slice(&0u64.to_le_bytes()); // diroffset at +48
    let mut loc = b"PK\x06\x07".to_vec();
    loc.extend_from_slice(&0u32.to_le_bytes());
    loc.extend_from_slice(&((6u64 << 20) - 98).to_le_bytes());
    loc.extend_from_slice(&1u32.to_le_bytes());
    let mut tail = z64;
    tail.extend_from_slice(&loc);
    tail.extend_from_slice(&eocd(0xFFFF, 0xFFFF_FFFF, 0xFFFF_FFFF));
    let zip64 = ending_in(6 << 20, &tail);
    let t = start(
        FakeBackend::webdav_cas(),
        &[
            ("S/huge.cbz", &huge),
            ("S/big.cbz", &big_cd),
            ("S/z64.cbz", &zip64),
        ],
        |_| {},
    );
    for name in ["huge", "big", "z64"] {
        t.fake().reset_calls();
        let mut f = fs::File::open(t.abs(&format!("S/{name}.cbz"))).unwrap();
        f.seek(std::io::SeekFrom::End(-22)).unwrap();
        let mut rec = [0u8; 22];
        f.read_exact(&mut rec).unwrap();
        assert_eq!(&rec[..4], b"PK\x05\x06");
        let log = t.fake().read_log();
        assert_eq!(log.len(), 1, "{name}: {log:?}");
        let (first, last) = log[0].range.unwrap();
        assert!(last.unwrap() + 1 - first <= 256 << 10, "{name}");
    }
}

/// Streaming a large (> 4 MiB) sidecar on a remote store declares the whole-file read
/// upfront (`will_read(0, u64::MAX)`), so a pinned provider serves it in one spool
/// download (streaming to disk, never buffering the whole file in RAM) rather than
/// sixteen 256 KiB ranged reads before reading ahead.
#[test]
fn streaming_sidecar_compile_is_one_provider_read_on_a_remote_store() {
    // Build a > 6 MiB dense sidecar (well past SMALL_MAX = 4 MiB and SEQ_BYTES = 4 MiB).
    let block = r#"{"box":[10,20,30,40],"vertical":true,"font_size":20.0,"lines_coords":[[[10,20],[30,20],[30,40],[10,40]]],"lines":["あいうえお"]}"#;
    let blocks = std::iter::repeat_n(block, 80).collect::<Vec<_>>().join(",");
    let pages = (0..600)
        .map(|i| {
            format!(
                r#"{{"version":"0.2.2","img_width":1600,"img_height":2400,"img_path":"p{i:03}.jpg","blocks":[{blocks}]}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let sidecar =
        format!(r#"{{"version":"0.2.2","volume_uuid":"remote-vol-1","pages":[{pages}]}}"#)
            .into_bytes();
    let size = sidecar.len() as u64;
    assert!(size > 6 << 20, "sidecar {size} bytes must exceed 6 MiB");

    let t = start(
        FakeBackend::drive_like(),
        &[("S/v.mokuro", &sidecar)],
        |_| {},
    );
    let p = t.abs("S/v.mokuro");
    t.fake().reset_calls();
    let compiled = bunko_library::sidecar::compile_sidecar(&p).expect("sidecar compiles");
    let pages = compiled.pages.expect("pages array");
    assert_eq!(pages.count, 600);
    assert_eq!(pages.char_count, 600 * 80 * 5);
    assert_eq!(compiled.volume_uuid.as_deref(), Some("remote-vol-1"));

    let log = t.fake().read_log();
    assert_eq!(log.len(), 1, "one provider read: {log:?}");
    assert_eq!(log[0].range, None, "the whole file: {log:?}");
    let bytes_read: u64 = log
        .iter()
        .map(|r| match r.range {
            None => size,
            Some((first, Some(last))) => last + 1 - first,
            Some((first, None)) => size - first,
        })
        .sum();
    assert_eq!(bytes_read, size);
    assert_eq!(t.store.cache_stats().spools, 1);

    // Without room in the spool budget, it still reads ahead in doubling ranged fetches
    // from the first read rather than 16 one-block reads.
    let t_full = start(
        FakeBackend::drive_like(),
        &[("S/v.mokuro", &sidecar)],
        |cfg| {
            cfg.spool_bytes = Some(1 << 20);
        },
    );
    let p_full = t_full.abs("S/v.mokuro");
    t_full.fake().reset_calls();
    let compiled_full = bunko_library::sidecar::compile_sidecar(&p_full).expect("sidecar compiles");
    assert_eq!(compiled_full.sha256, compiled.sha256);
    let log_full = t_full.fake().read_log();
    assert!(
        log_full.len() <= 6,
        "doubling read-ahead from the first read, not 16+ single blocks: {log_full:?}"
    );
    assert_eq!(t_full.store.cache_stats().spools, 0);
}

// ---- the zipdir table keeps directories only -----------------------------------------

/// The last read of an archive's first listing.
const TAIL: usize = 256 << 10;

fn u32_le(b: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes(b[at..at + 4].try_into().unwrap()))
}

/// Where the central directory of a plain zip (no comment) starts.
fn cd_offset(zip: &[u8]) -> usize {
    u32_le(zip, zip.len() - 6) as usize
}

/// `zip` with a comment of `n` bytes.
fn with_comment(zip: &[u8], n: usize) -> Vec<u8> {
    let mut z = zip.to_vec();
    let at = z.len() - 2;
    z[at..].copy_from_slice(&(n as u16).to_le_bytes());
    z.extend(std::iter::repeat_n(b'c', n));
    z
}

/// `zip` with zip64 end records before its end record (a writer may add them
/// whatever the sizes), the plain record's fields saturated.
fn with_zip64_records(zip: &[u8]) -> Vec<u8> {
    let n = zip.len();
    let e = &zip[n - 22..];
    let entries = u64::from(u16::from_le_bytes([e[10], e[11]]));
    let (cd_size, cd_off) = (u32_le(e, 12), u32_le(e, 16));
    let mut out = zip[..n - 22].to_vec();
    let rec_at = out.len() as u64;
    out.extend_from_slice(b"PK\x06\x06");
    out.extend_from_slice(&44u64.to_le_bytes());
    out.extend_from_slice(&[45, 0, 45, 0]);
    out.extend_from_slice(&[0; 8]);
    for v in [entries, entries, cd_size, cd_off] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(b"PK\x06\x07");
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&rec_at.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF]);
    out.extend_from_slice(&[0xFF; 8]);
    out.extend_from_slice(&[0, 0]);
    out
}

/// Read `[from, end)` of `p` through a new handle.
fn read_from(p: &Path, from: u64) -> Vec<u8> {
    let mut f = fs::File::open(p).unwrap();
    f.seek(std::io::SeekFrom::Start(from)).unwrap();
    let mut out = Vec::new();
    f.read_to_end(&mut out).unwrap();
    out
}

/// The bytes a directory row stores for `dir`: deflated at level 6 unless that is not
/// smaller (the rule, computed here on its own).
fn stored(dir: &[u8]) -> u64 {
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(dir).unwrap();
    (e.finish().unwrap().len()).min(dir.len()) as u64
}

/// `(pid, cver, eocd_off)` of the archive directories stored now, in order.
fn dir_keys(db: &rusqlite::Connection) -> Vec<(String, String, i64)> {
    db.prepare("SELECT pid, cver, eocd_off FROM archive_dir ORDER BY rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// An older build's row: `(pid, cver, eocd_off, cd, stamp)`.
type OldRow = (String, String, i64, Vec<u8>, i64);

/// Make the index what an older build left: `archive_dir` emptied and `rows` in a
/// `zipdir` table, in order. `published`: the published build's table (four columns,
/// no stamp) and no marker; else the earlier build of the directory-only rule's (a
/// stamp column, its rule marker 2 and its rewrite marker).
fn older_build(db: &rusqlite::Connection, published: bool, rows: &[OldRow]) {
    db.execute_batch(
        "DELETE FROM archive_dir;
         DELETE FROM meta WHERE k IN ('zipdir_rule', 'zipdir_compacted', 'zipdir_trim_at');",
    )
    .unwrap();
    if published {
        db.execute_batch(
            "CREATE TABLE zipdir(pid TEXT, cver TEXT, eocd_off INTEGER, cd BLOB, \
             PRIMARY KEY(pid, cver));",
        )
        .unwrap();
    } else {
        db.execute_batch(
            "CREATE TABLE zipdir(pid TEXT, cver TEXT, eocd_off INTEGER, cd BLOB, \
             last_access INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(pid, cver));
             CREATE INDEX zipdir_lru ON zipdir(last_access);
             INSERT INTO meta(k, v) VALUES('zipdir_rule', '2'), ('zipdir_compacted', '1');",
        )
        .unwrap();
    }
    for (pid, cver, eocd, cd, stamp) in rows {
        if published {
            db.execute(
                "INSERT INTO zipdir(pid, cver, eocd_off, cd) VALUES(?1, ?2, ?3, ?4)",
                rusqlite::params![pid, cver, eocd, cd],
            )
        } else {
            db.execute(
                "INSERT INTO zipdir(pid, cver, eocd_off, cd, last_access) VALUES(?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![pid, cver, eocd, cd, stamp],
            )
        }
        .unwrap();
    }
}

/// Rows in the old table (none once it is gone) and in the new one.
fn old_and_new_rows(index: &Path) -> (i64, i64) {
    let db = rusqlite::Connection::open(index).unwrap();
    let count = |t: &str| -> i64 {
        db.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
            .unwrap_or(0)
    };
    (count("zipdir"), count("archive_dir"))
}

/// The row of a listed archive is its central directory to the end, not the whole
/// 256 KiB read; a new handle lists it again and reads its last block with no
/// provider read (the block came with the tail read).
#[test]
fn an_archive_row_holds_its_directory_only() {
    let (zip, members) = archive(4, (3 << 20) / 2, 90);
    let cd = cd_offset(&zip);
    for (name, mk) in profiles() {
        let t = start(mk(), &[("S/v.cbz", &zip)], |_| {});
        let p = t.abs("S/v.cbz");
        let mut f = fs::File::open(&p).unwrap();
        assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
        drop(f);
        let st = t.store.cache_stats();
        assert_eq!(st.zipdirs, 1, "{name}");
        assert_eq!(
            st.zipdir_bytes,
            stored(&zip[cd..]),
            "{name}: the directory and the end record, of a {TAIL}-byte read"
        );
        t.fake().reset_calls();
        let mut f = fs::File::open(&p).unwrap();
        assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
        let last_block = (zip.len() as u64 - 1) / (256 << 10) * (256 << 10);
        assert_eq!(read_from(&p, last_block), &zip[last_block as usize..]);
        assert_eq!(
            t.fake().calls(FakeOp::Read),
            0,
            "{name}: {:?}",
            t.fake().read_log()
        );
    }
}

/// An end record that is not the file's last 22 bytes (a comment, trailing bytes)
/// makes a reader search the last 64 KiB: the row keeps that much, and listing the
/// archive again reads nothing. A zip64 archive keeps its directory and records.
#[test]
fn rows_keep_what_an_end_record_search_reads() {
    let (zip, members) = archive(3, 2 << 20, 100);
    let mut trailing = zip.clone();
    trailing.extend(std::iter::repeat_n(0u8, 3000));
    let cases = [
        ("comment", with_comment(&zip, 1000), true),
        ("trailing", trailing, true),
        ("zip64", with_zip64_records(&zip), false),
    ];
    for (name, bytes, searched) in cases {
        let t = start(FakeBackend::drive_like(), &[("S/v.cbz", &bytes)], |_| {});
        let p = t.abs("S/v.cbz");
        // The first listing fetches the tail; then the row is all a reader needs.
        let mut f = fs::File::open(&p).unwrap();
        let first = read_central_directory(&mut f).map(|e| e.len());
        drop(f);
        let size = bytes.len() as u64;
        // ZIP64: the whole tail read, as before the directory-only rule.
        let keep = if searched {
            (cd_offset(&zip) as u64).min(size - (22 + 0xFFFF + 20))
        } else {
            size.saturating_sub(TAIL as u64)
        };
        assert_eq!(
            t.store.cache_stats().zipdir_bytes,
            stored(&bytes[keep as usize..]),
            "{name}: {first:?}"
        );
        t.fake().reset_calls();
        let mut f = fs::File::open(&p).unwrap();
        let again = read_central_directory(&mut f).map(|e| e.len());
        // The same answer, an error included (as its message).
        assert_eq!(
            again.as_ref().map_err(|e| e.to_string()),
            first.as_ref().map_err(|e| e.to_string()),
            "{name}"
        );
        if searched {
            assert_eq!(again.unwrap(), members.len(), "{name}");
        }
        assert_eq!(read_from(&p, keep), &bytes[keep as usize..], "{name}");
        assert_eq!(
            t.fake().calls(FakeOp::Read),
            0,
            "{name}: {:?}",
            t.fake().read_log()
        );
    }
}

/// A filesystem reading the tests set.
struct Probe(Arc<std::sync::atomic::AtomicU64>);

impl bunko_remote::disk::DiskSpace for Probe {
    fn space(&self, _: &Path) -> std::io::Result<bunko_remote::disk::Space> {
        Ok(bunko_remote::disk::Space {
            total: 1 << 40,
            available: self.0.load(std::sync::atomic::Ordering::SeqCst),
        })
    }
}

/// Rows an older version wrote (the whole 256 KiB read) shrink to their directory at
/// the next start; listings still read nothing. With too little free space the
/// index keeps its size (and says so) until there is room; then it shrinks.
#[test]
fn old_rows_shrink_and_the_index_gives_the_space_back_when_there_is_room() {
    use std::sync::atomic::{AtomicU64, Ordering};
    const OLD_ROWS: usize = 64;
    let (zip, members) = archive(3, 2 << 20, 110);
    let tmp = TempDir::new().unwrap();
    let free = Arc::new(AtomicU64::new(u64::MAX / 4));
    let cfg = || {
        let mut c = config(&tmp);
        c.upkeep = false;
        c.disk = bunko_remote::disk::DiskProbe::new(Probe(free.clone()));
        c
    };
    let fake = || {
        let f = FakeBackend::webdav_cas();
        f.reader_put(&format!("{FOLDER}/S/v.cbz"), &zip);
        f
    };
    let list = |store: &Arc<RemoteStore<FakeBackend>>| {
        let mut f = store.open(&store.root().join("S/v.cbz")).unwrap();
        assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
    };
    {
        let store = RemoteStore::open(cfg(), fake()).unwrap();
        assert!(store.wait_steady(WAIT));
        list(&store);
        assert!(store.upkeep_now());
    }
    // From here on no room to compact (nor to cache anything new).
    free.store(0, Ordering::SeqCst);
    // As the published build left the index: the whole tail read in every row.
    let index = tmp.path().join("cloud/s/index.sqlite");
    {
        let db = rusqlite::Connection::open(&index).unwrap();
        let tail = zip[zip.len() - TAIL..].to_vec();
        let (pid, cver, eocd) = dir_keys(&db).remove(0);
        let mut rows = vec![(pid, cver, eocd, tail.clone(), 0)];
        for i in 1..OLD_ROWS {
            rows.push((format!("gone{i}"), "c".into(), eocd, tail.clone(), 0));
        }
        older_build(&db, true, &rows);
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    let before = std::fs::metadata(&index).unwrap().len();
    assert!(before > (OLD_ROWS * TAIL) as u64, "{before}");

    let store = RemoteStore::open(cfg(), fake()).unwrap();
    assert!(store.wait_steady(WAIT));
    assert_eq!(
        old_and_new_rows(&index),
        (OLD_ROWS as i64, 0),
        "not moved before the upkeep runs"
    );
    // No room to compact: the rows shrink, the file does not grow, and the status
    // says it is larger than its contents.
    assert!(!store.upkeep_now());
    assert_eq!(old_and_new_rows(&index), (0, OLD_ROWS as i64));
    let per_row = stored(&zip[cd_offset(&zip)..]);
    assert_eq!(store.cache_stats().zipdir_bytes, OLD_ROWS as u64 * per_row);
    let st = store.index_stats();
    let bunko_remote::upkeep::IndexUpkeep::WaitingForRoom { need } = st.upkeep else {
        panic!("{st:?}")
    };
    assert!(
        st.reclaimable_bytes > (OLD_ROWS * TAIL / 2) as u64,
        "{st:?}"
    );
    assert!(std::fs::metadata(&index).unwrap().len() <= before);
    store.backend().reset_calls();
    list(&store);
    assert_eq!(
        store.backend().calls(FakeOp::Read),
        0,
        "listed from the trimmed row"
    );

    // Room again: the next upkeep compacts.
    free.store(need, Ordering::SeqCst);
    assert!(store.upkeep_now());
    let after = std::fs::metadata(&index).unwrap().len();
    assert!(after < before / 4, "{before} -> {after}");
    assert_eq!(
        store.index_stats().upkeep,
        bunko_remote::upkeep::IndexUpkeep::Done
    );
    store.backend().reset_calls();
    list(&store);
    assert_eq!(store.backend().calls(FakeOp::Read), 0);
}

/// An index an older version left over the archive-directory bound keeps every row
/// until it is trimmed (they mostly shrink, and a deleted row costs a provider read
/// to list its archive again); trimmed, it is under the bound and still whole. The
/// earliest, least recently used row lists with no provider read throughout.
#[test]
fn an_index_over_its_bound_before_trimming_keeps_every_row() {
    // A 1 GB disk: the directory rows' bound is 20 MB; 100 old rows are 25.6 MiB.
    const OLD_ROWS: usize = 100;
    let (zip, members) = archive(3, 2 << 20, 111);
    let tmp = TempDir::new().unwrap();
    let cfg = || {
        let mut c = config(&tmp);
        c.upkeep = false;
        c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(FakeDisk::new(GB)));
        c
    };
    let fake = || {
        let f = FakeBackend::webdav_cas();
        f.reader_put(&format!("{FOLDER}/S/v.cbz"), &zip);
        f
    };
    let list = |store: &Arc<RemoteStore<FakeBackend>>| {
        store.backend().reset_calls();
        let mut f = store.open(&store.root().join("S/v.cbz")).unwrap();
        assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
        store.backend().calls(FakeOp::Read)
    };
    {
        let store = RemoteStore::open(cfg(), fake()).unwrap();
        assert!(store.wait_steady(WAIT));
        list(&store);
        assert!(store.upkeep_now());
    }
    let index = tmp.path().join("cloud/s/index.sqlite");
    let rows = || -> i64 {
        let (old, new) = old_and_new_rows(&index);
        old + new
    };
    {
        let db = rusqlite::Connection::open(&index).unwrap();
        let tail = zip[zip.len() - TAIL..].to_vec();
        // The real archive's row is the first and the least recently used.
        let (pid, cver, eocd) = dir_keys(&db).remove(0);
        let mut rows = vec![(pid, cver, eocd, tail.clone(), 0)];
        for i in 1..OLD_ROWS {
            rows.push((format!("gone{i}"), "c".into(), eocd, tail.clone(), i as i64));
        }
        older_build(&db, true, &rows);
    }
    let store = RemoteStore::open(cfg(), fake()).unwrap();
    assert!(store.wait_steady(WAIT));
    let bound = store.budgets().zipdir;
    assert!((OLD_ROWS * TAIL) as u64 > bound, "{bound}");
    assert_eq!(rows(), OLD_ROWS as i64, "no row deleted at open");
    assert_eq!(list(&store), 0, "the earliest row is still there");
    assert!(store.upkeep_now());
    assert_eq!(
        old_and_new_rows(&index),
        (0, OLD_ROWS as i64),
        "moved, every row fits"
    );
    let st = store.cache_stats();
    assert_eq!(st.zipdirs, OLD_ROWS as u64);
    assert!(st.zipdir_bytes < bound, "{st:?}");
    drop(store);
    let store = RemoteStore::open(cfg(), fake()).unwrap();
    assert!(store.wait_steady(WAIT));
    assert_eq!(list(&store), 0, "listed from its row after a restart");
}

/// The migration from either older format (the published build's whole tails, or the
/// earlier build's trimmed directories with their stamps), stopped after its first
/// batch and resumed after a restart: at the end no `zipdir` table, every row there,
/// and the byte total what SQL counts. Throughout, a directory already moved and one
/// still in the old table list with no provider read; a directory first listed during
/// the migration goes to the new table.
#[test]
fn the_migration_from_either_older_format_resumes_and_reads_nothing_twice() {
    const ROWS: usize = 40;
    let (v, vm) = archive(3, 2 << 20, 130);
    let (w, wm) = archive(4, 2 << 20, 131);
    let (x, xm) = archive(2, 2 << 20, 132);
    for published in [true, false] {
        let tmp = TempDir::new().unwrap();
        let cfg = || {
            let mut c = config(&tmp);
            c.upkeep = false;
            c
        };
        let fake = || {
            let f = FakeBackend::webdav_cas();
            for (name, z) in [("v", &v), ("w", &w), ("x", &x)] {
                f.reader_put(&format!("{FOLDER}/S/{name}.cbz"), z);
            }
            f
        };
        let list = |store: &Arc<RemoteStore<FakeBackend>>, name: &str, n: usize| {
            store.backend().reset_calls();
            let mut f = store.open(&store.root().join(name)).unwrap();
            assert_eq!(read_central_directory(&mut f).unwrap().len(), n, "{name}");
            store.backend().calls(FakeOp::Read)
        };
        let index = tmp.path().join("cloud/s/index.sqlite");
        {
            let store = RemoteStore::open(cfg(), fake()).unwrap();
            assert!(store.wait_steady(WAIT));
            list(&store, "S/v.cbz", vm.len());
            list(&store, "S/w.cbz", wm.len());
            assert!(store.upkeep_now());
        }
        {
            let db = rusqlite::Connection::open(&index).unwrap();
            let keys = dir_keys(&db);
            let key = |z: &[u8]| {
                let eocd = (z.len() - 22) as i64;
                keys.iter().find(|k| k.2 == eocd).unwrap().clone()
            };
            let row = |z: &[u8]| {
                if published {
                    z[z.len() - TAIL..].to_vec()
                } else {
                    z[cd_offset(z)..].to_vec()
                }
            };
            // v's row first, w's last, rows of archives that are gone between.
            let (vp, vc, ve) = key(&v);
            let (wp, wc, we) = key(&w);
            let mut rows = vec![(vp, vc, ve, row(&v), 0)];
            for i in 1..ROWS - 1 {
                rows.push((format!("gone{i}"), "c".into(), ve, row(&v), i as i64));
            }
            rows.push((wp, wc, we, row(&w), ROWS as i64));
            older_build(&db, published, &rows);
        }
        {
            let store = RemoteStore::open(cfg(), fake()).unwrap();
            assert!(store.wait_steady(WAIT));
            // The first batch, then a stop (a full disk).
            store.set_upkeep_hook(Some(Arc::new(|n| {
                (n == 1).then(|| {
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                        Some("database or disk is full".into()),
                    )
                })
            })));
            assert!(!store.upkeep_now());
            let (old, new) = old_and_new_rows(&index);
            assert!(
                new > 0 && old > 0 && old + new == ROWS as i64,
                "{old} + {new}"
            );
            let sql = || -> (u64, u64) {
                rusqlite::Connection::open(&index)
                    .unwrap()
                    .query_row(
                        "SELECT COUNT(*), COALESCE(SUM(length(dir)), 0) FROM archive_dir",
                        [],
                        |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
                    )
                    .unwrap()
            };
            let live = |s: &Arc<RemoteStore<FakeBackend>>| {
                let st = s.cache_stats();
                (st.zipdirs, st.zipdir_bytes)
            };
            assert_eq!(live(&store), sql(), "the live totals, at the stop");
            assert_eq!(list(&store, "S/v.cbz", vm.len()), 0, "moved");
            assert_eq!(list(&store, "S/w.cbz", wm.len()), 0, "from the old table");
            assert!(list(&store, "S/x.cbz", xm.len()) > 0, "never listed before");
            assert_eq!(
                old_and_new_rows(&index),
                (old, new + 1),
                "x's row went to the new table"
            );
            assert_eq!(live(&store), sql(), "the live totals, after a put");
        }
        let store = RemoteStore::open(cfg(), fake()).unwrap();
        assert!(store.wait_steady(WAIT));
        assert_eq!(list(&store, "S/w.cbz", wm.len()), 0, "from the old table");
        assert!(store.upkeep_now());
        assert_eq!(old_and_new_rows(&index), (0, ROWS as i64 + 1));
        let gone: bool = rusqlite::Connection::open(&index)
            .unwrap()
            .prepare("SELECT 1 FROM sqlite_master WHERE name = 'zipdir'")
            .unwrap()
            .exists([])
            .unwrap();
        assert!(!gone, "the old table is dropped");
        drop(store);
        let store = RemoteStore::open(cfg(), fake()).unwrap();
        assert!(store.wait_steady(WAIT));
        for (name, n) in [
            ("S/v.cbz", vm.len()),
            ("S/w.cbz", wm.len()),
            ("S/x.cbz", xm.len()),
        ] {
            assert_eq!(list(&store, name, n), 0, "{name}");
        }
        let sql: (i64, i64) = rusqlite::Connection::open(&index)
            .unwrap()
            .query_row(
                "SELECT COUNT(*), SUM(length(dir)) FROM archive_dir",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let st = store.cache_stats();
        assert_eq!((st.zipdirs, st.zipdir_bytes), (sql.0 as u64, sql.1 as u64));
    }
}

/// A directory row that does not decode (its bytes damaged, or a wrong length) is a
/// miss: the archive's directory is read from the provider again and stored again,
/// and after a restart it lists with no provider read.
#[test]
fn a_damaged_directory_row_is_read_again_and_heals() {
    let (zip, members) = archive(3, 2 << 20, 140);
    for damage in [
        "UPDATE archive_dir SET dir = zeroblob(length(dir))",
        "UPDATE archive_dir SET len = len + 1",
    ] {
        let tmp = TempDir::new().unwrap();
        let cfg = || {
            let mut c = config(&tmp);
            c.upkeep = false;
            c
        };
        let fake = || {
            let f = FakeBackend::webdav_cas();
            f.reader_put(&format!("{FOLDER}/S/v.cbz"), &zip);
            f
        };
        let list = |store: &Arc<RemoteStore<FakeBackend>>| {
            store.backend().reset_calls();
            let mut f = store.open(&store.root().join("S/v.cbz")).unwrap();
            assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
            store.backend().calls(FakeOp::Read)
        };
        let index = tmp.path().join("cloud/s/index.sqlite");
        {
            let store = RemoteStore::open(cfg(), fake()).unwrap();
            assert!(store.wait_steady(WAIT));
            assert!(list(&store) > 0);
        }
        rusqlite::Connection::open(&index)
            .unwrap()
            .execute(damage, [])
            .unwrap();
        {
            let store = RemoteStore::open(cfg(), fake()).unwrap();
            assert!(store.wait_steady(WAIT));
            assert!(list(&store) > 0, "{damage}: read again");
        }
        let store = RemoteStore::open(cfg(), fake()).unwrap();
        assert!(store.wait_steady(WAIT));
        assert_eq!(list(&store), 0, "{damage}: stored again");
        assert_eq!(
            store.cache_stats().zipdir_bytes,
            stored(&zip[cd_offset(&zip)..])
        );
    }
}

/// Measurement, run by hand (`--run-ignored only`): the upkeep of an index holding a
/// few thousand rows an older version wrote. Prints sizes and times.
#[test]
#[ignore = "a measurement: writes about 800 MB"]
fn measure_the_upkeep_of_old_rows() {
    use std::sync::atomic::AtomicU64;
    const ROWS: usize = 3000;
    let (zip, members) = archive(3, 2 << 20, 120);
    let tmp = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let free = Arc::new(AtomicU64::new(u64::MAX / 4));
    let cfg = || {
        let mut c = config(&tmp);
        c.upkeep = false;
        c.disk = bunko_remote::disk::DiskProbe::new(Probe(free.clone()));
        c
    };
    let fake = || {
        let f = FakeBackend::webdav_cas();
        f.reader_put(&format!("{FOLDER}/S/v.cbz"), &zip);
        f
    };
    {
        let store = RemoteStore::open(cfg(), fake()).unwrap();
        assert!(store.wait_steady(WAIT));
        let mut f = store.open(&store.root().join("S/v.cbz")).unwrap();
        assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
        assert!(store.upkeep_now());
    }
    let index = tmp.path().join("cloud/s/index.sqlite");
    // `MEASURE_FROM=earlier`: rows as the earlier build of the directory-only rule
    // left them; else as the published build did.
    let published = std::env::var("MEASURE_FROM").as_deref() != Ok("earlier");
    {
        let mut db = rusqlite::Connection::open(&index).unwrap();
        let row = if published {
            zip[zip.len() - TAIL..].to_vec()
        } else {
            zip[cd_offset(&zip)..].to_vec()
        };
        let tx = db.transaction().unwrap();
        let (pid, cver, eocd) = dir_keys(&tx).remove(0);
        let mut rows = vec![(pid, cver, eocd, row.clone(), 0)];
        for i in 1..ROWS {
            rows.push((format!("gone{i}"), "c".into(), eocd, row.clone(), i as i64));
        }
        older_build(&tx, published, &rows);
        tx.commit().unwrap();
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    let len = || std::fs::metadata(&index).unwrap().len();
    let rows = || -> i64 {
        let (old, new) = old_and_new_rows(&index);
        old + new
    };
    let before = len();
    let rows_before = rows();
    // The clock starts before the store opens: what the open does counts.
    let t_open = Instant::now();
    let store = RemoteStore::open(cfg(), fake()).unwrap();
    assert!(store.wait_steady(WAIT));
    let open = t_open.elapsed();
    let rows_open = rows();
    free.store(0, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    // The published build's rows free enough to need room for the rewrite; the
    // earlier build's were small already, and nothing is worth rewriting.
    assert_eq!(store.upkeep_now(), !published);
    let trim = t0.elapsed();
    let trimmed = len();
    let rows_trimmed = rows();
    let st = store.index_stats();
    free.store(u64::MAX / 4, std::sync::atomic::Ordering::SeqCst);
    let t1 = Instant::now();
    assert!(store.upkeep_now());
    let compact = t1.elapsed();
    let after = len();
    let rows_after = rows();
    let c = store.cache_stats();
    eprintln!(
        "MEASURE from={} rows: before={rows_before} after_open={rows_open} after_trim={rows_trimmed} \
         after_compaction={rows_after}; index bytes: before={before} after_trim={trimmed} \
         (reclaimable {}) after_compaction={after}; zipdir_bytes={} (zipdirs {}); \
         open={open:?} trim={trim:?} compaction={compact:?}",
        if published { "published" } else { "earlier" },
        st.reclaimable_bytes,
        c.zipdir_bytes,
        c.zipdirs
    );
    assert_eq!(old_and_new_rows(&index).0, 0, "the old table is gone");
    assert_eq!(
        (rows_open, rows_trimmed, rows_after),
        (ROWS as i64, ROWS as i64, ROWS as i64),
        "every row survives the migration"
    );
}

// ---- disk budgets and the free-space floor ---------------------------------------------

/// A filesystem of `total` bytes whose free space is `capacity` less what the store's
/// folder holds: evicting gives space back, as on a real disk.
struct FakeDisk {
    total: u64,
    capacity: std::sync::atomic::AtomicU64,
}

fn du(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| du(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

impl FakeDisk {
    fn new(total: u64) -> Arc<FakeDisk> {
        Arc::new(FakeDisk {
            total,
            capacity: std::sync::atomic::AtomicU64::new(u64::MAX / 4),
        })
    }

    /// Make `available` bytes free in `dir` now.
    fn set_free(&self, dir: &Path, available: u64) {
        self.capacity
            .store(du(dir) + available, std::sync::atomic::Ordering::SeqCst);
    }

    fn roomy(&self) {
        self.capacity
            .store(u64::MAX / 4, std::sync::atomic::Ordering::SeqCst);
    }
}

struct DiskOf(Arc<FakeDisk>);

impl bunko_remote::disk::DiskSpace for DiskOf {
    fn space(&self, dir: &Path) -> std::io::Result<bunko_remote::disk::Space> {
        let cap = self.0.capacity.load(std::sync::atomic::Ordering::SeqCst);
        Ok(bunko_remote::disk::Space {
            total: self.0.total,
            available: cap.saturating_sub(du(dir)),
        })
    }
}

const GB: u64 = 1_000_000_000;

fn store_dir(t: &T) -> PathBuf {
    t.root.parent().unwrap().to_path_buf()
}

/// Unset budgets follow the disk; explicit ones are used as written.
#[test]
fn budgets_follow_the_disk_unless_set() {
    let disk = FakeDisk::new(10 * GB);
    let d = disk.clone();
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.mokuro", SIDECAR)],
        move |c| {
            c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
        },
    );
    let b = t.store.budgets();
    assert_eq!(b.cache, 10 * GB / 100 * 5);
    assert_eq!(b.spool, 10 * GB / 100 * 15);
    assert_eq!(b.outbox_max, 10 * GB / 100 * 15);
    assert_eq!(b.floor, 10 * GB / 100 * 5);
    drop(t);
    let d = FakeDisk::new(10 * GB);
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.mokuro", SIDECAR)],
        move |c| {
            c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
            c.spool_bytes = Some(6 << 30);
            c.outbox_max_bytes = Some(5 << 30);
        },
    );
    let b = t.store.budgets();
    assert_eq!((b.spool, b.outbox_max), (6 << 30, 5 << 30));
    assert_eq!(b.cache, 10 * GB / 100 * 5);
}

/// A budget smaller than the last run's takes effect at the start: the least
/// recently used spool files and blobs go.
#[test]
fn a_smaller_budget_evicts_at_the_next_start() {
    let (a, _) = archive(3, 2 << 20, 130);
    let (b, _) = archive(3, 2 << 20, 131);
    let small: Vec<Vec<u8>> = (0..3).map(|i| noise(300_000, 140 + i)).collect();
    let fake = Arc::new(FakeBackend::drive_like());
    for (rel, bytes) in [("S/a.cbz", &a), ("S/b.cbz", &b)] {
        fake.reader_put(&format!("{FOLDER}/{rel}"), bytes);
    }
    for (i, s) in small.iter().enumerate() {
        fake.reader_put(&format!("{FOLDER}/S/{i}.mokuro"), s);
    }
    let tmp = TempDir::new().unwrap();
    let open = |spool: u64, cache: u64, fake: Arc<FakeBackend>| {
        let mut c = config(&tmp);
        c.spool_bytes = Some(spool);
        c.cache_bytes = Some(cache);
        let s = RemoteStore::open_shared(c, fake).unwrap();
        assert!(s.wait_steady(WAIT));
        s
    };
    {
        let s = open(64 << 20, 64 << 20, fake.clone());
        drop(s.local_path(&s.root().join("S/a.cbz"), None).unwrap());
        drop(s.local_path(&s.root().join("S/b.cbz"), None).unwrap());
        for i in 0..3 {
            let mut f = s.open(&s.root().join(format!("S/{i}.mokuro"))).unwrap();
            let mut v = Vec::new();
            f.read_to_end(&mut v).unwrap();
        }
        let st = s.cache_stats();
        assert_eq!((st.spools, st.blobs), (2, 3), "{st:?}");
    }
    let s = open(a.len().max(b.len()) as u64, 700_000, fake);
    let st = s.cache_stats();
    assert_eq!((st.spools, st.blobs), (1, 2), "{st:?}");
}

/// Under the floor the store evicts unpinned spool files first, then blobs; a pinned
/// spool file is never evicted; content that does not fit is served without being
/// cached; and once there is room again it is cached, without a restart.
#[test]
fn under_the_floor_spool_then_blobs_go_and_pinned_files_stay() {
    let (a, _) = archive(3, 2 << 20, 150);
    let (b, _) = archive(3, 2 << 20, 151);
    let small: Vec<Vec<u8>> = (0..4).map(|i| noise(1 << 20, 160 + i)).collect();
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let mut files: Vec<(String, Vec<u8>)> =
        vec![("S/a.cbz".into(), a.clone()), ("S/b.cbz".into(), b.clone())];
    for (i, s) in small.iter().enumerate() {
        files.push((format!("S/s{i}.mokuro"), s.clone()));
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    let d = disk.clone();
    let t = start(FakeBackend::drive_like(), &refs, move |c| {
        c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
    });
    let dir = store_dir(&t);
    let read = |i: usize| fs::read(t.abs(&format!("S/s{i}.mokuro"))).unwrap();
    drop(t.store.local_path(&t.abs("S/a.cbz"), None).unwrap());
    let held_b = t.store.local_path(&t.abs("S/b.cbz"), None).unwrap();
    assert_eq!(read(0), small[0]);
    assert_eq!(
        (t.store.cache_stats().spools, t.store.cache_stats().blobs),
        (2, 1)
    );

    // Just under the floor: the unpinned spool file makes room for the next blob.
    disk.set_free(&dir, floor - 1);
    assert_eq!(read(1), small[1]);
    let st = t.store.cache_stats();
    assert_eq!(
        (st.spools, st.blobs),
        (1, 2),
        "a went, b (pinned) stayed: {st:?}"
    );
    assert!(held_b.path().exists());

    // Room for half a blob: one blob goes for the next.
    disk.set_free(&dir, floor + (1 << 19));
    assert_eq!(read(2), small[2]);
    let st = t.store.cache_stats();
    assert_eq!((st.spools, st.blobs), (1, 2), "{st:?}");

    // Far under the floor: every blob goes and the next is still not cached, but it
    // is served; the pinned spool file stays.
    disk.set_free(&dir, floor - (3 << 20));
    assert_eq!(read(3), small[3]);
    let st = t.store.cache_stats();
    assert_eq!((st.spools, st.blobs), (1, 0), "{st:?}");
    assert!(held_b.path().exists());
    assert!(
        !t.store.accepting_claims(),
        "no new OCR claims under the floor"
    );

    // Room again: cached, no restart.
    disk.roomy();
    assert_eq!(read(3), small[3]);
    assert_eq!(t.store.cache_stats().blobs, 1);
    drop(held_b);
}

/// Under the floor with nothing to evict, a sequential read streams by ranged reads
/// (no spool), a whole-file `local_path` waits and then gives up with `StorageFull`
/// (its admission wait is short here), and works once there is room.
#[test]
fn under_the_floor_archives_stream_and_local_path_waits_for_room() {
    let (a, _) = archive(3, 2 << 20, 170);
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let d = disk.clone();
    let t = start(FakeBackend::drive_like(), &[("S/a.cbz", &a)], move |c| {
        c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
        c.spool_wait = Duration::ZERO;
    });
    disk.set_free(&store_dir(&t), floor - 1);
    assert_eq!(fs::read(t.abs("S/a.cbz")).unwrap(), a);
    assert_eq!(t.store.cache_stats().spools, 0, "streamed, not spooled");
    let Err(e) = t.store.local_path(&t.abs("S/a.cbz"), None) else {
        panic!("spooled under the floor")
    };
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "{e}");
    assert!(e.to_string().contains("free-space floor"), "{e}");
    disk.roomy();
    let held = t.store.local_path(&t.abs("S/a.cbz"), None).unwrap();
    assert_eq!(std::fs::read(held.path()).unwrap(), a);
}

/// Under the floor, claims are held only when evicting every unpinned spool file and
/// blob could not lift it; asking evicts nothing (the claim's own spool would).
#[test]
fn claims_are_held_under_the_floor_only_when_eviction_could_not_lift_it() {
    let (a, _) = archive(3, 2 << 20, 190);
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let d = disk.clone();
    let t = start(FakeBackend::drive_like(), &[("S/a.cbz", &a)], move |c| {
        c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
    });
    drop(t.store.local_path(&t.abs("S/a.cbz"), None).unwrap());
    assert_eq!(t.store.cache_stats().spools, 1);
    assert_eq!(t.store.claims_held(), None);
    // Short by less than the spooled archive: eviction could make it, so no hold, and
    // the spool file is still there.
    disk.set_free(&store_dir(&t), floor - (1 << 20));
    assert_eq!(t.store.claims_held(), None);
    assert_eq!(t.store.cache_stats().spools, 1, "asking evicts nothing");
    // Short by more than everything evictable: held.
    disk.set_free(&store_dir(&t), floor - (64 << 20));
    assert_eq!(t.store.claims_held(), Some("storage-disk-low"));
    assert_eq!(t.store.cache_stats().spools, 1, "asking evicts nothing");
    disk.roomy();
    assert_eq!(t.store.claims_held(), None);
}

/// A `local_path` waiting for room goes on once room is made: the waiter looks at the
/// free space again on its own timer (short here), with nothing in the store waking it.
#[test]
fn a_waiting_local_path_goes_on_when_room_is_made() {
    let (a, _) = archive(3, 2 << 20, 180);
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let d = disk.clone();
    let t = start(FakeBackend::drive_like(), &[("S/a.cbz", &a)], move |c| {
        c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
        c.room_recheck = Duration::from_millis(50);
    });
    disk.set_free(&store_dir(&t), floor - 1);
    // The admission says when it is refused and starts to wait.
    let (refused_tx, refused) = mpsc::channel();
    let refused_tx = std::sync::Mutex::new(refused_tx);
    t.store.set_disk_fault(Some(Arc::new(move |what: &str| {
        if what == "spool wait" {
            let _ = refused_tx.lock().unwrap().send(());
        }
        false
    })));
    let (tx, rx) = mpsc::channel();
    let (store, p) = (t.store.clone(), t.abs("S/a.cbz"));
    std::thread::spawn(move || {
        let r = store
            .local_path(&p, None)
            .map(|l| std::fs::read(l.path()).unwrap());
        tx.send(r).unwrap();
    });
    refused
        .recv_timeout(WAIT)
        .expect("the admission is refused under the floor");
    assert!(
        rx.try_recv().is_err(),
        "it waits instead of answering under the floor"
    );
    disk.roomy();
    let got = rx
        .recv_timeout(WAIT)
        .expect("the waiter goes on once there is room");
    assert_eq!(got.unwrap(), a);
    t.store.set_disk_fault(None);
}

/// An upload the disk has no room for (after evicting what can go) is refused with
/// `StorageFull` (507) and the caller keeps its file; with room it goes through.
#[test]
fn an_upload_under_the_floor_is_refused_as_storage_full() {
    use bunko_store::{Durability, Mode, Origin, WriteIntent};
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let d = disk.clone();
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.mokuro", SIDECAR)],
        move |c| {
            c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
        },
    );
    let base = store_dir(&t)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let src = base.join("upload.mokuro");
    std::fs::write(&src, b"{}").unwrap();
    let w = WriteIntent::new(
        Mode::CreateNew,
        Origin::Ocr { claim: "c".into() },
        Durability::Deferred,
    );
    disk.set_free(&store_dir(&t), floor - 1);
    let e = fs::publish(&src, t.abs("S/b.mokuro"), &w).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "{e}");
    assert!(e.to_string().contains("free disk space"), "{e}");
    assert!(src.exists(), "the caller keeps its bytes");
    disk.roomy();
    fs::publish(&src, t.abs("S/b.mokuro"), &w).unwrap();
}

// ---- a full disk ---------------------------------------------------------------------

/// A [`bunko_remote::room::DiskFault`] that fails the writes named in `only` (all of
/// them when empty) while `on`, counting the tries it saw.
struct Fault {
    on: Arc<std::sync::atomic::AtomicBool>,
    /// Fail only this many tries (`usize::MAX`: every one).
    failures: usize,
    /// The failing tries so far.
    budget: Arc<std::sync::atomic::AtomicUsize>,
    tries: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Fault {
    fn new(failures: usize) -> Fault {
        Fault {
            on: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            failures,
            budget: Arc::default(),
            tries: Arc::default(),
        }
    }

    fn hook(&self, only: &'static [&'static str]) -> bunko_remote::room::DiskFault {
        let (on, budget, tries) = (self.on.clone(), self.budget.clone(), self.tries.clone());
        let failures = self.failures;
        Arc::new(move |what: &str| {
            use std::sync::atomic::Ordering::SeqCst;
            if !only.is_empty() && !only.contains(&what) {
                return false;
            }
            tries.lock().unwrap().push(what.to_string());
            on.load(SeqCst) && budget.fetch_add(1, SeqCst) < failures
        })
    }

    fn tries(&self, what: &str) -> usize {
        self.tries
            .lock()
            .unwrap()
            .iter()
            .filter(|w| *w == what)
            .count()
    }
}

/// A write that finds no room evicts (unpinned spool files first, a pinned one
/// never) and tries once more; the second try succeeds and nothing reads as full.
#[test]
fn a_write_without_room_evicts_and_tries_once_more() {
    let (a, _) = archive(3, 2 << 20, 190);
    let (b, _) = archive(3, 2 << 20, 191);
    let small = noise(1 << 20, 192);
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.cbz", &a), ("S/b.cbz", &b), ("S/s.mokuro", &small)],
        |_| {},
    );
    drop(t.store.local_path(&t.abs("S/a.cbz"), None).unwrap());
    let held_b = t.store.local_path(&t.abs("S/b.cbz"), None).unwrap();
    assert_eq!(t.store.cache_stats().spools, 2);

    let fault = Fault::new(1);
    t.store
        .set_disk_fault(Some(fault.hook(&["blob cache insert"])));
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    assert_eq!(fault.tries("blob cache insert"), 2, "one retry");
    let st = t.store.cache_stats();
    assert_eq!(
        (st.spools, st.blobs),
        (1, 1),
        "a went for the retry, b is pinned: {st:?}"
    );
    assert!(held_b.path().exists());
    assert_eq!(
        t.store.disk_report().state,
        bunko_remote::room::DiskState::Ok
    );
}

/// A disk that stays full is a state, not a crash: reads are served without caching
/// (archives by ranged reads), a whole-file `local_path` and an upload fail with
/// `StorageFull` (507, not 500), each write is tried twice and no more, the status
/// reads "full"; once there is room again it all works and reads "ok", with no
/// restart.
#[test]
fn a_full_disk_serves_reads_refuses_writes_and_recovers_without_a_restart() {
    use bunko_remote::room::DiskState;
    use bunko_store::{Durability, Mode, Origin, WriteIntent};
    let (a, _) = archive(3, 2 << 20, 200);
    let small = noise(1 << 20, 201);
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.cbz", &a), ("S/s.mokuro", &small)],
        |_| {},
    );
    let base = store_dir(&t)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let src = base.join("upload.mokuro");
    std::fs::write(&src, b"{}").unwrap();
    let w = WriteIntent::new(
        Mode::CreateNew,
        Origin::Ocr { claim: "c".into() },
        Durability::Deferred,
    );

    let fault = Fault::new(usize::MAX);
    t.store.set_disk_fault(Some(fault.hook(&[])));
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    assert_eq!(fault.tries("blob cache insert"), 2);
    assert_eq!(t.store.disk_report().state, DiskState::Full);
    assert_eq!(fs::read(t.abs("S/a.cbz")).unwrap(), a, "streamed");
    let st = t.store.cache_stats();
    assert_eq!((st.blobs, st.spools), (0, 0), "{st:?}");
    let Err(e) = t.store.local_path(&t.abs("S/a.cbz"), None) else {
        panic!("spooled on a full disk")
    };
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "{e}");
    let e = fs::publish(&src, t.abs("S/b.mokuro"), &w).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "{e}");
    assert!(src.exists(), "the caller keeps its bytes");
    // Asked again, the same answers: still no 500, still no crash.
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    assert_eq!(fault.tries("blob cache insert"), 4);
    let r = t.store.disk_report();
    assert_eq!(r.state, DiskState::Full, "{r:?}");

    // Room again.
    fault.on.store(false, std::sync::atomic::Ordering::SeqCst);
    let r = t.store.disk_report();
    assert_eq!(r.state, DiskState::Ok, "{r:?}");
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    assert_eq!(t.store.cache_stats().blobs, 1);
    let held = t.store.local_path(&t.abs("S/a.cbz"), None).unwrap();
    assert_eq!(std::fs::read(held.path()).unwrap(), a);
    fs::publish(&src, t.abs("S/b.mokuro"), &w).unwrap();
}

/// The disk report: the filesystem against the floor, each part against its budget.
#[test]
fn the_disk_report_shows_each_part_against_its_budget() {
    use bunko_remote::room::DiskState;
    let (a, _) = archive(3, 2 << 20, 210);
    let small = noise(300_000, 211);
    let disk = FakeDisk::new(10 * GB);
    let d = disk.clone();
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.cbz", &a), ("S/s.mokuro", &small)],
        move |c| {
            c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
            c.outbox_max_bytes = Some(3 << 30);
        },
    );
    drop(t.store.local_path(&t.abs("S/a.cbz"), None).unwrap());
    fs::read(t.abs("S/s.mokuro")).unwrap();
    let b = t.store.budgets();
    let r = t.store.disk_report();
    assert_eq!(r.total, Some(10 * GB));
    assert_eq!((r.floor, r.state), (Some(b.floor), DiskState::Ok));
    assert_eq!(r.blobs.bytes, small.len() as u64);
    assert_eq!(r.blobs.budget, Some(b.cache));
    assert_eq!(r.spool.bytes, a.len() as u64);
    assert_eq!(r.spool.budget, Some(b.spool));
    assert_eq!(r.zipdir.bytes, t.store.cache_stats().zipdir_bytes);
    assert_eq!(r.zipdir.budget, Some(b.zipdir));
    assert!(
        r.index_file.bytes > 0 && r.index_file.budget.is_none(),
        "{r:?}"
    );
    assert_eq!((r.outbox.bytes, r.outbox.budget), (0, Some(3 << 30)));
    assert_eq!(r.outbox_hold, b.outbox_hold);
    disk.set_free(&store_dir(&t), b.floor - 1);
    let r = t.store.disk_report();
    assert_eq!(r.state, DiskState::Low, "{r:?}");
    assert!(r.available.is_some_and(|a| a < b.floor), "{r:?}");
}

/// An upload the disk refuses after all (no room to take the file in) is answered
/// with `StorageFull` (507), evicts for the next try and leaves the store reading
/// "full"; the next upload with room goes through and the store reads "ok".
#[test]
fn an_upload_the_disk_refuses_evicts_and_is_answered_storage_full() {
    use bunko_remote::room::DiskState;
    use bunko_store::{Durability, Mode, Origin, WriteIntent};
    let (a, _) = archive(3, 2 << 20, 220);
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.cbz", &a), ("S/a.mokuro", SIDECAR)],
        |_| {},
    );
    drop(t.store.local_path(&t.abs("S/a.cbz"), None).unwrap());
    let src = store_dir(&t)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("upload.mokuro");
    std::fs::write(&src, b"{}").unwrap();
    let w = WriteIntent::new(
        Mode::CreateNew,
        Origin::Ocr { claim: "c".into() },
        Durability::Deferred,
    );
    let fault = Fault::new(usize::MAX);
    t.store
        .set_disk_fault(Some(fault.hook(&["upload", "disk test write"])));
    let e = fs::publish(&src, t.abs("S/b.mokuro"), &w).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull, "{e}");
    assert!(src.exists(), "the caller keeps its bytes");
    assert_eq!(t.store.cache_stats().spools, 0, "evicted for the next try");
    assert_eq!(t.store.disk_report().state, DiskState::Full);
    fault.on.store(false, std::sync::atomic::Ordering::SeqCst);
    fs::publish(&src, t.abs("S/b.mokuro"), &w).unwrap();
    assert_eq!(t.store.disk_report().state, DiskState::Ok);
}

/// A store whose disk is already under its floor at start removes its spool files
/// (whole archives, all fetchable again), opens, and runs one floor pass over the
/// blobs; its databases and the rows in them are kept.
#[test]
fn a_store_on_a_full_disk_removes_its_spool_and_opens() {
    let (a, _) = archive(3, 2 << 20, 230);
    let (b, _) = archive(3, 2 << 20, 231);
    let small: Vec<Vec<u8>> = (0..4).map(|i| noise(1 << 20, 232 + i)).collect();
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{FOLDER}/S/a.cbz"), &a);
    fake.reader_put(&format!("{FOLDER}/S/b.cbz"), &b);
    for (i, s) in small.iter().enumerate() {
        fake.reader_put(&format!("{FOLDER}/S/s{i}.mokuro"), s);
    }
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("cloud/s");
    // The spool's bytes when the index is opened (the purge comes before it).
    let at_index_open = Arc::new(std::sync::Mutex::new(Vec::new()));
    let open = |fake: Arc<FakeBackend>| {
        let mut c = config(&tmp);
        c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(disk.clone()));
        let (seen, spool) = (at_index_open.clone(), dir.join("spool"));
        c.index_fault = Some(bunko_remote::index::IndexFault(Arc::new(move |what| {
            if what == "index open" {
                seen.lock().unwrap().push(du(&spool));
            }
            false
        })));
        let s = RemoteStore::open_shared(c, fake).unwrap();
        assert!(s.wait_steady(WAIT));
        s
    };
    {
        let s = open(fake.clone());
        drop(s.local_path(&s.root().join("S/a.cbz"), None).unwrap());
        drop(s.local_path(&s.root().join("S/b.cbz"), None).unwrap());
        for i in 0..4 {
            let mut f = s.open(&s.root().join(format!("S/s{i}.mokuro"))).unwrap();
            std::io::copy(&mut f, &mut std::io::sink()).unwrap();
        }
        let st = s.cache_stats();
        assert_eq!((st.spools, st.blobs), (2, 4), "{st:?}");
    }
    let spooled = du(&dir.join("spool"));
    assert!(spooled >= (a.len() + b.len()) as u64);
    // Under the floor by more than the spool holds: two blobs must go as well.
    disk.set_free(&dir, floor - spooled - (3 << 19));
    let s = open(fake);
    assert_eq!(
        at_index_open.lock().unwrap().last(),
        Some(&0),
        "the spool went before the databases opened"
    );
    assert_eq!(du(&dir.join("spool")), 0, "the spool files are gone");
    let st = s.cache_stats();
    assert_eq!(st.spools, 0, "{st:?}");
    assert_eq!(st.blobs, 2, "the floor pass evicted blobs: {st:?}");
    assert!(dir.join("index.sqlite").is_file() && dir.join("state.sqlite").is_file());
    let r = s.disk_report();
    assert!(r.available.unwrap() >= floor, "{r:?}");
}

/// A server that starts while its predecessor is still ending meets, on Windows, a
/// `-shm` file it cannot cut to a size: it tries again, for either database. A FIFO
/// stands in for that file (Linux: macOS reports it with an error that is not retried).
#[cfg(target_os = "linux")]
#[test]
fn a_store_waits_out_a_predecessor_that_is_still_ending() {
    use std::sync::atomic::{AtomicU32, Ordering};
    for db in ["state.sqlite", "index.sqlite"] {
        let fake = Arc::new(FakeBackend::drive_like());
        fake.reader_put(&format!("{FOLDER}/S/a.mokuro"), b"{}");
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("cloud/s");
        std::fs::create_dir_all(&dir).unwrap();
        let shm = dir.join(format!("{db}-shm"));
        let made = std::process::Command::new("mkfifo").arg(&shm).status();
        assert!(made.unwrap().success());
        // Every try begins with the folders: what is in the way goes at the third.
        let tries = Arc::new(AtomicU32::new(0));
        let mut c = config(&tmp);
        let counted = tries.clone();
        c.index_fault = Some(bunko_remote::index::IndexFault(Arc::new(move |what| {
            if what == "store folders" && counted.fetch_add(1, Ordering::SeqCst) == 2 {
                std::fs::remove_file(&shm).unwrap();
            }
            false
        })));
        let s = RemoteStore::open_shared(c, fake).unwrap();
        assert_eq!(tries.load(Ordering::SeqCst), 3, "{db}");
        assert!(s.wait_steady(WAIT));
    }
}

/// A damaged database is no such case: one try, and the file stays as it is.
#[test]
fn a_damaged_store_database_is_not_tried_again() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let fake = Arc::new(FakeBackend::drive_like());
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("cloud/s/state.sqlite");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let damaged = vec![b'x'; 8192];
    std::fs::write(&file, &damaged).unwrap();
    let tries = Arc::new(AtomicU32::new(0));
    let mut c = config(&tmp);
    let counted = tries.clone();
    c.index_fault = Some(bunko_remote::index::IndexFault(Arc::new(move |what| {
        if what == "store folders" {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        false
    })));
    assert!(RemoteStore::open_shared(c, fake).is_err());
    assert_eq!(tries.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&file).unwrap(), damaged);
}

/// A restored store missing an empty folder, on a disk too full to make it: the
/// spool goes first, the folder is made on the second try, and nothing outside the
/// spool is touched.
#[test]
fn a_missing_folder_on_a_full_disk_is_made_once_the_spool_is_gone() {
    let (a, _) = archive(3, 2 << 20, 240);
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{FOLDER}/S/a.cbz"), &a);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("cloud/s");
    // The spool's bytes at each attempt to make the folders; the first fails.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let open = |fake: Arc<FakeBackend>| {
        let mut c = config(&tmp);
        c.disk = bunko_remote::disk::DiskProbe::roomy();
        let (seen, spool) = (seen.clone(), dir.join("spool"));
        c.index_fault = Some(bunko_remote::index::IndexFault(Arc::new(move |what| {
            if what != "store folders" {
                return false;
            }
            let mut s = seen.lock().unwrap();
            s.push(du(&spool));
            s.len() == 2
        })));
        let s = RemoteStore::open_shared(c, fake).unwrap();
        assert!(s.wait_steady(WAIT));
        s
    };
    {
        let s = open(fake.clone());
        drop(s.local_path(&s.root().join("S/a.cbz"), None).unwrap());
        assert_eq!(s.cache_stats().spools, 1);
    }
    std::fs::remove_dir(dir.join("staging")).unwrap();
    std::fs::write(dir.join("keep"), b"not the spool's").unwrap();
    let s = open(fake);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(seen[1] >= a.len() as u64, "{seen:?}");
    assert_eq!(seen[2], 0, "the spool went before the second try");
    assert!(dir.join("staging").is_dir());
    assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"not the spool's");
    assert_eq!(s.cache_stats().spools, 0);
    assert!(dir.join("index.sqlite").is_file() && dir.join("state.sqlite").is_file());
}

/// An index from before the `archive_dir` table, on a disk too full for the schema change:
/// the store removes its spool files, tries once more, and opens with the change.
#[test]
fn an_older_index_whose_schema_change_finds_no_room_opens_after_the_spool_goes() {
    let (a, members) = archive(3, 2 << 20, 240);
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{FOLDER}/S/a.cbz"), &a);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("cloud/s");
    {
        let s = RemoteStore::open_shared(config(&tmp), fake.clone()).unwrap();
        assert!(s.wait_steady(WAIT));
        let mut f = s.open(&s.root().join("S/a.cbz")).unwrap();
        assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
        drop(s.local_path(&s.root().join("S/a.cbz"), None).unwrap());
    }
    // As the published build left it: its `zipdir` row, no `archive_dir` table.
    {
        let db = rusqlite::Connection::open(dir.join("index.sqlite")).unwrap();
        let (pid, cver, eocd) = dir_keys(&db).remove(0);
        older_build(
            &db,
            true,
            &[(pid, cver, eocd, a[a.len() - TAIL..].to_vec(), 0)],
        );
        db.execute_batch("DROP TABLE archive_dir").unwrap();
    }
    assert!(du(&dir.join("spool")) > 0);
    let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut c = config(&tmp);
    let t = tries.clone();
    c.index_fault = Some(bunko_remote::index::IndexFault(Arc::new(move |what| {
        what == "index schema" && t.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
    })));
    let s = RemoteStore::open_shared(c, fake).unwrap();
    assert!(s.wait_steady(WAIT));
    assert_eq!(
        tries.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one retry"
    );
    assert_eq!(du(&dir.join("spool")), 0, "the spool went for the retry");
    let has: bool = rusqlite::Connection::open(dir.join("index.sqlite"))
        .unwrap()
        .prepare("SELECT 1 FROM sqlite_master WHERE name = 'archive_dir'")
        .unwrap()
        .exists([])
        .unwrap();
    assert!(has, "the schema change ran on the retry");
    s.backend().reset_calls();
    let mut f = s.open(&s.root().join("S/a.cbz")).unwrap();
    assert_eq!(read_central_directory(&mut f).unwrap().len(), members.len());
    assert_eq!(
        s.backend().calls(FakeOp::Read),
        0,
        "its directory row was kept"
    );
}

/// A small file larger than the whole small-file budget is served and not cached;
/// the files already cached stay.
#[test]
fn a_file_larger_than_the_small_file_budget_is_served_uncached() {
    let big = noise(3 << 20, 250);
    let small = noise(300_000, 251);
    let t = start(
        FakeBackend::drive_like(),
        &[("S/big.mokuro", &big), ("S/small.mokuro", &small)],
        |c| c.cache_bytes = Some(1 << 20),
    );
    assert_eq!(fs::read(t.abs("S/small.mokuro")).unwrap(), small);
    assert_eq!(fs::read(t.abs("S/big.mokuro")).unwrap(), big);
    let st = t.store.cache_stats();
    assert_eq!((st.blobs, st.blob_bytes), (1, small.len() as u64), "{st:?}");
}

/// A pinned download that delivers one chunk and then fails (its second chunk finds no
/// room twice) removes its file while its filled length is still above zero. A reader
/// that held the spool but had not opened its file yet, paused until the failure is
/// over, reads the bytes ranged instead of failing on the vanished file.
#[test]
fn a_reader_of_a_download_that_failed_after_one_chunk_reads_ranged() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let big = noise(5 << 20, 41);
    let t = start(FakeBackend::drive_like(), &[("S/big.mokuro", &big)], |_| {});
    let spool_dir = t.root.parent().unwrap().join("spool");
    let writes = Arc::new(AtomicUsize::new(0));
    let paused = Arc::new(AtomicUsize::new(0));
    let store = Arc::downgrade(&t.store);
    let (w, pz, dir) = (writes.clone(), paused.clone(), spool_dir.clone());
    t.store
        .set_disk_fault(Some(Arc::new(move |what: &str| match what {
            // The first chunk is written; the second fails twice (a try, and the try
            // after making room); the rest would pass.
            "spool write" => (1..=2).contains(&w.fetch_add(1, SeqCst)),
            // The reader waits, before it looks at the download, until it has failed.
            "spool read" => {
                pz.fetch_add(1, SeqCst);
                let t0 = Instant::now();
                loop {
                    let gone = std::fs::read_dir(&dir).map_or(true, |mut d| d.next().is_none());
                    let forgotten = store.upgrade().is_none_or(|s| s.cache_stats().spools == 0);
                    if (w.load(SeqCst) >= 3 && gone && forgotten) || t0.elapsed() > WAIT {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                // `fail` publishes the failure just after it removes the file.
                std::thread::sleep(Duration::from_millis(50));
                false
            }
            _ => false,
        })));
    let mut f = fs::File::open(t.abs("S/big.mokuro")).unwrap();
    f.will_read(0, u64::MAX);
    let mut got = Vec::new();
    f.read_to_end(&mut got).expect("the read goes on ranged");
    assert!(
        got == big,
        "the bytes are the file's ({} of {})",
        got.len(),
        big.len()
    );
    assert!(paused.load(SeqCst) >= 1, "the reader was paused");
    assert!(writes.load(SeqCst) >= 3, "the second chunk failed twice");
    assert_eq!(
        t.store.cache_stats().spools,
        0,
        "the failed download is forgotten"
    );
    t.store.set_disk_fault(None);
}

/// Under the floor, with a blob whose row cannot be deleted (a full disk can refuse
/// the DELETE): eviction stops at the first refusal instead of picking the same blob
/// again; the read is served without caching, and an archive's tail just read is
/// handed to its reader from memory (one provider read for the archive, with no
/// block cache to fall back on).
#[test]
fn eviction_stops_when_a_row_cannot_be_deleted() {
    use std::io::SeekFrom;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (a, members) = archive(3, 2 << 20, 260);
    let small: Vec<Vec<u8>> = (0..2).map(|i| noise(1 << 20, 261 + i)).collect();
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let d = disk.clone();
    let t = start(
        FakeBackend::drive_like(),
        &[
            ("S/a.cbz", &a),
            ("S/s0.mokuro", &small[0]),
            ("S/s1.mokuro", &small[1]),
        ],
        move |c| {
            c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d));
            c.block_cache_bytes = 0;
        },
    );
    let dir = store_dir(&t);
    assert_eq!(fs::read(t.abs("S/s0.mokuro")).unwrap(), small[0]);
    let deletes = Arc::new(AtomicUsize::new(0));
    let n = deletes.clone();
    t.store.set_disk_fault(Some(Arc::new(move |what| {
        if what == "blob delete" {
            n.fetch_add(1, Ordering::SeqCst);
        }
        false
    })));
    rusqlite::Connection::open(dir.join("index.sqlite"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_delete BEFORE DELETE ON blob BEGIN
               SELECT RAISE(ABORT, 'database or disk is full');
             END;",
        )
        .unwrap();
    // Far enough under the floor that the blob file the first eviction unlinks (its
    // row stays) does not make room either.
    disk.set_free(&dir, floor - (2 << 20));
    let pid = t.fake().node_at(&format!("{FOLDER}/S/a.cbz")).unwrap().pid;
    t.fake().reset_calls();
    // A byte near the start of the tail the listing fetched.
    let at = a.len() as u64 - bunko_remote::cache::TAIL + 10;
    let (tx, rx) = mpsc::channel();
    let (store, s1, arc) = (t.store.clone(), t.abs("S/s1.mokuro"), t.abs("S/a.cbz"));
    std::thread::spawn(move || {
        let read = fs::read(&s1).map_err(|e| e.to_string());
        let listed = store
            .open(&arc)
            .map_err(|e| e.to_string())
            .and_then(|mut f| {
                let n = read_central_directory(&mut f)
                    .map_err(|e| e.to_string())?
                    .len();
                let mut b = [0u8];
                f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
                f.read_exact(&mut b).map_err(|e| e.to_string())?;
                Ok((n, b[0]))
            });
        let _ = tx.send((read, listed));
    });
    let (read, listed) = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("eviction did not stop");
    assert_eq!(read.unwrap(), small[1]);
    assert_eq!(listed.unwrap(), (members.len(), a[at as usize]));
    let reads: Vec<_> = t
        .fake()
        .read_log()
        .into_iter()
        .filter(|r| r.pid == pid)
        .collect();
    assert_eq!(reads.len(), 1, "the tail, once: {reads:?}");
    let st = t.store.cache_stats();
    assert_eq!((st.blobs, st.zipdirs), (1, 0), "nothing new cached: {st:?}");
    // One refused delete per write that needed room (the read's blob, the listing's
    // row), not one per retry.
    assert_eq!(deletes.load(Ordering::SeqCst), 2);
}

/// A stated length larger than the whole disk holds above its floor is refused before
/// anything is evicted; one that fits once the cache goes still evicts.
#[test]
fn a_length_no_eviction_could_fit_is_refused_before_evicting() {
    let (a, _) = archive(3, 2 << 20, 280);
    let small = noise(1 << 20, 281);
    let disk = FakeDisk::new(10 * GB);
    let floor = 10 * GB / 100 * 5;
    let d = disk.clone();
    let t = start(
        FakeBackend::drive_like(),
        &[("S/a.cbz", &a), ("S/s.mokuro", &small)],
        move |c| c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d)),
    );
    drop(t.store.local_path(&t.abs("S/a.cbz"), None).unwrap());
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    let cached = |t: &T| {
        let st = t.store.cache_stats();
        (st.spools, st.blobs)
    };
    assert_eq!(cached(&t), (1, 1));
    disk.set_free(&store_dir(&t), floor);
    let p = t.abs("S/new.cbz");
    let e = t.store.room_for(&p, 10 * GB - floor + 1).unwrap_err();
    assert!(bunko_store::is_local_disk_full(&e), "{e}");
    assert_eq!(cached(&t), (1, 1), "nothing evicted for it");
    t.store.room_for(&p, 1 << 20).unwrap();
    assert_eq!(cached(&t).0, 0, "the spool made room");
}

/// A disk that reports a size of 0 (or cannot be read) is an unknown one: the
/// budgets are the former defaults, never 0; no floor is kept; the status says it
/// could not be measured. No free space on a disk of known size is a full one.
#[test]
fn a_disk_of_unknown_size_keeps_the_former_defaults_and_no_floor() {
    use bunko_remote::room::{CACHE_DEFAULT, DiskState, SPOOL_DEFAULT};
    struct Zero;
    impl bunko_remote::disk::DiskSpace for Zero {
        fn space(&self, _: &Path) -> std::io::Result<bunko_remote::disk::Space> {
            Ok(bunko_remote::disk::Space {
                total: 0,
                available: 0,
            })
        }
    }
    let small = noise(300_000, 270);
    let t = start(FakeBackend::drive_like(), &[("S/s.mokuro", &small)], |c| {
        c.disk = bunko_remote::disk::DiskProbe::new(Zero)
    });
    let b = t.store.budgets();
    assert_eq!(
        (b.cache, b.spool, b.disk_total),
        (CACHE_DEFAULT, SPOOL_DEFAULT, None)
    );
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    assert_eq!(t.store.cache_stats().blobs, 1, "no floor: cached");
    let r = t.store.disk_report();
    assert_eq!(
        (r.state, r.total, r.available),
        (DiskState::Unknown, None, None)
    );
    assert_eq!((r.floor, r.sized_to), (None, None), "no floor, not sized");

    // A disk that could be measured at open and reads as size 0 later: unknown from
    // then on (no floor), with the budgets sized at open.
    let size = Arc::new(std::sync::atomic::AtomicU64::new(10 * GB));
    struct Later(Arc<std::sync::atomic::AtomicU64>);
    impl bunko_remote::disk::DiskSpace for Later {
        fn space(&self, _: &Path) -> std::io::Result<bunko_remote::disk::Space> {
            let total = self.0.load(std::sync::atomic::Ordering::SeqCst);
            Ok(bunko_remote::disk::Space {
                total,
                available: 0,
            })
        }
    }
    let l = size.clone();
    let t = start(FakeBackend::drive_like(), &[("S/s.mokuro", &small)], |c| {
        c.disk = bunko_remote::disk::DiskProbe::new(Later(l))
    });
    assert_eq!(t.store.disk_report().state, DiskState::Low);
    size.store(0, std::sync::atomic::Ordering::SeqCst);
    let r = t.store.disk_report();
    assert_eq!(
        (r.state, r.total, r.available),
        (DiskState::Unknown, None, None),
        "{r:?}"
    );
    assert_eq!(
        (r.floor, r.sized_to),
        (None, Some(10 * GB)),
        "no floor now; the budgets as sized at open"
    );
    assert_eq!(t.store.budgets().disk_total, Some(10 * GB));
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    assert_eq!(t.store.cache_stats().blobs, 1, "no floor: cached");

    // A real size with nothing free: under the floor, not unknown.
    let disk = FakeDisk::new(10 * GB);
    let d = disk.clone();
    let t = start(
        FakeBackend::drive_like(),
        &[("S/s.mokuro", &small)],
        move |c| c.disk = bunko_remote::disk::DiskProbe::new(DiskOf(d)),
    );
    disk.set_free(&store_dir(&t), 0);
    assert_eq!(fs::read(t.abs("S/s.mokuro")).unwrap(), small);
    assert_eq!(
        t.store.cache_stats().blobs,
        0,
        "under the floor: not cached"
    );
    let r = t.store.disk_report();
    // The fake disk counts the folder's own bytes: a checkpoint since can have given
    // a little back, so "under the floor", not exactly zero.
    assert_eq!(r.state, DiskState::Low, "{r:?}");
    assert!(
        r.available.zip(r.floor).is_some_and(|(a, f)| a < f),
        "{r:?}"
    );
}
