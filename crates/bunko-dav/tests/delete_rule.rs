//! A delete that could not reach the storage answers with an error: at every step of a
//! DELETE, a COPY or a series' removal. One of something that somebody removed outside Bunko
//! counts when the library shows that its place is there.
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

/// `path` as a URL has it.
fn enc(path: &str) -> String {
    path.bytes()
        .map(|b| match b.is_ascii() {
            true => (b as char).to_string(),
            false => format!("%{b:02X}"),
        })
        .collect()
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

    /// [`Self::remembers`], when files that are left of V can have gone.
    #[track_caller]
    fn remembers_all_but_deletes(&self, what: &str) {
        assert_eq!(self.forgot(), Vec::<String>::new(), "{what}");
        assert!(self.correction("V").exists(), "{what}");
    }

    /// Of all, V alone is forgotten, and once.
    #[track_caller]
    fn forgot_v(&self, what: &str) {
        for hook in [
            "forget_volume_upload Z/V.cbz",
            "forget_volume_uuid Z/V.cbz",
            "forget_ocr_sidecars_of_volume Z/V.cbz",
            "forget_other_spellings Z/V.cbz",
        ] {
            let times = self.forgot().iter().filter(|c| *c == hook).count();
            assert_eq!(times, 1, "{what}: {hook}");
        }
        assert_eq!(self.forgot().len(), 4, "{what}: {:?}", self.forgot());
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
            assert_eq!(own.delete(V).await.code(), 204, "{what}, a third time");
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

/// The corrections of V, which go after its archive.
const CORRECTIONS: [&str; 2] = ["V.curated.mokuro", "V.edit.mokuro"];

impl Own {
    /// [`Own::new`], with corrections beside the archive of V. `there`: does the library show
    /// that the place of something is there?
    fn corrected(there: bool) -> Own {
        let own = Own::new();
        *own.env.hooks.there.lock() = Some(there);
        for name in CORRECTIONS {
            std::fs::write(own.lib.join("Z").join(name), br#"{"pages": []}"#).unwrap();
        }
        own
    }

    /// What the DELETE that broke off left, by its audit event.
    #[track_caller]
    fn left(&self) -> Vec<String> {
        let details = self.deletes()[0].details.clone().unwrap();
        assert_eq!(details["complete"], false);
        details["left"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    fn listed(&self, name: &str) -> bool {
        self.lib.join("Z").join(name).exists()
    }

    async fn copy(&self, from: &str, to: &str, overwrite: &str) -> Resp {
        let to = format!("http://localhost:8080{to}");
        let headers = [("destination", to.as_str()), ("overwrite", overwrite)];
        self.env
            .req(Some("admin"), "COPY", from, &headers, b"")
            .await
    }
}

/// When it is known before that one file cannot go, nothing of its volume does, nor of its
/// series.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_goes_while_one_file_cannot() {
    let of_v = ["V.mokuro", "V.webp", "V.cbz", "V.edit.mokuro"].map(|name| (V, name));
    let of_z = ["V.cbz", "W.webp", "Z"].map(|name| (Z, name));
    for (path, name) in of_v.into_iter().chain(of_z) {
        let what = format!("{name}, DELETE {path}");
        let own = Own::corrected(true);
        let all = own.on_disk();
        own.fails_at("removable", name, io::ErrorKind::PermissionDenied);
        for _ in 0..2 {
            assert_eq!(own.delete(path).await.code(), 403, "{what}");
            own.remembers(&what);
            assert_eq!(own.on_disk(), all, "{what}");
        }
        own.back();
        assert_eq!(own.delete(path).await.code(), 204, "{what}");
        assert_eq!(own.on_disk(), if path == V { &W_ONLY[..] } else { &[] });
    }
    // Nor does a COPY onto the volume take anything.
    let own = Own::new();
    own.fails_at("removable", "V.cbz", io::ErrorKind::PermissionDenied);
    assert_eq!(own.copy(W, V, "T").await.code(), 403);
    own.remembers("copy");
    assert_eq!(own.on_disk(), ALL);
}

/// On Windows another program can have a file or a folder open so that nobody may remove it.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_another_program_keeps_open_keeps_its_volume_and_its_series() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let open = |p: &Path, share| {
        let mut options = std::fs::OpenOptions::new();
        let options = options.read(true).share_mode(share);
        let file = options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(p);
        file.unwrap()
    };
    let files = ["Z/V.mokuro", "Z/V.webp", "Z/V.cbz", "Z/V.edit.mokuro"];
    let of_v = files.map(|name| (V, name));
    let of_z = ["Z/V.cbz", "Z/W.webp", "Z"].map(|name| (Z, name));
    for (path, name) in of_v.into_iter().chain(of_z) {
        let what = format!("{name}, DELETE {path}");
        let own = Own::corrected(true);
        let (all, file) = (own.on_disk(), own.lib.join(name));
        // Read and written by others, but not deleted.
        let held = open(&file, 3);
        assert_eq!(own.delete(path).await.code(), 500, "{what}");
        assert_eq!(own.on_disk(), all, "{what}");
        own.remembers(&what);
        drop(held);
        // As Bunko has it open while somebody reads it.
        let read = (name != "Z").then(|| open(&file, 7));
        assert_eq!(own.delete(path).await.code(), 204, "{what}");
        drop(read);
        assert_eq!(own.on_disk(), if path == V { &W_ONLY[..] } else { &[] });
    }
}

/// A correction that stays when the archive is gone is an error each time, until a DELETE of
/// the volume takes it: also when nothing else shows that the volume's place is there. The
/// volume is forgotten with its archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_correction_that_stays_is_an_error_and_the_next_try_takes_it() {
    let left = [&CORRECTIONS[..], &W_ONLY].concat();
    for there in [true, false] {
        let what = format!("its place is there: {there}");
        let own = Own::corrected(there);
        own.fails_at("remove", CORRECTIONS[0], io::ErrorKind::PermissionDenied);
        for _ in 0..3 {
            let r = own.delete(V).await;
            assert_eq!(r.code(), 403, "{what}: {}", r.text());
            assert_eq!(own.on_disk(), left, "{what}");
            own.forgot_v(&what);
        }
        assert!(own.env.hooks.has("archives_removed V.cbz"), "{what}");
        let deletes = own.deletes();
        assert_eq!(deletes.len(), 1, "{what}: {deletes:?}");
        assert_eq!(deletes[0].target_path, V, "{what}");
        let details = deletes[0].details.as_ref().unwrap();
        assert_eq!(details["complete"], false, "{what}");
        own.back();
        let r = own.delete(V).await;
        assert_eq!(r.code(), 204, "{what}: {}", r.text());
        assert_eq!(own.on_disk(), W_ONLY, "{what}");
        own.forgot_v(&what);
        let gone: Vec<_> = own.deletes()[1..]
            .iter()
            .map(|a| a.target_path.clone())
            .collect();
        assert_eq!(gone, CORRECTIONS.map(|c| format!("{Z}{c}")), "{what}");
        // As Mokuro Reader goes on, and once more.
        for path in ["V.mokuro", "V.webp", "V.curated.mokuro"] {
            let r = own.delete(&format!("{Z}{path}")).await;
            assert_eq!(r.code(), 204, "{what}, {path}: {}", r.text());
        }
        let again = if there { 204 } else { 404 };
        assert_eq!(own.delete(V).await.code(), again, "{what}, again");
    }
}

/// Mokuro Reader asks for the text and the cover after an archive whose delete was an error:
/// they are gone, and the correction is taken with the archive's name alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_and_cover_are_gone_after_a_delete_that_left_a_correction() {
    let own = Own::corrected(true);
    own.fails_at("remove", CORRECTIONS[0], io::ErrorKind::PermissionDenied);
    assert_eq!(own.delete(V).await.code(), 403);
    for path in ["V.mokuro", "V.webp"] {
        let r = own.delete(&format!("{Z}{path}")).await;
        assert_eq!(r.code(), 204, "{path}: {}", r.text());
    }
    assert!(own.listed(CORRECTIONS[0]));
    own.back();
    assert_eq!(own.delete(V).await.code(), 204);
    assert_eq!(own.on_disk(), W_ONLY);
}

