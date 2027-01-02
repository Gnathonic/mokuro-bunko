//! GDriveBackend against cloudsim's Drive v3 (`bunko_cloudsim`), the simulator the
//! reader and the interop rig use too. Dropping the simulator fails the test if it saw
//! a request it could not accept.
#![cfg(feature = "gdrive")]

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use bunko_cloudsim::{CloudSim, DriveHandle};
use bunko_remote::backend::{
    BErr, Backend, ChangeItem, ChangePage, Cursor, HashKind, OpCtx, RNode, UploadSource,
    UploadTarget, read_to_vec,
};
use bunko_remote::gdrive::api::units;
use bunko_remote::gdrive::{GDriveBackend, GDriveConfig, StaticToken, TokenSourceDyn};
use md5::Md5;
use sha2::{Digest, Sha256};

fn hex_md5(b: &[u8]) -> String {
    hex::encode(Md5::digest(b))
}

fn hex_sha256(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

// ---------------------------------------------------------------- helpers

struct Env {
    mock: DriveHandle,
    be: GDriveBackend,
    _sim: CloudSim,
    _state: tempfile::TempDir,
    state_dir: PathBuf,
}

async fn env_with(tune: impl FnOnce(&mut GDriveConfig)) -> Env {
    let sim = bunko_cloudsim::start().await;
    let mock = sim.drive("default");
    // Every request is checked for what the driver must always send.
    mock.lock().strict_bunko = true;
    let state = tempfile::tempdir().unwrap();
    let mut cfg = GDriveConfig::new(state.path());
    cfg.api_base = sim.drive_api_base();
    tune(&mut cfg);
    let be = GDriveBackend::new(Arc::new(StaticToken::new("tok")), cfg).unwrap();
    Env {
        mock,
        be,
        _sim: sim,
        state_dir: state.path().to_path_buf(),
        _state: state,
    }
}

/// `locate_roots`' two queries: every exact-name root folder, and the top-level ones.
const ROOTS_Q: &str =
    "name='mokuro-reader' and mimeType='application/vnd.google-apps.folder' and trashed=false";
const TOP_Q: &str = "'root' in parents and name='mokuro-reader' and \
                     mimeType='application/vnd.google-apps.folder' and trashed=false";

async fn env() -> Env {
    env_with(|_| {}).await
}

struct Src {
    _dir: tempfile::TempDir,
    path: PathBuf,
    size: u64,
    sha256: [u8; 32],
}

fn src(bytes: &[u8]) -> Src {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("src.bin");
    std::fs::write(&path, bytes).unwrap();
    Src {
        _dir: dir,
        path,
        size: bytes.len() as u64,
        sha256: Sha256::digest(bytes).into(),
    }
}

impl Src {
    fn source(&self) -> UploadSource<'_> {
        UploadSource::File {
            path: &self.path,
            size: self.size,
            sha256: self.sha256,
        }
    }
}

fn op() -> OpCtx {
    OpCtx {
        op_id: "op-1".into(),
        resume: None,
    }
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1] ^ seed)
        .collect()
}

fn name(n: &RNode) -> String {
    String::from_utf8_lossy(&n.name_raw).into_owned()
}

async fn list_all(be: &GDriveBackend, roots: &[String]) -> Vec<RNode> {
    let mut out = Vec::new();
    be.list_all(roots, &mut |n| out.push(n)).await.unwrap();
    out
}

/// Parents are emitted before their children; returns pid → node.
fn check_order(nodes: &[RNode], roots: &[String]) -> HashMap<String, RNode> {
    let mut seen: HashSet<String> = roots.iter().cloned().collect();
    for n in nodes {
        let p = n.parent.clone().unwrap();
        assert!(seen.contains(&p), "{} listed before its parent", name(n));
        assert!(seen.insert(n.pid.clone()), "{} listed twice", name(n));
    }
    nodes.iter().map(|n| (n.pid.clone(), n.clone())).collect()
}

async fn drain(be: &GDriveBackend, mut c: Cursor) -> (Vec<ChangeItem>, Cursor, usize) {
    let mut all = Vec::new();
    let mut pages = 0;
    loop {
        match be.changes(&c).await.unwrap() {
            ChangePage::Page { items, next, more } => {
                pages += 1;
                all.extend(items);
                c = next;
                if !more {
                    return (all, c, pages);
                }
            }
            ChangePage::CursorLost => panic!("cursor lost"),
        }
    }
}

/// A library: two roots (one nested under an unrelated folder), a case variant and a
/// trashed copy that are not roots, and a stray file outside.
struct Lib {
    roots: Vec<String>,
    inside: Vec<String>,
    outside: Vec<String>,
}

