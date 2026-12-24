//! What the per-volume background readers cost on a cloud library: a cover, a page
//! count, a compiled catalog entry of one large archive must be a few ranged reads
//! (the central directory at the tail plus, for a cover, one member), never the whole
//! archive. A store over the Drive-like `FakeBackend`, mounted, driven exactly as the
//! server drives it (`thumbs::cover_image`, `owed::archive_pages`,
//! `archive::reader_image_names`, `compiler::compile_volume`); the bytes asked of the
//! backend come from its read log.

// Fixtures are checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tracing_subscriber::layer::SubscriberExt as _;

use bunko_remote::fake::{FakeBackend, FakeRead};
use bunko_remote::{RemoteStore, RemoteStoreConfig};
use bunko_server::thumbs::{Cover, cover_image};
use bunko_store::{LibraryStore, MountGuard};
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(20);
const MIB: u64 = 1 << 20;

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

/// A realistic volume: 40 pages of 1 MiB, alternately stored and deflated, written
/// out of name order (the cover is the first SORTED image name, not the first
/// member), plus a small non-image member.
fn volume(seed: u64) -> (Vec<u8>, Vec<u8>) {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let mut cover = Vec::new();
    for i in (0..40u64).rev() {
        let method = if i % 2 == 0 {
            zip::CompressionMethod::Stored
        } else {
            zip::CompressionMethod::Deflated
        };
        let opts = zip::write::SimpleFileOptions::default().compression_method(method);
        let data = noise(MIB as usize, seed + i);
        w.start_file(format!("Vol/{:03}.jpg", i + 1), opts).unwrap();
        w.write_all(&data).unwrap();
        if i == 0 {
            cover = data;
        }
    }
    w.start_file("Vol/info.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    w.write_all(b"scanlated").unwrap();
    (w.finish().unwrap().into_inner(), cover)
}

struct T {
    _tmp: TempDir,
    root: PathBuf,
    /// Library-relative path → provider id.
    pids: HashMap<String, String>,
    store: Arc<RemoteStore<FakeBackend>>,
    _mount: MountGuard,
}

impl T {
    fn start(files: &[(&str, &[u8])]) -> T {
        T::start_with(files, |_| {})
    }

    fn start_with(files: &[(&str, &[u8])], tune: impl FnOnce(&mut RemoteStoreConfig)) -> T {
        let fake = FakeBackend::drive_like();
        let mut pids = HashMap::new();
        for (rel, bytes) in files {
            let node = fake.reader_put(&format!("{FOLDER}/{rel}"), bytes);
            pids.insert(rel.to_string(), node.pid);
        }
        let tmp = TempDir::new().unwrap();
        let mut cfg = RemoteStoreConfig::new(
            tmp.path().join("cloud/s/library"),
            tmp.path().join("cloud/s"),
            FOLDER,
        );
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = false;
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        tune(&mut cfg);
        let root = cfg.root.clone();
        let store = RemoteStore::open(cfg, fake).unwrap();
        assert!(store.wait_steady(WAIT), "{:?}", store.engine_state());
        // A `series.json` the store did not write is a submission: the store reads that
        // version on a task of its own, after the feed is steady. Wait for the read,
        // so that it lands in no measured window.
        for (rel, _) in files {
            if !rel.ends_with("/series.json") {
                continue;
            }
            let t0 = std::time::Instant::now();
            while !store
                .submissions()
                .iter()
                .any(|(path, _, state)| path == rel && state != "fetching")
            {
                assert!(
                    t0.elapsed() < WAIT,
                    "the submission of {rel} was not read: {:?}",
                    store.submissions()
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);
        T {
            _tmp: tmp,
            root,
            pids,
            store,
            _mount: mount,
        }
    }

    /// Run `f`; the reads it asked of the backend.
    fn measure<R>(&self, f: impl FnOnce() -> R) -> (R, Vec<FakeRead>) {
        self.store.backend().reset_calls();
        let out = f();
        (out, self.store.backend().read_log())
    }
}

fn fetched(name: &str, log: &[FakeRead], archive: u64) -> u64 {
    log.iter()
        .map(|r| match r.range {
            Some((first, Some(last))) => last + 1 - first,
            Some((first, None)) => archive - first,
            None => panic!("{name}: a whole-file read: {log:?}"),
        })
        .sum()
}

#[test]
fn a_cloud_cover_costs_the_directory_and_one_member() {
    let (zip, cover) = volume(1);
    let size = zip.len() as u64;
    assert!(size > 40 * MIB);
    let t = T::start(&[("S/v1.cbz", &zip)]);
    let p = t.root.join("S/v1.cbz");
    let (got, log) = t.measure(|| cover_image(&p));
    let bytes = fetched("cover", &log, size);
    eprintln!(
        "cover: {} reads, {bytes} bytes of a {size}-byte archive",
        log.len()
    );
    match got {
        Cover::Image(b) => assert!(b == cover, "the first sorted image"),
        Cover::None(why) => panic!("no cover: {why}"),
    }
    assert!(
        bytes < 3 * MIB + cover.len() as u64,
        "a cover fetched {bytes} bytes in {} reads: {log:?}",
        log.len()
    );
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

/// A cover the storage would not take the name of is not made: the volume is not read, and
/// nothing waits or fails in the outbox. The others get theirs.
#[test]
fn a_cover_whose_name_the_storage_refuses_is_not_made() {
    let page = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
    )
    .unwrap();
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("001.jxl", zip::write::SimpleFileOptions::default())
        .unwrap();
    w.write_all(&page).unwrap();
    let zip = w.finish().unwrap().into_inner();
    let t = T::start(&[("S/Re:Zero 1.cbz", &zip), ("S/v1.cbz", &zip)]);
    // As the server registers it with the store.
    bunko_store::register_classifier(|e| {
        let refused = matches!(e.downcast_ref(), Some(bunko_remote::BErr::InvalidName));
        refused.then_some(bunko_store::ErrorClass::InvalidName)
    });
    t.store.backend().refuse_in_new_names(":");
    t.store.backend().reset_calls();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let covers = Arc::new(bunko_server::thumbs::Thumbnails::default());
    let task = {
        let _in = rt.enter();
        covers.spawn_remote(t.root.clone(), stop.clone())
    };
    let made = t.root.join("S/v1.webp");
    let t0 = std::time::Instant::now();
    while !bunko_store::fs::is_file(&made) || covers.pending() > 0 {
        assert!(t0.elapsed() < WAIT, "no cover");
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.cancel();
    rt.block_on(task).unwrap();
    assert!(t.store.wait_outbox_idle(WAIT));
    let log = t.store.backend().read_log();
    let refused = &t.pids["S/Re:Zero 1.cbz"];
    assert!(log.iter().all(|r| r.pid != *refused), "{log:?}");
    assert!(t.store.outbox().iter().all(|o| o.state != "FAILED"));
    assert!(t.store.conflicts().is_empty(), "{:?}", t.store.conflicts());
}

#[test]
fn cloud_page_counts_and_catalog_entries_cost_the_directory_only() {
    let (a, _) = volume(100);
    let (b, _) = volume(200);
    let (c, _) = volume(300);
    let size = a.len() as u64;
    let t = T::start(&[("S/a.cbz", &a), ("S/b.cbz", &b), ("S/c.cbz", &c)]);

    let p = t.root.join("S/a.cbz");
    let (pages, log) = t.measure(|| bunko_server::ocr::owed::archive_pages(&p));
    assert_eq!(pages, Some(40));
    let bytes = fetched("archive_pages", &log, size);
    eprintln!("archive_pages: {} reads, {bytes} bytes", log.len());
    assert!(bytes < 3 * MIB, "archive_pages fetched {bytes}: {log:?}");

    let p = t.root.join("S/b.cbz");
    let (names, log) = t.measure(|| bunko_library::archive::reader_image_names(&p));
    assert_eq!(names.map(|n| n.len()), Some(40));
    let bytes = fetched("reader_image_names", &log, size);
    eprintln!("reader_image_names: {} reads, {bytes} bytes", log.len());
    assert!(
        bytes < 3 * MIB,
        "reader_image_names fetched {bytes}: {log:?}"
    );

    let p = t.root.join("S/c.cbz");
    let ((entry, cacheable), log) =
        t.measure(|| bunko_library::compiler::compile_volume("S", &p, None, None));
    assert!(cacheable);
    assert_eq!(entry.page_count, 40);
    let bytes = fetched("compile_volume", &log, size);
    eprintln!("compile_volume: {} reads, {bytes} bytes", log.len());
    assert!(bytes < 3 * MIB, "compile_volume fetched {bytes}: {log:?}");
    assert_eq!(t.store.cache_stats().spools, 0, "no download");
}

/// The analytics page count of an archive whose directory is cached reads nothing
/// more (it reads the end record before any comment window).
#[test]
fn an_analytics_page_count_after_a_listing_costs_nothing() {
    let (a, _) = volume(400);
    let t = T::start(&[("S/a.cbz", &a)]);
    let p = t.root.join("S/a.cbz");
    let (pages, log) = t.measure(|| bunko_server::ocr::owed::archive_pages(&p));
    assert_eq!(pages, Some(40));
    assert!(!log.is_empty(), "the first listing fetches the tail");
    let (counted, log) = t.measure(|| {
        let mut f = bunko_store::fs::File::open(&p).unwrap();
        bunko_server::analytics::library::pages::count_pages(&mut f).unwrap()
    });
    assert_eq!(counted.pages, 40);
    assert!(log.is_empty(), "{log:?}");
}

/// The cloud cover is the member a local library picks: names out of order, a
/// duplicate name (the last entry wins), a non-image member sorting first.
#[test]
fn a_cloud_cover_is_the_member_a_local_cover_is() {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default();
    for (name, seed) in [
        ("b/002.png", 1u64),
        ("a/001.JPG", 2),
        ("a/000.txt", 3),
        ("c/000.jpg", 4),
        // Renamed to a second `a/001.JPG` below (the writer refuses duplicates).
        ("a/001.JPX", 5),
    ] {
        w.start_file(name, opts).unwrap();
        w.write_all(&noise(300_000, seed)).unwrap();
    }
    let mut zip = w.finish().unwrap().into_inner();
    assert_eq!(
        rename_all(&mut zip, b"a/001.JPX", b"a/001.JPG"),
        2,
        "local header and central directory"
    );

    let local = TempDir::new().unwrap();
    let lp = local.path().join("v.cbz");
    std::fs::write(&lp, &zip).unwrap();
    let Cover::Image(want) = cover_image(&lp) else {
        panic!("no local cover")
    };
    assert!(
        want == noise(300_000, 5),
        "the zip crate keeps the last duplicate"
    );

    let t = T::start(&[("S/v.cbz", &zip)]);
    let Cover::Image(got) = cover_image(&t.root.join("S/v.cbz")) else {
        panic!("no cloud cover")
    };
    assert!(got == want, "the same member");
}

fn rename_all(bytes: &mut [u8], from: &[u8], to: &[u8]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i + from.len() <= bytes.len() {
        if &bytes[i..i + from.len()] == from {
            bytes[i..i + from.len()].copy_from_slice(to);
            n += 1;
            i += from.len();
        } else {
            i += 1;
        }
    }
    n
}

/// A small volume whose pages are `{prefix}/NNN.jpg`, and its `.mokuro`.
fn small_volume(seed: u64, pages: usize) -> (Vec<u8>, Vec<u8>) {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut listed = Vec::new();
    for i in 0..pages {
        let name = format!("p/{i:03}.jpg");
        w.start_file(&name, opts).unwrap();
        w.write_all(&noise(20_000, seed + i as u64)).unwrap();
        listed.push(serde_json::json!({
            "img_path": name,
            "img_width": 800,
            "img_height": 1200,
            "blocks": [{"lines": [format!("ページ{seed}-{i}")]}],
        }));
    }
    let mokuro = serde_json::json!({
        "version": "0.2.2",
        "volume_uuid": format!("00000000-0000-4000-8000-{seed:012}"),
        "pages": listed,
    });
    (
        w.finish().unwrap().into_inner(),
        serde_json::to_vec(&mokuro).unwrap(),
    )
}

/// A cloud series compiled by another Bunko compiles again without reading its
/// volumes: each volume whose `.mokuro` the listing hashes to the `series.json`
/// entry's `mokuro_sha256` (and whose archive has its `archive_size`) is taken from
/// that entry. A volume that changed since is read and compiled.
#[test]
fn a_compiled_series_json_spares_reading_the_volumes_it_lists() {
    use bunko_library::compiler::{SeriesFolder, compile_series_volumes, entry_json};
    use bunko_library::schema::{SeriesFacts, SeriesIndexData, dump_series_file};
    use bunko_library::store::MetadataStore;

    let (a, a_mokuro) = small_volume(1, 12);
    let (b, b_mokuro) = small_volume(2, 9);
    let (_, b_edited) = small_volume(3, 9);
    let fresh = || {
        let dir = TempDir::new().unwrap();
        let db = bunko_db::Database::open(dir.path().join("bunko.db")).unwrap();
        (
            dir,
            bunko_server::library::DbMetadataStore::new(Arc::new(db)),
        )
    };
    let folder = |t: &T| SeriesFolder {
        title: "S".into(),
        path: t.root.join("S"),
    };
    let objects =
        |v: &[bunko_library::schema::VolumeEntry]| v.iter().map(entry_json).collect::<Vec<_>>();
    let volumes: [(&str, &[u8]); 4] = [
        ("S/a.cbz", &a),
        ("S/a.mokuro", &a_mokuro),
        ("S/b.cbz", &b),
        ("S/b.mokuro", &b_mokuro),
    ];

    // Another Bunko compiled the series: every volume read.
    let first = T::start(&volumes);
    let (_d, meta) = fresh();
    let (compiled, log) = first.measure(|| {
        compile_series_volumes(&folder(&first), Some(&meta as &dyn MetadataStore), true).unwrap()
    });
    assert_eq!(compiled.len(), 2);
    assert!(compiled.iter().all(|e| e.mokuro_sha256.is_some()));
    assert!(
        log.iter().any(|r| r.pid == first.pids["S/a.mokuro"]),
        "a cold compile reads the sidecars: {log:?}"
    );
    let series_json = dump_series_file(
        "S",
        &SeriesFacts::default(),
        &SeriesIndexData::default(),
        &compiled,
    )
    .unwrap();

    // A new install of the same library: no volume file is read (series.json is
    // read once, or already cached by the store's first sync).
    let mut files = volumes.to_vec();
    files.push(("S/series.json", &series_json));
    let second = T::start(&files);
    let (_d2, meta2) = fresh();
    let (seeded, log) = second.measure(|| {
        compile_series_volumes(&folder(&second), Some(&meta2 as &dyn MetadataStore), true).unwrap()
    });
    let read: Vec<&str> = log
        .iter()
        .filter_map(|r| {
            second
                .pids
                .iter()
                .find(|(_, pid)| **pid == r.pid)
                .map(|(rel, _)| rel.as_str())
        })
        .collect();
    assert!(read.iter().all(|rel| *rel == "S/series.json"), "{read:?}");
    assert_eq!(objects(&seeded), objects(&compiled));
    // The seeded entries are cached: the next compile reads nothing.
    let (_, log) = second.measure(|| {
        compile_series_volumes(&folder(&second), Some(&meta2 as &dyn MetadataStore), true).unwrap()
    });
    assert!(log.is_empty(), "{log:?}");
    // The OCR walk's page check on such an install, before any compile: the same.
    let (_d4, meta4) = fresh();
    let (missing, log) = second.measure(|| {
        bunko_library::compiler::missing_pages_now(
            &meta4 as &dyn MetadataStore,
            &second.root,
            &second.root.join("S/a.cbz"),
        )
        .unwrap()
    });
    assert_eq!(missing, 0);
    assert!(
        log.iter().all(|r| r.pid == second.pids["S/series.json"]),
        "{log:?}"
    );

    // b's sidecar changed since that compile: b is read, a is not.
    let files: [(&str, &[u8]); 5] = [
        ("S/a.cbz", &a),
        ("S/a.mokuro", &a_mokuro),
        ("S/b.cbz", &b),
        ("S/b.mokuro", &b_edited),
        ("S/series.json", &series_json),
    ];
    let third = T::start(&files);
    let (_d3, meta3) = fresh();
    let (mixed, log) = third.measure(|| {
        compile_series_volumes(&folder(&third), Some(&meta3 as &dyn MetadataStore), true).unwrap()
    });
    let read_pid = |rel: &str| log.iter().any(|r| r.pid == third.pids[rel]);
    assert!(!read_pid("S/a.mokuro") && !read_pid("S/a.cbz"), "{log:?}");
    assert!(read_pid("S/b.mokuro") && read_pid("S/b.cbz"), "{log:?}");
    assert_eq!(objects(&mixed[..1]), objects(&compiled[..1]));
    assert_ne!(mixed[1].mokuro_sha256, compiled[1].mokuro_sha256);
    assert_eq!(mixed[1].page_count, 9);
}

/// 0.7.5's JPEG XL pages on a cloud library: the OCR queue counts them, the cover is
/// the first JPEG XL page and decodes, and a `.nocover` record an older build kept
/// for the volume goes at the cover loop's next pass ([`NoCoverSet::clear_jxl`]),
/// while one of a volume without JPEG XL stays, and so does one this build wrote.
#[test]
fn a_cloud_volume_of_jpeg_xl_pages_is_counted_covered_and_loses_its_nocover_record() {
    use bunko_server::thumbs::NoCoverSet;
    let page = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
    )
    .unwrap();
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for name in ["v/002.jxl", "v/001.JXL", "v/info.txt"] {
        w.start_file(name, opts).unwrap();
        w.write_all(&page).unwrap();
    }
    let jxl = w.finish().unwrap().into_inner();
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("notes.txt", opts).unwrap();
    w.write_all(b"no image").unwrap();
    let plain = w.finish().unwrap().into_inner();
    let t = T::start(&[("S/j.cbz", &jxl), ("S/n.cbz", &plain)]);
    let (j, n) = (t.root.join("S/j.cbz"), t.root.join("S/n.cbz"));

    assert_eq!(bunko_server::ocr::owed::archive_pages(&j), Some(2));
    let Cover::Image(cover) = cover_image(&j) else {
        panic!("no cover")
    };
    assert!(cover == page, "the first sorted JPEG XL page");
    let webp = bunko_thumb::make_thumbnail(&cover).expect("a JPEG XL cover decodes");
    assert_eq!(&webp[0..4], b"RIFF");

    let local = TempDir::new().unwrap();
    let file = local.path().join("nocover.json");
    let earlier = NoCoverSet::load(file.clone(), t.root.clone());
    earlier.insert(&j).unwrap();
    earlier.insert(&n).unwrap();
    // This build's own verdict stands.
    assert!(earlier.clear_jxl().is_empty());
    assert!(earlier.contains(&j));
    drop(earlier);

    let records = NoCoverSet::load(file.clone(), t.root.clone());
    assert_eq!(records.clear_jxl(), std::slice::from_ref(&j));
    assert!(!records.contains(&j));
    assert!(records.contains(&n));
    let reloaded = NoCoverSet::load(file, t.root.clone());
    assert!(!reloaded.contains(&j), "saved");
    assert!(reloaded.contains(&n));
    assert!(records.clear_jxl().is_empty());
}

/// A library copied into the cloud folder (0.8's migration route) brings the
/// `<stem>.nocover` files a build before JPEG XL covers wrote, and nothing in the
/// cloud removes them. The cover loop does not believe one beside an archive of
/// JPEG XL pages, so that volume is looked at, gets its cover, and a cover it
/// still could not get is recorded locally; one beside any other archive stands.
#[test]
fn a_copied_in_nocover_file_does_not_hide_a_jpeg_xl_volume() {
    use bunko_server::thumbs::{NoCoverSet, needs_thumbnail_with, thumbnail_candidates_with};
    let page = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
    )
    .unwrap();
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("v/001.jxl", opts).unwrap();
    w.write_all(&page).unwrap();
    let jxl = w.finish().unwrap().into_inner();
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("notes.txt", opts).unwrap();
    w.write_all(b"no image").unwrap();
    let plain = w.finish().unwrap().into_inner();
    let t = T::start(&[
        ("S/j.cbz", &jxl),
        ("S/n.cbz", &plain),
        ("S/j.nocover", b""),
        ("S/n.nocover", b""),
    ]);
    let (j, n) = (t.root.join("S/j.cbz"), t.root.join("S/n.cbz"));
    assert!(bunko_store::fs::is_file(t.root.join("S/j.nocover")));
    assert!(bunko_store::fs::is_file(t.root.join("S/n.nocover")));

    let local = TempDir::new().unwrap();
    let records = NoCoverSet::load(local.path().join("nocover.json"), t.root.clone());
    assert!(needs_thumbnail_with(&j, Some(&records)));
    assert!(!needs_thumbnail_with(&n, Some(&records)));
    assert_eq!(
        thumbnail_candidates_with(&t.root, Some(&records)),
        std::slice::from_ref(&j)
    );
    // Without a cover it could make, the local record holds it.
    records.insert(&j).unwrap();
    assert!(!needs_thumbnail_with(&j, Some(&records)));
    // The cloud's file is left where it is.
    assert!(bunko_store::fs::is_file(t.root.join("S/j.nocover")));
}

/// The OCR queue's first walk of a cloud library opens no archive. A volume's page
/// count only feeds the queue's estimates, and on a first start the metadata cache is
/// still empty (its pass waits for the series.json files): reading every archive's
/// directory for it held up the first OCR job for as long as that took on a large
/// library. The count comes from the metadata cache once it has one.
#[test]
fn the_ocr_walk_of_a_cloud_library_opens_no_archive() {
    use bunko_server::ocr::owed;
    use bunko_server::ocr::types::{FileFacts, LibraryFacts};

    let (a, _) = volume(400);
    let (b, _) = volume(500);
    let t = T::start(&[("S/a.cbz", &a), ("T/b.cbz", &b)]);
    let rows = vec![bunko_core::generations::default_generation("g-1")];

    let (index, log) =
        t.measure(|| owed::walk(&t.root, &rows, &FileFacts, None, &Default::default()));
    assert!(log.is_empty(), "the walk read the archives: {log:?}");
    let owed: Vec<_> = index.volumes.keys().cloned().collect();
    assert_eq!(owed, ["S/a.cbz", "T/b.cbz"], "both volumes are owed");
    assert!(index.volumes.values().all(|v| v.pages.is_none()));

    // A count the metadata cache has is taken, still without a read.
    struct Cached;
    impl LibraryFacts for Cached {
        fn missing_pages(&self, _: &std::path::Path) -> i64 {
            0
        }
        fn page_count(&self, _: &std::path::Path) -> Option<i64> {
            Some(40)
        }
    }
    let (index, log) = t.measure(|| owed::walk(&t.root, &rows, &Cached, None, &Default::default()));
    assert!(log.is_empty(), "{log:?}");
    assert!(index.volumes.values().all(|v| v.pages == Some(40)));
}

/// Measurement, run by hand (`--run-ignored only`): provider reads of a listing, a
/// cover, an analytics page count and the archive's last member, the first time, again,
/// and after a restart (the directory from `index.sqlite`).
#[test]
#[ignore = "a measurement: prints the reads"]
fn measure_read_costs() {
    let (a, _) = volume(500);
    let size = a.len() as u64;
    // The member that ends nearest the end of the file.
    let entries =
        bunko_library::archive::zipdir::read_central_directory(&mut Cursor::new(&a)).unwrap();
    let last = entries
        .iter()
        .max_by_key(|e| e.header_offset)
        .unwrap()
        .filename
        .clone();
    let tmp = TempDir::new().unwrap();
    let open = || {
        let fake = FakeBackend::drive_like();
        fake.reader_put(&format!("{FOLDER}/S/a.cbz"), &a);
        let mut cfg = RemoteStoreConfig::new(
            tmp.path().join("cloud/s/library"),
            tmp.path().join("cloud/s"),
            FOLDER,
        );
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = false;
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        let store = RemoteStore::open(cfg, fake).unwrap();
        assert!(store.wait_steady(WAIT));
        let mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);
        (store, mount)
    };
    let round = |store: &Arc<RemoteStore<FakeBackend>>, label: &str| {
        let p = store.root().join("S/a.cbz");
        let measure = |f: &dyn Fn()| {
            store.backend().reset_calls();
            f();
            let l = store.backend().read_log();
            (l.len(), fetched(label, &l, size))
        };
        let listing = measure(&|| {
            bunko_server::ocr::owed::archive_pages(&p);
        });
        let count = measure(&|| {
            let mut f = bunko_store::fs::File::open(&p).unwrap();
            bunko_server::analytics::library::pages::count_pages(&mut f).unwrap();
        });
        let last_member = measure(&|| {
            let entries = bunko_library::archive::zipdir::list_entries(&p).unwrap();
            let e = entries.iter().find(|e| e.filename == last).unwrap();
            let mut m = bunko_library::archive::zipdir::open_member(&p, e).unwrap();
            std::io::copy(&mut m, &mut std::io::sink()).unwrap();
        });
        let cover = measure(&|| {
            cover_image(&p);
        });
        eprintln!(
            "MEASURE {label}: listing {listing:?} cover {cover:?} page_count {count:?} last_member {last_member:?} (reads, bytes)"
        );
    };
    {
        let (store, _mount) = open();
        round(&store, "first");
        round(&store, "again");
    }
    let (store, _mount) = open();
    round(&store, "after a restart");
}

/// A download of a cloud volume keeps its spool file, and the spool has room for no other
/// volume. Its client stops reading: the next volume waits, until the send limit lets go
/// of the download.
#[test]
fn a_client_that_stops_reading_gives_its_spool_file_back() {
    let ((a, _), (b, _)) = (volume(700), volume(800));
    let room = a.len() as u64 + b.len() as u64 / 2;
    // Outside the runtime below, whose clock the store does not see.
    let t = T::start_with(&[("S/a.cbz", &a), ("S/b.cbz", &b)], |cfg| {
        cfg.spool_bytes = Some(room);
        cfg.spool_wait = WAIT;
    });
    // Told when a write of the server starts to wait for its client.
    let (waits, mut write_waits) = tokio::sync::mpsc::unbounded_channel();
    let _told =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(WriteWaits(waits)));
    // Told when a volume waits for room in the spool.
    let (room_waits, mut spool_waits) = tokio::sync::mpsc::unbounded_channel();
    t.store.set_disk_fault(Some(Arc::new(move |what: &str| {
        if what == "spool wait" {
            let _ = room_waits.send(());
        }
        false
    })));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Each wait inside has a bound of real time: a bound around the whole would run out
    // when the test moves the clock.
    runtime.block_on(next_volume_waits_for_the_send_limit(
        &t,
        &mut write_waits,
        &mut spool_waits,
    ));
}