/// Somebody removed the archive outside Bunko: its DELETE takes the text and the cover, then
/// the corrections, by whatever spelling it asks. One that stays is an error, and whoever
/// uploaded the volume is remembered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_somebody_left_of_a_volume_goes_when_it_is_deleted() {
    for path in [
        V,
        "/mokuro-reader/z/v.CBZ",
        "/mokuro-reader/Z/V\u{200b}.cbz",
    ] {
        for remote in [false, true] {
            let what = format!("{path}, elsewhere: {remote}");
            let own = Own::in_a(remote);
            *own.env.hooks.there.lock() = Some(true);
            for name in CORRECTIONS {
                std::fs::write(own.lib.join("Z").join(name), b"{}").unwrap();
            }
            own.take_out(&["V.cbz"]);
            own.fails_at("remove", "V.webp", io::ErrorKind::PermissionDenied);
            assert_eq!(own.delete(&enc(path)).await.code(), 403, "{what}");
            assert!(CORRECTIONS.iter().all(|c| own.listed(c)), "{what}");
            let order = Arc::new(parking_lot::Mutex::new(vec![]));
            let seen = order.clone();
            own.when(move |o, p| {
                if o == "remove" {
                    seen.lock().push(p.file_name().unwrap().to_owned());
                }
                Ok(())
            });
            let r = own.delete(&enc(path)).await;
            assert_eq!(r.code(), 204, "{what}: {}", r.text());
            assert_eq!(own.on_disk(), W_ONLY, "{what}");
            let order = order.lock().clone();
            assert_eq!(order[order.len() - 2..], CORRECTIONS, "{what}: {order:?}");
            assert_eq!(own.forgot(), Vec::<String>::new(), "{what}");
            assert!(own.correction("V").exists(), "{what}");
            assert!(own.deletes().iter().all(|a| a.target_path != V), "{what}");
        }
    }
}

/// Where the answer is an error, because the volume can be on a disk that is away, all that
/// is there of it stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_of_a_volume_that_can_be_away_is_removed() {
    let left = [&CORRECTIONS[..], &ALL[1..]].concat();
    for (known, code) in [(true, 503), (false, 404)] {
        let what = format!("known: {known}");
        let own = Own::corrected(false);
        own.take_out(&["V.cbz"]);
        if !known {
            own.env.hooks.know(&["Z/W.cbz"]);
        }
        assert_eq!(own.delete(V).await.code(), code, "{what}");
        let mut left = left.clone();
        left.sort();
        assert_eq!(own.on_disk(), left, "{what}");
        own.remembers(&what);
    }
}

/// The archive comes back while the rest of it is removed, whenever that is: from then on
/// nothing of it goes, and the answer is an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_that_comes_back_keeps_what_is_left_of_it() {
    let mut errors = 0;
    for nth in 0.. {
        assert!(nth < 80, "the series is looked at without end");
        let own = Own::corrected(true);
        own.take_out(&["V.cbz"]);
        let back = Arc::new(AtomicBool::new(false));
        let late = Arc::new(parking_lot::Mutex::new(vec![]));
        let (came, went, z, mut steps) = (back.clone(), late.clone(), own.lib.join("Z"), 0);
        own.when(move |op, p| {
            if came.load(Ordering::SeqCst) {
                if op == "remove" {
                    went.lock().push(p.to_path_buf());
                }
            } else if op == "list" && p == z || op == "removed" {
                if steps == nth {
                    std::fs::write(z.join("V.cbz"), cbz_bytes(1)).unwrap();
                    came.store(true, Ordering::SeqCst);
                }
                steps += 1;
            }
            Ok(())
        });
        let r = own.delete(V).await;
        if !back.load(Ordering::SeqCst) {
            assert_eq!(r.code(), 204, "{}", r.text());
            break;
        }
        let (what, late) = (format!("back at step {nth}"), late.lock().clone());
        if r.code() == 204 {
            // It was there before anybody missed it.
            assert_eq!(own.on_disk(), W_ONLY, "{what}");
        } else {
            unavailable(&r, &what);
            assert!(own.listed("V.cbz"), "{what}");
            assert!(late.is_empty(), "{what}: {late:?}");
            own.remembers_all_but_deletes(&what);
            errors += 1;
        }
    }
    assert!(errors > 2, "it came back unseen: {errors}");
}

/// Somebody puts the archive back while its DELETE goes on, the same bytes with the same time,
/// also when the storage still lists the old one: as long as Bunko looks for it, the answer is
/// an error, and no correction goes from then on. The next DELETE takes all of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_that_comes_back_during_its_own_delete_is_an_error() {
    for (path, is_read) in [(V, false), (V, true), (Z, false), (Z, true)] {
        let mut errors = 0;
        for nth in 0.. {
            let what = format!("{path}, read: {is_read}, back at step {nth}");
            let own = Own::corrected(true);
            let there = Arc::new(parking_lot::Mutex::new(vec![]));
            let (seen, z, mut steps) = (there.clone(), own.lib.join("Z"), 0);
            let sent = std::fs::metadata(z.join("V.cbz")).unwrap();
            own.when(move |op, p| {
                let looks = op == "removed" || op == "list" && p == z;
                if looks && z.exists() && !z.join("V.cbz").exists() {
                    if steps == nth {
                        std::fs::write(z.join("V.cbz"), cbz_bytes(1)).unwrap();
                        let again = std::fs::File::options().write(true).open(z.join("V.cbz"));
                        again
                            .unwrap()
                            .set_modified(sent.modified().unwrap())
                            .unwrap();
                        *seen.lock() = names(&z);
                    }
                    steps += 1;
                }
                match op == "read" && is_read {
                    true => error(io::ErrorKind::ResourceBusy),
                    false => Ok(()),
                }
            });
            let r = own.delete(path).await;
            if there.lock().is_empty() || r.code() == 204 {
                // After the last look, or it went with its series.
                break;
            }
            unavailable(&r, &what);
            let mut stay = there.lock().clone();
            stay.retain(|name| CORRECTIONS.contains(&name.as_str()));
            assert!(stay.iter().all(|name| own.listed(name)), "{what}: {stay:?}");
            if path == V {
                assert_eq!(own.on_disk(), *there.lock(), "{what}");
                own.forgot_v(&what);
                assert_eq!(own.left(), stay, "{what}");
            }
            own.back();
            assert_eq!(own.delete(path).await.code(), 204, "{what}, again");
            let left = if path == V { &W_ONLY[..] } else { &[] };
            assert_eq!(own.on_disk(), left, "{what}");
            errors += 1;
        }
        let least = if path == V { 4 } else { 2 };
        assert!(errors >= least, "{path}: it came back unseen: {errors}");
    }
}

/// Every file of V, in the order that they go.
const OF_V: [&str; 5] = [
    "V.mokuro",
    "V.webp",
    "V.cbz",
    "V.curated.mokuro",
    "V.edit.mokuro",
];

impl Own {
    /// Somebody reads each of `files`: a network share lists it until they are done.
    fn read(&self, files: &[&'static str]) {
        let files = files.to_vec();
        self.when(
            move |op, p| match op == "read" && files.iter().any(|name| p.ends_with(name)) {
                true => error(io::ErrorKind::ResourceBusy),
                false => Ok(()),
            },
        );
    }
}

/// What a DELETE is to be told of: each file of V alone, and all of them.
fn each_and_all() -> Vec<Vec<&'static str>> {
    let each = OF_V.iter().map(|name| vec![*name]);
    each.chain([OF_V.to_vec()]).collect()
}

/// A file that the storage said yes to and lists until nobody reads it any more is gone: the
/// volume goes with this DELETE. The next one cannot tell, and is an error until then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_somebody_reads_is_gone() {
    for files in each_and_all() {
        let what = format!("{files:?}");
        let own = Own::corrected(true);
        own.read(&files);
        let r = own.delete(V).await;
        assert_eq!(r.code(), 204, "{what}: {}", r.text());
        assert_eq!(own.on_disk(), W_ONLY, "{what}");
        own.forgot_v(&what);
        assert_eq!(own.deletes().len(), 1, "{what}: {:?}", own.deletes());
        assert_eq!(own.deletes()[0].details, None, "{what}");
        let again = files.iter().filter(|name| **name != "V.edit.mokuro");
        for name in again.chain([&"V.cbz"]) {
            unavailable(&own.delete(&format!("{Z}{name}")).await, &what);
        }
        own.back();
        assert_eq!(own.delete(V).await.code(), 204, "{what}, again");
        own.forgot_v(&what);
    }
}

/// What a delete or somebody else left of a volume goes as well while it is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_left_of_a_volume_goes_while_somebody_reads_it() {
    for by_a_delete in [true, false] {
        for files in each_and_all() {
            let what = format!("{files:?}, left by a delete: {by_a_delete}");
            let own = Own::corrected(!by_a_delete);
            if by_a_delete {
                own.fails_at("remove", CORRECTIONS[0], io::ErrorKind::PermissionDenied);
                assert_eq!(own.delete(V).await.code(), 403, "{what}");
            } else {
                own.take_out(&["V.cbz"]);
            }
            own.read(&files);
            let r = own.delete(V).await;
            assert_eq!(r.code(), 204, "{what}: {}", r.text());
            assert_eq!(own.on_disk(), W_ONLY, "{what}");
        }
    }
}