fn library(m: &DriveHandle) -> Lib {
    let r1 = m.mkdir("root", "mokuro-reader");
    let other = m.mkdir("root", "Other");
    let r2 = m.mkdir(&other, "mokuro-reader");
    let variant = m.mkdir("root", "Mokuro-Reader");
    let trashed = m.mkdir("root", "mokuro-reader");
    m.lock().files.get_mut(&trashed).unwrap().trashed = true;
    let sa = m.mkdir(&r1, "Series A");
    let v1 = m.put(&sa, "Vol 1.cbz", b"cbz-1");
    let v1m = m.put(&sa, "Vol 1.mokuro", b"{}");
    let sb = m.mkdir(&r2, "Series B");
    let deep = m.mkdir(&sb, "Extras");
    let v2 = m.put(&deep, "Vol 2.cbz", b"cbz-2");
    let stray = m.put(&other, "stray.txt", b"x");
    let in_variant = m.put(&variant, "nope.cbz", b"n");
    let in_trash = m.put(&trashed, "gone.cbz", b"g");
    Lib {
        roots: vec![r1, r2],
        inside: vec![sa, v1, v1m, sb, deep, v2],
        outside: vec![other, variant, trashed, stray, in_variant, in_trash],
    }
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn locate_roots_finds_every_exact_visible_folder_oldest_first() {
    let e = env().await;
    let lib = library(&e.mock);
    e.mock.lock().page_size = 2;
    let roots = e.be.locate_roots("mokuro-reader").await.unwrap();
    let pids: Vec<_> = roots.iter().map(|r| r.pid.clone()).collect();
    assert_eq!(
        pids, lib.roots,
        "exact name, not trashed, any parent, oldest first"
    );
    assert!(roots.iter().all(|r| r.is_dir && !r.trashed));
    assert_eq!(roots[0].parent.as_deref(), Some("root"));
    assert!(roots[0].created_ms < roots[1].created_ms);
    // Paged: 3 live folder candidates (the mock's `name =` ignores case), 2 per page.
    assert_eq!(
        e.mock
            .count_path("GET", "/drive/v3/files", Some(("q", ROOTS_Q))),
        2
    );
    // Plus the top-level ones, asked once: their parent is My Drive's id.
    assert_eq!(
        e.mock
            .count_path("GET", "/drive/v3/files", Some(("q", TOP_Q))),
        1
    );
    let lists = e.mock.count_path("GET", "/drive/v3/files", None);
    assert_eq!(e.be.units_used(), lists as u64 * units::LIST);
    assert_eq!(e.mock.count_path("GET", "/drive/v3/files/root", None), 0);

    // A merge looks at the root by id, and compares its folder and name.
    for r in &roots {
        let s = e.be.stat(&r.pid).await.unwrap().unwrap();
        assert_eq!((&s.parent, &s.name_raw), (&r.parent, &r.name_raw));
    }

    let made = e.be.create_root("mokuro-reader").await.unwrap();
    assert_eq!(made.parent.as_deref(), Some("root"));
    assert_eq!(e.be.locate_roots("mokuro-reader").await.unwrap().len(), 3);
}

#[tokio::test]
async fn locate_roots_puts_a_top_level_root_before_an_older_nested_one() {
    let e = env().await;
    let other = e.mock.mkdir("root", "Backup");
    let nested = e.mock.mkdir(&other, "mokuro-reader");
    let top_b = e.mock.mkdir("root", "mokuro-reader");
    let top_a = e.mock.mkdir("root", "mokuro-reader");
    {
        // Two top-level roots of one age: the smaller id first.
        let mut m = e.mock.lock();
        let t = m.files[&top_b].created;
        m.files.get_mut(&top_a).unwrap().created = t;
    }
    let (first, second) = if top_a < top_b {
        (top_a.clone(), top_b.clone())
    } else {
        (top_b.clone(), top_a.clone())
    };
    for _ in 0..2 {
        let roots = e.be.locate_roots("mokuro-reader").await.unwrap();
        let pids: Vec<_> = roots.iter().map(|r| r.pid.clone()).collect();
        assert_eq!(pids, [first.clone(), second.clone(), nested.clone()]);
    }
    assert_eq!(
        e.mock
            .count_path("GET", "/drive/v3/files", Some(("q", TOP_Q))),
        1,
        "My Drive's id is learnt once per session"
    );
    // Under drive.file `files.get('root')` is a 404: never asked.
    assert_eq!(e.mock.count_path("GET", "/drive/v3/files/root", None), 0);
}

#[tokio::test]
async fn locate_roots_falls_back_to_age_order_when_my_drive_cannot_be_asked() {
    let e = env().await;
    let other = e.mock.mkdir("root", "Backup");
    let nested = e.mock.mkdir(&other, "mokuro-reader");
    let top = e.mock.mkdir("root", "mokuro-reader");
    // A refused top-level query (asked first) is no reason to stay offline: the roots
    // are still found, oldest first.
    for (status, reason) in [(404, "notFound"), (403, "appNotAuthorizedToFile")] {
        e.mock.fault(Some("GET"), "/drive/v3/files", status, reason);
        let roots = e.be.locate_roots("mokuro-reader").await.unwrap();
        let pids: Vec<_> = roots.iter().map(|r| r.pid.clone()).collect();
        assert_eq!(pids, [nested.clone(), top.clone()], "{status} {reason}");
    }
    // A passing failure is not remembered: the next locate asks again.
    let roots = e.be.locate_roots("mokuro-reader").await.unwrap();
    let pids: Vec<_> = roots.iter().map(|r| r.pid.clone()).collect();
    assert_eq!(pids, [top.clone(), nested.clone()]);
    assert_eq!(
        e.mock
            .count_path("GET", "/drive/v3/files", Some(("q", TOP_Q))),
        3
    );
}

#[tokio::test]
async fn locate_roots_with_no_top_level_root_asks_again_next_time() {
    let e = env().await;
    let other = e.mock.mkdir("root", "Backup");
    let nested = e.mock.mkdir(&other, "mokuro-reader");
    let roots = e.be.locate_roots("mokuro-reader").await.unwrap();
    assert_eq!(roots.len(), 1);
    // A top-level root made since (by a reader) is put first at the next locate.
    let top = e.mock.mkdir("root", "mokuro-reader");
    let roots = e.be.locate_roots("mokuro-reader").await.unwrap();
    let pids: Vec<_> = roots.iter().map(|r| r.pid.clone()).collect();
    assert_eq!(pids, [top, nested]);
}

#[tokio::test]
async fn locate_roots_still_fails_on_an_expired_grant_asking_for_my_drive() {
    let e = env().await;
    e.mock.mkdir("root", "mokuro-reader");
    e.mock
        .fault_n(Some("GET"), "/drive/v3/files", 401, "authError", None, 10);
    let err = e.be.locate_roots("mokuro-reader").await.unwrap_err();
    assert!(matches!(err, BErr::AuthExpired), "{err:?}");
}

#[tokio::test]
async fn list_all_keeps_descendants_only_buffering_orphans_across_pages() {
    let e = env().await;
    let lib = library(&e.mock);
    // Newest first, two per page: every child arrives before its parent.
    e.mock.lock().page_size = 2;
    let nodes = list_all(&e.be, &lib.roots).await;
    let by = check_order(&nodes, &lib.roots);
    let mut got: Vec<_> = by.keys().cloned().collect();
    got.sort();
    let mut want = lib.inside.clone();
    want.sort();
    assert_eq!(got, want);
    for o in &lib.outside {
        assert!(!by.contains_key(o));
    }
    let v1 = &by[&lib.inside[1]];
    assert_eq!(name(v1), "Vol 1.cbz");
    assert_eq!(v1.parent.as_deref(), Some(lib.inside[0].as_str()));
    assert_eq!(v1.size, 5);
    assert_eq!(v1.cver, hex_md5(b"cbz-1"));
    assert_eq!(v1.hash, Some((HashKind::Sha256, hex_sha256(b"cbz-1"))));
    assert_eq!(v1.version, "1");
    assert_eq!(
        v1.pin.as_deref(),
        Some(e.mock.head(&lib.inside[1]).as_str())
    );
    assert!(v1.base_mtime_ms > 0 && v1.created_ms == v1.base_mtime_ms);
    let sa = &by[&lib.inside[0]];
    assert!(sa.is_dir);
    assert_eq!(sa.cver, sa.version, "a folder's cver is its version");
    let mut kids = Vec::new();
    for dir in [&lib.roots[0], &lib.inside[0]] {
        e.be.list_dir(dir, &mut |n| kids.push(n)).await.unwrap();
    }
    assert!(kids.len() > 2, "{kids:?}");
    // A merge looks a listed copy up again by id before it trashes the other one.
    for n in &kids {
        let s = e.be.stat(&n.pid).await.unwrap().unwrap();
        assert_eq!(
            (&s.parent, &s.name_raw, &s.cver, s.is_dir, s.trashed),
            (&n.parent, &n.name_raw, &n.cver, n.is_dir, false)
        );
    }
    // 12 owned live files at 2 per page.
    let q = e.mock.requests();
    let pages: Vec<_> = q
        .iter()
        .filter(|r| {
            r.query.get("q").map(String::as_str) == Some("'me' in owners and trashed=false")
        })
        .collect();
    assert_eq!(pages.len(), 6);
    assert!(pages.iter().all(|r| r.query["pageSize"] == "1000"));
    assert!(pages[0].query["fields"].contains("sha256Checksum"));
}

#[tokio::test]
async fn list_all_spills_orphans_to_disk_past_the_bound() {
    let e = env_with(|c| c.max_orphans = 1).await;
    let lib = library(&e.mock);
    e.mock.lock().page_size = 3;
    let mut nodes = Vec::new();
    let mut spilled = false;
    let dir = e.state_dir.clone();
    e.be.list_all(&lib.roots, &mut |n| {
        spilled |= std::fs::read_dir(&dir).unwrap().next().is_some();
        nodes.push(n);
    })
    .await
    .unwrap();
    assert!(spilled, "the spill file existed while the listing ran");
    let by = check_order(&nodes, &lib.roots);
    let mut got: Vec<_> = by.keys().cloned().collect();
    got.sort();
    let mut want = lib.inside.clone();
    want.sort();
    assert_eq!(got, want);
    let left: Vec<_> = std::fs::read_dir(&e.state_dir).unwrap().collect();
    assert!(left.is_empty(), "spill files removed: {left:?}");
}

#[tokio::test]
async fn md5_is_the_hash_when_drive_has_no_sha256() {
    let e = env().await;
    e.mock.lock().sha256 = false;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let f = e.mock.put(&r, "a.cbz", b"abc");
    let n = e.be.stat(&f).await.unwrap().unwrap();
    assert_eq!(n.hash, Some((HashKind::Md5, hex_md5(b"abc"))));
}

#[tokio::test]
async fn changes_page_and_report_removed_and_trashed_files() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let keep = e.mock.put(&r, "keep.cbz", b"1");
    let trash = e.mock.put(&r, "trash.cbz", b"2");
    let del = e.mock.put(&r, "del.cbz", b"3");
    let c0 = e.be.start_cursor().await.unwrap();
    e.mock.lock().page_size = 2;
    let added = e.mock.put(&r, "new.cbz", b"4");
    e.mock.lock().rewrite(&keep, Bytes::from_static(b"1b"));
    e.mock.lock().files.get_mut(&trash).unwrap().trashed = true;
    e.mock.lock().log.push(trash.clone());
    e.mock.lock().delete(&del);

    let (items, c1, pages) = drain(&e.be, c0).await;
    assert_eq!(pages, 2);
    assert_eq!(items.len(), 4);
    match &items[0] {
        ChangeItem::Upsert(n) => {
            assert_eq!(n.pid, added);
            assert_eq!(n.parent.as_deref(), Some(r.as_str()));
        }
        other => panic!("{other:?}"),
    }
    match &items[1] {
        ChangeItem::Upsert(n) => {
            assert_eq!(n.pid, keep);
            assert_eq!(n.cver, hex_md5(b"1b"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(items[2], ChangeItem::Removed { pid: trash });
    assert_eq!(items[3], ChangeItem::Removed { pid: del });
    let req = e.mock.requests();
    let ch: Vec<_> = req
        .iter()
        .filter(|r| r.path == "/drive/v3/changes")
        .collect();
    assert!(ch.iter().all(|r| r.query["pageSize"] == "1000"));

    // Caught up: an empty page at the same token.
    match e.be.changes(&c1).await.unwrap() {
        ChangePage::Page { items, next, more } => {
            assert!(items.is_empty() && !more);
            assert_eq!(next, c1);
        }
        other => panic!("{other:?}"),
    }
    // Invalid tokens (400 and 404) mean a full resync.
    assert_eq!(
        e.be.changes(&Cursor("garbage".into())).await.unwrap(),
        ChangePage::CursorLost
    );
    assert_eq!(
        e.be.changes(&Cursor("t99999".into())).await.unwrap(),
        ChangePage::CursorLost
    );
    // A throttle on the feed is not a lost cursor.
    e.mock.fault(
        Some("GET"),
        "/drive/v3/changes",
        403,
        "userRateLimitExceeded",
    );
    assert!(matches!(
        e.be.changes(&c1).await,
        Err(BErr::Throttled(Some(_)))
    ));
}

#[tokio::test]
async fn ranged_reads_send_http_inclusive_ranges() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let data = pattern(1000, 7);
    let f = e.mock.put(&r, "a.cbz", &data);
    let body = read_to_vec(e.be.read(&f, None, Some((10, Some(19)))).await.unwrap())
        .await
        .unwrap();
    assert_eq!(body, &data[10..20]);
    let tail = read_to_vec(e.be.read(&f, None, Some((990, None))).await.unwrap())
        .await
        .unwrap();
    assert_eq!(tail, &data[990..]);
    let all = read_to_vec(e.be.read(&f, None, None).await.unwrap())
        .await
        .unwrap();
    assert_eq!(all, data);
    assert!(matches!(
        e.be.read(&f, None, Some((5000, None))).await,
        Err(BErr::Fatal(_))
    ));
    assert!(matches!(
        e.be.read("missing", None, None).await,
        Err(BErr::NotFound)
    ));
    let r = e.mock.requests();
    assert!(
        r.iter()
            .any(|q| q.query.get("alt").map(String::as_str) == Some("media"))
    );
}

#[tokio::test]
async fn pinned_reads_use_revisions_and_detect_a_changed_file() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let f = e.mock.put(&r, "a.cbz", b"version one");
    let pin1 = e.mock.head(&f);

    // Pinned through revisions/{rev}, with the range.
    let got = read_to_vec(
        e.be.read(&f, Some(&pin1), Some((0, Some(6))))
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(got, b"version");
    assert_eq!(e.mock.count("GET", &format!("/revisions/{pin1}"), None), 1);

    // After a rewrite, the old pin still reads the old bytes (Drive keeps revisions).
    e.mock
        .lock()
        .rewrite(&f, Bytes::from_static(b"version two!"));
    let got = read_to_vec(e.be.read(&f, Some(&pin1), None).await.unwrap())
        .await
        .unwrap();
    assert_eq!(got, b"version one");

    // The revision is gone: a stale pin fails before any download.
    e.mock.lock().keep_revisions = false;
    e.mock
        .lock()
        .rewrite(&f, Bytes::from_static(b"version three"));
    let media_path = format!("/drive/v3/files/{f}");
    let before = e
        .mock
        .count_path("GET", &media_path, Some(("alt", "media")));
    assert!(matches!(
        e.be.read(&f, Some(&pin1), None).await,
        Err(BErr::PreconditionFailed)
    ));
    let after = e
        .mock
        .count_path("GET", &media_path, Some(("alt", "media")));
    assert_eq!(before, after);

    // Revisions refused (drive.file): alt=media, then a re-stat at the end.
    e.mock.lock().revisions_forbidden = true;
    let head = e.mock.head(&f);
    let got = read_to_vec(e.be.read(&f, Some(&head), None).await.unwrap())
        .await
        .unwrap();
    assert_eq!(got, b"version three");
    let stale = e.be.read(&f, Some(&pin1), None).await.unwrap();
    let err = read_to_vec(stale).await.unwrap_err();
    let inner = err.get_ref().and_then(|e| e.downcast_ref::<BErr>());
    assert_eq!(inner, Some(&BErr::PreconditionFailed));
    // The 403 is remembered: no more revision requests.
    let revs = e.mock.count("GET", "/revisions/", None);
    let _ = read_to_vec(e.be.read(&f, Some(&head), None).await.unwrap()).await;
    assert_eq!(e.mock.count("GET", "/revisions/", None), revs);
}

#[tokio::test]
async fn small_uploads_are_multipart_with_a_preallocated_id() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let s = src(b"hello sidecar");
    let mut o = op();
    let n =
        e.be.upload(
            UploadTarget::New {
                parent: &r,
                name: "a.mokuro",
            },
            s.source(),
            &mut o,
        )
        .await
        .unwrap();
    assert!(n.pid.starts_with('g'), "the generateIds id: {}", n.pid);
    assert_eq!(n.parent.as_deref(), Some(r.as_str()));
    assert_eq!(name(&n), "a.mokuro");
    assert_eq!(n.cver, hex_md5(b"hello sidecar"));
    assert_eq!(n.hash, Some((HashKind::Sha256, hex::encode(s.sha256))));
    assert_eq!(e.mock.data(&n.pid), b"hello sidecar");
    assert_eq!(
        e.mock.count(
            "POST",
            "/upload/drive/v3/files",
            Some(("uploadType", "multipart"))
        ),
        1
    );
    assert!(o.resume.as_deref().unwrap().contains(&n.pid));

    // A retry with the same op (the response was lost) stats the id and stops there.
    let again =
        e.be.upload(
            UploadTarget::New {
                parent: &r,
                name: "a.mokuro",
            },
            s.source(),
            &mut o,
        )
        .await
        .unwrap();
    assert_eq!(again.pid, n.pid);
    assert_eq!(e.mock.count("POST", "/upload/", None), 1);
    assert_eq!(e.mock.count("GET", "generateIds", None), 1);
}

#[tokio::test]
async fn large_uploads_are_resumable_and_survive_an_interrupted_chunk() {
    let e = env_with(|c| c.chunk_size = 256 << 10).await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let data = pattern((5 << 20) + 300_000, 3);
    let s = src(&data);
    e.mock.lock().interrupt_chunk = Some(4);
    let mut o = op();
    let n =
        e.be.upload(
            UploadTarget::New {
                parent: &r,
                name: "big.cbz",
            },
            s.source(),
            &mut o,
        )
        .await
        .unwrap();
    assert_eq!(e.mock.data(&n.pid), data);
    assert_eq!(n.size, data.len() as u64);
    assert_eq!(
        e.mock.count(
            "POST",
            "/upload/drive/v3/files",
            Some(("uploadType", "resumable"))
        ),
        1
    );
    assert_eq!(
        e.mock
            .count("POST", "/upload/", Some(("uploadType", "multipart"))),
        0
    );
    let resume = o.resume.clone().unwrap();
    assert!(resume.contains("upload_id"), "session persisted: {resume}");
    // 22 chunks' worth, resumed mid-way after one status query.
    assert_eq!(e.mock.status_queries(), 1);
    assert!(e.mock.count("PUT", "/upload/", None) > 22);
}

/// The requests as they go over the wire: the question where an upload stands has no body,
/// and says so.
#[tokio::test]
async fn the_question_where_an_upload_stands_carries_a_length() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let session = format!("{base}/upload/drive/v3/files?upload_id=1");
    let (tx, mut heads) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let len = head
                .split_once("\r\ncontent-length: ")
                .and_then(|(_, r)| r.split_once("\r\n"))
                .map_or(0, |(n, _)| n.parse().unwrap());
            s.read_exact(&mut vec![0; len]).await.unwrap();
            let (status, extra, body) = if head.contains("generateids") {
                ("200 OK", String::new(), r#"{"ids":["g1"]}"#)
            } else if head.starts_with("post ") {
                ("200 OK", format!("location: {session}\r\n"), "")
            } else if head.contains("bytes */") {
                ("404 Not Found", String::new(), "")
            } else {
                ("503 Service Unavailable", String::new(), "")
            };
            tx.send(head).unwrap();
            let r = format!(
                "HTTP/1.1 {status}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(r.as_bytes()).await.unwrap();
        }
    });
    let state = tempfile::tempdir().unwrap();
    let mut cfg = GDriveConfig::new(state.path());
    cfg.api_base = base;
    let be = GDriveBackend::new(Arc::new(StaticToken::new("tok")), cfg).unwrap();
    let s = src(&pattern((5 << 20) + 1, 5));
    let mut o = op();
    let to = UploadTarget::New {
        parent: "p",
        name: "big.cbz",
    };
    let asked = async {
        loop {
            let head = heads.recv().await.unwrap();
            if head.contains("bytes */") {
                return head;
            }
        }
    };
    // The upload never ends well here: only what it asks counts.
    let head = tokio::select! {
        head = asked => head,
        r = be.upload(to, s.source(), &mut o) => panic!("ended without asking: {r:?}"),
    };
    assert!(head.starts_with("put "), "{head}");
    assert!(head.contains("\r\ncontent-length: 0\r\n"), "{head}");
}

