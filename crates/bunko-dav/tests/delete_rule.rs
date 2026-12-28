//! A delete that could not reach the storage answers with an error: at every step of a
//! DELETE, a COPY or a series' removal.
#![allow(clippy::disallowed_methods)] // the test plays the disk with std::fs
mod common;
#[path = "common/disk.rs"]
mod disk;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use common::*;
use disk::SharedRule;

/// A library disk that can go away. `Z` holds the volumes V and W, each with its text
/// and cover; "other" has a correction of both, and the server a record of both.
struct Own {
    env: Env,
    lib: PathBuf,
    away: PathBuf,
    rule: SharedRule,
    _elsewhere: tempfile::TempDir,
    _mounts: [bunko_store::MountGuard; 2],
}

const V: &str = "/mokuro-reader/Z/V.cbz";
const W: &str = "/mokuro-reader/Z/W.cbz";
const Z: &str = "/mokuro-reader/Z/";
const NONE: &str = "/mokuro-reader/None/";
const ALL: [&str; 6] = ["V.cbz", "V.mokuro", "V.webp", "W.cbz", "W.mokuro", "W.webp"];
const W_ONLY: [&str; 3] = ["W.cbz", "W.mokuro", "W.webp"];
/// V without its text and cover.
const BARE_V: [&str; 4] = ["V.cbz", "W.cbz", "W.mokuro", "W.webp"];

/// A disk goes: moved aside, with or without the folder it was mounted on (empty at first,
/// and the same one each time).
fn go(lib: &Path, away: &Path, folder_left: bool) {
    if !away.exists() {
        std::fs::rename(lib, away).unwrap();
        let below = away.with_extension("below");
        if below.exists() {
            std::fs::rename(below, lib).unwrap();
        } else if folder_left {
            std::fs::create_dir(lib).unwrap();
        }
    }
}

/// It is mounted again, over that folder.
fn come_back(lib: &Path, away: &Path) {
    if away.exists() {
        if lib.exists() {
            std::fs::rename(lib, away.with_extension("below")).unwrap();
        }
        std::fs::rename(away, lib).unwrap();
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect(),
        Err(_) => vec![],
    };
    v.sort();
    v
}

fn error(kind: io::ErrorKind) -> io::Result<()> {
    Err(kind.into())
}

impl Own {
    fn new() -> Own {
        Own::in_a(false)
    }

    /// `remote`: in a storage elsewhere, whose listings are Bunko's index of it.
    fn in_a(remote: bool) -> Own {
        let env = Env::new();
        let lib = std::fs::canonicalize(env.base.join("library")).unwrap();
        let away = std::fs::canonicalize(&env.base).unwrap().join("away");
        std::fs::create_dir_all(lib.join("Z")).unwrap();
        for v in ["V", "W"] {
            std::fs::write(lib.join(format!("Z/{v}.cbz")), cbz_bytes(1)).unwrap();
            std::fs::write(lib.join(format!("Z/{v}.mokuro")), b"{}").unwrap();
            std::fs::write(lib.join(format!("Z/{v}.webp")), b"x").unwrap();
        }
        env.hooks.know(&["Z/V.cbz", "Z/W.cbz"]);
        let elsewhere = tempfile::tempdir().unwrap();
        let (rule, mounts) = disk::mount(&lib, elsewhere.path(), remote);
        let own = Own {
            env,
            lib,
            away,
            rule,
            _elsewhere: elsewhere,
            _mounts: mounts,
        };
        own.correct("V");
        own.correct("W");
        own
    }

    fn correction(&self, volume: &str) -> PathBuf {
        self.env
            .base
            .join(format!("users/other/edits/Z/{volume}.edit.mokuro"))
    }

    fn correct(&self, volume: &str) {
        let p = self.correction(volume);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, br#"{"pages": []}"#).unwrap();
    }

    fn when(&self, f: impl FnMut(&str, &Path) -> io::Result<()> + Send + 'static) {
        *self.rule.lock() = Some(Box::new(f));
    }

    /// The disk goes as `op` comes to `name`.
    fn goes_at(&self, op: &'static str, name: &'static str, folder_left: bool) {
        let (lib, away) = (self.lib.clone(), self.away.clone());
        self.when(move |o, p| {
            if o == op && p.ends_with(name) {
                go(&lib, &away, folder_left);
            }
            Ok(())
        });
    }

    /// `op` on `name` fails with `kind`.
    fn fails_at(&self, op: &'static str, name: &'static str, kind: io::ErrorKind) {
        self.when(move |o, p| {
            if o == op && p.ends_with(name) {
                return error(kind);
            }
            Ok(())
        });
    }

    fn goes(&self, folder_left: bool) {
        go(&self.lib, &self.away, folder_left);
    }

    /// The disk is back, and nothing fails any more.
    fn back(&self) {
        *self.rule.lock() = None;
        come_back(&self.lib, &self.away);
    }

    /// The series Z as a disk of its own: its folder, and where that is while it is away.
    fn series_disk(&self) -> (PathBuf, PathBuf) {
        (
            self.lib.join("Z"),
            self.away.with_file_name("disk-of-the-series"),
        )
    }

    /// What the disk holds of the series, wherever it is.
    fn on_disk(&self) -> Vec<String> {
        let lib = if self.away.exists() {
            &self.away
        } else {
            &self.lib
        };
        names(&lib.join("Z"))
    }

    fn take_out(&self, files: &[&str]) {
        for name in files {
            std::fs::remove_file(self.lib.join("Z").join(name)).unwrap();
        }
    }

    async fn delete(&self, path: &str) -> Resp {
        self.env.req(Some("admin"), "DELETE", path, &[], b"").await
    }

    /// What Mokuro Reader asks before it deletes a series or uploads into one.
    async fn find(&self, path: &str) -> Resp {
        self.look(path, "0").await
    }

    async fn look(&self, path: &str, depth: &str) -> Resp {
        let depth = [("depth", depth)];
        self.env
            .req(Some("admin"), "PROPFIND", path, &depth, b"")
            .await
    }

    async fn send(&self, method: &'static str, path: &str, body: &[u8]) -> u16 {
        self.env
            .req(Some("admin"), method, path, &[], body)
            .await
            .code()
    }