/// The folder of a series cannot go while it lists such a file: every volume is gone and
/// forgotten, and the answer is an error until nobody reads it any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_with_a_file_that_somebody_reads_goes_with_the_next_try() {
    for files in each_and_all() {
        let what = format!("{files:?}");
        let own = Own::corrected(true);
        own.read(&files);
        for _ in 0..2 {
            unavailable(&own.delete(Z).await, &what);
            assert_eq!(own.on_disk(), Vec::<String>::new(), "{what}");
            for volume in ["V", "W"] {
                let forgot = format!("forget_volume_upload Z/{volume}.cbz");
                assert!(own.env.hooks.has(&forgot), "{what}: {forgot}");
                assert!(!own.correction(volume).exists(), "{what}: {volume}");
            }
            assert!(!own.env.hooks.has("series_folder_removed Z"), "{what}");
        }
        own.back();
        assert_eq!(own.delete(Z).await.code(), 204, "{what}");
        assert!(!own.lib.join("Z").exists(), "{what}");
        own.forgot_series(&what);
    }
}

/// A COPY takes the place of a volume while somebody reads what is beside its archive. The
/// name of the archive itself is free when nobody reads that any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_replaces_a_volume_that_somebody_reads() {
    let copied = ["V.cbz", "W.cbz", "W.mokuro", "W.webp"];
    for files in each_and_all() {
        let what = format!("{files:?}");
        let own = Own::corrected(true);
        own.read(&files);
        let r = own.copy(W, V, "T").await;
        if files.contains(&"V.cbz") {
            assert_eq!(r.code(), 403, "{what}: {}", r.text());
            assert_eq!(own.on_disk(), W_ONLY, "{what}");
            own.back();
            assert_eq!(own.copy(W, V, "T").await.code(), 201, "{what}");
        } else {
            assert_eq!(r.code(), 204, "{what}: {}", r.text());
        }
        assert_eq!(own.on_disk(), copied, "{what}");
    }
}

/// The same for a series: a COPY takes its other volumes away, a MOVE its folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_replaces_one_that_somebody_reads() {
    const Y: &str = "/mokuro-reader/Y/";
    let onto = [("destination", "http://localhost:8080/mokuro-reader/Z/")];
    let onto = [onto[0], ("overwrite", "T")];
    for files in each_and_all() {
        // A folder can list its files in any order.
        for backwards in [false, true] {
            let what = format!("{files:?}, backwards: {backwards}");
            let own = Own::corrected(true);
            let (y, z) = (own.lib.join("Y"), own.lib.join("Z"));
            let mut of_v = OF_V;
            if backwards {
                of_v.reverse();
            }
            for name in of_v {
                std::fs::remove_file(z.join(name)).unwrap();
                std::fs::write(z.join(name), cbz_bytes(1)).unwrap();
            }
            std::fs::create_dir(&y).unwrap();
            std::fs::write(y.join("W.cbz"), cbz_bytes(2)).unwrap();
            own.env.hooks.know(&["Z/V.cbz", "Z/W.cbz", "Y/W.cbz"]);
            own.read(&files);
            let r = own.env.req(Some("admin"), "COPY", Y, &onto, b"").await;
            assert_eq!(r.code(), 204, "{what}: {}", r.text());
            assert_eq!(own.on_disk(), ["W.cbz"], "{what}");
            let r = own.env.req(Some("admin"), "MOVE", Y, &onto, b"").await;
            assert_eq!(r.code(), 503, "{what}: {}", r.text());
            assert_eq!(names(&y), ["W.cbz"], "{what}");
            own.back();
            let r = own.env.req(Some("admin"), "MOVE", Y, &onto, b"").await;
            assert_eq!(r.code(), 204, "{what}: {}", r.text());
            assert_eq!((names(&z), y.exists()), (vec!["W.cbz".into()], false));
        }
    }
}

/// A series is looked through as often for many volumes as for a few.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_delete_lists_its_folder_a_few_times() {
    let mut looks = vec![];
    for volumes in [1, 40] {
        let own = Own::corrected(true);
        for nth in 0..volumes {
            for suffix in ["cbz", "curated.mokuro", "edit.mokuro"] {
                std::fs::write(own.lib.join(format!("Z/X{nth}.{suffix}")), b"{}").unwrap();
            }
        }
        let count = Arc::new(AtomicUsize::new(0));
        let counted = count.clone();
        own.when(move |op, _| {
            counted.fetch_add((op == "list") as usize, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(own.delete(Z).await.code(), 204);
        looks.push(count.load(Ordering::SeqCst));
    }
    assert_eq!(looks[0], looks[1]);
}

/// Somebody removes the archive while its DELETE goes on, whenever that is: what is left of it
/// goes with this DELETE or with the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_that_goes_during_its_delete_leaves_nothing() {
    for nth in 0.. {
        let what = format!("gone at step {nth}");
        let own = Own::corrected(true);
        let gone = Arc::new(AtomicBool::new(false));
        let (went, z, mut steps) = (gone.clone(), own.lib.join("Z"), 0);
        own.when(move |op, p| {
            if op == "removed" || op == "list" && p == z {
                if steps == nth && std::fs::remove_file(z.join("V.cbz")).is_ok() {
                    went.store(true, Ordering::SeqCst);
                }
                steps += 1;
            }
            Ok(())
        });
        let r = own.delete(V).await;
        if r.code() != 204 {
            unavailable(&r, &what);
            assert_eq!(own.delete(V).await.code(), 204, "{what}, again");
        }
        assert_eq!(own.on_disk(), W_ONLY, "{what}");
        if !gone.load(Ordering::SeqCst) {
            assert!(nth > 2, "{what}: Bunko took it before");
            break;
        }
    }
}

/// What is left of a volume is behind the DAV lock of its archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_left_of_a_locked_volume_stays() {
    let own = Own::corrected(true);
    let info = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
    let r = own.env.req(Some("admin"), "LOCK", V, &[], info).await;
    assert_eq!(r.code(), 200, "{}", r.text());
    let token = r.header("lock-token").unwrap().to_string();
    own.take_out(&["V.cbz"]);
    assert_eq!(own.delete(V).await.code(), 423);
    assert_eq!(own.on_disk().len(), ALL.len() - 1 + CORRECTIONS.len());
    let held = format!("({token})");
    let held = [("if", held.as_str())];
    let r = own.env.req(Some("admin"), "DELETE", V, &held, b"").await;
    assert_eq!(r.code(), 204, "{}", r.text());
    assert_eq!(own.on_disk(), W_ONLY);
}

/// What comes to a volume while it is deleted goes with it. When it stays, the next DELETE
/// takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_comes_to_a_volume_that_is_going_goes_too() {
    for stays in [false, true] {
        let what = format!("a new text, stays: {stays}");
        let own = Own::corrected(false);
        let text = own.lib.join("Z/V.mokuro");
        let mut came = false;
        own.when(move |o, p| {
            if o == "removed" && p.ends_with("V.cbz") {
                std::fs::write(&text, b"{}").unwrap();
                came = true;
            }
            match stays && came && o == "remove" && p == text {
                true => error(io::ErrorKind::PermissionDenied),
                false => Ok(()),
            }
        });
        let code = if stays { 403 } else { 204 };
        assert_eq!(own.delete(V).await.code(), code, "{what}");
        own.forgot_v(&what);
        if stays {
            assert_eq!(own.left(), ["V.mokuro"], "{what}");
            own.back();
            assert_eq!(own.delete(V).await.code(), 204, "{what}, again");
        }
        assert_eq!(own.on_disk(), W_ONLY, "{what}");
    }
}

/// A file that a listed archive has too is not what is left of another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_belongs_to_a_listed_archive_stays() {
    for (missing, beside, file) in [
        ("V.hayai.cbz", "V.cbz", "V.hayai.mokuro"),
        ("V.curated.cbz", "V.cbz", "V.curated.mokuro"),
        ("X.cbz", "X.zip", "X.mokuro"),
        ("X.cbz", "x.cbr", "X.webp"),
    ] {
        let own = Own::new();
        *own.env.hooks.there.lock() = Some(true);
        for name in [beside, file] {
            std::fs::write(own.lib.join("Z").join(name), b"{}").unwrap();
        }
        let r = own.delete(&format!("{Z}{missing}")).await;
        assert_eq!(r.code(), 204, "{missing}: {}", r.text());
        assert!(own.listed(file), "{missing} took {file}");
    }
    // Nor is a folder a file of a volume.
    let own = Own::corrected(true);
    std::fs::create_dir(own.lib.join("Z/X.mokuro")).unwrap();
    let r = own.delete(&format!("{Z}X.cbz")).await;
    assert_eq!(r.code(), 204, "{}", r.text());
    assert!(own.listed("X.mokuro"));
}