#[tokio::test]
async fn a_failed_upload_resumes_its_session_on_the_next_call() {
    let e = env_with(|c| c.chunk_size = 256 << 10).await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let data = pattern((6 << 20) + 1, 9);
    let s = src(&data);
    let mut o = op();
    // Chunk 6 half-lands, then the session endpoint is down (the status query too):
    // the call gives up with the session kept.
    {
        let mut st = e.mock.lock();
        st.interrupt_chunk = Some(6);
        st.down_after_interrupt = true;
    }
    let res =
        e.be.upload(
            UploadTarget::New {
                parent: &r,
                name: "big.cbz",
            },
            s.source(),
            &mut o,
        )
        .await;
    assert!(matches!(res, Err(BErr::Transient(_))), "{res:?}");
    let resume = o.resume.clone().unwrap();
    assert!(resume.contains("upload_id"));
    e.mock.lock().session_down = false;
    let n =
        e.be.upload(
            UploadTarget::New {
                parent: &r,
                name: "big.cbz",
            },
            s.source(),
            &mut o,
        )
        .await
        .unwrap();
    assert_eq!(e.mock.data(&n.pid), data);
    assert_eq!(
        e.mock.count("POST", "/upload/", None),
        1,
        "one session only"
    );
}

#[tokio::test]
async fn replace_keeps_the_id_and_skips_identical_bytes() {
    let e = env_with(|c| c.chunk_size = 256 << 10).await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let f = e.mock.put(&r, "series.json", b"{\"v\":1}");
    let base = e.be.stat(&f).await.unwrap().unwrap();

    let s2 = src(b"{\"v\":2}");
    let n =
        e.be.upload(
            UploadTarget::Replace {
                pid: &f,
                if_cver: Some(&base.cver),
            },
            s2.source(),
            &mut op(),
        )
        .await
        .unwrap();
    assert_eq!(n.pid, f);
    assert_ne!(n.cver, base.cver);
    assert_eq!(e.mock.data(&f), b"{\"v\":2}");
    assert_eq!(
        e.mock.count(
            "PATCH",
            &format!("/upload/drive/v3/files/{f}"),
            Some(("uploadType", "multipart"))
        ),
        1
    );

    // Same bytes again: nothing is uploaded (no new revision), the node comes back.
    let patches = e.mock.count("PATCH", "/upload/", None);
    let same =
        e.be.upload(
            UploadTarget::Replace {
                pid: &f,
                if_cver: Some(&base.cver),
            },
            s2.source(),
            &mut op(),
        )
        .await
        .unwrap();
    assert_eq!(same.cver, n.cver);
    assert_eq!(e.mock.count("PATCH", "/upload/", None), patches);

    // And by md5 when Drive has no sha256 for the file.
    e.mock.lock().sha256 = false;
    e.be.upload(
        UploadTarget::Replace {
            pid: &f,
            if_cver: None,
        },
        s2.source(),
        &mut op(),
    )
    .await
    .unwrap();
    assert_eq!(e.mock.count("PATCH", "/upload/", None), patches);
    e.mock.lock().sha256 = true;

    // A stale base is refused.
    let s3 = src(b"{\"v\":3}");
    assert_eq!(
        e.be.upload(
            UploadTarget::Replace {
                pid: &f,
                if_cver: Some(&base.cver)
            },
            s3.source(),
            &mut op()
        )
        .await,
        Err(BErr::PreconditionFailed)
    );
    assert_eq!(e.mock.data(&f), b"{\"v\":2}");

    // Large replaces are resumable PATCH sessions on the same id.
    let big = pattern((5 << 20) + 10, 1);
    let sb = src(&big);
    let n =
        e.be.upload(
            UploadTarget::Replace {
                pid: &f,
                if_cver: Some(&same.cver),
            },
            sb.source(),
            &mut op(),
        )
        .await
        .unwrap();
    assert_eq!(n.pid, f);
    assert_eq!(e.mock.data(&f), big);
    assert_eq!(
        e.mock.count(
            "PATCH",
            &format!("/upload/drive/v3/files/{f}"),
            Some(("uploadType", "resumable"))
        ),
        1
    );

    // Replacing a folder or a missing file is NotFound.
    assert_eq!(
        e.be.upload(
            UploadTarget::Replace {
                pid: &r,
                if_cver: None
            },
            s3.source(),
            &mut op()
        )
        .await,
        Err(BErr::NotFound)
    );
    assert_eq!(
        e.be.upload(
            UploadTarget::Replace {
                pid: "nope",
                if_cver: None
            },
            s3.source(),
            &mut op()
        )
        .await,
        Err(BErr::NotFound)
    );
}