    fn forgot(&self) -> Vec<String> {
        self.env
            .hooks
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("forget_") || c.starts_with("series_folder_removed"))
            .collect()
    }

    fn deletes(&self) -> Vec<bunko_dav::AuditEvent> {
        let mut all = self.env.hooks.audits();
        all.retain(|a| a.action == "delete");
        all
    }

    /// Nothing of the volumes, nor of the series, is forgotten.
    #[track_caller]
    fn remembers(&self, what: &str) {
        assert_eq!(self.forgot(), Vec::<String>::new(), "{what}");
        assert!(
            self.correction("V").exists() && self.correction("W").exists(),
            "{what}: a correction went"
        );
        assert_eq!(self.deletes(), vec![], "{what}");
    }

    /// Of all, V alone is forgotten, and once.
    #[track_caller]
    fn forgot_v(&self, what: &str) {
        for hook in [
            "forget_volume_upload Z/V.cbz",
            "forget_volume_uuid Z/V.cbz",
            "forget_ocr_sidecars_of_volume Z/V.cbz",
        ] {
            let times = self.forgot().iter().filter(|c| *c == hook).count();
            assert_eq!(times, 1, "{what}: {hook}");
        }
        assert_eq!(self.forgot().len(), 3, "{what}: {:?}", self.forgot());
        assert!(!self.correction("V").exists(), "{what}");
        assert!(self.correction("W").exists(), "{what}");
    }

    #[track_caller]
    fn forgot_series(&self, what: &str) {
        for hook in [
            "forget_volume_uploads_under_prefix Z",
            "forget_ocr_sidecars_under_prefix Z",
            "forget_volume_uuids_under_prefix Z",
            "series_folder_removed Z",
        ] {
            assert!(self.env.hooks.has(hook), "{what}: {hook}");
        }
        assert!(
            !self.correction("V").exists() && !self.correction("W").exists(),
            "{what}"
        );
    }
}

/// What a disk leaves where it was: nothing, or the empty folder it was mounted on.
const LEFT: [bool; 2] = [false, true];

/// A 503 that Mokuro Reader shows at once instead of asking again by itself.
#[track_caller]
fn unavailable(r: &Resp, what: &str) {
    assert_eq!(r.code(), 503, "{what}: {}", r.text());
    assert_eq!(r.header("retry-after"), Some("60"), "{what}");
}