/// A volume of a series whose DELETE left its correction: the next DELETE takes that, one of
/// the series as well as one of the volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_that_left_a_correction_is_finished_by_the_next_try() {
    for next in [Z, V] {
        let own = Own::corrected(false);
        own.fails_at("remove", CORRECTIONS[0], io::ErrorKind::PermissionDenied);
        assert_eq!(own.delete(Z).await.code(), 403, "{next}");
        assert_eq!(own.on_disk(), CORRECTIONS, "{next}");
        for volume in ["V", "W"] {
            let forgot = format!("forget_volume_uuid Z/{volume}.cbz");
            assert!(own.env.hooks.has(&forgot), "{next}: {forgot}");
            assert!(!own.correction(volume).exists(), "{next}: {volume}");
        }
        assert!(!own.env.hooks.has("series_folder_removed Z"), "{next}");
        assert_eq!(own.delete(next).await.code(), 403, "{next}, still refused");
        own.back();
        let r = own.delete(next).await;
        assert_eq!(r.code(), 204, "{next}: {}", r.text());
        assert_eq!(own.on_disk(), Vec::<String>::new(), "{next}");
    }
}

/// A COPY replaces a volume with all that is its. When a correction stayed, the next COPY to
/// that name takes it first; one that may replace nothing, and one to a name where only
/// somebody else left something, takes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_left_a_correction_is_finished_by_the_next_try() {
    let own = Own::corrected(true);
    own.fails_at("remove", CORRECTIONS[0], io::ErrorKind::PermissionDenied);
    for _ in 0..2 {
        assert_eq!(own.copy(W, V, "T").await.code(), 403);
        assert!(!own.listed("V.cbz"));
        assert!(own.listed(CORRECTIONS[0]));
    }
    own.back();
    let r = own.copy(W, V, "T").await;
    assert_eq!(r.code(), 201, "{}", r.text());
    assert_eq!(own.on_disk(), ["V.cbz", "W.cbz", "W.mokuro", "W.webp"]);

    for (refused, overwrite) in [(true, "F"), (false, "T")] {
        let own = Own::corrected(true);
        if refused {
            own.fails_at("remove", CORRECTIONS[0], io::ErrorKind::PermissionDenied);
            assert_eq!(own.delete(V).await.code(), 403);
            own.back();
        } else {
            own.take_out(&["V.cbz"]);
        }
        let r = own.copy(W, V, overwrite).await;
        assert_eq!(r.code(), 201, "{overwrite}: {}", r.text());
        assert!(own.listed(CORRECTIONS[0]), "{overwrite}");
    }
}

/// A pool of disks can hold several copies of a file or a folder, and remove one of them for
/// each yes. It is not gone as long as one is there: that is an error, and the next try goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_stays_after_a_yes_is_not_gone() {
    let of_v = OF_V.map(|name| format!("{Z}{name}"));
    let of_the_volume = of_v.iter().map(|path| (V, path.as_str(), "DELETE"));
    let alone = of_v
        .iter()
        .map(|path| (path.as_str(), path.as_str(), "DELETE"));
    let replaced = of_v.iter().map(|path| (V, path.as_str(), "COPY"));
    let all = of_the_volume.chain(alone).chain(replaced);
    for (asked, stays, method) in all.chain([(Z, Z, "DELETE")]) {
        for copies in [2, 5] {
            let what = format!("{method} {asked}, {copies} copies of {stays}");
            let own = Own::corrected(true);
            let stays = own.lib.join(&stays["/mokuro-reader/".len()..]);
            let (at, mut left) = (stays.clone(), copies);
            own.when(move |op, p| {
                left -= (op == "really" && p == at) as usize;
                match op == "really" && p == at && left > 0 {
                    true => error(io::ErrorKind::Other),
                    false => Ok(()),
                }
            });
            // The corrections in the library folder are this account's.
            let mut ctx = own.env.ctx(Some("admin"));
            ctx.owns_cloud_root = true;
            for nth in 0.. {
                assert!(nth < copies, "{what}: it never ends");
                let r = match method {
                    "COPY" => own.copy(W, V, "T").await,
                    _ => {
                        let delete = request(method, asked, &[], b"");
                        own.env.send_ctx(ctx.clone(), delete).await
                    }
                };
                if r.status.is_success() {
                    break;
                }
                assert_eq!(r.code(), 503, "{what}: {}", r.text());
            }
            match method {
                "COPY" => assert_eq!(own.on_disk(), BARE_V, "{what}"),
                _ => assert!(!stays.exists(), "{what}"),
            }
        }
    }
}

/// A link in the library goes itself, as the volume, the text or the series of its name. What
/// it leads to is another one's and stays.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_goes_and_what_it_leads_to_stays() {
    use std::os::unix::fs::symlink;
    for to in ["W.cbz", "../series/vol1.cbz"] {
        for copy in [false, true] {
            let what = format!("to {to}, copied onto: {copy}");
            let own = Own::corrected(true);
            own.take_out(&["V.cbz"]);
            let link = own.lib.join("Z/V.cbz");
            symlink(to, &link).unwrap();
            let r = match copy {
                true => own.copy("/mokuro-reader/manga1.cbz", V, "T").await,
                false => own.delete(V).await,
            };
            assert_eq!(r.code(), 204, "{what}: {}", r.text());
            let left = if copy { &BARE_V[..] } else { &W_ONLY };
            assert_eq!(own.on_disk(), left, "{what}");
            assert!(!link.is_symlink(), "{what}");
            assert!(own.lib.join("Z").join(to).exists(), "{what}");
            own.forgot_v(&what);
        }
    }
    let own = Own::new();
    own.take_out(&["V.mokuro"]);
    symlink("W.mokuro", own.lib.join("Z/V.mokuro")).unwrap();
    let r = own.delete("/mokuro-reader/Z/V.mokuro").await;
    assert_eq!(r.code(), 204, "{}", r.text());
    let left = ["V.cbz", "V.webp", "W.cbz", "W.mokuro", "W.webp"];
    assert_eq!(own.on_disk(), left);

    let own = Own::new();
    let link = own.lib.join("L");
    symlink("Z", &link).unwrap();
    let r = own.delete("/mokuro-reader/L/").await;
    assert_eq!(r.code(), 204, "{}", r.text());
    assert!(!link.is_symlink());
    assert_eq!(own.on_disk(), ALL);
    symlink("Z", &link).unwrap();
    let onto = [("destination", "http://localhost:8080/mokuro-reader/L/")];
    let from = "/mokuro-reader/series/";
    let r = own.env.req(Some("admin"), "MOVE", from, &onto, b"").await;
    assert_eq!(r.code(), 204, "{}", r.text());
    assert!(!link.is_symlink() && link.join("vol1.cbz").exists());
    assert_eq!(own.on_disk(), ALL);

    // A folder is copied into the one that the link leads to, when nobody writes there.
    let own = Own::new();
    let link = own.lib.join("L");
    symlink("Z", &link).unwrap();
    let locks = own.env.dav.write_locks();
    locks.set_wait(std::time::Duration::ZERO);
    let writing = locks.try_lock(&own.lib.join("Z/V.cbz"));
    let r = own.copy(from, "/mokuro-reader/L/", "T").await;
    assert_eq!((r.code(), writing.is_some()), (423, true), "{}", r.text());
    assert_eq!(own.on_disk(), ALL);
    drop(writing);
    let r = own.copy(from, "/mokuro-reader/L/", "T").await;
    assert_eq!(r.code(), 204, "{}", r.text());
    assert!(link.is_symlink() && own.listed("vol1.cbz") && !own.listed("V.cbz"));
}