/// The Status fast path (queue file v2 §6.6): an overwrite is one media PATCH by id,
/// with no `files.get` preflight and no same-content check.
#[tokio::test]
async fn overwrite_is_one_media_patch_by_id() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let dir = e.mock.mkdir(&r, "Example Saga");
    let f = e
        .mock
        .put(&dir, ".mokuro-series-queue.json", b"{\"v\":2,\"rev\":1}");
    let before = e.mock.requests().len();
    let units = e.be.units_used();
    let s2 = src(b"{\"v\":2,\"rev\":2}");
    let n =
        e.be.overwrite(&f, None, s2.source(), &mut op())
            .await
            .unwrap();
    let reqs = e.mock.requests()[before..].to_vec();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(reqs[0].method, "PATCH");
    assert_eq!(reqs[0].path, format!("/upload/drive/v3/files/{f}"));
    assert_eq!(
        reqs[0].query.get("uploadType").map(String::as_str),
        Some("multipart")
    );
    assert_eq!(e.be.units_used() - units, units::UPDATE);
    assert_eq!(e.mock.data(&f), b"{\"v\":2,\"rev\":2}");
    assert_eq!(
        (n.pid.as_str(), n.parent.as_deref(), n.trashed),
        (f.as_str(), Some(dir.as_str()), false)
    );
    assert_eq!(
        n.hash,
        Some((HashKind::Sha256, hex_sha256(b"{\"v\":2,\"rev\":2}")))
    );

    // Drive writes a file in the trash all the same: the answer says where it is.
    e.mock.lock().files.get_mut(&f).unwrap().trashed = true;
    let s3 = src(b"{\"v\":2,\"rev\":3}");
    let n =
        e.be.overwrite(&f, None, s3.source(), &mut op())
            .await
            .unwrap();
    assert!(n.trashed);

    // A file that is gone is NotFound.
    e.mock.lock().delete(&f);
    assert_eq!(
        e.be.overwrite(&f, None, s3.source(), &mut op()).await,
        Err(BErr::NotFound)
    );

    // A version to check still takes the preflight.
    let g = e.mock.put(&dir, "series.json", b"{}");
    let cur = e.be.stat(&g).await.unwrap().unwrap();
    let before = e.mock.requests().len();
    e.be.overwrite(&g, Some(&cur.cver), s3.source(), &mut op())
        .await
        .unwrap();
    let reqs = e.mock.requests()[before..].to_vec();
    assert_eq!(
        reqs.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(),
        ["GET", "PATCH"]
    );
}