/// A 403, after which Mokuro Reader deletes the volumes one by one.
#[track_caller]
fn refused(r: &Resp, missing: &str, what: &str) {
    assert_eq!(r.code(), 403, "{what}: {}", r.text());
    let text = format!(
        "The storage does not show {missing} of this series. Nothing was deleted: delete its \
         volumes one by one."
    );
    assert!(r.text().contains(&text), "{what}: {}", r.text());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_without_the_storage_is_an_error() {
    for folder in LEFT {
        let what = format!("empty folder left: {folder}");
        let own = Own::new();
        own.goes(folder);
        for path in [V, "/mokuro-reader/Z/V.mokuro", Z] {
            unavailable(&own.delete(path).await, &format!("{what}, {path}"));
        }
        assert_eq!(own.find(Z).await.code(), 207, "{what}");
        own.remembers(&what);
        own.back();
        assert_eq!(own.on_disk(), ALL, "{what}");
        assert_eq!(own.delete(V).await.code(), 204, "{what}");
        assert_eq!(own.on_disk(), W_ONLY, "{what}");
        own.forgot_v(&what);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_that_loses_the_storage_at_the_archive_is_an_error() {
    for folder in LEFT {
        let what = format!("empty folder left: {folder}");
        let own = Own::new();
        own.goes_at("remove", "V.cbz", folder);
        unavailable(&own.delete(V).await, &what);
        own.remembers(&what);
        assert_eq!(own.on_disk(), BARE_V, "{what}");
        own.back();
        assert_eq!(own.delete(V).await.code(), 204, "{what}");
        assert_eq!(own.on_disk(), W_ONLY, "{what}");
        own.forgot_v(&what);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_that_broke_off_is_finished_by_the_next_try() {
    for (op, name) in [
        ("remove", "V.mokuro"),
        ("remove", "V.webp"),
        ("removed", "V.webp"),
    ] {
        for folder in LEFT {
            let what = format!("{op} {name}, empty folder left: {folder}");
            let own = Own::new();
            own.goes_at(op, name, folder);
            unavailable(&own.delete(V).await, &what);
            unavailable(&own.delete(V).await, &format!("{what}, still away"));
            own.remembers(&what);
            own.back();
            assert_eq!(own.delete(V).await.code(), 204, "{what}");
            assert_eq!(own.on_disk(), W_ONLY, "{what}");
            own.forgot_v(&what);
            assert_eq!(own.delete(V).await.code(), 404, "{what}, a third time");
            own.forgot_v(&what);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_or_cover_that_stays_is_an_error_and_the_next_try_takes_it() {
    let no_text = ["V.cbz", "V.webp", "W.cbz", "W.mokuro", "W.webp"];
    for (name, kind, code, left) in [
        ("V.mokuro", io::ErrorKind::PermissionDenied, 403, &ALL[..]),
        ("V.webp", io::ErrorKind::Other, 500, &no_text[..]),
    ] {
        let own = Own::new();
        own.fails_at("remove", name, kind);
        for _ in 0..2 {
            assert_eq!(own.delete(V).await.code(), code, "{name}");
            own.remembers(name);
            // The volume is still one.
            assert_eq!(own.on_disk(), left, "{name}");
            assert!(!own.env.hooks.has("archives_removed V.cbz"), "{name}");
        }
        assert!(own.env.hooks.has("library_changed"), "{name}");
        own.back();
        assert_eq!(own.delete(V).await.code(), 204, "{name}");
        assert_eq!(own.on_disk(), W_ONLY, "{name}");
        own.forgot_v(name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_that_stays_keeps_its_records() {
    let own = Own::new();
    own.fails_at("remove", "V.cbz", io::ErrorKind::PermissionDenied);
    assert_eq!(own.delete(V).await.code(), 403);
    own.remembers("archive");
    assert_eq!(own.on_disk(), BARE_V);
    assert!(!own.env.hooks.has("archives_removed V.cbz"));
    // A listing that Bunko keeps shows what went.
    assert!(own.env.hooks.has("library_changed"));
    own.back();
    assert_eq!(own.delete(V).await.code(), 204);
    own.forgot_v("the next try");
}

/// The corrections beside the archive go last: nobody can make them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_goes_as_text_and_cover_then_archive_then_corrections() {
    let own = Own::new();
    for name in [
        "V.curated.mokuro",
        "V.edit.mokuro",
        "V.hayai.mokuro",
        "V.nocover",
    ] {
        std::fs::write(own.lib.join("Z").join(name), b"{}").unwrap();
    }
    let order = Arc::new(parking_lot::Mutex::new(vec![]));
    let seen = order.clone();
    own.when(move |o, p| {
        if o == "remove" {
            seen.lock()
                .push(p.file_name().unwrap().to_str().unwrap().to_string());
        }
        Ok(())
    });
    assert_eq!(own.delete(V).await.code(), 204);
    let order = order.lock().clone();
    assert_eq!(order.len(), 7, "{order:?}");
    assert_eq!(
        order[4..],
        ["V.cbz", "V.curated.mokuro", "V.edit.mokuro"],
        "{order:?}"
    );
    assert_eq!(own.on_disk(), W_ONLY);
}

/// Whichever listing of the folder fails: the answer says what happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_that_cannot_be_listed_is_never_a_delete() {
    for path in [V, Z] {
        let mut failed = 0;
        for nth in 0.. {
            assert!(nth < 40, "{path}: the folder is listed without end");
            let what = format!("{path}, listing {nth}");
            let own = Own::new();
            let (seen, hit) = (AtomicUsize::new(0), Arc::new(AtomicBool::new(false)));
            let hit2 = hit.clone();
            own.when(move |o, p| {
                if o == "list" && p.ends_with("Z") && seen.fetch_add(1, Ordering::SeqCst) == nth {
                    hit2.store(true, Ordering::SeqCst);
                    return error(io::ErrorKind::Other);
                }
                Ok(())
            });
            let code = own.delete(path).await.code();
            if !hit.load(Ordering::SeqCst) {
                assert!(failed > 0, "{path}: no listing ever failed a delete");
                break;
            }
            if code != 204 {
                failed += 1;
                assert!(matches!(code, 500 | 503), "{what}: {code}");
                if path == V {
                    own.remembers(&what);
                }
                assert!(!own.env.hooks.has("series_folder_removed Z"), "{what}");
                own.back();
                assert_eq!(own.delete(path).await.code(), 204, "{what}, again");
            }
            if path == V {
                assert_eq!(own.on_disk(), W_ONLY, "{what}");
                own.forgot_v(&what);
            } else {
                assert!(!own.lib.join("Z").exists(), "{what}");
                own.forgot_series(&what);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_that_breaks_off_forgets_only_what_is_gone() {
    let own = Own::new();
    own.fails_at("remove", "W.cbz", io::ErrorKind::PermissionDenied);
    assert_eq!(own.delete(Z).await.code(), 403);
    assert_eq!(own.on_disk(), ["W.cbz"]);
    own.forgot_v("V went");
    assert!(own.env.hooks.has("archives_removed V.cbz"));
    assert!(!own.env.hooks.has("archives_removed W.cbz"));
    let deletes = own.deletes();
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(deletes[0].target_path, "/mokuro-reader/Z");
    let details = serde_json::json!({ "complete": false, "volumes": 1 });
    assert_eq!(deletes[0].details, Some(details));
    own.back();
    assert_eq!(own.delete(Z).await.code(), 204);
    assert!(!own.lib.join("Z").exists());
    own.forgot_series("the next try");
    assert_eq!(own.deletes().len(), 2);
    assert_eq!(own.deletes()[1].details, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_delete_that_loses_the_storage_is_an_error() {
    // Where it goes, and which volumes are gone by then.
    for (op, name, gone) in [
        ("remove", "V.mokuro", ""),
        ("remove", "V.cbz", ""),
        ("remove", "W.mokuro", "V"),
        ("remove", "W.cbz", "V"),
        ("tree", "Z", "VW"),
    ] {
        for folder in LEFT {
            let what = format!("{op} {name}, empty folder left: {folder}");
            let own = Own::new();
            own.goes_at(op, name, folder);
            unavailable(&own.delete(Z).await, &what);
            for v in ["V", "W"] {
                let forgot = own
                    .forgot()
                    .contains(&format!("forget_volume_uuid Z/{v}.cbz"));
                assert_eq!(forgot, gone.contains(v), "{what}: {v}");
                assert_eq!(!own.correction(v).exists(), gone.contains(v), "{what}: {v}");
            }
            assert!(!own.env.hooks.has("series_folder_removed Z"), "{what}");
            if gone != "VW" {
                unavailable(&own.delete(Z).await, &format!("{what}, still away"));
            }
            own.back();
            assert_eq!(own.delete(Z).await.code(), 204, "{what}");
            assert!(!own.lib.join("Z").exists(), "{what}");
            own.forgot_series(&what);
            assert_eq!(own.delete(Z).await.code(), 404, "{what}, a third time");
        }
    }
}

/// A file that some other program puts into the folder while it goes, and one whose name
/// is no Unicode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stray_file_does_not_stop_a_series() {
    let own = Own::new();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"\xff.cbz");
        std::fs::write(own.lib.join("Z").join(name), b"x").unwrap();
    }
    let once = AtomicBool::new(false);
    own.when(move |o, p| {
        if o == "rmdir" && p.ends_with("Z") && !once.swap(true, Ordering::SeqCst) {
            std::fs::write(p.join(".DS_Store"), b"x").unwrap();
        }
        Ok(())
    });
    assert_eq!(own.delete(Z).await.code(), 204);
    assert!(!own.lib.join("Z").exists());
    own.forgot_series("stray file");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_onto_a_volume_that_could_not_go_is_an_error() {
    let own = Own::new();
    own.goes_at("remove", "V.cbz", false);
    let onto = [("destination", "http://localhost:8080/mokuro-reader/Z/V.cbz")];
    let r = own.env.req(Some("admin"), "COPY", W, &onto, b"").await;
    assert_eq!(r.code(), 503, "{}", r.text());
    own.remembers("copy");
    assert_eq!(own.on_disk(), BARE_V);
    assert!(own.env.hooks.has("library_changed"));
}

/// A link to a folder that a COPY replaces goes alone: what it leads to is not in the
/// folder that is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn a_link_to_a_folder_goes_alone() {
    let own = Own::new();
    std::os::unix::fs::symlink(own.lib.join("Z"), own.lib.join("series/link")).unwrap();
    std::fs::create_dir(own.lib.join("New")).unwrap();
    let onto = [("destination", "http://localhost:8080/mokuro-reader/series/")];
    let from = "/mokuro-reader/New/";
    let r = own.env.req(Some("admin"), "COPY", from, &onto, b"").await;
    assert_eq!(r.code(), 204, "{}", r.text());
    assert_eq!(names(&own.lib.join("series")), Vec::<String>::new());
    assert_eq!(own.on_disk(), ALL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_or_a_correction_alone_is_gone_only_when_it_is() {
    let text = "/mokuro-reader/Z/V.mokuro";
    let own = Own::new();
    own.goes_at("remove", "V.mokuro", false);
    unavailable(&own.delete(text).await, "text");
    unavailable(&own.delete(text).await, "text, still away");
    own.remembers("text");
    assert_eq!(own.on_disk(), ALL);
    own.back();
    assert_eq!(own.delete(text).await.code(), 204);
    // Its archive is there: there is no such file.
    assert_eq!(own.delete(text).await.code(), 404);

    // The cloud folder's owner has its corrections in the library folder.
    std::fs::write(own.lib.join("Z/V.edit.mokuro"), br#"{"pages": []}"#).unwrap();
    own.goes_at("remove", "V.edit.mokuro", true);
    let mut ctx = own.env.ctx(Some("admin"));
    ctx.owns_cloud_root = true;
    let edit = "/mokuro-reader/Z/V.edit.mokuro";
    let delete = || request("DELETE", edit, &[], b"");
    let r = own.env.send_ctx(ctx.clone(), delete()).await;
    unavailable(&r, "correction");
    own.back();
    assert!(own.lib.join("Z/V.edit.mokuro").exists());
    assert_eq!(own.env.send_ctx(ctx, delete()).await.code(), 204);
    assert!(!own.lib.join("Z/V.edit.mokuro").exists());

    // An archive that Bunko never heard of: nothing beside its name is left of anything.
    for (name, code) in [
        ("X.mokuro", 204),
        ("X.mokuro.gz", 204),
        ("X.webp", 204),
        ("X.hayai.mokuro", 204),
        ("X.edit.mokuro", 204),
        ("X.cbz", 404),
        ("X.jpg", 404),
        ("V.hayai.mokuro", 404),
    ] {
        let r = own.delete(&format!("{Z}{name}")).await;
        assert_eq!(r.code(), code, "{name}");
    }
    assert_eq!(own.delete(&format!("{NONE}X.mokuro")).await.code(), 404);
}

/// "Not found" is no yes: the disk can have gone, and nobody can tell that from here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_somebody_else_removed_is_an_error() {
    for (name, next) in [("V.cbz", 503), ("V.mokuro", 204)] {
        let own = Own::new();
        own.when(move |o, p| {
            if o == "remove" && p.ends_with(name) {
                std::fs::remove_file(p).unwrap();
            }
            Ok(())
        });
        unavailable(&own.delete(V).await, name);
        own.remembers(name);
        own.back();
        assert_eq!(own.delete(V).await.code(), next, "{name}");
    }
    let own = Own::new();
    own.when(|o, p| {
        if o == "remove" && p.ends_with("V.cbz") {
            std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
        }
        Ok(())
    });
    unavailable(&own.delete(V).await, "folder");
    own.remembers("folder");
}

/// A volume that Bunko never had a record of: nobody can miss it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_was_not_there_is_404_and_forgets_nothing() {
    let own = Own::new();
    for path in ["/mokuro-reader/Z/never.cbz", NONE] {
        assert_eq!(own.delete(path).await.code(), 404, "{path}");
    }
    own.take_out(&["V.cbz"]);
    own.env.hooks.know(&["Z/W.cbz"]);
    assert_eq!(own.delete(V).await.code(), 404);
    own.remembers("never there");
    assert!(own.lib.join("Z/V.mokuro").exists());
}

/// A connected storage can hold a second one of a name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_stays_listed_is_not_gone() {
    let own = Own::in_a(true);
    own.fails_at("really", "V.cbz", io::ErrorKind::Other);
    assert_eq!(own.delete(V).await.code(), 412);
    own.remembers("volume");
    own.back();
    assert_eq!(own.delete(V).await.code(), 204);
    own.forgot_v("volume");

    let own = Own::in_a(true);
    own.when(|o, p| {
        if o == "felled" {
            std::fs::create_dir(p).unwrap();
        }
        Ok(())
    });
    assert_eq!(own.delete(Z).await.code(), 412);
    own.remembers("series");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_deletes_of_one_volume_forget_it_once() {
    let own = Own::new();
    let (a, b) = tokio::join!(own.delete(V), own.delete(V));
    let mut codes = [a.code(), b.code()];
    codes.sort();
    assert_eq!(codes, [204, 404]);
    own.forgot_v("two deletes");
}

/// A series on a disk of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_delete_that_loses_its_disk_is_an_error() {
    // Where it goes, what the disk has then, and whether V is gone.
    for (name, left, v_went) in [
        ("V.mokuro", 6, false),
        ("V.cbz", 4, false),
        ("W.mokuro", 3, true),
        ("W.cbz", 1, true),
    ] {
        let own = Own::new();
        let (z, away) = own.series_disk();
        let at = (z.clone(), away.clone());
        own.when(move |o, p| {
            if o == "remove" && p.ends_with(name) {
                go(&at.0, &at.1, true);
            }
            Ok(())
        });
        unavailable(&own.delete(Z).await, name);
        assert_eq!(names(&away).len(), left, "{name}: {:?}", names(&away));
        let missing = if v_went { "1 volume" } else { "2 volumes" };
        refused(&own.delete(Z).await, missing, name);
        unavailable(&own.delete(W).await, name);
        match v_went {
            true => own.forgot_v(name),
            false => own.remembers(name),
        }
        *own.rule.lock() = None;
        come_back(&z, &away);
        assert_eq!(own.delete(Z).await.code(), 204, "{name}");
        assert!(!z.exists(), "{name}");
        own.forgot_series(name);
    }
    // The files are gone before the disk goes.
    let own = Own::new();
    let (z, away) = own.series_disk();
    let at = (z.clone(), away.clone());
    own.when(move |o, _| {
        if o == "tree" {
            go(&at.0, &at.1, true);
        }
        Ok(())
    });
    assert_eq!(own.delete(Z).await.code(), 204);
    assert_eq!(names(&away), Vec::<String>::new());
    own.forgot_series("the files went");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_whose_disk_is_not_there_is_an_error() {
    for sent in [false, true] {
        let what = format!("sent meanwhile: {sent}");
        let own = Own::new();
        let (z, away) = own.series_disk();
        go(&z, &away, true);
        // Bunko writes this one itself, wherever the folder is.
        std::fs::write(z.join("series.json"), b"{}").unwrap();
        refused(&own.delete(Z).await, "2 volumes", &what);
        let n = format!("{Z}N.cbz");
        if sent {
            assert_eq!(own.send("PUT", &n, &cbz_bytes(2)).await, 201);
            refused(&own.delete(Z).await, "2 volumes", &what);
        }
        for path in [V, W] {
            unavailable(&own.delete(path).await, &format!("{what}, {path}"));
        }
        // The rest of the library is there.
        assert_eq!(own.find(NONE).await.code(), 404);
        own.remembers(&what);
        if sent {
            assert_eq!(own.delete(&n).await.code(), 204);
        }
        assert_eq!(names(&z), ["series.json"], "{what}");
        assert_eq!(names(&away), ALL, "{what}");
        come_back(&z, &away);
        assert_eq!(own.delete(Z).await.code(), 204, "{what}");
        own.forgot_series(&what);
    }
    // The whole folder goes with its disk.
    let own = Own::new();
    let (z, away) = own.series_disk();
    go(&z, &away, false);
    unavailable(&own.delete(Z).await, "no folder");
    assert_eq!(own.find(Z).await.code(), 207);
    own.remembers("no folder");
}

/// A volume that somebody took out by hand is not told from one that is away: the series
/// is refused, and the rest goes one by one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_that_was_emptied_by_hand_goes_one_by_one() {
    let own = Own::new();
    own.take_out(&["V.cbz", "V.mokuro", "V.webp"]);
    refused(&own.delete(Z).await, "1 volume", "by hand");
    unavailable(&own.delete(V).await, "by hand");
    own.remembers("by hand");
    assert_eq!(own.delete(W).await.code(), 204);
    assert_eq!(own.on_disk(), Vec::<String>::new());
    assert!(own.correction("V").exists());
    // Without a record of V there is nothing to miss.
    own.env.hooks.know(&[]);
    assert_eq!(own.delete(Z).await.code(), 204);
    assert!(!own.lib.join("Z").exists());
    own.forgot_series("no record");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_with_a_missing_volume_is_refused_and_untouched() {
    for remote in [false, true] {
        let what = format!("elsewhere: {remote}");
        let own = Own::in_a(remote);
        own.env
            .hooks
            .know(&["Z/V.cbz", "Z/W.cbz", "Z/X.cbz", "Z/Extra/1.cbz"]);
        refused(&own.delete(Z).await, "2 volumes", &what);
        assert_eq!(own.on_disk(), ALL, "{what}");
        own.remembers(&what);
        assert!(!own.env.hooks.has("archives_removed Z"), "{what}");
    }
    // A storage that cannot take a folder whole says so before anything goes.
    let own = Own::in_a(true);
    own.fails_at("tree", "Z", io::ErrorKind::Unsupported);
    let r = own.delete(Z).await;
    assert_eq!(r.code(), 403);
    assert!(r.text().contains("delete its volumes one by one"));
    own.remembers("a folder that cannot go whole");
}

/// A storage elsewhere is looked at again for what a DELETE misses, and for nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_that_misses_a_volume_has_the_storage_looked_at() {
    let own = Own::in_a(true);
    own.env.hooks.know(&["Z/V.cbz", "Z/W.cbz", "Z/X.cbz"]);
    let looks = Arc::new(AtomicUsize::new(0));
    let seen = looks.clone();
    own.when(move |op, _| {
        seen.fetch_add(usize::from(op == "look"), Ordering::SeqCst);
        Ok(())
    });
    for (path, code, looked) in [
        ("/mokuro-reader/Z/X.cbz", 503, 1),
        (Z, 403, 1),
        (V, 204, 0),
        ("/mokuro-reader/Z/V.mokuro", 204, 0),
        (V, 404, 0),
        (NONE, 404, 0),
    ] {
        let r = own.delete(path).await;
        assert_eq!(r.code(), code, "{path}: {}", r.text());
        assert_eq!(looks.swap(0, Ordering::SeqCst), looked, "{path}");
    }
    own.env.hooks.silent.store(true, Ordering::SeqCst);
    unavailable(&own.delete(Z).await, "no records");
    assert_eq!(looks.load(Ordering::SeqCst), 1, "no records");
}

/// Mokuro Reader deletes the archive first and asks for its files then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reader_deletes_a_refused_series_file_by_file() {
    let own = Own::new();
    std::fs::write(own.lib.join("Z/V.hayai.mokuro"), b"{}").unwrap();
    own.env.hooks.know(&["Z/V.cbz", "Z/W.cbz", "Z/X.cbz"]);
    refused(&own.delete(Z).await, "1 volume", "the series");
    for (volume, code) in [("V", 204), ("W", 204), ("X", 503)] {
        for file in ["cbz", "mokuro", "webp", "hayai.mokuro", "edit.mokuro"] {
            let r = own.delete(&format!("{Z}{volume}.{file}")).await;
            assert_eq!(r.code(), code, "{volume}.{file}: {}", r.text());
        }
    }
    assert_eq!(own.on_disk(), Vec::<String>::new());
    refused(&own.delete(Z).await, "1 volume", "the empty series");
    // The one that was away is back.
    std::fs::write(own.lib.join("Z/X.cbz"), cbz_bytes(1)).unwrap();
    assert_eq!(own.delete(Z).await.code(), 204);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_series_folder_answers_a_look_as_a_folder_only_when_it_is_known() {
    let own = Own::new();
    own.env.hooks.know(&["Z/V.cbz", "Z/sub/1.cbz", "loose.cbz"]);
    assert_eq!(own.find(Z).await.code(), 207);
    std::fs::remove_dir_all(own.lib.join("Z")).unwrap();
    let r = own.find(Z).await;
    assert_eq!(r.code(), 207, "{}", r.text());
    assert!(r.text().contains("collection"), "{}", r.text());
    assert!(r.text().contains(&format!("<D:href>{Z}</D:href>")));
    unavailable(&own.delete(Z).await, "known");
    // Every other look is answered as ever.
    assert_eq!(own.look(Z, "1").await.code(), 404);
    assert_eq!(own.look(Z, "infinity").await.code(), 404);
    for path in [NONE, V, "/mokuro-reader/Z/sub/", "/mokuro-reader/loose.cbz"] {
        assert_eq!(own.find(path).await.code(), 404, "{path}");
    }
}

/// The folder that such a look is answered with is like any other: it has no tag that a client
/// could know, its properties can be asked for by name, and a MKCOL makes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_series_folder_is_looked_at_and_made_like_any_other() {
    let own = Own::new();
    let named =
        br#"<propfind xmlns="DAV:"><prop><resourcetype/><lockdiscovery/></prop></propfind>"#;
    let looks = [
        (None, &b""[..], 207),
        (None, named, 207),
        (None, b"<no", 400),
        (Some(("if-none-match", "\"abc\"")), b"", 207),
        (Some(("if-match", "\"abc\"")), b"", 412),
        (Some(("if-match", "*")), b"", 207),
    ];
    let ask = async |when: &str| {
        for (header, body, code) in looks {
            let headers: Vec<_> = [("depth", "0")].into_iter().chain(header).collect();
            let r = own
                .env
                .req(Some("admin"), "PROPFIND", Z, &headers, body)
                .await;
            assert_eq!(r.code(), code, "{when}, {headers:?}: {}", r.text());
            if code == 207 {
                assert!(r.text().contains("collection"), "{when}: {}", r.text());
            }
        }
    };
    ask("there").await;
    own.goes(true);
    ask("away").await;
    // Records are found by the name they have: in another letter case it is a new series.
    assert_eq!(own.find("/mokuro-reader/z/").await.code(), 404);
    assert_eq!(own.send("MKCOL", Z, b"").await, 201);
    assert_eq!(own.send("MKCOL", Z, b"").await, 405);
    ask("made").await;
    refused(&own.delete(Z).await, "2 volumes", "made");
    own.remembers("made");
}

/// A disk that is mounted in the library: all that is on it goes, and the empty folder it
/// is mounted on stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_mount_folder_counts_as_deleted() {
    let own = Own::new();
    own.fails_at("rmdir", "Z", io::ErrorKind::ResourceBusy);
    assert_eq!(own.delete(Z).await.code(), 204);
    assert!(own.lib.join("Z").exists());
    assert_eq!(own.on_disk(), Vec::<String>::new());
    own.forgot_series("mounted");
    // With a file left in it, it does not.
    let own = Own::new();
    std::fs::write(own.lib.join("Z/notes.txt"), b"x").unwrap();
    own.fails_at("remove", "notes.txt", io::ErrorKind::PermissionDenied);
    assert_eq!(own.delete(Z).await.code(), 403);
    assert_eq!(own.on_disk(), ["notes.txt"]);
    assert!(!own.env.hooks.has("series_folder_removed Z"));
}

/// A folder of the system that nobody may read is on every disk of some file systems: the
/// series is refused before anything goes, and its volumes go one by one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_on_a_disk_of_its_own_can_be_deleted() {
    let own = Own::new();
    std::fs::create_dir(own.lib.join("Z/lost+found")).unwrap();
    own.fails_at("list", "lost+found", io::ErrorKind::PermissionDenied);
    assert_eq!(own.delete(Z).await.code(), 403);
    own.remembers("the series");
    for path in [V, W] {
        assert_eq!(own.delete(path).await.code(), 204, "{path}");
    }
    assert_eq!(own.on_disk(), ["lost+found"]);
}

/// A series is forgotten with its last file, not before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_that_left_something_is_not_forgotten() {
    for at_once in [true, false] {
        let what = format!("at once: {at_once}");
        let own = Own::new();
        let (z, aside) = own.series_disk();
        let at = (z.clone(), aside.clone());
        own.when(move |o, p| {
            if o == "remove" && p.ends_with("W.cbz") {
                if at_once {
                    go(&at.0, &at.1, false);
                }
                return error(io::ErrorKind::Other);
            }
            Ok(())
        });
        assert_eq!(own.delete(Z).await.code(), 500, "{what}");
        *own.rule.lock() = None;
        if !at_once {
            go(&z, &aside, false);
        }
        assert_eq!(own.find(Z).await.code(), 207, "{what}");
        unavailable(&own.delete(Z).await, &what);
        own.forgot_v(&what);
        come_back(&z, &aside);
        assert_eq!(own.delete(Z).await.code(), 204, "{what}");
        own.forgot_series(&what);
    }
}

/// One text or cover that cannot go: its volume stays, and every other one goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_delete_goes_on_after_a_file_that_stays() {
    for (name, left) in [("V.mokuro", &ALL[..3]), ("V.webp", &["V.cbz", "V.webp"])] {
        let own = Own::new();
        own.fails_at("remove", name, io::ErrorKind::PermissionDenied);
        assert_eq!(own.delete(Z).await.code(), 403, "{name}");
        assert_eq!(own.on_disk(), left, "{name}");
        assert!(own.correction("V").exists(), "{name}");
        assert!(!own.correction("W").exists(), "{name}");
        let forgot = own.forgot();
        assert!(forgot.iter().all(|c| c.ends_with("Z/W.cbz")), "{forgot:?}");
        assert_eq!(forgot.len(), 3, "{forgot:?}");
        // The volume alone can be finished, and the series.
        assert_eq!(own.delete(V).await.code(), 403, "{name}");
        own.back();
        assert_eq!(own.delete(V).await.code(), 204, "{name}");
        assert_eq!(own.on_disk(), Vec::<String>::new());
        assert_eq!(own.delete(Z).await.code(), 204, "{name}");
        own.forgot_series(name);
    }
}

/// The records of the library cannot be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_without_the_records_is_an_error() {
    let own = Own::new();
    own.env.hooks.silent.store(true, Ordering::SeqCst);
    unavailable(&own.delete(Z).await, "a series that is there");
    assert_eq!(own.on_disk(), ALL);
    own.goes(true);
    unavailable(&own.delete(V).await, "volume");
    unavailable(&own.delete(Z).await, "series");
    assert_eq!(own.find(Z).await.code(), 207);
    own.remembers("no records");
    own.back();
    // Nothing is asked about a volume that is there.
    assert_eq!(own.delete(V).await.code(), 204);
}

/// Mokuro Reader makes no folder for a series that its look was answered as one: the upload
/// does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_makes_the_folder_of_a_series_nobody_can_tell_about() {
    let own = Own::new();
    own.goes(true);
    let (body, second) = (cbz_bytes(2), "/mokuro-reader/Z/Vb.cbz");
    let (a, b) = tokio::join!(own.send("PUT", V, &body), own.send("PUT", second, &body));
    assert_eq!((a, b), (201, 201));
    let calls = own.env.hooks.calls();
    let made = calls.iter().filter(|c| c.starts_with("series_folder"));
    assert_eq!(made.collect::<Vec<_>>(), ["series_folder_created Z admin"]);
    assert_eq!(own.find(Z).await.code(), 207);
    // Not one that nobody knows: a client that was told so makes the folder itself.
    let new = "/mokuro-reader/New/1.cbz";
    assert_eq!(own.send("PUT", new, &body).await, 409);
    assert!(!own.lib.join("New").exists());
    // Nor a folder in a series.
    let below = "/mokuro-reader/None/a/1.cbz";
    own.env.hooks.silent.store(true, Ordering::SeqCst);
    assert_eq!(own.send("PUT", below, &body).await, 409);
    assert_eq!(own.send("PUT", new, &body).await, 201);
}

/// Bunko cannot tell a library that was emptied by hand from a disk that is away. Uploads
/// into it work all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_removed_by_hand_takes_uploads() {
    let own = Own::new();
    for name in names(&own.lib) {
        let p = own.lib.join(name);
        let _ = std::fs::remove_file(&p).or_else(|_| std::fs::remove_dir_all(&p));
    }
    assert_eq!(own.find(Z).await.code(), 207);
    unavailable(&own.delete(V).await, "by hand");
    own.remembers("by hand");
    for path in [V, W] {
        assert_eq!(own.send("PUT", path, &cbz_bytes(2)).await, 201, "{path}");
    }
    assert_eq!(own.find(Z).await.code(), 207);
    assert_eq!(own.delete(Z).await.code(), 204);
    own.forgot_series("sent again");
}

/// Something else than the library is in its place: other folders, or what Bunko was sent
/// meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_in_another_folder_than_the_library_is_an_error() {
    for stray in ["lost+found", ".hidden", "New"] {
        let own = Own::new();
        own.goes(true);
        std::fs::create_dir(own.lib.join(stray)).unwrap();
        for path in [V, Z] {
            unavailable(&own.delete(path).await, &format!("{stray}, {path}"));
        }
        own.remembers(stray);
        own.back();
        assert_eq!(own.delete(V).await.code(), 204, "{stray}");
        own.forgot_v(stray);
    }
    for sent in ["New/N", "Z/N"] {
        let own = Own::new();
        own.goes(true);
        let path = format!("/mokuro-reader/{sent}.cbz");
        let folder = path.rsplit_once('/').unwrap().0;
        assert_eq!(own.send("MKCOL", folder, b"").await, 201);
        assert_eq!(own.send("PUT", &path, &cbz_bytes(2)).await, 201);
        unavailable(&own.delete(V).await, sent);
        match sent {
            "Z/N" => refused(&own.delete(Z).await, "2 volumes", sent),
            _ => unavailable(&own.delete(Z).await, sent),
        }
        own.remembers(sent);
        // What is there can go.
        assert_eq!(own.delete(&path).await.code(), 204, "{sent}");
        own.back();
        assert_eq!(own.on_disk(), ALL, "{sent}");
        assert_eq!(own.delete(Z).await.code(), 204, "{sent}");
        own.forgot_series(sent);
    }
}

/// The first start that looks for the storage does not find it: the records tell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_after_a_start_without_the_storage_is_an_error() {
    for folder in LEFT {
        let what = format!("empty folder left: {folder}");
        let mut own = Own::new();
        own.goes(folder);
        let layout = bunko_core::StorageLayout::new(&own.env.base);
        own.env.dav = bunko_dav::Dav::new(&layout, bunko_dav::DavConfig::default()).unwrap();
        for path in [V, Z] {
            unavailable(&own.delete(path).await, &format!("{what}, {path}"));
        }
        own.remembers(&what);
        own.back();
        assert_eq!(own.delete(V).await.code(), 204, "{what}");
        own.forgot_v(&what);
    }
}

/// The disk comes back as a new mount: every folder can have another number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_is_finished_on_a_disk_that_was_mounted_again() {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let to = to.join(e.file_name());
            match e.file_type().unwrap().is_dir() {
                true => copy(&e.path(), &to),
                false => std::fs::copy(e.path(), to).map(|_| ()).unwrap(),
            }
        }
    }
    for (op, name) in [("remove", "V.mokuro"), ("removed", "V.webp")] {
        let own = Own::new();
        own.goes_at(op, name, true);
        unavailable(&own.delete(V).await, name);
        own.remembers(name);
        *own.rule.lock() = None;
        std::fs::remove_dir(&own.lib).unwrap();
        copy(&own.away, &own.lib);
        std::fs::rename(&own.away, own.away.with_file_name("before")).unwrap();
        assert_eq!(own.delete(V).await.code(), 204, "{name}");
        assert_eq!(names(&own.lib.join("Z")), W_ONLY, "{name}");
        own.forgot_v(name);
        assert_eq!(own.delete(V).await.code(), 404, "{name}, a third time");
    }
}