/// So does a link that leads to nothing in the library.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_to_nothing_goes_too() {
    use std::os::unix::fs::symlink;
    for to in ["gone/V.cbz", "W.cbz/V.cbz"] {
        for copy in [false, true] {
            let what = format!("to {to}, copied onto: {copy}");
            let own = Own::corrected(true);
            own.take_out(&["V.cbz"]);
            let link = own.lib.join("Z/V.cbz");
            symlink(to, &link).unwrap();
            let r = match copy {
                true => {
                    assert_eq!(own.copy(W, V, "F").await.code(), 412, "{what}");
                    own.copy(W, V, "T").await
                }
                false => own.delete(V).await,
            };
            assert_eq!(r.code(), 204, "{what}: {}", r.text());
            let left = if copy { &BARE_V[..] } else { &W_ONLY };
            assert_eq!(own.on_disk(), left, "{what}");
            assert!(!link.is_symlink(), "{what}");
            own.forgot_v(&what);
        }
        for name in ["Z/V.mokuro", "Z/V.webp", "Z/V.curated.mokuro", "L"] {
            let own = Own::new();
            let link = own.lib.join(name);
            let _ = std::fs::remove_file(&link);
            symlink(to, &link).unwrap();
            let r = own.delete(&format!("/mokuro-reader/{name}")).await;
            assert_eq!(r.code(), 204, "{name} to {to}: {}", r.text());
            assert!(!link.is_symlink(), "{name} to {to}");
            assert!(own.listed("V.cbz"), "{name} to {to}");
        }
    }
}

/// Windows has links of their own to folders.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_to_a_folder_that_is_not_there_goes_too() {
    for name in ["L", "Z/V.cbz", "Z/V.mokuro"] {
        let own = Own::new();
        let link = own.lib.join(name);
        let _ = std::fs::remove_file(&link);
        if std::os::windows::fs::symlink_dir("gone", &link).is_err() {
            eprintln!("skipped: this account may not make links");
            return;
        }
        let r = own.delete(&format!("/mokuro-reader/{name}")).await;
        assert_eq!(r.code(), 204, "{name}: {}", r.text());
        assert!(!link.is_symlink(), "{name}");
    }
}

/// "Deleted" is never said of a link that is there, whatever it leads to: one that came just
/// now, or a correction in the library folder.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_that_is_there_is_not_gone() {
    use std::os::unix::fs::symlink;
    for asked in [V, "/mokuro-reader/Z/V.mokuro"] {
        for nth in 0.. {
            assert!(nth < 40, "{asked}: it is looked for without end");
            let own = Own::corrected(true);
            own.take_out(&["V.cbz", "V.mokuro"]);
            let link = own.lib.join(&asked["/mokuro-reader/".len()..]);
            let (at, mut seen) = (link.clone(), 0);
            let came = Arc::new(AtomicBool::new(false));
            let comes = came.clone();
            own.when(move |op, p| {
                if op == "stat" && p == at {
                    if seen == nth {
                        symlink("gone", &at).unwrap();
                        comes.store(true, Ordering::SeqCst);
                    }
                    seen += 1;
                }
                Ok(())
            });
            let r = own.delete(asked).await;
            if !came.load(Ordering::SeqCst) {
                assert!(nth > 1, "{asked}: it was never looked for");
                break;
            }
            let went = !link.is_symlink();
            assert_eq!(
                r.status.is_success(),
                went,
                "{asked}, look {nth}: {}",
                r.text()
            );
            own.back();
            assert_eq!(own.delete(asked).await.code(), 204, "{asked}, look {nth}");
            assert!(!link.is_symlink(), "{asked}, look {nth}");
        }
    }
    let own = Own::corrected(true);
    own.take_out(&["V.cbz", CORRECTIONS[1]]);
    let link = own.lib.join("Z").join(CORRECTIONS[1]);
    symlink("gone", &link).unwrap();
    let mut ctx = own.env.ctx(Some("admin"));
    ctx.owns_cloud_root = true;
    let delete = request("DELETE", &format!("{Z}{}", CORRECTIONS[1]), &[], b"");
    unavailable(&own.env.send_ctx(ctx, delete).await, "a correction");
    assert!(link.is_symlink());
    assert_eq!(own.delete(V).await.code(), 204);
    assert!(!link.is_symlink());
}

/// A link that leads out of the library is refused in the same way whether something is there
/// or not: what it leads to can be on a disk that is away.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_out_of_the_library_is_refused_there_or_not() {
    use std::os::unix::fs::symlink;
    let text = "/mokuro-reader/Z/V.mokuro";
    let onto = "/mokuro-reader/L/";
    for through_another in [false, true] {
        for (method, asked) in [
            ("DELETE", V),
            ("DELETE", text),
            ("DELETE", onto),
            ("COPY", V),
            ("MOVE", V),
            ("MOVE", onto),
        ] {
            let codes = [true, false].map(async |there| {
                let what = format!("{method} {asked}, through another: {through_another}");
                let own = Own::new();
                let out = own.env.base.join("elsewhere");
                let link = own
                    .lib
                    .join(asked["/mokuro-reader/".len()..].trim_end_matches('/'));
                let _ = std::fs::remove_file(&link);
                match through_another {
                    true => {
                        symlink(&out, own.lib.join("other")).unwrap();
                        symlink(own.lib.join("other/it"), &link).unwrap();
                    }
                    false => symlink(out.join("it"), &link).unwrap(),
                }
                if there {
                    std::fs::create_dir(&out).unwrap();
                    match asked == onto {
                        true => std::fs::create_dir(out.join("it")).unwrap(),
                        false => std::fs::write(out.join("it"), cbz_bytes(1)).unwrap(),
                    }
                }
                let before = own.on_disk();
                let from = if asked == onto {
                    "/mokuro-reader/series/"
                } else {
                    W
                };
                let to = format!("http://localhost:8080{asked}");
                let to = [("destination", to.as_str())];
                let r = match method {
                    "DELETE" => own.delete(asked).await,
                    _ => own.env.req(Some("admin"), method, from, &to, b"").await,
                };
                assert!(link.is_symlink(), "{what}");
                assert_eq!(own.on_disk(), before, "{what}");
                assert_eq!(out.join("it").exists(), there, "{what}");
                own.remembers(&what);
                (what, r.code())
            });
            let [there, away] = codes;
            let ((what, there), (_, away)) = (there.await, away.await);
            let refused = if method == "DELETE" { 404 } else { 403 };
            assert_eq!((there, away), (refused, refused), "{what}");
        }
    }
}

/// A link that no request finds stays: a library's marker file, one that leads to it, and the
/// cloud folder owner's own file, by whichever way.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_that_no_request_finds_stays() {
    use std::os::unix::fs::symlink;
    let marker = ".mokuro-bunko.json";
    for (link, to, asked) in [
        (marker, "gone", marker),
        ("Z/X.cbz", "../.mokuro-bunko.json", "Z/X.cbz"),
        ("goals.json", "Z/V.mokuro", "L/goals.json"),
    ] {
        let own = Own::new();
        if link != marker {
            std::fs::write(own.lib.join(marker), b"{}").unwrap();
        }
        symlink(".", own.lib.join("L")).unwrap();
        let link = own.lib.join(link);
        symlink(to, &link).unwrap();
        let asked = format!("/mokuro-reader/{asked}");
        let r = own.delete(&asked).await;
        assert!(!r.status.is_success(), "{asked}: {}", r.code());
        assert!(link.is_symlink(), "{asked}");
        assert_eq!(
            own.on_disk().len(),
            ALL.len() + usize::from(link.ends_with("Z/X.cbz"))
        );
        own.remembers(&asked);
    }
}

/// An account that may change only its own corrections leaves the library's file of that name
/// alone, whatever comes or goes meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_for_an_own_correction_leaves_the_library_alone() {
    let asked = "/mokuro-reader/Z/V.edit.mokuro";
    let from = "/mokuro-reader/Z/V.edit-2.mokuro";
    let to = format!("http://localhost:8080{asked}");
    for method in ["DELETE", "COPY", "MOVE"] {
        for comes in [true, false] {
            for nth in 0.. {
                let what = format!("{method}, the archive comes: {comes}, at look {nth}");
                assert!(nth < 300, "{what}: it looks without end");
                let own = Own::new();
                let text = own.lib.join("Z/V.edit.mokuro");
                std::fs::write(&text, b"the library's").unwrap();
                let archive = own.lib.join("Z/V.edit.cbz");
                if !comes {
                    std::fs::write(&archive, cbz_bytes(1)).unwrap();
                }
                let correction = own.correction("V");
                let other = correction.with_file_name("V.edit-2.mokuro");
                std::fs::write(&other, b"the other").unwrap();
                let changed = Arc::new(AtomicBool::new(false));
                let (changes, series, mut seen) = (changed.clone(), own.lib.join("Z"), 0);
                own.when(move |op, p| {
                    if ["list", "stat"].contains(&op) && p.starts_with(&series) {
                        if seen == nth {
                            match comes {
                                true => std::fs::write(&archive, cbz_bytes(1)).unwrap(),
                                false => std::fs::remove_file(&archive).unwrap(),
                            }
                            changes.store(true, Ordering::SeqCst);
                        }
                        seen += 1;
                    }
                    Ok(())
                });
                let mut ctx = own.env.ctx(Some("other"));
                ctx.role = bunko_core::Role::Registered;
                ctx.personal_only = true;
                let req = match method {
                    "DELETE" => request(method, asked, &[], b""),
                    _ => request(method, from, &[("destination", &to)], b""),
                };
                let r = own.env.send_ctx(ctx, req).await;
                let there = std::fs::read(&text).ok();
                assert_eq!(
                    there.as_deref(),
                    Some(&b"the library's"[..]),
                    "{what}: {}",
                    r.code()
                );
                if r.status.is_success() {
                    let left = std::fs::read(&correction).ok();
                    let copied = (method != "DELETE").then_some(&b"the other"[..]);
                    assert_eq!(left.as_deref(), copied, "{what}");
                }
                if !changed.load(Ordering::SeqCst) {
                    assert!(nth > 3, "{what}: it was never looked for");
                    assert_eq!(r.status.is_success(), comes, "{what}: {}", r.text());
                    break;
                }
            }
        }
    }
}