#[tokio::test]
async fn metadata_writes_and_queries() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let a = e.be.mkdir(&r, "A", &op()).await.unwrap();
    let b = e.be.mkdir(&r, "B", &op()).await.unwrap();
    assert!(a.is_dir);
    let f = e.mock.put(&a.pid, "v.cbz", b"zz");
    let cur = e.be.stat(&f).await.unwrap().unwrap();

    // Move + rename keeps the id.
    let moved =
        e.be.update(&f, Some(&b.pid), Some("w.cbz"), Some(&cur.cver))
            .await
            .unwrap();
    assert_eq!(moved.pid, f);
    assert_eq!(moved.parent.as_deref(), Some(b.pid.as_str()));
    assert_eq!(name(&moved), "w.cbz");
    let req = e.mock.requests();
    let patch = req.iter().rfind(|q| q.method == "PATCH").unwrap();
    assert_eq!(patch.query["addParents"], b.pid);
    assert_eq!(patch.query["removeParents"], a.pid);
    // Case-only rename, no preflight.
    let gets = e.mock.count("GET", &format!("/drive/v3/files/{f}"), None);
    let renamed = e.be.update(&f, None, Some("W.cbz"), None).await.unwrap();
    assert_eq!(name(&renamed), "W.cbz");
    assert_eq!(
        e.mock.count("GET", &format!("/drive/v3/files/{f}"), None),
        gets
    );
    assert_eq!(
        e.be.update(&f, None, Some("x"), Some("stale")).await,
        Err(BErr::PreconditionFailed)
    );

    // find_named matches exactly (Drive's `name =` ignores case) and reports the clock.
    let (found, at) = e.be.find_named(&b.pid, "W.cbz").await.unwrap();
    assert_eq!(found.len(), 1);
    let (none, _) = e.be.find_named(&b.pid, "w.cbz").await.unwrap();
    assert!(none.is_empty());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!((at.0 - now).abs() < 5_000, "Date header: {at:?}");

    let copy = e.be.copy(&f, &a.pid, "copy.cbz").await.unwrap();
    assert_ne!(copy.pid, f);
    assert_eq!(e.mock.data(&copy.pid), b"zz");

    let mut kids = Vec::new();
    e.be.list_dir(&b.pid, &mut |n| kids.push(n)).await.unwrap();
    assert_eq!(kids.len(), 1);
    assert_eq!(
        e.be.trash(&f, Some("stale")).await,
        Err(BErr::PreconditionFailed)
    );
    e.be.trash(&f, None).await.unwrap();
    assert!(e.be.stat(&f).await.unwrap().unwrap().trashed);
    let mut kids = Vec::new();
    e.be.list_dir(&b.pid, &mut |n| kids.push(n)).await.unwrap();
    assert!(kids.is_empty());

    e.be.delete_permanent(&copy.pid).await.unwrap();
    assert_eq!(e.be.stat(&copy.pid).await.unwrap(), None);
    assert_eq!(e.be.delete_permanent(&copy.pid).await, Err(BErr::NotFound));

    let q = e.be.quota().await.unwrap().unwrap();
    assert_eq!(q.total, 1 << 30);
    assert_eq!(q.available, (1 << 30) - 2);
    let acct = e.be.account().await.unwrap();
    assert_eq!(acct.id, "perm-1");
    assert_eq!(acct.label, "me@example.com");
    assert_eq!(
        e.be.wait_change(&Cursor("t0".into()), Duration::from_millis(1))
            .await,
        Err(BErr::Unsupported)
    );
    assert!(!e.mock.requests().iter().any(|q| q.path.contains("revoke")));
}