/// A storage elsewhere: what leaves Bunko's index of it during a delete was not deleted by
/// it, and nobody asked the storage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_leaves_the_index_during_a_delete_is_not_gone() {
    for (path, op, name) in [
        (V, "remove", "V.cbz"),
        (V, "remove", "V.mokuro"),
        (Z, "tree", "Z"),
    ] {
        for no_answer in [false, true] {
            let what = format!("{path} at {name}, no answer: {no_answer}");
            let own = Own::in_a(true);
            let (z, away) = (own.lib.join("Z"), own.away.clone());
            own.when(move |o, p| {
                if o == op && p.ends_with(name) {
                    std::fs::rename(&z, &away).unwrap();
                    if no_answer {
                        return Err(bunko_store::unavailable("no answer"));
                    }
                }
                Ok(())
            });
            unavailable(&own.delete(path).await, &what);
            // Nothing of it is listed now, and that is still no answer of the storage.
            unavailable(&own.delete(path).await, &format!("{what}, again"));
            own.remembers(&what);
        }
    }
}

/// A volume leaves the index of a storage elsewhere after its series was found whole, and
/// before that is deleted there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_goes_right_before_its_series_is_not_gone() {
    let own = Own::in_a(true);
    let (v, away) = (own.lib.join("Z/V.cbz"), own.lib.join("away"));
    own.when(move |op, p| {
        if op == "expected" && p.ends_with("V.cbz") && v.exists() {
            std::fs::rename(&v, &away).unwrap();
        }
        Ok(())
    });
    unavailable(&own.delete(Z).await, "the series");
    own.remembers("the series");
    assert_eq!(own.on_disk(), ALL[1..], "the rest stays");
    refused(&own.delete(Z).await, "1 volume", "the next try");
    std::fs::rename(own.lib.join("away"), own.lib.join("Z/V.cbz")).unwrap();
    *own.rule.lock() = None;
    assert_eq!(own.delete(Z).await.code(), 204);
    own.forgot_series("it is back");
}