/// A correction goes when Bunko knows that its archive is gone. When nobody can say, it stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_correction_stays_when_nobody_can_say_that_its_archive_is_gone() {
    for path in [V, Z] {
        let own = Own::corrected(true);
        let mut went = false;
        own.when(move |op, p| {
            went |= op == "removed" && p.ends_with("V.cbz");
            match went && op == "stat" && p.ends_with("V.cbz") {
                true => error(io::ErrorKind::PermissionDenied),
                false => Ok(()),
            }
        });
        unavailable(&own.delete(path).await, path);
        assert!(CORRECTIONS.iter().all(|c| own.listed(c)), "{path}");
        own.back();
        assert_eq!(own.delete(path).await.code(), 204, "{path}, again");
    }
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
                match path == V && !own.listed("V.cbz") {
                    true => own.forgot_v(&what),
                    false if path == V => own.remembers(&what),
                    false => {}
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
    // It is gone, and the storage is there.
    assert_eq!(own.delete(text).await.code(), 204);
    assert_eq!(
        own.on_disk(),
        ["V.cbz", "V.webp", "W.cbz", "W.mokuro", "W.webp"]
    );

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

    // What is named as a file of a volume, whether Bunko ever heard of that or not, is gone
    // when the library shows that its place is there. When nobody can say, only what belongs
    // to an archive that its folder does not list is.
    for (path, there, cannot_say) in [
        ("Z/X.mokuro", 204, 204),
        ("Z/X.mokuro.gz", 204, 204),
        ("Z/X.webp", 204, 204),
        ("Z/X.hayai.mokuro", 204, 204),
        ("Z/X.edit.mokuro", 204, 204),
        ("Z/X.cbz", 204, 404),
        ("Z/V.hayai.mokuro", 204, 404),
        ("None/X.mokuro", 204, 404),
        ("Z/X.jpg", 404, 404),
        ("None", 404, 404),
    ] {
        for (says, code) in [(true, there), (false, cannot_say)] {
            *own.env.hooks.there.lock() = Some(says);
            let r = own.delete(&format!("/mokuro-reader/{path}")).await;
            assert_eq!(r.code(), code, "{path}, {says}: {}", r.text());
        }
    }
}

/// "Not found" in the middle of a delete is no yes: the disk can have gone just then.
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

/// A volume that Bunko never had a record of is gone as well as any other, with what is left of
/// it, and nothing is forgotten. A folder that nobody knows was never there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_nobody_knew_is_gone_and_nothing_is_forgotten() {
    let own = Own::new();
    let never = "/mokuro-reader/Z/never.cbz";
    for (path, code) in [(never, 204), (NONE, 404)] {
        assert_eq!(own.delete(path).await.code(), code, "{path}");
    }
    own.take_out(&["V.cbz"]);
    own.env.hooks.know(&["Z/W.cbz"]);
    own.remembers("never there");
    assert_eq!(own.delete(V).await.code(), 204);
    own.remembers_all_but_deletes("no record");
    assert_eq!(own.on_disk(), W_ONLY);
}

/// Somebody removed a volume outside Bunko, and the rest of the library is there: its delete
/// counts, as often as it is asked for, and nothing of it is forgotten. What is left of it goes
/// with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_somebody_removed_counts_as_deleted() {
    for remote in [false, true] {
        let what = format!("elsewhere: {remote}");
        let own = Own::in_a(remote);
        *own.env.hooks.there.lock() = Some(true);
        own.take_out(&["V.cbz", "V.mokuro"]);
        let text = "/mokuro-reader/Z/V.mokuro";
        assert_eq!(own.delete(text).await.code(), 204, "{what}");
        own.remembers(&what);
        assert_eq!(own.on_disk(), ["V.webp", "W.cbz", "W.mokuro", "W.webp"]);
        for _ in 0..2 {
            for path in [V, text] {
                let r = own.delete(path).await;
                assert_eq!((r.code(), r.text()), (204, String::new()), "{what}, {path}");
            }
        }
        own.remembers_all_but_deletes(&what);
        assert_eq!(own.on_disk(), W_ONLY, "{what}");
    }
}

/// The same for a series with such a volume, in one request: what is there goes and is
/// forgotten, and the other volume keeps its records, as the series its owner. So does a
/// series that somebody removed whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_with_volumes_that_somebody_removed_goes_in_one_request() {
    for remote in [false, true] {
        let what = format!("elsewhere: {remote}");
        let own = Own::in_a(remote);
        *own.env.hooks.there.lock() = Some(true);
        own.take_out(&["W.cbz"]);
        let r = own.delete(Z).await;
        assert_eq!(r.code(), 204, "{what}: {}", r.text());
        assert!(!own.lib.join("Z").exists(), "{what}");
        own.forgot_v(&what);
        assert_eq!(own.deletes().len(), 1, "{what}");
        assert_eq!(own.deletes()[0].target_path, "/mokuro-reader/Z", "{what}");
        // Again, now that all of it is gone.
        assert_eq!(own.find(Z).await.code(), 207, "{what}");
        assert_eq!(own.delete(Z).await.code(), 204, "{what}, again");
        own.forgot_v(&what);
        assert_eq!(own.deletes().len(), 1, "{what}, again");

        let own = Own::in_a(remote);
        *own.env.hooks.there.lock() = Some(true);
        std::fs::remove_dir_all(own.lib.join("Z")).unwrap();
        assert_eq!(own.delete(Z).await.code(), 204, "{what}, whole");
        own.remembers(&what);
    }
}

/// What is known of the volumes by another spelling is asked for once, however many go, and
/// only for those that went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_spellings_are_forgotten_once_for_all_of_a_request() {
    let once = |own: &Own| {
        let mut calls = own.forgot();
        calls.retain(|call| call.starts_with("forget_other_spellings"));
        calls
    };
    let sorted = |call: &str| {
        let rels = call.trim_start_matches("forget_other_spellings ");
        let mut rels: Vec<_> = rels.split(", ").map(str::to_string).collect();
        rels.sort();
        rels
    };
    for (missing, breaks, rels) in [
        (true, false, "Z/U.cbz, Z/V.cbz"),
        (true, true, "Z/U.cbz"),
        (false, false, "Z"),
        (false, true, "Z/U.cbz, Z/W.cbz"),
    ] {
        let what = format!("one missing: {missing}, breaks off: {breaks}");
        let own = Own::new();
        *own.env.hooks.there.lock() = Some(true);
        std::fs::write(own.lib.join("Z/U.cbz"), cbz_bytes(1)).unwrap();
        if missing {
            own.take_out(&["W.cbz"]);
        }
        if breaks {
            own.fails_at("remove", "V.cbz", io::ErrorKind::PermissionDenied);
        }
        assert_eq!(own.delete(Z).await.code() == 204, !breaks, "{what}");
        assert_eq!(
            once(&own),
            [format!("forget_other_spellings {rels}")],
            "{what}"
        );
    }
    let own = Own::new();
    assert_eq!(own.delete(V).await.code(), 204);
    assert_eq!(once(&own), ["forget_other_spellings Z/V.cbz"]);
    // A series that replaces another one: by a MOVE that goes first, and then the names that
    // the volumes had; by a COPY file by file.
    let (moved, copied) = (vec!["Z", "Y/V.cbz, Y/W.cbz"], vec!["Z/V.cbz, Z/W.cbz"]);
    for (method, rels) in [("MOVE", moved), ("COPY", copied)] {
        let own = Own::new();
        std::fs::create_dir(own.lib.join("Y")).unwrap();
        for v in ["V", "W"] {
            std::fs::write(own.lib.join(format!("Y/{v}.cbz")), cbz_bytes(1)).unwrap();
        }
        let to = [("destination", Z)];
        let from = "/mokuro-reader/Y/";
        let r = own.env.req(Some("admin"), method, from, &to, b"").await;
        assert_eq!(r.code(), 204, "{method}: {}", r.text());
        let told: Vec<_> = once(&own).iter().map(|call| sorted(call)).collect();
        let rels: Vec<_> = rels.iter().map(|rels| sorted(rels)).collect();
        assert_eq!(told, rels, "{method}");
    }
}