/// Hands out `tok-0`, `tok-1`, … advancing on `invalidate`.
struct Rotating {
    n: AtomicUsize,
    invalidated: AtomicUsize,
}

impl TokenSourceDyn for Rotating {
    fn access_token(&self) -> Pin<Box<dyn Future<Output = Result<String, BErr>> + Send + '_>> {
        Box::pin(async move { Ok(format!("tok-{}", self.n.load(Ordering::SeqCst))) })
    }
    fn invalidate(&self) {
        self.n.fetch_add(1, Ordering::SeqCst);
        self.invalidated.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn a_401_refreshes_the_token_once() {
    let sim = bunko_cloudsim::start().await;
    let mock = sim.drive("default");
    mock.lock().strict_bunko = true;
    let r = mock.mkdir("root", "mokuro-reader");
    mock.lock().valid_token = "tok-1".into();
    let tokens = Arc::new(Rotating {
        n: AtomicUsize::new(0),
        invalidated: AtomicUsize::new(0),
    });
    let state = tempfile::tempdir().unwrap();
    let mut cfg = GDriveConfig::new(state.path());
    cfg.api_base = sim.drive_api_base();
    let be = GDriveBackend::new(tokens.clone(), cfg).unwrap();
    assert!(be.stat(&r).await.unwrap().is_some());
    assert_eq!(tokens.invalidated.load(Ordering::SeqCst), 1);
    assert!(be.stat(&r).await.unwrap().is_some());
    assert_eq!(tokens.invalidated.load(Ordering::SeqCst), 1);
    // Units count every request sent, the refused one included.
    assert_eq!(be.units_used(), 3 * units::GET);

    // The fresh token is refused too: authorization has expired.
    mock.lock().valid_token = "something-else".into();
    assert_eq!(be.stat(&r).await, Err(BErr::AuthExpired));
    assert_eq!(tokens.invalidated.load(Ordering::SeqCst), 2);
}

/// `RefreshingToken` as the drivers' token seam (the server wraps it the same way).
#[cfg(feature = "oauth")]
struct Refreshing(bunko_remote::auth::RefreshingToken);

#[cfg(feature = "oauth")]
impl TokenSourceDyn for Refreshing {
    fn access_token(&self) -> Pin<Box<dyn Future<Output = Result<String, BErr>> + Send + '_>> {
        use bunko_remote::auth::TokenSource;
        Box::pin(self.0.access_token())
    }
    fn invalidate(&self) {
        use bunko_remote::auth::TokenSource;
        self.0.invalidate()
    }
}