struct WriteWaits(tokio::sync::mpsc::UnboundedSender<()>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WriteWaits {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == bunko_server::stall::WAITS {
            let _ = self.0.send(());
        }
    }
}

async fn next_volume_waits_for_the_send_limit(
    t: &T,
    write_waits: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
    spool_waits: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
) {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    use tokio::time::timeout;

    // Told of each chunk of the download; closed when the download is let go.
    let (tell, mut chunks) = tokio::sync::mpsc::unbounded_channel();
    let tell = Arc::new(std::sync::Mutex::new(Some(tell)));
    let first = t.root.join("S/a.cbz");
    let app = axum::Router::new().route(
        "/a",
        axum::routing::get(move || async move {
            let file = bunko_store::afs::File::open(&first).await.unwrap();
            let len = bunko_store::afs::metadata(&first).await.unwrap().len();
            let tell = tell.lock().unwrap().take().unwrap();
            let body = file.into_stream(0, len).inspect(move |chunk| {
                let _ = tell.send(chunk.is_ok());
            });
            axum::body::Body::from_stream(body)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let limits = bunko_server::stall::ClientLimits::default();
    let server = tokio::spawn(bunko_server::serve::serve_limited(
        listener,
        app,
        None,
        stop.clone(),
        Duration::from_secs(1),
        None,
        limits,
    ));
    // It reads nothing, and its system takes in little.
    let client = tokio::net::TcpSocket::new_v4().unwrap();
    client.set_recv_buffer_size(16 * 1024).unwrap();
    let mut client = client.connect(addr).await.unwrap();
    client
        .write_all(b"GET /a HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(timeout(WAIT, chunks.recv()).await, Ok(Some(true)));
    // The server is stuck on a write.
    assert_eq!(timeout(WAIT, write_waits.recv()).await, Ok(Some(())));
    assert_eq!(t.store.cache_stats().spools, 1, "the download spools");

    let (store, second) = (t.store.clone(), t.root.join("S/b.cbz"));
    let next = bunko_core::mem::spawn_blocking(move || {
        // Late on purpose: the test must wait for it, not for time to pass.
        std::thread::sleep(Duration::from_millis(300));
        store.local_path(&second, None).map(|_| ())
    });
    assert_eq!(timeout(WAIT, spool_waits.recv()).await, Ok(Some(())));
    assert!(!next.is_finished(), "there is no room for it");
    assert!(!chunks.is_closed(), "the download is still held");

    // The send limit passes, on this runtime's clock. A write that went through meanwhile,
    // or a queue that became shorter on Linux, starts it again: then once more.
    let mut rounds = 0;
    while !chunks.is_closed() {
        rounds += 1;
        assert!(rounds <= 3, "the download is held past the send limit");
        tokio::time::pause();
        tokio::time::advance(limits.send).await;
        tokio::time::resume();
        let gone = async {
            while let Some(chunk) = chunks.recv().await {
                assert!(chunk, "a chunk of the download failed");
            }
        };
        // Still held: the wait started again. On Linux the queue has usually become
        // shorter by the first round: the client's system took in what fit after the wait
        // began.
        let _ = timeout(Duration::from_secs(2), gone).await;
    }
    let spooled = timeout(WAIT, next).await.expect("the next volume").unwrap();
    assert!(spooled.is_ok(), "{spooled:?}");
    drop(client);
    stop.cancel();
    server.await.unwrap().unwrap();
}