/// Some of a series was removed outside Bunko, and the storage goes while the rest is
/// deleted: an error, and only what went is forgotten.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_that_somebody_took_from_and_that_loses_the_storage_is_an_error() {
    for (op, name, v_went) in [
        ("remove", "V.mokuro", false),
        ("remove", "V.cbz", false),
        // The folder cannot be looked at any more.
        ("removed", "V.cbz", true),
        ("tree", "Z", true),
    ] {
        for folder in LEFT {
            let what = format!("{op} {name}, empty folder left: {folder}");
            let own = Own::new();
            *own.env.hooks.there.lock() = Some(true);
            own.take_out(&["W.cbz"]);
            own.goes_at(op, name, folder);
            unavailable(&own.delete(Z).await, &what);
            match v_went {
                true => {
                    own.forgot_v(&what);
                    assert_eq!(own.deletes().len(), 1, "{what}");
                }
                false => own.remembers(&what),
            }
        }
    }
}

/// The disk comes back while a delete finds out whether the volume is gone, or goes: whenever
/// that is, "deleted" is said only when the volume is, and all that is left of one without its
/// archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disk_that_comes_or_goes_during_a_delete_makes_no_yes() {
    for (archive, comes) in [(true, true), (false, true), (false, false)] {
        let mut errors = 0;
        for nth in 0.. {
            assert!(nth < 60, "the library is listed without end");
            let own = Own::corrected(true);
            if !archive {
                own.take_out(&["V.cbz"]);
            }
            let all = own.on_disk();
            if comes {
                own.goes(true);
            }
            let (lib, away, hooks) = (own.lib.clone(), own.away.clone(), own.env.hooks.clone());
            let mut listings = 0;
            own.when(move |op, p| {
                if op == "list" && (p == lib || p == lib.join("Z")) {
                    if listings == nth && comes {
                        come_back(&lib, &away);
                    } else if listings == nth {
                        go(&lib, &away, true);
                        *hooks.there.lock() = Some(false);
                    }
                    listings += 1;
                }
                Ok(())
            });
            let code = own.delete(V).await.code();
            let what = format!("archive: {archive}, comes: {comes}, listing {nth}: {code}");
            if own.away.exists() == comes {
                break;
            }
            if code == 204 {
                assert_eq!(own.on_disk(), W_ONLY, "{what}");
            } else {
                assert_eq!(code, 503, "{what}");
                assert!(!comes || own.on_disk() == all, "{what}");
                own.remembers_all_but_deletes(&what);
                errors += 1;
            }
        }
        assert!(errors > 0 || !archive && comes, "it was never missed");
    }
}

/// What comes back, in its own spelling or in another letter case, its folder too, is there
/// all the same. Nobody hears that it is not there, either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_comes_back_in_another_letter_case_during_a_delete_is_not_gone() {
    for (path, respelled) in [V, "/mokuro-reader/Z/V.mokuro", Z]
        .into_iter()
        .flat_map(|path| [(path, false), (path, true)])
    {
        let mut errors = 0;
        for nth in 0.. {
            assert!(nth < 40, "{path}: the library is listed without end");
            let own = Own::new();
            own.goes(true);
            *own.env.hooks.there.lock() = Some(true);
            if respelled {
                for name in &ALL[..3] {
                    let other = own
                        .away
                        .join("Z")
                        .join(name.to_uppercase().replace('V', "v"));
                    std::fs::rename(own.away.join("Z").join(name), other).unwrap();
                }
                std::fs::rename(own.away.join("Z"), own.away.join("z")).unwrap();
            }
            let (lib, away) = (own.lib.clone(), own.away.clone());
            let mut listings = 0;
            own.when(move |op, p| {
                if op == "list" && p == lib {
                    if listings == nth {
                        come_back(&lib, &away);
                    }
                    listings += 1;
                }
                Ok(())
            });
            let what = format!("{path}, respelled: {respelled}, back at listing {nth}");
            let r = own.delete(path).await;
            if own.away.exists() {
                assert_eq!(r.code(), 204, "{what}: it never came back");
                break;
            }
            // It was back in time to be deleted.
            let went = !respelled && r.code() == 204;
            if went {
                let rel = path.strip_prefix("/mokuro-reader/").unwrap();
                assert!(!own.lib.join(rel).exists(), "{what}");
                continue;
            }
            unavailable(&r, &what);
            let series = own.lib.join(if respelled { "z" } else { "Z" });
            assert_eq!(names(&series).len(), ALL.len(), "{what}");
            own.remembers(&what);
            errors += 1;
        }
        assert!(errors > 1, "{path}: it came back unseen: {errors}");
    }
}

/// The same for a series that a volume was missing from: what comes back is not removed
/// unseen, whenever it does. Nor is anything else when it is back before the first file goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_comes_back_during_its_series_delete_is_not_lost() {
    let mut errors = 0;
    for nth in 0.. {
        assert!(nth < 40, "the series is touched without end");
        let own = Own::new();
        *own.env.hooks.there.lock() = Some(true);
        let (z, aside) = own.series_disk();
        std::fs::create_dir(&aside).unwrap();
        let of_v = &ALL[..3];
        for name in of_v {
            std::fs::rename(z.join(name), aside.join(name)).unwrap();
        }
        let back = Arc::new(AtomicBool::new(false));
        let went = Arc::new(AtomicBool::new(false));
        let (came, removing, mut steps) = (back.clone(), went.clone(), 0);
        let lib = own.lib.clone();
        own.when(move |op, p| {
            if op == "remove" && !came.load(Ordering::SeqCst) {
                removing.store(true, Ordering::SeqCst);
            }
            let looks = op == "list" && (p == z || p == lib);
            if z.exists() && (looks || op == "remove" && p.starts_with(&z)) {
                if steps == nth {
                    for name in &ALL[..3] {
                        std::fs::rename(aside.join(name), z.join(name)).unwrap();
                    }
                    came.store(true, Ordering::SeqCst);
                }
                steps += 1;
            }
            Ok(())
        });
        let r = own.delete(Z).await;
        if !back.load(Ordering::SeqCst) {
            assert_eq!(r.code(), 204, "{}", r.text());
            break;
        }
        let what = format!("back at step {nth}: {}", r.code());
        let forgot = own.forgot().join(", ");
        let v_went = forgot.contains("Z/V.cbz") || forgot.contains("under_prefix");
        if r.code() == 204 {
            // It was there before anybody missed it, so it went with its records.
            assert!(!own.lib.join("Z").exists() && v_went, "{what}: {forgot}");
        } else {
            assert_eq!(r.code(), 503, "{what}: {}", r.text());
            let left = own.on_disk();
            assert!(of_v.iter().all(|f| left.iter().any(|l| l == f)), "{what}");
            assert!(!v_went && own.correction("V").exists(), "{what}: {forgot}");
            if !went.load(Ordering::SeqCst) {
                assert_eq!(left, ALL, "{what}");
                own.remembers(&what);
            }
            errors += 1;
        }
    }
    assert!(errors > 1, "it came back unseen: {errors}");
}