/// The real refresh path against cloudsim's token endpoint: the stored access token
/// has expired on the server, the 401 refreshes it once, and the call succeeds.
#[cfg(feature = "oauth")]
#[tokio::test]
async fn an_expired_token_is_refreshed_through_the_token_endpoint() {
    use bunko_cloudsim::Provider;
    use bunko_remote::auth::{CredentialStore, OAuthClient, RefreshingToken, StoredCredential};

    let sim = bunko_cloudsim::start().await;
    let t = sim.token(Provider::Google, "alice");
    sim.drive("alice").lock().strict_bunko = true;
    let r = sim.drive("alice").mkdir("root", "mokuro-reader");
    let dir = tempfile::tempdir().unwrap();
    let creds = Arc::new(CredentialStore::open_with_key(&dir.path().join("cloud"), None).unwrap());
    let later = time::OffsetDateTime::now_utc() + Duration::from_secs(3600);
    creds
        .put(
            "g",
            StoredCredential {
                provider: "gdrive".into(),
                refresh_token: Some(t.refresh_token.clone()),
                access_token: Some(t.access_token.clone()),
                expires_at: Some(later),
                client_id: Some("cid".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let mut client = OAuthClient::google("cid", "csecret");
    client.token_url = sim.token_url(Provider::Google);
    let tokens = Arc::new(Refreshing(RefreshingToken::new(client, "g", creds.clone())));
    let state = tempfile::tempdir().unwrap();
    let mut cfg = GDriveConfig::new(state.path());
    cfg.api_base = sim.drive_api_base();
    let be = GDriveBackend::new(tokens, cfg).unwrap();

    assert!(be.stat(&r).await.unwrap().is_some());
    assert_eq!(sim.refreshes(), 0, "a live token needs no refresh");
    sim.expire(&t.access_token);
    assert!(be.stat(&r).await.unwrap().is_some());
    assert_eq!(sim.refreshes(), 1);
    let stored = creds.get("g").unwrap().unwrap();
    assert_ne!(
        stored.access_token.as_deref(),
        Some(t.access_token.as_str())
    );
    assert_eq!(
        stored.refresh_token.as_deref(),
        Some(t.refresh_token.as_str())
    );
    assert!(be.stat(&r).await.unwrap().is_some());
    assert_eq!(sim.refreshes(), 1, "the new token is cached");

    // Revoked: the refresh answers invalid_grant and the store needs re-auth.
    sim.revoke(&t.refresh_token);
    assert!(matches!(
        be.stat(&r).await,
        Err(BErr::AuthRevoked | BErr::AuthExpired)
    ));
}

#[tokio::test]
async fn errors_map_to_backend_errors() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let f = e.mock.put(&r, "a.cbz", b"abc");
    let path = format!("/drive/v3/files/{f}");

    e.mock
        .fault_n(None, &path, 403, "rateLimitExceeded", Some(7), 1);
    assert_eq!(
        e.be.stat(&f).await,
        Err(BErr::Throttled(Some(Duration::from_secs(7))))
    );
    e.mock.fault(None, &path, 403, "userRateLimitExceeded");
    match e.be.stat(&f).await {
        Err(BErr::Throttled(Some(d))) => {
            assert!(d >= Duration::from_secs(1) && d < Duration::from_secs(70))
        }
        other => panic!("{other:?}"),
    }
    e.mock.fault(None, &path, 429, "rateLimitExceeded");
    assert!(matches!(e.be.stat(&f).await, Err(BErr::Throttled(Some(_)))));
    e.mock.fault(None, &path, 403, "dailyLimitExceeded");
    assert_eq!(
        e.be.stat(&f).await,
        Err(BErr::DailyLimit(Some(Duration::from_secs(3600))))
    );
    e.mock.fault(None, "/upload/", 403, "storageQuotaExceeded");
    let s = src(b"new bytes");
    assert_eq!(
        e.be.upload(
            UploadTarget::Replace {
                pid: &f,
                if_cver: None
            },
            s.source(),
            &mut op()
        )
        .await,
        Err(BErr::StorageFull)
    );
    e.mock.fault(None, &path, 403, "insufficientPermissions");
    assert_eq!(e.be.stat(&f).await, Err(BErr::AuthRevoked));
    e.mock.fault(None, &path, 403, "appNotAuthorized");
    assert_eq!(e.be.stat(&f).await, Err(BErr::AuthRevoked));
    e.mock.fault(None, &path, 403, "appNotAuthorizedToFile");
    assert_eq!(e.be.stat(&f).await, Ok(None));
    e.mock.fault(None, &path, 412, "conditionNotMet");
    assert_eq!(e.be.trash(&f, None).await, Err(BErr::PreconditionFailed));
    e.mock.fault(None, &path, 500, "backendError");
    assert!(matches!(e.be.stat(&f).await, Err(BErr::Transient(_))));
    e.mock.fault(None, &path, 503, "backendError");
    assert!(matches!(
        e.be.read(&f, None, None).await,
        Err(BErr::Transient(_))
    ));
    e.mock.fault(Some("PATCH"), &path, 404, "notFound");
    assert_eq!(e.be.trash(&f, None).await, Err(BErr::NotFound));
    assert_eq!(e.be.stat("missing").await, Ok(None));
    assert_eq!(
        e.be.update("missing", None, Some("x"), None).await,
        Err(BErr::NotFound)
    );
    // Everything still works afterwards.
    assert!(e.be.stat(&f).await.unwrap().is_some());
}

#[tokio::test]
async fn unit_costs_follow_the_limits_page() {
    let e = env().await;
    let r = e.mock.mkdir("root", "mokuro-reader");
    let f = e.mock.put(&r, "a.cbz", b"abc");
    let u0 = e.be.units_used();
    e.be.stat(&f).await.unwrap();
    assert_eq!(e.be.units_used() - u0, units::GET);
    let u0 = e.be.units_used();
    let mut v = Vec::new();
    e.be.list_dir(&r, &mut |n| v.push(n)).await.unwrap();
    assert_eq!(e.be.units_used() - u0, units::LIST);
    let u0 = e.be.units_used();
    read_to_vec(e.be.read(&f, None, None).await.unwrap())
        .await
        .unwrap();
    assert_eq!(e.be.units_used() - u0, units::DOWNLOAD);
    let u0 = e.be.units_used();
    e.be.update(&f, None, Some("b.cbz"), None).await.unwrap();
    assert_eq!(e.be.units_used() - u0, units::UPDATE);
    let u0 = e.be.units_used();
    e.be.mkdir(&r, "d", &op()).await.unwrap();
    assert_eq!(e.be.units_used() - u0, units::CREATE);
    let u0 = e.be.units_used();
    let c = e.be.start_cursor().await.unwrap();
    e.be.changes(&c).await.unwrap();
    assert_eq!(e.be.units_used() - u0, units::GET + units::CHANGES);
}

/// The Status fast path end to end (queue file v2 §6.6, §12.1): a store on the Drive
/// driver writes a series' queue file it already holds with one call in the
/// governor's api log, which is one media PATCH by id on the wire.
#[test]
fn a_status_write_through_the_store_is_one_call_and_one_patch() {
    use bunko_remote::{RemoteStore, RemoteStoreConfig};
    use bunko_store::{Durability, LibraryStore, Mode, Origin, WriteIntent, fs};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let sim = rt.block_on(bunko_cloudsim::start());
    let mock = sim.drive("default");
    mock.lock().strict_bunko = true;
    let r = mock.mkdir("root", "mokuro-reader");
    let dir = mock.mkdir(&r, "Example Saga");
    mock.put(&dir, "Example Saga 01.cbz", b"zip");
    let tmp = tempfile::tempdir().unwrap();
    let mut dcfg = GDriveConfig::new(tmp.path().join("drive"));
    dcfg.api_base = sim.drive_api_base();
    let be = Arc::new(GDriveBackend::new(Arc::new(StaticToken::new("tok")), dcfg).unwrap());
    let root = tmp.path().join("cloud/s/library");
    let mut cfg = RemoteStoreConfig::new(&root, tmp.path().join("cloud/s"), "mokuro-reader");
    cfg.disk = bunko_remote::disk::DiskProbe::roomy();
    cfg.poll_active = Duration::from_secs(3600);
    cfg.poll_idle = Duration::from_secs(3600);
    cfg.lease = false;
    cfg.retry_base = Duration::from_millis(20);
    cfg.mount_id = 3;
    let store = RemoteStore::open_shared(cfg, be).unwrap();
    store.set_lease_gate(Arc::new(|| true));
    let _mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);
    assert!(store.wait_steady(Duration::from_secs(30)));

    let dest = root.join("Example Saga").join(".mokuro-series-queue.json");
    let write = |n: u32| {
        let src = tmp.path().join(format!("q{n}.json"));
        std::fs::write(&src, format!("{{\"v\":2,\"rev\":{n}}}")).unwrap();
        fs::publish(
            &src,
            &dest,
            &WriteIntent::new(
                Mode::Replace { base: None },
                Origin::Status,
                Durability::Deferred,
            ),
        )
        .unwrap();
        assert!(store.wait_outbox_idle(Duration::from_secs(30)));
    };
    write(1);
    let id = mock
        .lock()
        .child(&dir, ".mokuro-series-queue.json")
        .expect("the file is created");
    let calls = store.api_stats().total_hour();
    let before = mock.requests().len();
    write(2);
    let after = store.api_stats().total_hour();
    assert_eq!(after.calls - calls.calls, 1, "one call in the api log");
    assert_eq!(after.units - calls.units, units::UPDATE);
    let reqs = mock.requests()[before..].to_vec();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(
        (reqs[0].method.as_str(), reqs[0].path.as_str()),
        ("PATCH", format!("/upload/drive/v3/files/{id}").as_str())
    );
    assert_eq!(mock.data(&id), b"{\"v\":2,\"rev\":2}");

    // Deleted behind the store's back: the PATCH's 404 falls back to a create.
    mock.lock().delete(&id);
    write(3);
    let id2 = mock
        .lock()
        .child(&dir, ".mokuro-series-queue.json")
        .expect("created again");
    assert_ne!(id2, id);
    assert_eq!(mock.data(&id2), b"{\"v\":2,\"rev\":3}");
    drop(_mount);
    drop(store);
    drop(sim);
    rt.shutdown_timeout(Duration::from_secs(5));
}