/// COPY of a folder onto one, and what it copies goes once it was listed: that is no reason
/// to take the files of the destination for left over, nor to say that it was copied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_copy_whose_source_goes_is_an_error() {
    // The listings of the source (`true`) and of the destination, in their order; the source
    // goes at listing `at`.
    let copy = async |at: Option<usize>, folder_left: bool| {
        let own = Own::new();
        let (from, to) = (own.lib.join("series"), own.env.base.join("series away"));
        std::fs::remove_dir_all(&from).unwrap();
        std::fs::create_dir(&from).unwrap();
        for name in ALL {
            let new = if name.ends_with(".cbz") {
                cbz_bytes(2)
            } else {
                b"[]".to_vec()
            };
            std::fs::write(from.join(name), new).unwrap();
        }
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let listings = seen.clone();
        own.when(move |o, p| {
            let source = p.ends_with("series");
            if o == "list" && (source || p.ends_with("Z")) {
                let mut listings = listings.lock();
                if at == Some(listings.len()) {
                    go(&from, &to, folder_left);
                }
                listings.push(source);
            }
            Ok(())
        });
        let onto = [("destination", "http://localhost:8080/mokuro-reader/Z/")];
        let from = "/mokuro-reader/series/";
        let r = own.env.req(Some("admin"), "COPY", from, &onto, b"").await;
        let new = |name: &&str| {
            let size = std::fs::metadata(own.lib.join("Z").join(name))
                .unwrap()
                .len();
            size == if name.ends_with(".cbz") {
                cbz_bytes(2).len() as u64
            } else {
                2
            }
        };
        let left = own.on_disk();
        let copied = left == ALL && ALL.iter().all(new);
        let listings = std::mem::take(&mut *seen.lock());
        (r.code(), left, copied, listings)
    };
    let (code, left, copied, listings) = copy(None, false).await;
    assert!(code == 204 && copied, "{code} {left:?}");
    // The last two times the source is listed to find what is left over, and to copy it.
    let source = listings.iter().rposition(|source| *source).unwrap();
    let first = listings[..source]
        .iter()
        .rposition(|source| *source)
        .unwrap();
    let during = (first..listings.len()).filter(|n| !listings[*n]);
    assert!(during.clone().count() > 6, "{listings:?}");
    for at in during {
        for folder_left in [false, true] {
            let (code, left, copied, _) = copy(Some(at), folder_left).await;
            let what = format!("listing {at}, folder left {folder_left}: {code} {left:?}");
            assert_eq!(code == 204, copied, "{what}");
            // Only the volume that is being replaced can be missing.
            assert!(left.len() >= 3, "{what}");
        }
    }
}