/// What the library lists of a connected storage is of Bunko's last look: before "deleted" is
/// said of something that is not listed, the storage itself is asked for that very file,
/// folder or missing volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_storage_is_asked_itself_before_a_yes() {
    use io::ErrorKind::{AlreadyExists, TimedOut};
    let text = "/mokuro-reader/Z/V.mokuro";
    // What is deleted, what is not listed of the series, and what the storage is asked for.
    for (path, missing, known, asked) in [
        (V, &ALL[..3], true, "Z/V.cbz"),
        (V, &ALL[..3], false, "Z/V.cbz"),
        (text, &ALL[..3], true, "Z/V.mokuro"),
        (text, &ALL[..2], false, "Z/V.mokuro"),
        (Z, &ALL[..], true, "Z"),
        (Z, &ALL[..3], true, "Z/V.cbz"),
    ] {
        let what = format!("{path} without {missing:?}, known: {known}");
        let own = Own::in_a(true);
        *own.env.hooks.there.lock() = Some(true);
        if !known {
            own.env.hooks.know(&["Z/W.cbz"]);
        }
        own.take_out(missing);
        if missing == ALL {
            std::fs::remove_dir(own.lib.join("Z")).unwrap();
        }
        let left = own.on_disk();
        for answer in [AlreadyExists, TimedOut] {
            let what = format!("{what}, {answer:?}");
            own.fails_at("has", asked, answer);
            unavailable(&own.delete(path).await, &what);
            assert_eq!(own.on_disk(), left, "{what}");
            own.remembers(&what);
        }
        // It has something else.
        own.fails_at("has", "Z/U.cbz", AlreadyExists);
        let r = own.delete(path).await;
        assert_eq!(r.code(), 204, "{what}: {}", r.text());
    }
}

/// Mokuro Reader deletes a series that is not taken whole file by file, each archive first.
/// What belongs to the last one is gone with it, although a folder without an archive says
/// nothing about where its volumes are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_files_of_the_last_volume_are_gone_with_it() {
    let own = Own::new();
    *own.env.hooks.there.lock() = Some(false);
    for volume in ["V", "W"] {
        for file in ["cbz", "mokuro", "webp"] {
            let r = own.delete(&format!("{Z}{volume}.{file}")).await;
            assert_eq!(r.code(), 204, "{volume}.{file}: {}", r.text());
        }
    }
    assert_eq!(own.on_disk(), Vec::<String>::new());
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
    *own.env.hooks.there.lock() = Some(true);
    let (a, b) = tokio::join!(own.delete(V), own.delete(V));
    assert_eq!([a.code(), b.code()], [204, 204]);
    own.forgot_v("two deletes");
    // And of what is left of one.
    let own = Own::corrected(true);
    own.take_out(&["V.cbz"]);
    let (a, b) = tokio::join!(own.delete(V), own.delete(V));
    assert_eq!([a.code(), b.code()], [204, 204]);
    assert_eq!(own.on_disk(), W_ONLY);
    assert_eq!(own.deletes().len(), 4, "{:?}", own.deletes());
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

/// Nobody can say whether a volume that is missing was removed or is away: the series is
/// refused, and the rest goes one by one.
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
        (V, 204, 0),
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
/// is mounted on stays, whatever the system says about that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_mount_folder_counts_as_deleted() {
    use io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem, ResourceBusy};
    // Only the error shows it where the system does not tell of a disk.
    let kinds: &[_] = match cfg!(unix) {
        true => &[ResourceBusy, PermissionDenied, ReadOnlyFilesystem],
        false => &[ResourceBusy],
    };
    for kind in kinds {
        let what = format!("{kind:?}");
        let mounted = |own: &Own, busy: (&'static str, &'static str)| {
            let kind = *kind;
            own.when(move |op, p| match op {
                "device" if p.ends_with("Z") => error(io::ErrorKind::CrossesDevices),
                _ if op == busy.0 && p.ends_with(busy.1) => error(kind),
                _ => Ok(()),
            });
        };
        let own = Own::new();
        mounted(&own, ("rmdir", "Z"));
        let r = own.delete(Z).await;
        assert_eq!(r.code(), 204, "{what}: {}", r.text());
        assert!(own.lib.join("Z").exists(), "{what}");
        assert_eq!(own.on_disk(), Vec::<String>::new(), "{what}");
        own.forgot_series(&what);
        assert_eq!(own.delete(Z).await.code(), 204, "{what}, again");
        // With a file left in it, it does not.
        let own = Own::new();
        std::fs::write(own.lib.join("Z/notes.txt"), b"x").unwrap();
        mounted(&own, ("remove", "notes.txt"));
        assert!(own.delete(Z).await.code() >= 400, "{what}");
        assert_eq!(own.on_disk(), ["notes.txt"], "{what}");
        assert!(!own.env.hooks.has("series_folder_removed Z"), "{what}");
    }
}

/// A mounted folder that cannot be listed when its files went is an error.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_folder_that_cannot_be_listed_is_an_error() {
    let own = Own::new();
    let mut asked = false;
    own.when(move |op, p| match op {
        "device" if p.ends_with("Z") => error(io::ErrorKind::CrossesDevices),
        "rmdir" if p.ends_with("Z") => {
            asked = true;
            error(io::ErrorKind::PermissionDenied)
        }
        "list" if asked && p.ends_with("Z") => error(io::ErrorKind::Other),
        _ => Ok(()),
    });
    assert_eq!(own.delete(Z).await.code(), 403);
    assert!(!own.env.hooks.has("series_folder_removed Z"));
}

/// An empty folder that may not be removed is still there: the series keeps its records until
/// the folder goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_folder_that_stays_is_an_error() {
    for (kind, code) in [
        (io::ErrorKind::PermissionDenied, 403),
        (io::ErrorKind::ReadOnlyFilesystem, 500),
        // Elsewhere that is what shows a disk.
        #[cfg(target_os = "linux")]
        (io::ErrorKind::ResourceBusy, 503),
    ] {
        let own = Own::new();
        own.fails_at("rmdir", "Z", kind);
        for _ in 0..2 {
            assert_eq!(own.delete(Z).await.code(), code, "{kind:?}");
            assert!(own.lib.join("Z").exists(), "{kind:?}");
            assert!(!own.env.hooks.has("series_folder_removed Z"), "{kind:?}");
        }
        own.back();
        assert_eq!(own.delete(Z).await.code(), 204, "{kind:?}");
        assert!(!own.lib.join("Z").exists(), "{kind:?}");
        own.forgot_series("the next try");
    }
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
        assert_eq!(forgot.len(), 4, "{forgot:?}");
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

/// An upload that comes while another one makes that folder waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_waits_for_the_folder_that_another_one_makes() {
    let own = Own::new();
    own.goes(true);
    *own.env.hooks.slow_owner.lock() = std::time::Duration::from_millis(500);
    let body = cbz_bytes(2);
    let second = async {
        while !own.env.hooks.has("series_folder_created Z admin") {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        own.send("PUT", W, &body).await
    };
    assert_eq!(tokio::join!(own.send("PUT", V, &body), second), (201, 201));
}

/// Bunko cannot tell a library that was emptied from a disk that is away. Uploads into it
/// work all the same.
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
        assert_eq!(own.delete(V).await.code(), 204, "{name}, a third time");
        own.forgot_v(name);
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

/// COPY of a folder onto one whose disk goes, whenever that is: it says that it was copied only
/// when nothing that the source does not have is left on that disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_copy_whose_destination_goes_is_an_error() {
    let mut errors = 0;
    for nth in 0.. {
        assert!(nth < 80, "the destination is looked at without end");
        let own = Own::new();
        let (z, away) = own.series_disk();
        let (at, mut steps) = ((z.clone(), away.clone()), 0);
        own.when(move |o, p| {
            if o == "list" && p == at.0 || o == "removed" {
                if steps == nth {
                    go(&at.0, &at.1, true);
                }
                steps += 1;
            }
            Ok(())
        });
        let r = own.copy("/mokuro-reader/series/", Z, "T").await;
        if !away.exists() {
            assert_eq!(r.code(), 204, "{}", r.text());
            assert_eq!(names(&z), ["vol1.cbz"]);
            break;
        }
        let left = names(&away);
        let what = format!("gone at step {nth}: {} {left:?}", r.code());
        match r.status.is_success() {
            true => assert!(
                !left.iter().any(|name| ALL.contains(&name.as_str())),
                "{what}"
            ),
            false => errors += 1,
        }
    }
    assert!(errors > 2, "it was never missed: {errors}");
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

/// What is left of a volume is looked for below the library, however its path begins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_stays_in_the_library() {
    let own = Own::new();
    let outside = tempfile::tempdir().unwrap();
    let outside = std::fs::canonicalize(outside.path()).unwrap();
    std::fs::write(outside.join("V.mokuro"), b"{}").unwrap();
    let path = outside.join("V.cbz").to_string_lossy().replace('\\', "/");
    for path in [path.clone(), format!("/{path}"), format!("//{path}")] {
        let r = own.delete(&enc(&format!("/mokuro-reader/{path}"))).await;
        assert_eq!(names(&outside), ["V.mokuro"], "{path}: {}", r.code());
    }
    assert_eq!(own.on_disk(), ALL);
}