/// COPY of a folder onto one: what cannot be read is no reason to delete, nor to say
/// that it was copied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_copy_that_cannot_read_a_side_is_an_error() {
    for side in ["series", "Z"] {
        for nth in 0..40 {
            let own = Own::new();
            let (seen, hit) = (AtomicUsize::new(0), Arc::new(AtomicBool::new(false)));
            let hit2 = hit.clone();
            own.when(move |o, p| {
                if o == "list" && p.ends_with(side) && seen.fetch_add(1, Ordering::SeqCst) >= nth {
                    hit2.store(true, Ordering::SeqCst);
                    return error(io::ErrorKind::Other);
                }
                Ok(())
            });
            let r = own
                .env
                .req(
                    Some("admin"),
                    "COPY",
                    "/mokuro-reader/series/",
                    &[("destination", "http://localhost:8080/mokuro-reader/Z/")],
                    b"",
                )
                .await;
            let left = own.on_disk();
            if !hit.load(Ordering::SeqCst) {
                assert_eq!(r.code(), 204);
                assert_eq!(left, ["vol1.cbz"]);
                break;
            }
            assert!(nth < 39, "{side} is listed without end");
            let what = format!("{side}, from listing {nth}: {} {left:?}", r.code());
            if r.status.is_success() {
                assert_eq!(left, ["vol1.cbz"], "{what}");
            }
            if !left.iter().any(|n| n == "vol1.cbz") {
                assert!(!r.status.is_success(), "{what}");
            }
            // The source was never read: nothing made way for it.
            if nth == 0 && side == "series" {
                assert_eq!(left, ALL, "{what}");
            }
        }
    }
}
