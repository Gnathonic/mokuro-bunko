//! The looks for OCR files Bunko cannot use (`ocr::unusable`): which files block OCR,
//! what becomes of a damaged one and of one that cannot be read, what the admin reads
//! about them, and that OCR then makes the text again. On a library on this disk, and on
//! a connected folder and a cloud library, where nothing is renamed or deleted.
//!
//! A sidecar that holds [`BROKEN`] stands for one the disk fails on in mid-file: it is
//! the same for every user and on every host.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bunko_core::generations::{Generation, default_generation};
use bunko_db::Database;
use bunko_server::ocr::collect::{CollectRequest, Outcome};
use bunko_server::ocr::owed::{self, KnownPages};
use bunko_server::ocr::types::{DavLocks, FileFacts, Job, PathLocks, Stamp};
use bunko_server::ocr::unusable::{self, At, Looks};
use bunko_server::thumbs::SidecarCheck;
use bunko_store::{LibraryStore, LocalStore};
use serde_json::Value;

const GOOD: &[u8] = br#"{"version":"0.2.5","title":"S","volume":"V","volume_uuid":"new","ocr_engine":{"id":"hayai-nova","detector":"ppocr-manga","patch_budget":512},"pages":[{"img_path":"001.png","blocks":[]}]}"#;
const DAMAGED: &[u8] = br#"{"version":"0.2.5","pages":["#;
/// A text with a byte in it that is not UTF-8; its beginning and end are as they should be.
const BAD_BYTE: &[u8] = b"{\"pages\":[{\"blocks\":[{\"lines\":[\"a corr\xffction\"]}]}]}";
/// What a file holds that the disk cannot read ([`read`]).
const BROKEN: &[u8] = b"a bad sector, and a correction";

/// What the system says of a bad sector.
fn bad_sector() -> io::Error {
    io::Error::from_raw_os_error(if cfg!(windows) { 1117 } else { 5 })
}

/// [`unusable::read`] on a disk with bad sectors ([`BROKEN`]).
fn read(path: &Path) -> (SidecarCheck, Option<Stamp>) {
    let (check, stamp) = unusable::read(path);
    if std::fs::read(path).is_ok_and(|b| b.starts_with(BROKEN)) {
        return (SidecarCheck::Unreadable(bad_sector().to_string()), stamp);
    }
    (check, stamp)
}

/// How the notices word [`bad_sector`].
fn the_error() -> String {
    let text = bad_sector().to_string();
    let text = text.split(" (os error").next().unwrap();
    text.trim_end_matches('.').to_string()
}

/// How the notices word what is wrong with a [`BROKEN`] file.
fn broken() -> String {
    format!("cannot be read ({})", the_error())
}

/// What a folder listing does when it comes to a path.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// This folder cannot be listed at all.
    Closed,
    /// This folder was moved away since its parent was listed.
    Gone,
    /// The listing fails here, with the entries before it given.
    Fails,
    /// The listing leaves this entry out and says nothing.
    LeftOut,
}

/// A library on this disk whose listings fail where a test says.
struct FaultyDisk {
    disk: LocalStore,
    faults: Mutex<HashMap<PathBuf, Fault>>,
    /// What another program does once, between the last look at a file and what is done
    /// with it.
    meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    remote: bool,
}

impl FaultyDisk {
    /// Mounted at `root` while the guard lives.
    fn mount(root: PathBuf, remote: bool) -> (Arc<FaultyDisk>, bunko_store::MountGuard) {
        let disk = Arc::new(FaultyDisk {
            disk: LocalStore::new(root),
            faults: Mutex::default(),
            meanwhile: Mutex::default(),
            remote,
        });
        (disk.clone(), bunko_store::mount(disk))
    }

    fn run_meanwhile(&self) {
        if let Some(f) = self.meanwhile.lock().unwrap().take() {
            f();
        }
    }

    fn set(&self, path: PathBuf, fault: Option<Fault>) {
        let mut faults = self.faults.lock().unwrap();
        match fault {
            Some(fault) => faults.insert(path, fault),
            None => faults.remove(&path),
        };
    }
}

impl LibraryStore for FaultyDisk {
    fn read_dir(&self, p: &Path) -> io::Result<bunko_store::ReadDir> {
        let faults = self.faults.lock().unwrap().clone();
        match faults.get(p) {
            Some(Fault::Closed) => return Err(bad_sector()),
            Some(Fault::Gone) => return Err(io::ErrorKind::NotFound.into()),
            _ => {}
        }
        let mut entries: Vec<_> = self.disk.read_dir(p)?.collect();
        entries.sort_by_key(|e| e.as_ref().unwrap().file_name());
        let mut out = Vec::new();
        for entry in entries {
            match faults.get(&entry.as_ref().unwrap().path()) {
                Some(Fault::Fails) => {
                    out.push(Err(bad_sector()));
                    break;
                }
                Some(Fault::LeftOut) => {}
                _ => out.push(entry),
            }
        }
        Ok(bunko_store::ReadDir::Remote(out.into_iter()))
    }

    fn root(&self) -> &Path {
        self.disk.root()
    }
    fn caps(&self) -> bunko_store::Caps {
        bunko_store::Caps {
            remote: self.remote,
            ..self.disk.caps()
        }
    }
    fn metadata(&self, p: &Path) -> io::Result<bunko_store::Meta> {
        self.disk.metadata(p)
    }
    fn symlink_metadata(&self, p: &Path) -> io::Result<bunko_store::Meta> {
        let found = self.disk.symlink_metadata(p);
        if p.extension().is_some_and(|x| x == "unreadable") {
            self.run_meanwhile();
        }
        found
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.disk.canonicalize(p)
    }
    fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
        self.disk.read_link(p)
    }
    fn open(&self, p: &Path) -> io::Result<bunko_store::File> {
        self.disk.open(p)
    }
    fn local_path(
        &self,
        p: &Path,
        expect: Option<&bunko_store::Version>,
    ) -> io::Result<bunko_store::LocalPath> {
        self.disk.local_path(p, expect)
    }
    fn open_with(&self, p: &Path, o: &bunko_store::OpenOptions) -> io::Result<bunko_store::File> {
        self.disk.open_with(p, o)
    }
    fn publish(
        &self,
        staged: &Path,
        dest: &Path,
        w: &bunko_store::WriteIntent,
    ) -> io::Result<bunko_store::Published> {
        self.disk.publish(staged, dest, w)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.disk.rename(from, to)
    }
    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
        self.disk.copy(from, to)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.run_meanwhile();
        self.disk.remove_file(p)
    }
    fn remove_dir(&self, p: &Path) -> io::Result<()> {
        self.disk.remove_dir(p)
    }
    fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
        self.disk.remove_dir_all(p)
    }
    fn create_dir(&self, p: &Path) -> io::Result<()> {
        self.disk.create_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.disk.create_dir_all(p)
    }
    fn watch(&self, sink: bunko_store::WatchSink) -> io::Result<bunko_store::WatchGuard> {
        self.disk.watch(sink)
    }
}

fn gzipped(text: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(text).unwrap();
    gz.finish().unwrap()
}

/// A volume archive of `pages` pages.
fn cbz(pages: usize) -> Vec<u8> {
    let names: Vec<String> = (1..=pages).map(|n| format!("{n:03}.png")).collect();
    cbz_of(&names)
}

/// A volume archive with these images.
fn cbz_of(names: &[String]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("info.txt", options).unwrap();
    for name in names {
        zip.start_file(name.as_str(), options).unwrap();
        zip.write_all(b"not really an image").unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn layer(id: &str, name: &str) -> Generation {
    let mut row = default_generation(id);
    row.name = name.into();
    row.primary = false;
    row
}

/// The main model, the layer `fast`, and the disabled layer `slow`.
fn rows() -> Vec<Generation> {
    let mut slow = layer("g-3", "slow");
    slow.enabled = false;
    vec![default_generation("g-1"), layer("g-2", "fast"), slow]
}

/// A library on this disk, and the looks at it.
struct Env {
    dir: tempfile::TempDir,
    db: Arc<Database>,
    dav: bunko_dav::PathWriteLocks,
    /// A look that has no database.
    without_db: bool,
    /// Whether OCR can run.
    ocr: Rc<Cell<bool>>,
    rows: Vec<Generation>,
    looks: Looks,
    /// The files that left their name, or could be read again.
    changed: RefCell<Vec<String>>,
    disk: Arc<FaultyDisk>,
    _mounts: [bunko_store::MountGuard; 2],
}

impl Env {
    fn new(rows: Vec<Generation>) -> Env {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("library/S")).unwrap();
        let db = Arc::new(Database::open(dir.path().join("mokuro.db")).unwrap());
        let (disk, library) = FaultyDisk::mount(dir.path().join("library"), false);
        // A store of this disk is asked only while a remote one is mounted somewhere.
        let (_, elsewhere) = FaultyDisk::mount(dir.path().join("elsewhere"), true);
        Env {
            _mounts: [library, elsewhere],
            disk,
            dir,
            db,
            dav: Default::default(),
            without_db: false,
            ocr: Rc::new(Cell::new(true)),
            rows,
            looks: Looks::default(),
            changed: RefCell::default(),
        }
    }

    /// With the main model alone, and one-page volumes `S/<name>.cbz`.
    fn of(volumes: &[&str]) -> Env {
        let e = Env::new(vec![default_generation("g-1")]);
        for name in volumes {
            e.write(&format!("S/{name}.cbz"), &cbz(1));
        }
        e
    }

    fn library(&self) -> PathBuf {
        self.dir.path().join("library")
    }

    fn lib(&self, rel: &str) -> PathBuf {
        self.library().join(rel)
    }

    fn fault(&self, rel: &str, fault: impl Into<Option<Fault>>) {
        self.disk.set(self.lib(rel), fault.into());
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        std::fs::create_dir_all(self.lib(rel).parent().unwrap()).unwrap();
        std::fs::write(self.lib(rel), bytes).unwrap();
    }

    /// Other bytes in the same file, at the same time (what a repaired disk reads).
    fn rewrite(&self, rel: &str, bytes: &[u8]) {
        let was = std::fs::metadata(self.lib(rel)).unwrap();
        std::fs::write(self.lib(rel), bytes).unwrap();
        self.date(rel, was.modified().unwrap());
    }

    fn date(&self, rel: &str, at: SystemTime) {
        let file = std::fs::File::options().write(true).open(self.lib(rel));
        file.unwrap().set_modified(at).unwrap();
    }

    fn hour_old(&self, rel: &str) {
        self.date(rel, SystemTime::now() - Duration::from_secs(3600));
    }

    /// `rel` is what Bunko wrote, and nothing has changed it: its row is as old as it is.
    fn own(&self, rel: &str) {
        let date = std::fs::metadata(self.lib(rel)).unwrap();
        let date = date.modified().unwrap();
        self.written(rel, date);
    }

    /// The row of `rel` says that Bunko wrote it at `at`.
    fn written(&self, rel: &str, at: SystemTime) {
        let row = bunko_db::OcrSidecar {
            sidecar_path: rel.into(),
            generation_id: "g-1".into(),
            ..Default::default()
        };
        self.db.record_ocr_sidecar(&row).unwrap();
        let at = at.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        let db = rusqlite::Connection::open(self.dir.path().join("mokuro.db")).unwrap();
        let set = "UPDATE ocr_sidecars SET written_at = datetime(?, 'unixepoch') \
                   WHERE sidecar_path = ?";
        let rows = db.execute(set, (at.as_secs() as i64, rel)).unwrap();
        assert_eq!(rows, 1);
    }

    fn look_as(
        &mut self,
        start: bool,
        check: &dyn Fn(&Path) -> (SidecarCheck, Option<Stamp>),
    ) -> usize {
        let locks: PathLocks = Arc::new(DavLocks(self.dav.clone()));
        let library = self.library();
        let changed = |path: &Path| {
            let rel = path.strip_prefix(&library).unwrap().to_string_lossy();
            self.changed.borrow_mut().push(rel.replace('\\', "/"));
        };
        let at = At {
            library: &library,
            db: (!self.without_db).then_some(&*self.db),
            locks: &locks,
            rows: &self.rows,
            changed: &changed,
            ocr: &|| self.ocr.get(),
            check,
        };
        self.looks.look(&at, start)
    }

    /// One of the looks while Bunko runs.
    fn look(&mut self) -> usize {
        self.look_as(false, &read)
    }

    /// The look at a start: nothing is known from before.
    fn start(&mut self) -> usize {
        self.looks = Looks::default();
        self.look_as(true, &read)
    }

    /// `(severity, text, hint)` of each notice.
    fn notices(&self) -> Vec<(String, String, String)> {
        let word = |p: &Value, key: &str| p[key].as_str().unwrap().to_string();
        let problems = self.looks.problems();
        problems
            .iter()
            .map(|p| (word(p, "severity"), word(p, "text"), word(p, "hint")))
            .collect()
    }

    /// The one notice, as the page shows it.
    #[track_caller]
    fn notice(&self) -> String {
        let notices = self.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        format!("{}: {} — {}", notices[0].0, notices[0].1, notices[0].2)
    }

    fn names(&self, folder: &str) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.lib(folder))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The models `rel` is owed text from.
    fn owed(&self, rel: &str) -> Vec<String> {
        let known = KnownPages::new();
        let index = owed::walk(&self.library(), &self.rows, &FileFacts, None, &known);
        let volume = index.volumes.get(rel);
        volume.map_or(Vec::new(), |v| {
            v.rows.iter().map(|r| r.to_string()).collect()
        })
    }

    /// OCR hands in a result for `rel`.
    fn install(&self, rel: &str, row: usize) -> Outcome {
        let work = self.dir.path().join(".processing/s-1");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("result.mokuro"), GOOD).unwrap();
        let row = self.rows[row].clone();
        let request = CollectRequest {
            job: Job::new(rel, &row.id),
            rows: self.rows.clone(),
            row,
            library: self.library(),
            inbox: self.dir.path().join("inbox"),
            result: work.join("result.mokuro"),
            expected_sha256: None,
            stamp: None,
            machine: "local".into(),
            account: None,
            runner_build: None,
            pages: Some(1),
            failed_pages: Some(0),
            generator: "mokuro-bunko test".into(),
            db: Some(self.db.clone()),
            facts: Arc::new(FileFacts),
            locks: Arc::new(DavLocks(self.dav.clone())),
            sid: "s-1".into(),
            claim: "c-1".into(),
            congestion: None,
            upgrade: None,
        };
        bunko_server::ocr::collect::run(request).outcome
    }

    fn json(&self, rel: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.lib(rel)).unwrap()).unwrap()
    }
}

const WAITS: &str = "OCR for it waits until the file is repaired or moved out of the library. It may hold corrections, so keep a copy before you delete it.";
const RENAMED: &str = "warn: 1 OCR file could not be used, so Bunko renamed it — OCR can make this text again. Any corrections are in the renamed file only. Bunko never deletes it or puts it back. To put it back once it is repaired, move the new file out of the library and take .unreadable off its name.";
const RENAMED_SOME: &str = "OCR can make this text again. Any corrections are in the renamed files only. Bunko never deletes them or puts them back. To put one back once it is repaired, move the new file out of the library and take .unreadable off its name.";
const KEPT: &str = "warn: 1 damaged OCR file may hold corrections, so Bunko keeps it — It does not hold up OCR. Repair it, or move it out of the library.";
const KEPT_SOME: &str = "They do not hold up OCR. Repair them, or move them out of the library.";

fn blocks(file: &str) -> String {
    format!("fail: 1 file blocks OCR: Bunko cannot use it — {WAITS}\n{file}")
}

// 1.

/// A file that cannot be read is shown from the first look, kept for three and renamed at
/// the fourth. The volume then counts as having no text, and gets it under the same id.
#[test]
fn a_file_that_cannot_be_read_is_renamed_and_ocr_makes_it_again() {
    let mut e = Env::of(&["V"]);
    e.write("S/V.mokuro", BROKEN);
    e.db.remember_volume_uuid("S/V.cbz", "uuid-v").unwrap();
    e.db.record_ocr_sidecar(&bunko_db::OcrSidecar {
        sidecar_path: "S/V.mokuro".into(),
        volume_key: "S/V.cbz".into(),
        generation_id: "g-1".into(),
        ..Default::default()
    })
    .unwrap();
    let shown = blocks(&format!(
        "S/V.mokuro: {}. Bunko renames it if this stays so.",
        broken()
    ));
    for look in 1..=3 {
        if look == 1 {
            e.start()
        } else {
            e.look()
        };
        assert_eq!(e.notice(), shown, "look {look}");
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro"]);
        assert!(e.owed("S/V.cbz").is_empty());
    }
    assert!(e.changed.borrow().is_empty());
    e.look();
    assert_eq!(e.names("S"), ["V.cbz", "V.mokuro.unreadable"]);
    assert_eq!(
        std::fs::read(e.lib("S/V.mokuro.unreadable")).unwrap(),
        BROKEN
    );
    assert_eq!(*e.changed.borrow(), ["S/V.mokuro"]);
    assert!(e.db.get_ocr_sidecar("S/V.mokuro").unwrap().is_none());
    let renamed = format!("{RENAMED}\nS/V.mokuro.unreadable: {}.", broken());
    assert_eq!(e.notice(), renamed);

    assert_eq!(e.owed("S/V.cbz"), ["g-1"]);
    let made = e.install("S/V.cbz", 0);
    assert_eq!(made, Outcome::Installed(e.lib("S/V.mokuro")));
    assert_eq!(e.json("S/V.mokuro")["volume_uuid"], "uuid-v");
    assert!(e.owed("S/V.cbz").is_empty());
    e.look();
    assert_eq!(e.notice(), renamed);

    // The new one breaks too: the name is taken.
    e.write("S/V.mokuro", BROKEN);
    for _ in 0..4 {
        e.look();
    }
    let names = ["V.cbz", "V.mokuro.unreadable", "V.mokuro.unreadable-2"];
    assert_eq!(e.names("S"), names);
}

/// A renamed file is never written over: when the folder's listing fails before it comes
/// to the name, or leaves it out, the name is not taken for free.
#[test]
fn a_renamed_file_is_never_replaced() {
    let mut e = Env::of(&["V"]);
    e.write("S/V.mokuro.unreadable", b"the first one, with corrections");
    e.write("S/V.mokuro", BROKEN);
    for _ in 0..3 {
        e.look();
    }
    let disk = e.disk.clone();
    let taken = e.lib("S/V.mokuro.unreadable");
    // The disk fails once the look has listed the folder and reads the file.
    let failing = |fault: Fault| {
        let (disk, taken) = (disk.clone(), taken.clone());
        move |path: &Path| {
            disk.set(taken.clone(), Some(fault));
            read(path)
        }
    };
    let first = |e: &Env| std::fs::read(e.lib("S/V.mokuro.unreadable")).unwrap();
    e.look_as(false, &failing(Fault::Fails));
    assert_eq!(first(&e), b"the first one, with corrections");
    assert_eq!(std::fs::read(e.lib("S/V.mokuro")).unwrap(), BROKEN);
    let hint = &e.notices()[0].2;
    let said = format!("and cannot be renamed ({}).", the_error());
    assert!(hint.ends_with(&said), "{hint}");

    e.fault("S/V.mokuro.unreadable", None);
    e.look_as(false, &failing(Fault::LeftOut));
    assert_eq!(first(&e), b"the first one, with corrections");
    let second = std::fs::read(e.lib("S/V.mokuro.unreadable-2")).unwrap();
    assert_eq!(second, BROKEN);
    assert!(!e.lib("S/V.mokuro").exists());
}

/// The same for a compressed file, one in another spelling and an enabled model's layer,
/// and never for a layer that blocks nothing.
#[test]
fn only_the_files_that_block_ocr_are_renamed() {
    let mut e = Env::new(rows());
    for volume in ["V", "W", "X"] {
        e.write(&format!("S/{volume}.cbz"), &cbz(1));
    }
    // Taken, in another spelling.
    e.write("S/W.MOKURO.unreadable", GOOD);
    let broken = ["V.fast.mokuro.gz", "W.mokuro", "X.MOKURO"];
    let others = [
        "V.curated.mokuro",
        "V.edit.mokuro",
        "V.notes.mokuro",
        "V.slow.mokuro",
        "gone.mokuro",
    ];
    for name in broken.iter().chain(&others) {
        e.write(&format!("S/{name}"), BROKEN);
    }
    e.write("S/V.mokuro.gz", &gzipped(GOOD));
    e.start();
    for _ in 0..3 {
        assert!(e.notices()[0].1.starts_with("3 files block OCR"));
        e.look();
    }
    let names = e.names("S");
    for name in broken {
        assert!(!names.iter().any(|n| n == name), "{names:?}");
    }
    for name in others.into_iter().chain([
        "V.mokuro.gz",
        "V.fast.mokuro.gz.unreadable",
        "W.MOKURO.unreadable",
        "W.mokuro.unreadable-2",
        "X.MOKURO.unreadable",
    ]) {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
    assert_eq!(e.owed("S/V.cbz"), ["g-2"]);
    let made = e.install("S/V.cbz", 1);
    assert!(matches!(made, Outcome::Installed(_)), "{made:?}");
    assert_eq!(e.notices().len(), 1, "{:?}", e.notices());
}

/// Which file is a volume's is decided by the one name rule here too: `STRASSE.MOKURO` is
/// `Straße.cbz`'s, and a layer's id may be in capitals. The new name keeps the spelling, and
/// is known for one in any spelling of its ending.
#[test]
fn a_file_in_any_spelling_of_its_volume_is_renamed() {
    let mut e = Env::new(rows());
    e.write("S/Straße.cbz", &cbz(1));
    e.write("S/STRASSE.MOKURO", BROKEN);
    e.write("S/straße.FAST.mokuro.GZ", BROKEN);
    assert!(e.owed("S/Straße.cbz").is_empty());
    e.start();
    for _ in 0..3 {
        assert!(e.notices()[0].1.starts_with("2 files block OCR"));
        e.look();
    }
    let mut names = [
        "STRASSE.MOKURO.unreadable",
        "Straße.cbz",
        "straße.FAST.mokuro.GZ.unreadable",
    ];
    names.sort();
    assert_eq!(e.names("S"), names);
    assert_eq!(e.owed("S/Straße.cbz"), ["g-1", "g-2"]);
    for row in [0, 1] {
        let made = e.install("S/Straße.cbz", row);
        assert!(matches!(made, Outcome::Installed(_)), "{made:?}");
    }
    assert!(e.owed("S/Straße.cbz").is_empty());
    e.write("S/W.mokuro.UNREADABLE-2", GOOD);
    e.start();
    let hint = &e.notices()[0].2;
    assert!(
        hint.contains("\nS/W.mokuro.UNREADABLE-2: can be read again."),
        "{hint}"
    );
}

// 2.

/// A file that can be read again before the fourth look stays where it is, and its series
/// is compiled again. One with a new size or time starts its tries again.
#[test]
fn a_file_that_is_readable_again_stays() {
    let mut e = Env::of(&["V", "W"]);
    e.write("S/V.mokuro", BROKEN);
    e.write("S/W.mokuro", BROKEN);
    e.start();
    e.look();
    e.look();
    e.rewrite("S/V.mokuro", GOOD);
    e.write("S/W.mokuro", &[BROKEN, b"!"].concat());
    for _ in 0..3 {
        e.look();
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro", "W.cbz", "W.mokuro"]);
        assert!(e.notice().contains("S/W.mokuro: "), "{}", e.notice());
    }
    assert_eq!(*e.changed.borrow(), ["S/V.mokuro"]);
    e.look();
    let names = ["V.cbz", "V.mokuro", "W.cbz", "W.mokuro.unreadable"];
    assert_eq!(e.names("S"), names);
}

// 3.

/// A damaged file that is Bunko's own output, as Bunko wrote it: gone at once at a start
/// when nobody has changed it lately, else after four looks with the same size and time.
#[test]
fn a_damaged_file_of_bunkos_own_is_deleted() {
    let mut e = Env::of(&["V", "W", "X"]);
    let names = ["V.mokuro", "W.mokuro", "X.mokuro", "X.fast.mokuro"];
    for name in names {
        e.write(&format!("S/{name}"), DAMAGED);
    }
    e.hour_old("S/V.mokuro");
    // A clock that was wrong when it was written.
    e.date("S/X.mokuro", SystemTime::now() + Duration::from_secs(86400));
    for name in names {
        e.own(&format!("S/{name}"));
    }
    assert_eq!(e.start(), 1);
    assert_eq!(e.owed("S/V.cbz"), ["g-1"]);
    let notice = &e.notices()[0];
    assert_eq!(notice.1, "2 files block OCR: Bunko cannot use them");
    assert!(
        notice
            .2
            .ends_with("S/W.mokuro: damaged. Bunko deletes it if this stays so.\nS/X.mokuro: damaged. Bunko deletes it if this stays so.")
    );
    assert_eq!(e.look() + e.look(), 0);
    // The one that blocks nothing, too: the start left it.
    assert_eq!(e.look(), 3);
    assert_eq!(e.names("S"), ["V.cbz", "W.cbz", "X.cbz"]);
    assert!(e.notices().is_empty());

    // One that arrives while Bunko runs, and grows: it is still being written.
    let mut text = DAMAGED.to_vec();
    for _ in 0..6 {
        text.push(b' ');
        e.write("S/V.mokuro", &text);
        e.own("S/V.mokuro");
        assert_eq!(e.look(), 0);
    }
    assert_eq!(e.look() + e.look(), 0);
    assert!(e.lib("S/V.mokuro").exists());
    assert_eq!(e.look(), 1);
    assert!(!e.lib("S/V.mokuro").exists());
}

/// A damaged file that may hold corrections and blocks OCR is renamed, at the same times:
/// one without a row, and one that is not as Bunko wrote it. Its content stays whole, and
/// OCR makes the text again.
#[test]
fn a_damaged_file_that_may_hold_corrections_is_renamed() {
    let day = Duration::from_secs(86400);
    let volumes = ["A", "B", "C", "D", "E", "F"];
    for start in [true, false] {
        let mut e = Env::of(&volumes);
        // Nobody's row; one changed a little later; a copy that kept its own, older date.
        let names = [
            "A.mokuro",
            "B.mokuro.gz",
            "C.MOKURO",
            "D.mokuro",
            "E.mokuro",
        ];
        for name in names {
            let file = format!("S/{name}");
            e.write(&file, DAMAGED);
            if start {
                e.hour_old(&file);
            }
        }
        let date = std::fs::metadata(e.lib("S/D.mokuro")).unwrap();
        let date = date.modified().unwrap();
        e.written("S/D.mokuro", date - Duration::from_secs(10));
        e.written("S/E.mokuro", date + day);
        // What Bunko wrote, and the disk reads otherwise now.
        let made = e.install("S/F.cbz", 0);
        assert_eq!(made, Outcome::Installed(e.lib("S/F.mokuro")));
        e.rewrite("S/F.mokuro", DAMAGED);
        assert!(
            volumes
                .iter()
                .all(|v| e.owed(&format!("S/{v}.cbz")).is_empty())
        );

        let mut removed = if start { e.start() } else { 0 };
        for _ in 0..if start { 0 } else { 3 } {
            assert_eq!(e.look(), 0);
            let notice = &e.notices()[0];
            assert_eq!(notice.1, "6 files block OCR: Bunko cannot use them");
            assert!(
                notice
                    .2
                    .contains("S/A.mokuro: damaged. Bunko renames it if")
            );
        }
        for _ in 0..4 {
            removed += e.look();
        }
        assert_eq!(removed, 1);
        for name in names {
            assert!(!e.lib(&format!("S/{name}")).exists(), "{name}");
            let kept = std::fs::read(e.lib(&format!("S/{name}.unreadable")));
            assert_eq!(kept.unwrap(), DAMAGED, "{name}");
            assert!(
                e.db.get_ocr_sidecar(&format!("S/{name}"))
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            e.names("S").len(),
            volumes.len() + names.len(),
            "F's is gone"
        );
        assert_eq!(e.changed.borrow().len(), volumes.len());
        for volume in volumes {
            let volume = format!("S/{volume}.cbz");
            assert_eq!(e.owed(&volume), ["g-1"]);
            let made = e.install(&volume, 0);
            assert!(matches!(made, Outcome::Installed(_)), "{made:?}");
        }
        for again in [false, true] {
            if again {
                e.start();
            }
            let notices = e.notices();
            assert_eq!(notices.len(), 1, "{notices:?}");
            let said = "5 OCR files could not be used, so Bunko renamed them";
            assert_eq!(notices[0].1, said);
            let hint = &notices[0].2;
            assert!(hint.starts_with(&format!("{RENAMED_SOME}\nS/A.mokuro.unreadable: damaged.")));
            assert!(
                hint.ends_with("\nS/E.mokuro.unreadable: damaged."),
                "{hint}"
            );
        }
    }
}

/// A folder moved over WebDAV takes the rows along, and neither the files' dates nor the
/// rows' change: what is Bunko's own stays so.
#[test]
fn a_moved_folder_keeps_what_is_bunkos_own() {
    let mut e = Env::of(&["V"]);
    e.write("S/V.mokuro", DAMAGED);
    e.hour_old("S/V.mokuro");
    e.own("S/V.mokuro");
    std::fs::rename(e.lib("S"), e.lib("T")).unwrap();
    e.db.rename_ocr_sidecars_under_prefix("S", "T").unwrap();
    assert_eq!(e.start(), 1);
    assert_eq!(e.names("T"), ["V.cbz"]);
}

/// Without a database nothing is known to be Bunko's own: nothing is deleted.
#[test]
fn without_a_database_no_damaged_file_is_deleted() {
    let mut e = Env::of(&["V"]);
    for file in ["S/V.mokuro", "S/V.edit.mokuro"] {
        e.write(file, DAMAGED);
        e.hour_old(file);
        e.own(file);
    }
    e.without_db = true;
    assert_eq!(e.start(), 0);
    let names = ["V.cbz", "V.edit.mokuro", "V.mokuro.unreadable"];
    assert_eq!(e.names("S"), names);
    assert_eq!(e.owed("S/V.cbz"), ["g-1"]);
}

/// A restart starts the tries again: one changed lately is renamed after four looks since.
#[test]
fn a_restart_starts_the_tries_again() {
    for text in [DAMAGED, BAD_BYTE] {
        let mut e = Env::of(&["V"]);
        e.write("S/V.mokuro", text);
        for _ in 0..3 {
            e.look();
        }
        e.start();
        for _ in 0..3 {
            assert_eq!(e.names("S"), ["V.cbz", "V.mokuro"]);
            e.look();
        }
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro.unreadable"]);
    }
}

/// A damaged file that may hold corrections and blocks nothing stays where it is, under its
/// own name. The page shows it from the look at start on, until it is repaired or gone.
#[test]
fn damaged_corrections_stay_and_are_shown() {
    let mut e = Env::new(rows());
    e.write("S/V.cbz", &cbz(1));
    e.write("S/V.mokuro", GOOD);
    e.write("S/V.fast.mokuro", GOOD);
    let kept = [
        "S/V.curated.mokuro",
        "S/V.edit.mokuro",
        "S/V.notes.MOKURO",
        "S/V.slow.mokuro.gz",
        "S/gone.mokuro",
    ];
    for file in kept {
        e.write(file, DAMAGED);
        e.hour_old(file);
    }
    // A layer Bunko made, and somebody has changed since.
    e.written(
        "S/V.slow.mokuro.gz",
        SystemTime::now() - Duration::from_secs(7200),
    );
    // One it made and nobody has.
    e.write("S/gone.slow.mokuro", DAMAGED);
    e.hour_old("S/gone.slow.mokuro");
    e.own("S/gone.slow.mokuro");
    assert_eq!(e.start(), 1);
    let all = e.names("S");
    assert_eq!(all.len(), 3 + kept.len());
    let shown = |e: &Env, files: &[&str]| {
        let notices = e.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        let files: Vec<String> = files.iter().map(|f| format!("{f}: damaged.")).collect();
        assert_eq!(notices[0].0, "warn");
        assert!(
            notices[0]
                .2
                .ends_with(&format!("library.\n{}", files.join("\n")))
        );
    };
    for _ in 0..2 * unusable::RENAMED_EVERY {
        shown(&e, &kept);
        assert_eq!(e.look(), 0);
        assert_eq!(e.names("S"), all);
    }
    for file in kept {
        assert_eq!(std::fs::read(e.lib(file)).unwrap(), DAMAGED, "{file}");
    }
    assert!(e.owed("S/V.cbz").is_empty());

    // Repaired, moved out; one more comes with a restart.
    e.write(kept[0], GOOD);
    std::fs::remove_file(e.lib(kept[4])).unwrap();
    e.look();
    shown(&e, &kept[1..4]);
    e.write(kept[4], DAMAGED);
    e.start();
    shown(&e, &kept[1..]);
    for file in &kept[2..] {
        std::fs::remove_file(e.lib(file)).unwrap();
    }
    e.look();
    assert_eq!(e.notice(), format!("{KEPT}\n{}: damaged.", kept[1]));
    e.write(kept[1], GOOD);
    e.look();
    assert!(e.notices().is_empty(), "{:?}", e.notices());
}

/// One that stays is read whole for four looks, then once an hour: a repair that changes
/// neither its size nor its date is seen then.
#[test]
fn a_kept_file_is_read_once_an_hour() {
    let mut e = Env::of(&["V"]);
    let mut text = DAMAGED.to_vec();
    text.resize(GOOD.len(), b' ');
    e.write("S/V.edit.mokuro", &text);
    e.start();
    for _ in 1..4 {
        e.look();
    }
    e.rewrite("S/V.edit.mokuro", GOOD);
    let reads = Cell::new(0);
    let counted = |path: &Path| {
        reads.set(reads.get() + 1);
        read(path)
    };
    for _ in 4..unusable::RENAMED_EVERY {
        e.look_as(false, &counted);
        assert_eq!(e.notice(), format!("{KEPT}\nS/V.edit.mokuro: damaged."));
    }
    assert_eq!(reads.get(), 0);
    e.look_as(false, &counted);
    assert_eq!(reads.get(), 1);
    assert!(e.notices().is_empty(), "{:?}", e.notices());
}

/// A text with characters in it that are not UTF-8 is renamed when it blocks OCR, and
/// never deleted, whoever wrote it. One that blocks nothing stays and is not shown.
#[test]
fn a_file_with_bad_characters_is_renamed() {
    let shift_jis = b"{\"pages\":[{\"lines\":[\"\x83\x5c\x95\x5c\"]}]}";
    let bad = [
        ("U.mokuro", BAD_BYTE.to_vec()),
        ("V.mokuro.gz", gzipped(BAD_BYTE)),
        ("W.MOKURO", BAD_BYTE.to_vec()),
        ("X.mokuro", shift_jis.to_vec()),
    ];
    for start in [true, false] {
        let mut e = Env::of(&["U", "V", "W", "X"]);
        for (name, bytes) in &bad {
            e.write(&format!("S/{name}"), bytes);
            if start {
                e.hour_old(&format!("S/{name}"));
            }
        }
        e.own("S/U.mokuro");
        e.write("S/U.edit.mokuro", BAD_BYTE);
        e.hour_old("S/U.edit.mokuro");
        if start {
            e.start();
        }
        for _ in 0..if start { 0 } else { 3 } {
            e.look();
            let hint = &e.notices()[0].2;
            let why = "has characters that are not UTF-8. Bunko renames it if this stays so.";
            assert!(hint.contains(&format!("S/U.mokuro: {why}")), "{hint}");
        }
        assert_eq!(e.look(), 0);
        for (name, bytes) in &bad {
            assert!(!e.lib(&format!("S/{name}")).exists(), "{name}");
            let kept = std::fs::read(e.lib(&format!("S/{name}.unreadable")));
            assert_eq!(kept.unwrap(), *bytes, "{name}");
        }
        assert!(e.lib("S/U.edit.mokuro").exists());
        for volume in ["U", "V", "W", "X"] {
            assert_eq!(e.owed(&format!("S/{volume}.cbz")), ["g-1"]);
        }
        let notices = e.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        let said = "S/X.mokuro.unreadable: has characters that are not UTF-8.";
        assert!(notices[0].2.ends_with(said), "{notices:?}");
    }
}

/// Readers keep the progress in a volume by the id in its main file, and read past a bad
/// character: the new text has the id that was in the renamed file. A layer's is not the
/// volume's.
#[test]
fn a_volume_keeps_its_id_when_its_file_is_renamed() {
    let text = |id: &str| {
        let mut text =
            format!("\u{feff}{{\"volume_uuid\":\"{id}\",\"pages\":[],\"x\":\"").into_bytes();
        text.extend(b"\xff\"}");
        text
    };
    let mut e = Env::new(vec![default_generation("g-1"), layer("g-2", "zoom")]);
    for volume in ["V", "W"] {
        e.write(&format!("S/{volume}.cbz"), &cbz(1));
    }
    e.write("S/V.mokuro", &text("from-v"));
    e.write("S/W.MOKURO.gz", &gzipped(&text("from-w")));
    e.write("S/V.zoom.mokuro", &text("from-a-layer"));
    e.db.remember_volume_uuid("S/W.cbz", "an-older-one")
        .unwrap();
    for _ in 0..4 {
        e.look();
    }
    for (volume, id) in [("V", "from-v"), ("W", "from-w")] {
        let made = e.install(&format!("S/{volume}.cbz"), 0);
        assert!(matches!(made, Outcome::Installed(_)), "{made:?}");
        assert_eq!(e.json(&format!("S/{volume}.mokuro"))["volume_uuid"], id);
    }
}

/// The files a look deletes or renames, and whether they are Bunko's own output.
const EACH_KIND: [(&[u8], bool); 4] = [
    (DAMAGED, true),
    (DAMAGED, false),
    (BAD_BYTE, false),
    (BROKEN, false),
];

/// Only the file that was read is deleted or renamed: not one uploaded since, nor one a
/// client is writing.
#[test]
fn a_file_replaced_after_it_was_read_stays() {
    for (text, own) in EACH_KIND {
        let mut e = Env::of(&["V", "W"]);
        for file in ["S/V.mokuro", "S/W.mokuro"] {
            e.write(file, text);
            if own {
                e.own(file);
            }
        }
        for _ in 0..3 {
            e.look();
        }
        let upload = e.lib("S/V.mokuro");
        let writing = e.dav.try_lock(&e.lib("S/w.MOKURO")).unwrap();
        let removed = e.look_as(false, &|path| {
            let seen = read(path);
            if path == upload {
                std::fs::write(path, GOOD).unwrap();
            }
            seen
        });
        assert_eq!(removed, 0);
        assert_eq!(std::fs::read(e.lib("S/V.mokuro")).unwrap(), GOOD);
        assert_eq!(std::fs::read(e.lib("S/W.mokuro")).unwrap(), text);
        drop(writing);
        assert_eq!(e.look(), usize::from(own));
        assert!(e.lib("S/V.mokuro").exists());
        assert!(!e.lib("S/W.mokuro").exists());
        assert_eq!(e.lib("S/W.mokuro.unreadable").exists(), !own);
    }
}

/// What was found is read once more before the file is deleted or renamed: a good file
/// put back since with the same size and time stays, as does one a share gave wrongly
/// once.
#[test]
fn a_file_that_is_good_again_when_its_time_comes_stays() {
    let padded = |text: &[u8]| {
        let mut text = text.to_vec();
        text.resize(GOOD.len(), b' ');
        text
    };
    let cases = EACH_KIND.iter().flat_map(|(text, own)| {
        let at_start = (*text != BROKEN).then_some((*text, *own, true));
        at_start.into_iter().chain([(*text, *own, false)])
    });
    for (text, own, start) in cases {
        let mut e = Env::of(&["V"]);
        e.write("S/V.mokuro", &padded(text));
        e.hour_old("S/V.mokuro");
        if !start {
            // Not old enough for the look at start.
            e.date("S/V.mokuro", SystemTime::now());
        }
        if own {
            e.own("S/V.mokuro");
        }
        for _ in 0..if start { 0 } else { 3 } {
            e.look();
        }
        let date = std::fs::metadata(e.lib("S/V.mokuro")).unwrap();
        let date = date.modified().unwrap();
        let reads = Cell::new(0);
        let removed = e.look_as(start, &|path| {
            let seen = read(path);
            reads.set(reads.get() + 1);
            std::fs::write(path, GOOD).unwrap();
            let file = std::fs::File::options().write(true).open(path);
            file.unwrap().set_modified(date).unwrap();
            seen
        });
        assert_eq!(removed, 0);
        assert_eq!(reads.get(), 2);
        assert_eq!(std::fs::read(e.lib("S/V.mokuro")).unwrap(), GOOD);
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro"]);
        e.look();
        assert!(e.notices().is_empty(), "{:?}", e.notices());
        assert_eq!(*e.changed.borrow(), ["S/V.mokuro"]);
    }
}

/// Another program, which does not take WebDAV's lock, puts a file there in the moment
/// between the last look and the delete or the rename: neither loses it.
#[test]
fn a_file_put_there_by_another_program_is_not_lost() {
    let another = |e: &Env, rel: &str| {
        let (from, to) = (e.dir.path().join("elsewhere.tmp"), e.lib(rel));
        std::fs::write(&from, GOOD).unwrap();
        let put = move || std::fs::rename(from, to).unwrap();
        *e.disk.meanwhile.lock().unwrap() = Some(Box::new(put));
    };
    for (text, own) in EACH_KIND {
        let mut e = Env::of(&["V"]);
        e.write("S/V.mokuro", text);
        if own {
            e.own("S/V.mokuro");
        }
        for _ in 0..3 {
            e.look();
        }
        another(&e, "S/V.mokuro");
        assert_eq!(e.look(), 0);
        assert!(e.disk.meanwhile.lock().unwrap().is_none());
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro"]);
        assert_eq!(std::fs::read(e.lib("S/V.mokuro")).unwrap(), GOOD);
        // Nothing was wrong with the delete or the rename.
        let notice = e.notice();
        assert!(notice.ends_with("if this stays so."), "{notice}");
        e.look();
        assert!(e.notices().is_empty(), "{:?}", e.notices());
    }

    let mut e = Env::of(&["V"]);
    e.write("S/V.mokuro", BROKEN);
    another(&e, "S/V.mokuro.unreadable");
    for _ in 0..4 {
        e.look();
    }
    assert!(e.disk.meanwhile.lock().unwrap().is_none());
    let taken = std::fs::read(e.lib("S/V.mokuro.unreadable")).unwrap();
    assert_eq!(taken, GOOD);
    let second = std::fs::read(e.lib("S/V.mokuro.unreadable-2")).unwrap();
    assert_eq!(second, BROKEN);
    assert!(!e.lib("S/V.mokuro").exists());
}

/// A damaged file of Bunko's own goes although there is no room for a longer name.
#[test]
fn a_damaged_file_with_a_long_name_is_deleted() {
    let name = "V".repeat(245);
    let mut e = Env::of(&[]);
    e.write("S/x", b"x");
    let file = format!("S/{name}.mokuro");
    if std::fs::write(e.lib(&file), DAMAGED).is_err() {
        eprintln!("skipped: this disk takes no such name");
        return;
    }
    e.hour_old(&file);
    e.own(&file);
    assert_eq!(e.start(), 1);
    assert_eq!(e.names("S"), ["x"]);
}

/// Nor does a long name hold up OCR when the file may hold corrections or cannot be read:
/// without room for the ending the new name loses its beginning, never its end, which tells
/// one volume from the next.
#[test]
fn a_file_with_a_long_name_is_renamed() {
    let titles = ["V".repeat(243), "\u{5dfb}".repeat(81)];
    let texts = [DAMAGED, BAD_BYTE, BROKEN];
    let volumes: Vec<String> = titles
        .iter()
        .flat_map(|title| (1..=3).map(move |n| format!("{title} {n}")))
        .collect();
    let mut e = Env::of(&[]);
    e.write("S/x", b"x");
    let cbz_of = |v: &str| format!("S/{v}.cbz");
    for volume in &volumes {
        if std::fs::write(e.lib(&cbz_of(volume)), cbz(1)).is_err() {
            eprintln!("skipped: this disk takes no such name");
            return;
        }
    }
    let bad: Vec<_> = volumes.iter().zip(texts.iter().cycle()).collect();
    // The second time the first name is taken, by another file.
    for round in [1, 2] {
        for (volume, text) in &bad {
            let text = [*text, " ".repeat(round).as_bytes()].concat();
            e.write(&format!("S/{volume}.mokuro"), &text);
        }
        for _ in 0..4 {
            e.look();
        }
        for (volume, text) in &bad {
            assert_eq!(e.owed(&cbz_of(volume)), ["g-1"], "{:?}", e.notices());
            let title: String = volume.chars().skip(40).collect();
            let ending = [".mokuro.unreadable", ".mokuro.unreadable-2"][round - 1];
            let names = e.names("S");
            let kept = names
                .iter()
                .find(|n| n.ends_with(&format!("{title}{ending}")));
            let kept = kept.unwrap_or_else(|| panic!("{title}{ending}: {names:?}"));
            let text = [*text, " ".repeat(round).as_bytes()].concat();
            assert_eq!(std::fs::read(e.lib(&format!("S/{kept}"))).unwrap(), text);
        }
    }
    let cut = e.names("S").iter().any(|n| n.starts_with('\u{2026}'));
    assert!(cut, "{:?}", e.names("S"));
    // Known for renamed ones after a restart too.
    for start in [false, true] {
        if start {
            e.start();
        }
        let notices = e.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].1.starts_with("12 OCR files"), "{notices:?}");
        let said = "If a name begins with \u{201c}\u{2026}\u{201d} in place of its beginning, it was too long: put its beginning back too.\n";
        assert!(notices[0].2.contains(said), "{notices:?}");
    }
}

/// Nothing is deleted when a folder on the way can no longer be listed at that moment: it
/// may hold another spelling.
#[test]
fn a_file_stays_when_a_folder_closes_after_it_was_read() {
    for closed in ["", "S"] {
        let mut e = Env::of(&["V"]);
        e.write("S/V.mokuro", DAMAGED);
        e.hour_old("S/V.mokuro");
        e.own("S/V.mokuro");
        let (disk, folder) = (e.disk.clone(), e.lib(closed));
        let removed = e.look_as(true, &|path| {
            disk.set(folder.clone(), Some(Fault::Closed));
            read(path)
        });
        assert_eq!(removed, 0, "{closed:?}");
        assert!(e.lib("S/V.mokuro").exists(), "{closed:?}");
        e.fault(closed, None);
        assert_eq!(e.start(), 1);
    }
}

// 4.

/// Above the limit the other files that block OCR are still named.
#[test]
fn above_the_limit_the_other_files_are_named() {
    let mut e = Env::of(&["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K"]);
    for name in ["A", "B", "C", "D", "E", "F"] {
        e.write(&format!("S/{name}.mokuro"), BROKEN);
    }
    e.write("S/G.mokuro", b"null");
    e.write("S/H.mokuro/inside.txt", b"x");
    for (name, text) in [("I", DAMAGED), ("J", DAMAGED), ("K", BAD_BYTE)] {
        e.write(&format!("S/{name}.mokuro"), text);
        e.hour_old(&format!("S/{name}.mokuro"));
    }
    e.own("S/I.mokuro");
    let all = e.names("S");
    assert_eq!(e.start(), 0);
    for _ in 0..6 {
        assert_eq!(e.names("S"), all);
        let notices = e.notices();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].1.starts_with("More than 5 OCR files"));
        assert_eq!(notices[1].1, "5 files block OCR: Bunko cannot use them");
        let why = "while more than 5 OCR files or folders cannot be read (the log names them).";
        let said = format!(
            "S/G.mokuro: not an OCR file.\nS/H.mokuro: a folder has this name.\nS/I.mokuro: damaged. Bunko does not delete it {why}\nS/J.mokuro: damaged. Bunko does not rename it {why}\nS/K.mokuro: has characters that are not UTF-8. Bunko does not rename it {why}"
        );
        assert!(notices[1].2.ends_with(&said), "{}", notices[1].2);
        assert_eq!(e.look(), 0);
    }
}

/// Files that block nothing count too before a damaged one is deleted or renamed, and go
/// on counting after the look at start, but never keep one that cannot be read from being
/// renamed.
#[test]
fn unreadable_layers_stop_what_is_done_with_damaged_files() {
    let mut e = Env::of(&["V", "W", "X"]);
    for n in 1..=6 {
        e.write(&format!("S/{n}.curated.mokuro"), BROKEN);
    }
    for name in ["V", "X"] {
        e.write(&format!("S/{name}.mokuro"), DAMAGED);
        e.hour_old(&format!("S/{name}.mokuro"));
    }
    e.own("S/V.mokuro");
    e.write("S/W.mokuro", BROKEN);
    assert_eq!(e.start(), 0);
    for _ in 0..6 {
        assert_eq!(e.look(), 0);
        let notice = &e.notices()[0].2;
        assert!(notice.contains("S/V.mokuro: damaged. Bunko does not delete it while more than 5"));
        assert!(notice.contains("S/X.mokuro: damaged. Bunko does not rename it while more than 5"));
    }
    assert!(e.lib("S/W.mokuro.unreadable").exists());
    assert!(e.lib("S/X.mokuro").exists());
    for n in 1..=2 {
        e.rewrite(&format!("S/{n}.curated.mokuro"), GOOD);
    }
    for _ in 0..3 {
        assert_eq!(e.look(), 0);
        assert!(e.lib("S/X.mokuro").exists());
    }
    assert_eq!(e.look(), 1);
    assert!(e.lib("S/X.mokuro.unreadable").exists());
}

/// A fault that comes and goes does not set a library aside in steps: with five renamed
/// files in it, readable again or not, no more are renamed.
#[test]
fn no_more_than_five_files_are_renamed() {
    let names: Vec<String> = (0..20).map(|n| format!("{n:02}")).collect();
    let volumes: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut e = Env::of(&volumes);
    for name in &volumes {
        e.write(&format!("S/{name}.mokuro"), GOOD);
    }
    e.start();
    for some in volumes.chunks(5) {
        for name in some {
            e.rewrite(&format!("S/{name}.mokuro"), BROKEN);
        }
        let failing = |path: &Path| read(path);
        // The size and time of a good file are not read again: it is touched.
        for name in some {
            e.date(&format!("S/{name}.mokuro"), SystemTime::now());
        }
        for _ in 0..4 {
            e.look_as(false, &failing);
        }
        let last = format!("S/{}.mokuro", some[4]);
        if some[0] != "00" {
            let said = format!(
                "{last}: {}. Bunko does not rename it while 5 renamed files that it could not read, or that are whole again, are in the library.",
                broken()
            );
            assert!(e.notices()[0].2.contains(&said), "{:?}", e.notices());
        }
        // An hour later all can be read again.
        for name in e.names("S").iter().filter(|n| n.contains(".mokuro")) {
            e.write(&format!("S/{name}"), GOOD);
        }
        e.look();
    }
    let renamed = e.names("S");
    let renamed = renamed.iter().filter(|n| n.ends_with(".unreadable"));
    assert_eq!(renamed.count(), 5);
}

/// With more than five files that cannot be read nothing is renamed or deleted; at five
/// the looks go on. The renamed ones count, after a restart too.
#[test]
fn an_error_of_many_files_changes_none() {
    let volumes = ["A", "B", "C", "D", "E", "F", "G", "H", "I"];
    let mut e = Env::of(&volumes);
    for name in &volumes[..6] {
        e.write(&format!("S/{name}.mokuro"), BROKEN);
    }
    for (name, text) in [("G", DAMAGED), ("H", DAMAGED), ("I", BAD_BYTE)] {
        e.write(&format!("S/{name}.mokuro"), text);
        e.hour_old(&format!("S/{name}.mokuro"));
    }
    e.own("S/G.mokuro");
    let all = e.names("S");
    assert_eq!(e.start(), 0);
    for _ in 0..5 {
        assert_eq!(e.look(), 0);
        assert_eq!(e.names("S"), all);
        let notices = e.notices();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert_eq!(
            notices[0].1,
            "More than 5 OCR files cannot be read, so Bunko changes none of them"
        );
    }
    e.rewrite("S/F.mokuro", GOOD);
    for _ in 0..3 {
        assert_eq!(e.look(), 0);
        assert_eq!(e.names("S"), all);
    }
    assert_eq!(e.look(), 1);
    let renamed = e.names("S");
    let renamed = renamed.iter().filter(|n| n.ends_with(".mokuro.unreadable"));
    assert_eq!(renamed.count(), 7);
    assert!(!e.lib("S/G.mokuro").exists());
    assert!(!e.lib("S/G.mokuro.unreadable").exists());

    e.write("S/A.mokuro", BROKEN);
    e.start();
    for _ in 0..5 {
        e.look();
    }
    assert!(e.lib("S/A.mokuro").exists());
    let notices = e.notices();
    assert!(notices[0].1.starts_with("More than 5"), "{notices:?}");
    assert!(notices[1].1.starts_with("7 OCR files"), "{notices:?}");
}

/// Files that were read whole are no sign of a failing disk: however many are damaged, all
/// are renamed and OCR makes their text again. After a restart too they take no room from
/// the five that could not be read, nor do those stop them.
#[test]
fn many_damaged_files_do_not_hold_up_ocr() {
    let names: Vec<String> = (0..20).map(|n| format!("{n:02}")).collect();
    let volumes: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut e = Env::of(&volumes);
    let texts = [DAMAGED, BAD_BYTE];
    let owed = |e: &Env, some: &[&str]| {
        let owed = |v: &&str| e.owed(&format!("S/{v}.cbz")) == ["g-1"];
        some.iter().all(owed)
    };
    // At start those that nobody has changed lately, later the others.
    for (n, name) in volumes[..8].iter().enumerate() {
        e.write(&format!("S/{name}.mokuro"), texts[n % 2]);
        e.hour_old(&format!("S/{name}.mokuro"));
    }
    assert_eq!(e.start(), 0);
    assert!(owed(&e, &volumes[..8]));
    for (n, name) in volumes[8..14].iter().enumerate() {
        e.write(&format!("S/{name}.mokuro"), texts[n % 2]);
    }
    for _ in 0..3 {
        e.look();
        assert!(e.notices()[0].1.starts_with("6 files block OCR"));
    }
    e.look();
    assert!(owed(&e, &volumes[..14]));
    let notices = e.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let said = "14 OCR files could not be used, so Bunko renamed them";
    assert_eq!(notices[0].1, said);

    // Five that cannot be read are still renamed, and no more than five.
    let restart = |e: &mut Env| {
        e.start();
        for _ in 0..4 {
            e.look();
        }
    };
    for name in &volumes[14..19] {
        e.write(&format!("S/{name}.mokuro"), BROKEN);
    }
    restart(&mut e);
    assert!(owed(&e, &volumes[..19]));
    for name in &volumes[14..19] {
        e.rewrite(&format!("S/{name}.mokuro.unreadable"), GOOD);
    }
    e.write("S/19.mokuro", BROKEN);
    restart(&mut e);
    assert!(!owed(&e, &volumes[19..]));
    let said = "S/19.mokuro: ";
    assert!(e.notices()[0].2.contains(said), "{:?}", e.notices());

    // Nor do those five stop one that is damaged.
    for text in texts {
        e.write("S/19.mokuro", text);
        restart(&mut e);
        assert!(owed(&e, &volumes[19..]));
    }
}

/// A mirror that puts the same bad file back again and again leaves one renamed copy of it,
/// not one with every run. Another content, or another volume's file, gets its own.
#[test]
fn the_same_file_put_back_is_kept_once() {
    for text in [DAMAGED, BAD_BYTE] {
        let mut e = Env::of(&["V", "W"]);
        let one = ["V.cbz", "V.mokuro.unreadable", "W.cbz"];
        for run in 0..4 {
            e.write("S/V.mokuro", text);
            e.hour_old("S/V.mokuro");
            if run % 2 == 0 {
                e.start();
            } else {
                for _ in 0..4 {
                    e.look();
                }
            }
            assert_eq!(e.names("S"), one, "{run}");
            assert_eq!(e.owed("S/V.cbz"), ["g-1"]);
            assert_eq!(e.changed.borrow_mut().drain(..).count(), 1);
            let made = e.install("S/V.cbz", 0);
            assert!(matches!(made, Outcome::Installed(_)), "{made:?}");
        }
        let kept = std::fs::read(e.lib("S/V.mokuro.unreadable"));
        assert_eq!(kept.unwrap(), text);

        let mut other = text.to_vec();
        other[text.len() / 2] ^= 1;
        e.write("S/V.mokuro", &other);
        e.hour_old("S/V.mokuro");
        e.write("S/W.mokuro", text);
        for _ in 0..4 {
            e.look();
        }
        let second = std::fs::read(e.lib("S/V.mokuro.unreadable-2"));
        assert_eq!(second.unwrap(), other);
        let kept = std::fs::read(e.lib("S/W.mokuro.unreadable"));
        assert_eq!(kept.unwrap(), text);
    }
}

/// The same for names too long for the ending: each new name is cut as it needs, so the
/// second is cut shorter than the first, or is the first one to be cut.
#[test]
fn a_long_name_put_back_is_kept_once() {
    let titles = ["V".repeat(245), "V".repeat(237), "\u{5dfb}".repeat(81)];
    for title in titles {
        for text in [DAMAGED, BAD_BYTE] {
            let mut e = Env::of(&[]);
            e.write("S/x", b"x");
            let archive = format!("S/{title}.cbz");
            if std::fs::write(e.lib(&archive), cbz(1)).is_err() {
                eprintln!("skipped: this disk takes no such name");
                return;
            }
            let mut first = Vec::new();
            for run in 0..4 {
                let file = format!("S/{title}.mokuro");
                e.write(&file, text);
                e.hour_old(&file);
                e.start();
                assert!(!e.lib(&file).exists(), "{run}: {:?}", e.notices());
                let mut kept = e.names("S");
                kept.retain(|n| n.contains(".unreadable"));
                assert_eq!(kept.len(), 1, "{run}: {kept:?}");
                if run == 0 {
                    first = kept;
                } else {
                    assert_eq!(kept, first, "{run}");
                }
            }
            let kept = std::fs::read(e.lib(&format!("S/{}", first[0])));
            assert_eq!(kept.unwrap(), text);
        }
    }
}

/// The copy a look has on its list can be gone by the time the same file is renamed again.
/// The new one then gets its name, and is no second copy of itself.
#[test]
fn a_renamed_file_is_no_copy_of_itself() {
    // A disk that ignores case finds the new file by the old spelling too.
    for earlier in ["S/V.mokuro.unreadable", "S/V.mokuro.UNREADABLE"] {
        let mut e = Env::of(&["V"]);
        e.write(earlier, DAMAGED);
        e.write("S/V.mokuro", DAMAGED);
        e.hour_old("S/V.mokuro");
        let (path, earlier) = (e.lib("S/V.mokuro"), e.lib(earlier));
        let reads = Cell::new(0);
        e.look_as(true, &|p| {
            if p == path {
                reads.set(reads.get() + 1);
                if reads.get() == 2 {
                    std::fs::remove_file(&earlier).unwrap();
                }
            }
            read(p)
        });
        assert_eq!(reads.get(), 2);
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro.unreadable"]);
        let kept = std::fs::read(e.lib("S/V.mokuro.unreadable"));
        assert_eq!(kept.unwrap(), DAMAGED);
    }
}

/// A link has no content of its own: a file is not removed because a renamed link leads to
/// the same. A link put back again and again is still kept once.
#[cfg(unix)]
#[test]
fn a_renamed_link_is_no_copy() {
    let mut e = Env::of(&["V"]);
    let elsewhere = e.library().with_file_name("elsewhere.mokuro");
    std::fs::write(&elsewhere, DAMAGED).unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    let file = std::fs::File::options().write(true).open(&elsewhere);
    file.unwrap().set_modified(old).unwrap();
    for _ in 0..2 {
        std::os::unix::fs::symlink(&elsewhere, e.lib("S/V.mokuro")).unwrap();
        e.start();
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro.unreadable"]);
    }
    // The real file is kept beside the link, and is then the copy that counts.
    for _ in 0..2 {
        e.write("S/V.mokuro", DAMAGED);
        e.hour_old("S/V.mokuro");
        e.start();
        let kept = ["V.cbz", "V.mokuro.unreadable", "V.mokuro.unreadable-2"];
        assert_eq!(e.names("S"), kept);
        let second = std::fs::symlink_metadata(e.lib("S/V.mokuro.unreadable-2"));
        assert!(second.unwrap().is_file());
    }
}

/// While Bunko runs, a renamed file counts for the reason it was renamed for: five that
/// were damaged and are repaired stop none, and five that could not be read stop the next
/// also when the disk gives them back damaged.
#[test]
fn renamed_files_count_for_the_reason_they_were_renamed_for() {
    let volumes = ["A", "B", "C", "D", "E", "F"];
    for (text, then, stops) in [(DAMAGED, GOOD, false), (BROKEN, DAMAGED, true)] {
        let mut e = Env::of(&volumes);
        for name in &volumes[..5] {
            e.write(&format!("S/{name}.mokuro"), text);
        }
        for _ in 0..4 {
            e.look();
        }
        for name in &volumes[..5] {
            e.write(&format!("S/{name}.mokuro.unreadable"), then);
        }
        e.write("S/F.mokuro", BROKEN);
        for _ in 0..4 {
            e.look();
        }
        assert_eq!(e.lib("S/F.mokuro").exists(), stops);
        let said = format!(
            "S/F.mokuro: {}. Bunko does not rename it while 5 renamed files that it could not read, or that are whole again, are in the library.",
            broken()
        );
        let hint = &e.notices()[0].2;
        assert_eq!(hint.contains(&said), stops, "{hint}");
    }
}

/// The same while the five renamed ones still cannot be read.
#[test]
fn five_unreadable_files_do_not_keep_a_damaged_one() {
    let mut e = Env::of(&["A", "B", "C", "D", "E", "F", "G"]);
    for name in ["A", "B", "C", "D", "E"] {
        e.write(&format!("S/{name}.mokuro.unreadable"), BROKEN);
    }
    e.write("S/F.mokuro", DAMAGED);
    e.hour_old("S/F.mokuro");
    e.write("S/G.mokuro", BAD_BYTE);
    e.start();
    assert_eq!(e.owed("S/F.cbz"), ["g-1"]);
    for _ in 0..3 {
        assert!(e.owed("S/G.cbz").is_empty());
        e.look();
    }
    assert_eq!(e.owed("S/G.cbz"), ["g-1"]);
    for (file, text) in [("F", DAMAGED), ("G", BAD_BYTE)] {
        let kept = std::fs::read(e.lib(&format!("S/{file}.mokuro.unreadable")));
        assert_eq!(kept.unwrap(), text);
    }
}

/// A fault that spreads from folder to folder does not pass the limit in steps: what is
/// known of a folder that cannot be listed any more still counts, and the folder does.
#[test]
fn a_folder_that_cannot_be_listed_counts() {
    let mut e = Env::of(&[]);
    for series in ["A", "B"] {
        for n in 1..=5 {
            e.write(&format!("{series}/{n}.cbz"), &cbz(1));
            e.write(&format!("{series}/{n}.mokuro"), GOOD);
        }
    }
    let renamed = |e: &Env, series: &str| {
        let names = e.names(series);
        let renamed = names.iter().filter(|n| n.ends_with(".unreadable"));
        renamed.count()
    };
    let break_some = |e: &Env, series: &str, upto: usize| {
        for n in 1..=upto {
            e.write(&format!("{series}/{n}.mokuro"), BROKEN);
        }
    };
    e.start();
    break_some(&e, "A", 5);
    for _ in 0..4 {
        e.look();
    }
    assert_eq!(renamed(&e, "A"), 5);
    e.fault("A", Fault::Closed);
    break_some(&e, "B", 4);
    let more = "More than 5 OCR files and folders cannot be read, so Bunko changes none of them";
    for _ in 0..6 {
        e.look();
        assert_eq!(e.notices()[0].1, more);
    }
    let hint = &e.notices()[0].2;
    let folder = format!("First ones:\nA: cannot be listed ({}).", the_error());
    assert!(hint.contains(&folder), "{hint}");
    // After a restart too, when only the folder is known.
    break_some(&e, "B", 5);
    e.start();
    for _ in 0..6 {
        e.look();
        assert_eq!(e.notices()[0].1, more);
    }
    assert_eq!(renamed(&e, "B"), 0);

    // A folder whose listing fails half-way is one that cannot be listed.
    e.fault("A", None);
    e.fault("B/3.mokuro", Fault::Fails);
    for _ in 0..6 {
        e.look();
    }
    assert_eq!(renamed(&e, "B"), 0);
    e.fault("B/3.mokuro", None);
    for n in 1..=5 {
        std::fs::remove_file(e.lib(&format!("A/{n}.mokuro.unreadable"))).unwrap();
    }
    for _ in 0..4 {
        e.look();
    }
    assert_eq!(renamed(&e, "B"), 5);
}

/// What an earlier look found in a folder still counts, and is still shown, when the
/// folder cannot be listed any more.
#[test]
fn files_of_a_closed_folder_are_not_forgotten() {
    let mut e = Env::of(&[]);
    for (series, last) in [("A", 3), ("B", 2)] {
        for n in 1..=last {
            e.write(&format!("{series}/{n}.cbz"), &cbz(1));
            e.write(&format!("{series}/{n}.mokuro"), GOOD);
        }
    }
    e.start();
    for n in 1..=3 {
        e.write(&format!("A/{n}.mokuro"), BROKEN);
    }
    e.look();
    e.fault("A", Fault::Closed);
    for _ in 0..5 {
        e.look();
    }
    let closed = format!("and a folder above it cannot be listed ({}).", the_error());
    let notice = e.notice();
    assert!(notice.contains(&format!("A/1.mokuro: {}, {closed}", broken())));
    for n in 1..=2 {
        e.write(&format!("B/{n}.mokuro"), BROKEN);
    }
    for _ in 0..5 {
        e.look();
        assert!(e.notice().contains("More than 5"), "{}", e.notice());
    }
    // Above the limit their tries started again.
    for n in 1..=2 {
        e.write(&format!("B/{n}.mokuro"), GOOD);
    }
    e.fault("A", None);
    for _ in 0..3 {
        e.look();
        assert_eq!(e.names("A").len(), 6);
    }
    assert!(e.lib("A/1.mokuro").exists());
    e.look();
    assert!(e.lib("A/1.mokuro.unreadable").exists());
    // A folder that is moved away takes its files with it.
    e.fault("A", Fault::Gone);
    e.look();
    assert!(e.notices().is_empty(), "{:?}", e.notices());
}

/// In a folder whose listing ends early the files it gave are judged and shown, as OCR
/// goes by them too. None is renamed or deleted: what the listing did not give could be a
/// better file of the same volume, or another spelling of it.
#[test]
fn files_of_a_folder_listed_in_part_are_only_shown() {
    for fault in [Fault::Fails, Fault::Closed] {
        let mut e = Env::of(&["V", "W"]);
        for (file, text) in [("S/V.mokuro", BROKEN), ("S/W.mokuro", DAMAGED)] {
            e.write(file, text);
            e.hour_old(file);
        }
        e.write("S/zz last.txt", b"x");
        let all = e.names("S");
        let disk = e.disk.clone();
        let (folder, last) = (e.lib("S"), e.lib("S/zz last.txt"));
        let failing = if fault == Fault::Fails { last } else { folder };
        // The listing fails; the disk is sound again when the look acts.
        let sound = |path: &Path| {
            disk.set(failing.clone(), None);
            read(path)
        };
        let mut start = true;
        for _ in 0..6 {
            disk.set(failing.clone(), Some(fault));
            assert_eq!(e.look_as(start, &sound), 0);
            start = false;
            assert_eq!(e.names("S"), all);
            if fault == Fault::Fails {
                let closed = format!("and a folder above it cannot be listed ({}).", the_error());
                let said = format!(
                    "S/V.mokuro: {}, {closed}\nS/W.mokuro: damaged, {closed}",
                    broken()
                );
                assert!(e.notice().ends_with(&said), "{}", e.notice());
            }
        }
        disk.set(failing.clone(), None);
        for _ in 0..4 {
            e.look();
        }
        assert!(e.lib("S/V.mokuro.unreadable").exists());
        assert!(!e.lib("S/W.mokuro").exists());
    }
}

/// Folders that cannot be listed are no trouble of their own, but more than five keep a
/// damaged file from being deleted, and one that cannot be read from being renamed. Hidden
/// ones (a system's own) never count.
#[test]
fn closed_folders_count_and_hidden_ones_do_not() {
    let mut e = Env::of(&["V", "W"]);
    for n in 0..8 {
        for name in [format!(".system-{n}"), format!("private {n}")] {
            std::fs::create_dir_all(e.lib(&name)).unwrap();
            e.fault(&name, Fault::Closed);
        }
    }
    e.start();
    assert!(e.notices().is_empty(), "{:?}", e.notices());
    e.write("S/V.mokuro", DAMAGED);
    e.hour_old("S/V.mokuro");
    e.own("S/V.mokuro");
    assert_eq!(e.start(), 0);
    let said = "S/V.mokuro: damaged. Bunko does not delete it while more than 5 OCR files or folders cannot be read (the log names them).";
    assert_eq!(e.notice(), blocks(said));
    e.write("S/W.mokuro", BROKEN);
    for _ in 0..5 {
        e.look();
        assert!(e.notices()[0].1.starts_with("More than 5 OCR files and"));
    }
    for n in 0..4 {
        e.fault(&format!("private {n}"), None);
    }
    for _ in 0..4 {
        e.look();
    }
    assert_eq!(e.names("S"), ["V.cbz", "W.cbz", "W.mokuro.unreadable"]);
}

/// Above the limit the renamed files are read at every look, so the notice goes with its
/// cause.
#[test]
fn renamed_files_are_read_again_at_once_above_the_limit() {
    let volumes = ["A", "B", "C", "D", "E", "F"];
    let mut e = Env::of(&volumes);
    for name in &volumes[..5] {
        e.write(&format!("S/{name}.mokuro.unreadable"), BROKEN);
    }
    e.write("S/F.mokuro", BROKEN);
    e.start();
    e.look();
    assert!(e.notices()[0].1.starts_with("More than 5"));
    e.write("S/F.mokuro", BROKEN);
    // The cause is repaired, which changes neither size nor time.
    let sound = |path: &Path| {
        if path.extension().is_some_and(|x| x == "unreadable") {
            let (_, stamp) = read(path);
            return (SidecarCheck::Valid, stamp);
        }
        read(path)
    };
    for _ in 0..5 {
        e.look_as(false, &sound);
        let text = &e.notices()[0].1;
        assert!(text.starts_with("1 file blocks OCR"), "{text}");
    }
    // The admin puts one back.
    std::fs::rename(e.lib("S/A.mokuro.unreadable"), e.lib("S/A.mokuro")).unwrap();
    e.look_as(false, &sound);
    assert!(e.lib("S/F.mokuro.unreadable").exists());
}

// 5.

#[cfg(unix)]
fn mode(path: &Path, bits: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap();
}

/// Whether this user (root) reads and writes whatever the permissions say.
#[cfg(unix)]
fn everything_is_allowed(dir: &Path) -> bool {
    let probe = dir.join("probe");
    std::fs::write(&probe, b"x").unwrap();
    mode(&probe, 0o000);
    let allowed = std::fs::File::open(&probe).is_ok();
    std::fs::remove_file(&probe).unwrap();
    if allowed {
        eprintln!("skipped: this user (root) reads every file");
    }
    allowed
}

/// What happens after the start is found too: a file that was read well loses its
/// permission, a layer that cannot be used arrives, and one in a folder of a series.
#[cfg(unix)]
#[test]
fn files_are_found_while_bunko_runs() {
    let mut e = Env::new(rows());
    if everything_is_allowed(e.dir.path()) {
        return;
    }
    for volume in ["S/V", "S/W", "S/extra/X"] {
        e.write(&format!("{volume}.cbz"), &cbz(1));
        e.write(&format!("{volume}.mokuro"), GOOD);
    }
    e.start();
    e.look();
    assert!(e.notices().is_empty(), "{:?}", e.notices());
    mode(&e.lib("S/V.mokuro"), 0o000);
    e.write("S/W.fast.mokuro", BROKEN);
    e.write("S/extra/X.mokuro", DAMAGED);
    e.look();
    let hint = &e.notices()[0].2;
    for (file, why) in [
        ("S/V.mokuro", "cannot be read (Permission denied)"),
        ("S/W.fast.mokuro", broken().as_str()),
        ("S/extra/X.mokuro", "damaged"),
    ] {
        assert!(hint.contains(&format!("{file}: {why}.")), "{hint}");
    }
    for _ in 0..3 {
        e.look();
    }
    assert!(e.lib("S/V.mokuro.unreadable").exists());
    assert!(e.lib("S/W.fast.mokuro.unreadable").exists());
    assert_eq!(e.names("S/extra"), ["X.cbz", "X.mokuro.unreadable"]);
}

// 6.

/// While the archive cannot be used either, OCR could not make the text again: the
/// sidecar stays, and the page says why.
#[test]
fn a_file_stays_while_its_archive_cannot_be_read() {
    let mut e = Env::of(&["V", "W", "X", "Y"]);
    e.write("S/V.cbz", b"no archive");
    e.write("S/W.cbz", &cbz(0));
    e.write("S/X.cbz", b"no archive");
    e.write("S/Y.cbz", b"no archive");
    e.write("S/V.mokuro", BROKEN);
    e.write("S/W.mokuro", BROKEN);
    e.write("S/X.mokuro", BAD_BYTE);
    e.write("S/Y.mokuro", DAMAGED);
    e.hour_old("S/X.mokuro");
    e.hour_old("S/Y.mokuro");
    e.start();
    for _ in 0..5 {
        e.look();
        let hint = &e.notices()[0].2;
        for (file, why, archive) in [
            ("V", broken().as_str(), "damaged"),
            ("W", broken().as_str(), "it has no pages"),
            ("X", "has characters that are not UTF-8", "damaged"),
            ("Y", "damaged", "damaged"),
        ] {
            let said = format!(
                "S/{file}.mokuro: {why}, and the volume's archive cannot be read either ({archive})."
            );
            assert!(hint.contains(&said), "{hint}");
        }
    }
    for name in ["V", "X", "Y"] {
        e.write(&format!("S/{name}.cbz"), &cbz(1));
    }
    e.look();
    assert_eq!(
        e.names("S"),
        [
            "V.cbz",
            "V.mokuro.unreadable",
            "W.cbz",
            "W.mokuro",
            "X.cbz",
            "X.mokuro.unreadable",
            "Y.cbz",
            "Y.mokuro.unreadable"
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_file_stays_while_its_archive_may_not_be_read() {
    let mut e = Env::of(&["V"]);
    if everything_is_allowed(e.dir.path()) {
        return;
    }
    e.write("S/V.mokuro", GOOD);
    mode(&e.lib("S/V.mokuro"), 0o000);
    mode(&e.lib("S/V.cbz"), 0o000);
    for _ in 0..5 {
        e.look();
    }
    let said = "S/V.mokuro: cannot be read (Permission denied), and the volume's archive cannot be read either (Permission denied).";
    assert_eq!(e.notice(), blocks(said));
}

// 7.

/// In a folder Bunko may not write the file stays, with both errors on the page, and
/// every look tries again.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_renamed_is_shown() {
    let mut e = Env::of(&["V", "W", "X", "Y"]);
    if everything_is_allowed(e.dir.path()) {
        return;
    }
    e.write("S/V.mokuro", GOOD);
    mode(&e.lib("S/V.mokuro"), 0o000);
    e.write("S/W.mokuro", DAMAGED);
    e.own("S/W.mokuro");
    e.write("S/X.mokuro", DAMAGED);
    e.write("S/Y.mokuro", BAD_BYTE);
    mode(&e.lib("S"), 0o555);
    for _ in 0..6 {
        e.look();
    }
    let hint = &e.notices()[0].2;
    for said in [
        "S/V.mokuro: cannot be read (Permission denied) and cannot be renamed (Permission denied).",
        "S/W.mokuro: damaged and cannot be deleted (Permission denied).",
        "S/X.mokuro: damaged and cannot be renamed (Permission denied).",
        "S/Y.mokuro: has characters that are not UTF-8 and cannot be renamed (Permission denied).",
    ] {
        assert!(hint.contains(said), "{hint}");
    }
    assert!(e.changed.borrow().is_empty());
    mode(&e.lib("S"), 0o755);
    assert_eq!(e.look(), 1);
    let sidecars: Vec<String> = e.names("S");
    let sidecars = sidecars.iter().filter(|n| !n.ends_with(".cbz"));
    let names = ["V.mokuro", "X.mokuro", "Y.mokuro"].map(|n| format!("{n}.unreadable"));
    assert!(sidecars.eq(&names));
}

// 8.

/// A renamed file that can be read again is reported, compressed or not, and left where
/// it is, the new text beside it. The notice is there again after a restart.
#[test]
fn a_renamed_file_that_is_readable_again_is_reported() {
    let mut e = Env::of(&["V", "W", "X"]);
    e.write("S/V.mokuro", BROKEN);
    e.write("S/W.mokuro.gz", BROKEN);
    e.write("S/X.mokuro.gz", BROKEN);
    e.start();
    for _ in 0..3 {
        e.look();
    }
    let renamed = [
        "S/V.mokuro.unreadable",
        "S/W.mokuro.gz.unreadable",
        "S/X.mokuro.gz.unreadable",
    ];
    let new = [GOOD, b" "].concat();
    e.write("S/V.mokuro", &new);
    e.write("S/W.mokuro", &new);
    e.write("S/X.mokuro", &new);
    e.rewrite(renamed[0], GOOD);
    e.rewrite(renamed[1], &gzipped(GOOD));
    // Its name says it is compressed.
    e.rewrite(renamed[2], DAMAGED);
    let notice = "S/V.mokuro.unreadable: can be read again.\nS/W.mokuro.gz.unreadable: can be read again.\nS/X.mokuro.gz.unreadable: damaged.";
    let hint = |e: &Env| e.notices()[0].2.clone();
    // Read again once an hour, whatever its size and time say.
    assert!(!hint(&e).ends_with(notice), "{}", hint(&e));
    for _ in 0..unusable::RENAMED_EVERY {
        e.look();
    }
    assert!(hint(&e).ends_with(notice), "{}", hint(&e));
    e.start();
    assert!(hint(&e).ends_with(notice), "{}", hint(&e));
    assert_eq!(e.notices().len(), 1);
    for (name, bytes) in [
        ("V.mokuro", &new[..]),
        ("W.mokuro", &new[..]),
        ("X.mokuro", &new[..]),
        ("V.mokuro.unreadable", GOOD),
        ("X.mokuro.gz.unreadable", DAMAGED),
    ] {
        let now = std::fs::read(e.lib(&format!("S/{name}"))).unwrap();
        assert_eq!(now, bytes, "{name}");
    }
    // Whole, but not compressed: its name is wrong.
    e.write(renamed[2], GOOD);
    e.look();
    let said = "S/X.mokuro.gz.unreadable: can be read again, but is not compressed, but its name has .gz (take .gz off the name).";
    assert!(hint(&e).ends_with(said), "{}", hint(&e));
    // The admin moves them away.
    for rel in renamed {
        std::fs::remove_file(e.lib(rel)).unwrap();
    }
    e.look();
    assert!(e.notices().is_empty());
}

/// A cause that is repaired without a change of the file (a permission given back) is
/// seen once an hour.
#[test]
fn a_renamed_file_is_read_again_once_an_hour() {
    let mut e = Env::of(&["V"]);
    let mut text = BROKEN.to_vec();
    text.resize(GOOD.len(), b' ');
    e.write("S/V.mokuro", &text);
    e.start();
    for _ in 1..4 {
        e.look();
    }
    let file = "S/V.mokuro.unreadable";
    e.rewrite(file, GOOD);
    for look in 4..unusable::RENAMED_EVERY {
        e.look();
        assert!(
            e.notice().ends_with(&format!("{file}: {}.", broken())),
            "{look}"
        );
    }
    e.look();
    assert!(e.notice().ends_with(&format!("{file}: can be read again.")));
}

// 9.

/// A link whose target is gone: no OCR while it holds the name, whose result could not be
/// written. The link itself is renamed.
#[cfg(unix)]
#[test]
fn a_link_without_a_target_is_renamed() {
    let mut e = Env::of(&["V"]);
    std::os::unix::fs::symlink("gone", e.lib("S/V.mokuro")).unwrap();
    e.start();
    let said =
        "S/V.mokuro: cannot be read (a link without a target). Bunko renames it if this stays so.";
    assert_eq!(e.notice(), blocks(said));
    for _ in 0..3 {
        assert!(e.owed("S/V.cbz").is_empty());
        e.look();
    }
    assert_eq!(e.names("S"), ["V.cbz", "V.mokuro.unreadable"]);
    let link = std::fs::read_link(e.lib("S/V.mokuro.unreadable")).unwrap();
    assert_eq!(link, Path::new("gone"));
    assert_eq!(e.owed("S/V.cbz"), ["g-1"]);
    let made = e.install("S/V.cbz", 0);
    assert!(matches!(made, Outcome::Installed(_)), "{made:?}");
    assert!(e.owed("S/V.cbz").is_empty());
}

// 10.

/// What is neither damaged nor unreadable, but no text either, stays and is shown.
#[test]
fn files_that_are_no_ocr_files_stay_and_are_shown() {
    let mut e = Env::of(&["A", "B", "C", "D", "E"]);
    e.write("S/A.mokuro", b"null");
    e.write("S/B.mokuro", b" [] ");
    e.write("S/C.mokuro", GOOD);
    e.write("S/D.mokuro/inside.txt", b"x");
    e.write("S/E.MOKURO.gz/inside.txt", b"x");
    let all = e.names("S");
    // A small cap: the third is over it.
    let capped = |path: &Path| match read(path) {
        (SidecarCheck::Valid, stamp) => (SidecarCheck::TooLarge, stamp),
        other => other,
    };
    e.look_as(true, &capped);
    for _ in 0..5 {
        let hint = &e.notices()[0].2;
        assert!(
            hint.ends_with("S/A.mokuro: not an OCR file.\nS/B.mokuro: not an OCR file.\nS/C.mokuro: larger than 256 MiB.\nS/D.mokuro: a folder has this name.\nS/E.MOKURO.gz: a folder has this name."),
            "{hint}"
        );
        assert_eq!(e.look_as(false, &capped), 0);
        assert_eq!(e.names("S"), all);
    }
    assert!(e.owed("S/D.cbz").is_empty() && e.owed("S/E.cbz").is_empty());
}

/// A text that is there, but packed or saved otherwise than it is read, may hold
/// corrections: it stays, and the page says what is wrong with it.
#[test]
fn a_text_that_can_be_repaired_stays_and_is_shown() {
    let mut e = Env::of(&["A", "B", "C", "D", "E", "F", "G"]);
    let utf16 = std::str::from_utf8(GOOD).unwrap().encode_utf16();
    let utf16: Vec<u8> = utf16.flat_map(u16::to_le_bytes).collect();
    for (name, bytes) in [
        ("A.mokuro", gzipped(GOOD)),
        ("B.mokuro.gz", GOOD.to_vec()),
        ("C.mokuro.gz", gzipped(&gzipped(GOOD))),
        ("D.mokuro", [b"\xff\xfe", &utf16[..]].concat()),
        ("E.mokuro.gz", [&gzipped(GOOD)[..], b"left over"].concat()),
        ("F.mokuro", utf16),
        ("G.mokuro", ["\u{feff}\u{feff}".as_bytes(), GOOD].concat()),
    ] {
        e.write(&format!("S/{name}"), &bytes);
        e.hour_old(&format!("S/{name}"));
    }
    let all = e.names("S");
    assert_eq!(e.start(), 0);
    for _ in 0..5 {
        let hint = &e.notices()[0].2;
        assert!(
            hint.ends_with("S/A.mokuro: compressed, but its name has no .gz (add .gz to the name).\nS/B.mokuro.gz: not compressed, but its name has .gz (take .gz off the name).\nS/C.mokuro.gz: compressed more than once.\nS/D.mokuro: not saved as plain UTF-8.\nS/E.mokuro.gz: longer than its text, with other data behind it.\nand 2 more."),
            "{hint}"
        );
        assert_eq!(e.look(), 0);
        assert_eq!(e.names("S"), all);
    }
}

/// No regular file: it is never opened (a pipe would hold the look).
#[cfg(unix)]
#[test]
fn a_device_is_not_opened() {
    let mut e = Env::of(&["V"]);
    std::os::unix::fs::symlink("/dev/null", e.lib("S/V.mokuro")).unwrap();
    e.look_as(true, &|path| panic!("read {}", path.display()));
    assert_eq!(e.notice(), blocks("S/V.mokuro: not an OCR file."));
}

/// The companion files macOS writes beside each file on a share (`._V.cbz`) are no volume
/// and no text.
#[test]
fn companion_files_are_left_alone() {
    let mut e = Env::of(&["V"]);
    e.write("S/V.mokuro", GOOD);
    for name in ["._V.cbz", "._V.mokuro", "._V.mokuro.gz.unreadable"] {
        e.write(
            &format!("S/{name}"),
            b"\x00\x05\x16\x07\x00\x02\x00\x00Mac OS X",
        );
        e.hour_old(&format!("S/{name}"));
    }
    let all = e.names("S");
    assert_eq!(e.start(), 0);
    for _ in 0..5 {
        assert!(e.notices().is_empty(), "{:?}", e.notices());
        assert_eq!(e.look(), 0);
    }
    assert_eq!(e.names("S"), all);
}

/// A file that blocks nothing because its volume, or the series it is in, is frozen (two
/// spellings of one name) is neither shown nor touched.
#[test]
fn a_frozen_volume_is_not_shown() {
    for (one, other) in [("V", "v"), ("Straße", "STRASSE")] {
        let mut e = Env::of(&[one, other, "W"]);
        if e.names("S").len() < 3 {
            eprintln!("skipped {one}: this disk holds one spelling of a name");
            continue;
        }
        e.write(&format!("S/{one}.mokuro"), BROKEN);
        e.write(&format!("S/{other}.mokuro.gz"), DAMAGED);
        e.hour_old(&format!("S/{other}.mokuro.gz"));
        e.write("S/W.mokuro", GOOD);
        for series in [one, other] {
            e.write(&format!("{series}/X.cbz"), &cbz(1));
            e.write(&format!("{series}/X.mokuro"), DAMAGED);
            e.hour_old(&format!("{series}/X.mokuro"));
        }
        let all = [e.names("S"), e.names(one), e.names(other)];
        assert_eq!(e.start(), 0);
        for _ in 0..5 {
            assert!(e.notices().is_empty(), "{:?}", e.notices());
            assert_eq!(e.look(), 0);
        }
        assert_eq!([e.names("S"), e.names(one), e.names(other)], all);
    }
}

// 14.

/// The words of the four notices, for one file and for several.
#[test]
fn the_notices() {
    let mut e = Env::of(&["A", "B", "C", "D", "E", "F", "G"]);
    let why = broken();
    e.write("S/A.mokuro", BROKEN);
    e.start();
    assert_eq!(
        e.notices(),
        [(
            "fail".to_string(),
            "1 file blocks OCR: Bunko cannot use it".to_string(),
            format!(
                "OCR for it waits until the file is repaired or moved out of the library. It may hold corrections, so keep a copy before you delete it.\nS/A.mokuro: {why}. Bunko renames it if this stays so."
            )
        )]
    );
    e.write("S/B.mokuro", b"null");
    e.look();
    assert_eq!(
        e.notices(),
        [(
            "fail".to_string(),
            "2 files block OCR: Bunko cannot use them".to_string(),
            format!(
                "OCR for them waits until the files are repaired or moved out of the library. They may hold corrections, so keep a copy before you delete them.\nS/A.mokuro: {why}. Bunko renames it if this stays so.\nS/B.mokuro: not an OCR file."
            )
        )]
    );
    e.write("S/B.mokuro", DAMAGED);
    e.look();
    let hint = &e.notices()[0].2;
    assert!(hint.ends_with("S/B.mokuro: damaged. Bunko renames it if this stays so."));
    e.own("S/B.mokuro");
    e.look();
    let hint = &e.notices()[0].2;
    assert!(hint.ends_with("S/B.mokuro: damaged. Bunko deletes it if this stays so."));
    std::fs::remove_file(e.lib("S/B.mokuro")).unwrap();
    e.look();
    let renamed = format!("{RENAMED}\nS/A.mokuro.unreadable: {why}.");
    assert_eq!(e.notice(), renamed);
    e.write("S/B.mokuro.unreadable", GOOD);
    e.look();
    assert_eq!(
        e.notices(),
        [(
            "warn".to_string(),
            "2 OCR files could not be used, so Bunko renamed them".to_string(),
            format!(
                "{RENAMED_SOME}\nS/A.mokuro.unreadable: {why}.\nS/B.mokuro.unreadable: can be read again."
            )
        )]
    );
    std::fs::remove_file(e.lib("S/A.mokuro.unreadable")).unwrap();
    std::fs::remove_file(e.lib("S/B.mokuro.unreadable")).unwrap();
    e.write("S/A.edit.mokuro", DAMAGED);
    e.write("S/B.edit.mokuro.gz", DAMAGED);
    e.start();
    assert_eq!(
        e.notices(),
        [(
            "warn".to_string(),
            "2 damaged OCR files may hold corrections, so Bunko keeps them".to_string(),
            format!("{KEPT_SOME}\nS/A.edit.mokuro: damaged.\nS/B.edit.mokuro.gz: damaged.")
        )]
    );
    std::fs::remove_file(e.lib("S/A.edit.mokuro")).unwrap();
    std::fs::remove_file(e.lib("S/B.edit.mokuro.gz")).unwrap();
    for name in ["A", "B", "C", "D", "E", "F", "G"] {
        e.write(&format!("S/{name}.mokuro"), BROKEN);
    }
    e.look();
    let files = ["A", "B", "C", "D", "E"].map(|n| format!("S/{n}.mokuro: {why}."));
    assert_eq!(
        e.notices(),
        [(
            "fail".to_string(),
            "More than 5 OCR files cannot be read, so Bunko changes none of them".to_string(),
            format!(
                "This is usually a wrong file permission, or a problem with the disk or network share. Repair the files or move them out of the library; at 5 or fewer Bunko goes on by itself. Renamed files count too while they cannot be read. First ones:\n{}\nand 2 more.",
                files.join("\n")
            )
        )]
    );
    e.fault("T", Fault::Closed);
    std::fs::create_dir_all(e.lib("T")).unwrap();
    e.look();
    let files = ["A", "B", "C", "D"].map(|n| format!("S/{n}.mokuro: {why}."));
    assert_eq!(
        e.notices(),
        [(
            "fail".to_string(),
            "More than 5 OCR files and folders cannot be read, so Bunko changes none of them"
                .to_string(),
            format!(
                "This is usually a wrong file permission, or a problem with the disk or network share. Repair the files or move them out of the library; at 5 or fewer Bunko goes on by itself. Renamed files count too while they cannot be read, as do folders. First ones:\nT: cannot be listed ({}).\n{}\nand 3 more.",
                the_error(),
                files.join("\n")
            )
        )]
    );
}

// A volume whose archive lacks pages, and a server where no OCR can run.

/// The text of three pages, `001.png` to `003.png`, with `line` in each.
fn three_pages(line: &[u8]) -> Vec<u8> {
    let mut text = br#"{"version":"0.2.5","volume_uuid":"old","pages":["#.to_vec();
    for n in 1..=3 {
        let sep = if n > 1 { "," } else { "" };
        text.extend(format!(r#"{sep}{{"img_path":"{n:03}.png","blocks":[{{"lines":[""#).bytes());
        text.extend(line);
        text.extend(br#""]}]}"#);
    }
    text.extend(b"]}");
    text
}

/// Files with bad content that name three pages: the file's name, its bytes, what the page
/// says of it, and how it counts the pages that `S/V.cbz` lacks.
fn three_pages_damaged() -> [(&'static str, Vec<u8>, &'static str, &'static str); 5] {
    let whole = three_pages(b"a line");
    let cut = whole[..whole.len() - 12].to_vec();
    // The second byte of these characters is a backslash.
    let shift_jis = three_pages(b"\x95\x5c\x83\x5c\x95\x5c");
    let long: String = (0..9000u32)
        .map(|n| (n * 7919 % 10007).to_string())
        .collect();
    let long = [&whole[..whole.len() - 6], long.as_bytes()].concat();
    let gz = gzipped(&long);
    let mut wrong_sum = gz.clone();
    wrong_sum[gz.len() - 8] ^= 1;
    [
        ("V.mokuro", three_pages(b"a corr\xffction"), BAD, ""),
        ("V.mokuro", shift_jis, BAD, "at least "),
        ("V.mokuro", cut, "damaged", "at least "),
        (
            "V.mokuro.gz",
            gz[..gz.len() / 2].to_vec(),
            "damaged",
            "at least ",
        ),
        ("V.mokuro.gz", wrong_sum, "damaged", "at least "),
    ]
}

const BAD: &str = "has characters that are not UTF-8";

/// How the page words that the archive of a volume lacks `pages` ("2 pages").
fn lacks(pages: &str) -> String {
    format!(
        ", and names {pages} that the volume's archive does not have. Replace the archive with a complete one."
    )
}

/// While the archive lacks pages that the file still names, the file stays, Bunko's own
/// too: OCR could not make the text of those pages again. The page says so. With a complete
/// archive in its place the file goes at the next look.
#[test]
fn a_file_that_names_missing_pages_stays() {
    for (name, bytes, why, about) in three_pages_damaged() {
        for (start, own) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut e = Env::of(&["V"]);
            let file = format!("S/{name}");
            e.write(&file, &bytes);
            if start {
                e.hour_old(&file);
            }
            if own {
                e.own(&file);
            }
            let said = blocks(&format!(
                "{file}: {why}{}",
                lacks(&format!("{about}2 pages"))
            ));
            for look in 0..6 {
                let removed = if start && look == 0 {
                    e.start()
                } else {
                    e.look()
                };
                assert_eq!(removed, 0);
                assert_eq!(e.names("S"), ["V.cbz", name], "{why} {start} {own}");
                assert_eq!(e.notice(), said);
            }
            assert_eq!(std::fs::read(e.lib(&file)).unwrap(), bytes);
            assert!(e.changed.borrow().is_empty());
            e.write("S/V.cbz", &cbz(2));
            e.look();
            let one = blocks(&format!(
                "{file}: {why}{}",
                lacks(&format!("{about}1 page"))
            ));
            assert_eq!(e.notice(), one);

            e.write("S/V.cbz", &cbz(3));
            let deleted = own && why == "damaged";
            assert_eq!(e.look(), usize::from(deleted));
            assert!(!e.lib(&file).exists());
            let kept = e.lib(&format!("{file}.unreadable"));
            assert_eq!(kept.exists(), !deleted);
            assert_eq!(e.owed("S/V.cbz"), ["g-1"]);
        }
    }
}

/// With a complete archive the same files go as any other, also when its pages only have
/// other names than the file gives them.
#[test]
fn a_damaged_file_of_a_complete_volume_goes() {
    let complete = [
        cbz(3),
        cbz_of(&["a.png", "b.png", "c.png"].map(String::from)),
    ];
    for (name, bytes, why, _) in three_pages_damaged() {
        for (archive, own) in complete.iter().flat_map(|a| [(a, false), (a, true)]) {
            let mut e = Env::of(&[]);
            let file = format!("S/{name}");
            e.write("S/V.cbz", archive);
            e.write(&file, &bytes);
            e.hour_old(&file);
            if own {
                e.own(&file);
            }
            let deleted = own && why == "damaged";
            assert_eq!(e.start(), usize::from(deleted), "{why}: {:?}", e.notices());
            assert!(!e.lib(&file).exists(), "{why}: {:?}", e.notices());
            assert_eq!(e.lib(&format!("{file}.unreadable")).exists(), !deleted);
        }
    }
}

/// Wrong bytes in a compressed file change what comes behind them, names of pages too:
/// such a name is no page that a complete archive lacks.
#[test]
fn a_gzip_with_wrong_bytes_of_a_complete_volume_goes() {
    let page = |n: u32| {
        let line: String = (0..100)
            .map(|i| (i * n * 7919 % 10007).to_string())
            .collect();
        format!(r#"{{"img_path":"{n:03}.png","blocks":[{{"lines":["{line}"]}}]}}"#)
    };
    let pages: Vec<String> = (1..=200).map(page).collect();
    let gz = gzipped(format!(r#"{{"pages":[{}]}}"#, pages.join(",")).as_bytes());
    let e = &mut Env::of(&[]);
    let archive = cbz(200);
    for n in 1..=30 {
        let mut wrong = gz.clone();
        wrong[gz.len() / 32 * n] ^= 1 << (n % 8);
        e.write(&format!("S/V{n}.cbz"), &archive);
        e.write(&format!("S/V{n}.mokuro.gz"), &wrong);
        e.hour_old(&format!("S/V{n}.mokuro.gz"));
    }
    e.start();
    let stay: Vec<String> = e.names("S");
    let stay: Vec<&String> = stay.iter().filter(|n| n.ends_with(".gz")).collect();
    assert!(stay.is_empty(), "{stay:?}: {:?}", e.notices());
}

/// Pages that are numbered anew in each chapter, in an archive with one more folder around
/// them: a file cut off in the second chapter names none that is missing.
#[test]
fn a_cut_off_file_with_chapters_of_a_complete_volume_goes() {
    let names: Vec<String> = (0..60)
        .map(|n| format!("c{}/{:03}.png", n / 20 + 1, n % 20 + 1))
        .collect();
    let pages = names[..30]
        .iter()
        .map(|n| format!(r#"{{"img_path":"{n}"}},"#));
    let cut = format!(r#"{{"pages":[{}"#, pages.collect::<String>());
    let mut e = Env::of(&[]);
    let images: Vec<String> = names.iter().map(|n| format!("Vol 1/{n}")).collect();
    e.write("S/V.cbz", &cbz_of(&images));
    e.write("S/V.mokuro", cut.as_bytes());
    e.hour_old("S/V.mokuro");
    e.start();
    assert!(!e.lib("S/V.mokuro").exists(), "{:?}", e.notices());
}

/// A file that waits for its archive or for OCR is read whole for four looks, then once an
/// hour. A new archive is seen at the next look.
#[test]
fn a_waiting_file_is_read_once_an_hour() {
    for ocr in [true, false] {
        let mut e = Env::of(&["V", "W"]);
        let damaged = &three_pages_damaged()[2].1;
        for name in ["V", "W"] {
            e.write(&format!("S/{name}.mokuro"), damaged);
        }
        e.ocr.set(ocr);
        e.start();
        for _ in 1..4 {
            e.look();
        }
        // One that names no page, seen when it is read again.
        let mut other = DAMAGED.to_vec();
        other.resize(damaged.len(), b' ');
        e.rewrite("S/V.mokuro", &other);
        let reads = Cell::new(0);
        let counted = |path: &Path| {
            reads.set(reads.get() + 1);
            read(path)
        };
        let said = e.notice();
        for look in 4..unusable::RENAMED_EVERY - 1 {
            e.look_as(false, &counted);
            assert_eq!((reads.get(), e.notice()), (0, said.clone()), "{look}");
        }
        e.ocr.set(true);
        e.write("S/W.cbz", &cbz(3));
        e.look_as(false, &counted);
        assert!(e.lib("S/W.mokuro.unreadable").exists());
        e.look_as(false, &counted);
        assert!(e.lib("S/V.mokuro.unreadable").exists());
    }
}

/// The same while the archive cannot be read.
#[test]
fn a_file_with_a_damaged_archive_is_read_once_an_hour() {
    let mut e = Env::of(&["V"]);
    e.write("S/V.cbz", b"no archive");
    e.write("S/V.mokuro", DAMAGED);
    e.start();
    for _ in 1..4 {
        e.look();
    }
    let reads = Cell::new(0);
    let counted = |path: &Path| {
        reads.set(reads.get() + 1);
        read(path)
    };
    for look in 4..unusable::RENAMED_EVERY - 1 {
        e.look_as(false, &counted);
        assert_eq!(reads.get(), 0, "{look}");
    }
    e.write("S/V.cbz", &cbz(1));
    e.look_as(false, &counted);
    assert_eq!(e.names("S"), ["V.cbz", "V.mokuro.unreadable"]);
}

/// Bunko's own damaged file that blocks nothing waits for the archive too, and so does any
/// of its own whose archive cannot be read: nobody can tell then whether it lacks pages.
#[test]
fn bunkos_own_damaged_files_wait_for_the_archive() {
    let damaged = &three_pages_damaged()[2].1;
    let mut e = Env::of(&["V", "W", "X"]);
    e.write("S/V.mokuro", GOOD);
    e.write("S/W.cbz", b"no archive");
    e.write("S/X.cbz", b"no archive");
    let files = [
        "S/V.old.mokuro",
        "S/W.old.mokuro",
        "S/X.mokuro",
        "S/gone.mokuro",
    ];
    for file in files {
        e.write(file, damaged);
        e.hour_old(file);
        e.own(file);
    }
    // One without an archive goes.
    assert_eq!(e.start(), 1);
    assert!(!e.lib("S/gone.mokuro").exists());
    let unread = "damaged, and the volume's archive cannot be read either (damaged).";
    for _ in 0..6 {
        let notices = e.notices();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].2.ends_with(&format!("\nS/X.mokuro: {unread}")));
        assert_eq!(
            (notices[1].0.as_str(), notices[1].1.as_str()),
            (
                "warn",
                "2 damaged OCR files wait for their volumes' archives"
            )
        );
        assert_eq!(
            notices[1].2,
            format!(
                "They do not hold up OCR. Once the archives are whole and OCR can run, Bunko deletes them.\nS/V.old.mokuro: damaged{}\nS/W.old.mokuro: {unread}",
                lacks("at least 2 pages")
            )
        );
        assert_eq!(e.look(), 0);
    }
    e.write("S/W.cbz", &cbz(3));
    e.write("S/X.cbz", &cbz(3));
    assert_eq!(e.look(), 2);
    assert_eq!(
        e.notice(),
        format!(
            "warn: 1 damaged OCR file waits for its volume's archive — It does not hold up OCR. Once the archive is whole and OCR can run, Bunko deletes it.\nS/V.old.mokuro: damaged{}",
            lacks("at least 2 pages")
        )
    );
    e.write("S/V.cbz", &cbz(3));
    assert_eq!(e.look(), 1);
    assert!(e.notices().is_empty(), "{:?}", e.notices());
}

/// The archive and OCR are asked once more right before the file goes.
#[test]
fn a_file_stays_when_its_archive_or_ocr_goes_in_the_meantime() {
    for (archive_goes, own) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut e = Env::of(&[]);
        e.write("S/V.cbz", &cbz(3));
        e.write("S/V.mokuro", &three_pages_damaged()[2].1);
        e.hour_old("S/V.mokuro");
        if own {
            e.own("S/V.mokuro");
        }
        let (cbz_path, ocr) = (e.lib("S/V.cbz"), e.ocr.clone());
        let reads = Cell::new(0);
        let removed = e.look_as(true, &|path| {
            reads.set(reads.get() + 1);
            if reads.get() == 2 && archive_goes {
                std::fs::write(&cbz_path, cbz(1)).unwrap();
            } else if reads.get() == 2 {
                ocr.set(false);
            }
            read(path)
        });
        assert_eq!((removed, reads.get()), (0, 2));
        assert_eq!(e.names("S"), ["V.cbz", "V.mokuro"]);
    }
}

/// An archive is replaced in two steps by many: deleted, and put there anew. Bunko's own
/// damaged file that waited for it is not deleted in between.
#[test]
fn a_file_waits_while_its_archive_is_replaced() {
    let mut e = Env::of(&["V"]);
    e.write("S/V.mokuro", &three_pages_damaged()[2].1);
    e.hour_old("S/V.mokuro");
    e.own("S/V.mokuro");
    e.start();
    for _ in 1..6 {
        e.look();
    }
    std::fs::remove_file(e.lib("S/V.cbz")).unwrap();
    for _ in 1..4 {
        assert_eq!(e.look(), 0);
    }
    e.write("S/V.cbz", &cbz(2));
    for _ in 0..6 {
        assert_eq!(e.look(), 0);
        assert!(e.notice().contains("names at least 1 page that"));
    }
    // One that does not come back takes the file with it, as ever.
    std::fs::remove_file(e.lib("S/V.cbz")).unwrap();
    assert_eq!((0..6).map(|_| e.look()).sum::<usize>(), 1);
}

/// The same whenever the archive goes: before a look that reads the file again, and before
/// the first look at which OCR can run, which else goes on as the look at start.
#[test]
fn a_file_waits_for_its_archive_from_any_look_on() {
    for (looks, ocr) in (1..=13).map(|n| (n, true)).chain([(1, false), (2, false)]) {
        let mut e = Env::of(&["V", "W"]);
        for file in ["S/V.mokuro", "S/W.mokuro"] {
            e.write(file, &three_pages_damaged()[2].1);
            e.hour_old(file);
            e.own(file);
        }
        e.write("S/W.cbz", &cbz(if ocr { 1 } else { 3 }));
        e.ocr.set(ocr);
        e.start();
        for _ in 1..looks {
            e.look();
        }
        e.ocr.set(true);
        std::fs::remove_file(e.lib("S/V.cbz")).unwrap();
        for _ in 0..3 {
            e.look();
            assert!(e.lib("S/V.mokuro").exists(), "{looks} {ocr}");
        }
        assert_eq!(e.lib("S/W.mokuro").exists(), ocr);
    }
}

/// Nor does it go sooner when its archive goes while no OCR can run: that the look at start
/// saw it counts no more, and a file that came later has to stay the same as ever.
#[test]
fn a_file_without_its_archive_waits_as_long_without_ocr() {
    let mut e = Env::of(&["V"]);
    let damaged = &three_pages_damaged()[2].1;
    let own = |e: &mut Env, file: &str| {
        e.write(file, damaged);
        e.hour_old(file);
        e.own(file);
    };
    e.write("S/X.cbz", &cbz(3));
    own(&mut e, "S/V.mokuro");
    own(&mut e, "S/W.mokuro");
    e.ocr.set(false);
    e.start();
    std::fs::remove_file(e.lib("S/V.cbz")).unwrap();
    own(&mut e, "S/X.mokuro");
    e.look();
    e.look();
    e.ocr.set(true);
    // Only the one that nothing but OCR held back goes on as at start.
    assert_eq!(e.look(), 1);
    assert_eq!(e.names("S"), ["V.mokuro", "X.cbz", "X.mokuro"]);
    e.look();
    assert_eq!(e.look(), 1);
    assert_eq!(e.names("S"), ["X.cbz"]);
}

/// Folder names in Shift_JIS cannot be compared, but there are more pages than images.
#[test]
fn a_file_whose_page_names_cannot_be_read_stays() {
    let names = [
        &b"\x95\x5c\x88\xea/1"[..],
        b"\x95\x5c\x88\xea/2",
        b"\x95\x5c\x93\xf1/1",
    ];
    let names = names.map(|n| [b"{\"img_path\":\"", n, b".png\"}"].concat());
    let pages = names.join(&b","[..]);
    let text = [&b"{\"pages\":["[..], &pages, b"]}"].concat();
    let mut e = Env::of(&[]);
    // The folders of two chapters look the same once their bytes are lost.
    let images = ["一/1.png", "一/2.png", "二/1.png"].map(String::from);
    e.write("S/V.cbz", &cbz_of(&images[..2]));
    e.write("S/V.mokuro", &text);
    e.hour_old("S/V.mokuro");
    e.start();
    let said = blocks(&format!("S/V.mokuro: {BAD}{}", lacks("at least 1 page")));
    assert_eq!(e.notice(), said);
    e.write("S/V.cbz", &cbz_of(&images));
    for _ in 1..unusable::TRIES {
        e.look();
    }
    assert!(e.lib("S/V.mokuro.unreadable").exists());
}

/// A reader takes `<archive>.webp` for the cover: a file that names it names no page.
#[test]
fn a_file_that_names_the_cover_goes() {
    let mut e = Env::of(&[]);
    let images = ["001.png", "002.png", "V.webp"].map(String::from);
    e.write("S/V.cbz", &cbz_of(&images));
    let pages = images.map(|n| format!(r#"{{"img_path":"{n}"}},"#)).concat();
    e.write("S/V.mokuro", format!(r#"{{"pages":[{pages}"#).as_bytes());
    e.hour_old("S/V.mokuro");
    e.start();
    assert!(e.lib("S/V.mokuro.unreadable").exists(), "{:?}", e.notices());
}

/// While no OCR can run nothing would make a text again: no file is renamed or deleted,
/// whatever is wrong with it. The page names those that block OCR as ever, and why they
/// stay. Once OCR can run, the next look goes on.
#[test]
fn without_ocr_no_file_goes() {
    let mut e = Env::of(&["U", "V", "W", "X"]);
    for (name, bytes) in [
        ("U.mokuro", DAMAGED),
        ("V.mokuro", DAMAGED),
        ("W.mokuro", BAD_BYTE),
        ("X.mokuro", BROKEN),
        ("X.old.mokuro", DAMAGED),
    ] {
        e.write(&format!("S/{name}"), bytes);
        e.hour_old(&format!("S/{name}"));
    }
    e.own("S/U.mokuro");
    e.own("S/X.old.mokuro");
    e.ocr.set(false);
    let all = e.names("S");
    assert_eq!(e.start(), 0);
    let stays = |does: &str| {
        format!(
            "Bunko {does} it once OCR can run: this server runs none now, and no processor is connected."
        )
    };
    for _ in 0..6 {
        assert_eq!(e.names("S"), all);
        assert_eq!(
            e.notice(),
            format!(
                "fail: 4 files block OCR: Bunko cannot use them — OCR for them waits until the files are repaired or moved out of the library. They may hold corrections, so keep a copy before you delete them.\nS/U.mokuro: damaged. {}\nS/V.mokuro: damaged. {}\nS/W.mokuro: {BAD}. {}\nS/X.mokuro: {}. {}",
                stays("deletes"),
                stays("renames"),
                stays("renames"),
                broken(),
                stays("renames")
            )
        );
        assert_eq!(e.look(), 0);
    }
    assert!(e.changed.borrow().is_empty());

    e.ocr.set(true);
    assert_eq!(e.look(), 2);
    let mut left: Vec<String> = ["V", "W", "X"]
        .iter()
        .map(|v| format!("{v}.mokuro.unreadable"))
        .chain(["U", "V", "W", "X"].iter().map(|v| format!("{v}.cbz")))
        .collect();
    left.sort();
    assert_eq!(e.names("S"), left);
}

/// What the look at start would have done, had OCR been able to run, the first look at
/// which it can does. A file that is new waits as ever.
#[test]
fn the_first_look_with_ocr_goes_on_as_at_start() {
    let mut e = Env::of(&["U", "V", "W", "X"]);
    for name in ["U", "V", "W"] {
        e.write(&format!("S/{name}.mokuro"), DAMAGED);
    }
    e.hour_old("S/U.mokuro");
    e.hour_old("S/V.mokuro");
    e.own("S/U.mokuro");
    e.ocr.set(false);
    assert_eq!(e.start(), 0);
    assert!(e.looks.wait_for_ocr());
    // Whoever copies this one in may have given it its old date before its end is there.
    e.write("S/X.mokuro", DAMAGED);
    e.hour_old("S/X.mokuro");
    e.ocr.set(true);
    assert_eq!(e.look(), 1);
    assert!(!e.looks.wait_for_ocr());
    let left = [
        "U.cbz",
        "V.cbz",
        "V.mokuro.unreadable",
        "W.cbz",
        "W.mokuro",
        "X.cbz",
        "X.mokuro",
    ];
    assert_eq!(e.names("S"), left);
}

// 12 and 15, and the running server.

mod server {
    use super::*;
    use bunko_core::config::LibraryBackend;
    use bunko_core::{Config, Role};
    use bunko_db::UserStatus;
    use bunko_remote::fake::{FakeBackend, FakeOp};
    use bunko_server::app::start_library_services;
    use bunko_server::app::{ServeOptions, Services, SidecarWatch, assemble};
    use bunko_server::ocr::sched::{Msg, RegisterInput, RegisterOutcome};
    use bunko_server::ocr::{LocalChannels, LocalProcessorFactory, LocalStart};
    use tokio_util::sync::CancellationToken;

    /// What the start of this server's own OCR does.
    #[derive(Clone, Copy)]
    enum OwnOcr {
        /// Comes up, and can run no model.
        Up,
        /// Goes on for as long as the test runs.
        Starts,
        /// Fails after a moment.
        Fails,
    }

    impl LocalProcessorFactory for OwnOcr {
        fn start(&self, _: &Path, cancel: CancellationToken) -> LocalStart {
            let own = *self;
            Box::pin(async move {
                match own {
                    OwnOcr::Up => {}
                    OwnOcr::Starts => cancel.cancelled().await,
                    OwnOcr::Fails => tokio::time::sleep(Duration::from_millis(500)).await,
                }
                if !matches!(own, OwnOcr::Up) {
                    return Err("no OCR in this test".into());
                }
                let (ops, held_ops) = tokio::sync::mpsc::channel(64);
                let (held_events, events) = tokio::sync::mpsc::channel(1);
                tokio::spawn(async move {
                    let _held = (held_ops, held_events);
                    std::future::pending::<()>().await
                });
                Ok(LocalChannels {
                    ops,
                    events,
                    catalog: Default::default(),
                    host: Default::default(),
                    finished: None,
                    changed: None,
                })
            })
        }
    }

    fn with_ocr(ocr: OwnOcr) -> ServeOptions {
        ServeOptions {
            local: Some(Arc::new(ocr)),
            ..Default::default()
        }
    }

    struct Server {
        dir: tempfile::TempDir,
        services: Services,
        stop: CancellationToken,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.cancel();
        }
    }

    impl Server {
        /// Services over a library filled by `fill` (given the folder that holds `library/`
        /// on this disk, or the connected folder), not started yet.
        async fn new(
            backend: LibraryBackend,
            fake: Option<&Arc<FakeBackend>>,
            fill: impl FnOnce(&Path),
        ) -> Server {
            Server::with(&with_ocr(OwnOcr::Up), backend, fake, fill).await
        }

        async fn with(
            options: &ServeOptions,
            backend: LibraryBackend,
            fake: Option<&Arc<FakeBackend>>,
            fill: impl FnOnce(&Path),
        ) -> Server {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("storage");
            let mut config = Config::default();
            config.storage.base_path = base.clone();
            config.storage.library.backend = backend;
            config.server.serve_readers = true;
            config.ocr.autobench = false;
            config.catalog.enrich_community = false;
            let no_lease = |c: &mut bunko_remote::RemoteStoreConfig| c.lease = false;
            match (backend, fake) {
                (_, Some(fake)) => bunko_server::storage::testing::register_tuned(
                    &base,
                    fake.clone(),
                    Some(no_lease),
                ),
                (LibraryBackend::Folder, _) => {
                    let folder = dir.path().join("connected");
                    fill(&folder);
                    config.storage.library.path = Some(folder);
                    bunko_server::storage::test_cloud::register_tune(&base, no_lease);
                }
                _ => fill(&base.join("library")),
            }
            let services = Services::new(config, None, options).unwrap();
            services
                .db
                .create_user("admin", "pass1234", Role::Admin, UserStatus::Active, "")
                .unwrap();
            Server {
                dir,
                services,
                stop: CancellationToken::new(),
            }
        }

        fn start(&self) {
            drop(start_library_services(&self.services, self.stop.clone()));
        }

        /// The metadata pass over a connected library, once all of it is listed.
        async fn compile(&self) {
            let storage = self.services.storage.clone().unwrap();
            let steady = move || storage.wait_steady(Duration::from_secs(20));
            assert!(bunko_core::mem::spawn_blocking(steady).await.unwrap());
            self.services.library.recompile_all_now().await;
        }

        /// The notices about OCR files in the admin's storage status.
        fn notices(&self) -> Vec<String> {
            let status =
                bunko_core::mem::block_in_place(|| self.services.storage_control.status_json());
            let problems = status["problems"].as_array().unwrap().iter();
            problems
                .filter(|p| p["kind"].as_str().unwrap().starts_with("ocr-files-"))
                .map(|p| {
                    format!(
                        "{} {}",
                        p["text"].as_str().unwrap(),
                        p["hint"].as_str().unwrap()
                    )
                })
                .collect()
        }

        /// A look, and the notices after it.
        async fn look(&self, watch: SidecarWatch) -> (SidecarWatch, Vec<String>) {
            let mut watch = watch;
            let watch = bunko_core::mem::spawn_blocking(move || {
                watch.look(false);
                watch
            });
            (watch.await.unwrap(), self.notices())
        }

        async fn send(&self, method: &str, path: &str) -> (u16, String) {
            use base64::Engine as _;
            use tower::ServiceExt as _;
            let login = base64::engine::general_purpose::STANDARD.encode("admin:pass1234");
            let depth = if method == "PROPFIND" {
                "1"
            } else {
                "infinity"
            };
            let request = http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", "localhost:8080")
                .header("depth", depth)
                .header("authorization", format!("Basic {login}"));
            let app = assemble(&self.services, &ServeOptions::default());
            let request = request.body(axum::body::Body::empty()).unwrap();
            let answer = app.oneshot(request).await.unwrap();
            let status = answer.status().as_u16();
            let body = http_body_util::BodyExt::collect(answer.into_body());
            let body = body.await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    }

    async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while !f() {
            assert!(std::time::Instant::now() < until, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn put(folder: &Path, rel: &str, bytes: &[u8]) {
        let path = folder.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn named(notice: &str) -> &str {
        notice.split("before you delete ").nth(1).unwrap()
    }

    /// A started server looks at once, and again when its own OCR is up. The admin's
    /// storage status has the notices.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_started_server_shows_what_blocks_ocr() {
        let mut server = Server::new(LibraryBackend::Local, None, |library| {
            for name in ["V", "W"] {
                put(library, &format!("S/{name}.cbz"), &cbz(1));
            }
            put(library, "S/V.mokuro", b"null");
            put(library, "S/V.curated.mokuro", DAMAGED);
            put(library, "S/W.mokuro", DAMAGED);
            let old = std::fs::File::options()
                .write(true)
                .open(library.join("S/W.mokuro"));
            let hour_ago = SystemTime::now() - Duration::from_secs(3600);
            old.unwrap().set_modified(hour_ago).unwrap();
        })
        .await;
        // A look leaves a file whose volume is being written just then, as by its new cover.
        server.services.sidecar_look_every = Duration::from_millis(200);
        server.start();
        eventually("the first looks", || server.notices().len() == 3).await;
        let notices = server.notices();
        assert_eq!(named(&notices[0]), "it.\nS/V.mokuro: not an OCR file.");
        assert!(notices[1].ends_with("\nS/V.curated.mokuro: damaged."));
        assert!(notices[2].ends_with("\nS/W.mokuro.unreadable: damaged."));
        let library = server.dir.path().join("storage/library");
        assert!(!library.join("S/W.mokuro").exists());
        for (kept, bytes) in [
            ("V.mokuro", &b"null"[..]),
            ("V.curated.mokuro", DAMAGED),
            ("W.mokuro.unreadable", DAMAGED),
        ] {
            let now = std::fs::read(library.join("S").join(kept));
            assert_eq!(now.unwrap(), bytes, "{kept}");
        }
    }

    /// It looks again and again: a file that is damaged but too new for the look at start
    /// goes after the later ones, and its series is compiled without it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_started_server_goes_on_looking() {
        let options = ServeOptions {
            library_policy: Some(bunko_library::DebouncePolicy {
                debounce: Duration::from_millis(50),
                ..Default::default()
            }),
            ..with_ocr(OwnOcr::Up)
        };
        let mut server = Server::with(&options, LibraryBackend::Local, None, |library| {
            put(library, "S/V.cbz", &cbz(1));
            put(library, "S/V.mokuro", DAMAGED);
        })
        .await;
        // What Bunko wrote a moment ago.
        let row = bunko_db::OcrSidecar {
            sidecar_path: "S/V.mokuro".into(),
            volume_key: "S/V.cbz".into(),
            ..Default::default()
        };
        server.services.db.record_ocr_sidecar(&row).unwrap();
        let every = Duration::from_millis(200);
        server.services.sidecar_look_every = every;
        let started = std::time::Instant::now();
        server.start();
        let library = server.dir.path().join("storage/library");
        eventually("the first look", || !server.notices().is_empty()).await;
        assert!(library.join("S/V.mokuro").exists());
        eventually("the file to go", || !library.join("S/V.mokuro").exists()).await;
        assert!(started.elapsed() >= every * (unusable::TRIES - 1));
        eventually("the notice to go", || server.notices().is_empty()).await;
        eventually("the series file", || {
            let file = std::fs::read(library.join("S/series.json")).unwrap_or_default();
            let series: Value = serde_json::from_slice(&file).unwrap_or_default();
            let volume = &series["volumes"][0];
            volume.is_object() && volume.get("mokuro_size").is_none_or(Value::is_null)
        })
        .await;
    }

    /// A server that runs no OCR itself leaves the files where they are until a processor
    /// is connected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_without_ocr_waits_for_a_processor() {
        let options = ServeOptions::default();
        let mut server = Server::with(&options, LibraryBackend::Local, None, |library| {
            put(library, "S/V.cbz", &cbz(1));
            put(library, "S/V.mokuro", DAMAGED);
            let file = std::fs::File::options()
                .write(true)
                .open(library.join("S/V.mokuro"));
            let hour_ago = SystemTime::now() - Duration::from_secs(3600);
            file.unwrap().set_modified(hour_ago).unwrap();
        })
        .await;
        server.services.sidecar_look_every = Duration::from_millis(100);
        server.start();
        eventually("the first look", || !server.notices().is_empty()).await;
        let file = server.dir.path().join("storage/library/S/V.mokuro");
        for _ in 0..10 {
            let notices = server.notices();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert_eq!(
                named(&notices[0]),
                "it.\nS/V.mokuro: damaged. Bunko renames it once OCR can run: this server runs none now, and no processor is connected."
            );
            assert!(file.exists());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let ocr = &server.services.ocr;
        let (reply, answer) = tokio::sync::oneshot::channel();
        let body = serde_json::json!({
            "protocol": 3, "name": "one", "host": {}, "max_sessions": 1,
            "catalog": {"engines": ["hayai-nova"], "devices": [{"id": "cpu", "label": "CPU"}]},
        });
        let username = "one".to_string();
        let input = RegisterInput {
            username: username.clone(),
            body,
            account_stamp: None,
        };
        ocr.send(Msg::Register { input, reply });
        let RegisterOutcome::Ok(registered) = answer.await.unwrap() else {
            panic!("the processor was refused");
        };
        let (ops, _ops) = tokio::sync::mpsc::unbounded_channel();
        let (reply, answer) = tokio::sync::oneshot::channel();
        ocr.send(Msg::SocketOpen {
            pid: registered.processor_id,
            username,
            ops,
            reply,
        });
        answer.await.unwrap().unwrap();
        eventually("the file to go", || !file.exists()).await;
        assert!(file.with_file_name("V.mokuro.unreadable").exists());
    }

    /// The start of this server's own OCR may fail: until it is up no file goes, the look
    /// at start included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_whose_ocr_does_not_start_keeps_the_files() {
        let options = with_ocr(OwnOcr::Fails);
        let server = Server::with(&options, LibraryBackend::Local, None, |library| {
            put(library, "S/V.cbz", &cbz(1));
            put(library, "S/V.mokuro", DAMAGED);
            let file = std::fs::File::options()
                .write(true)
                .open(library.join("S/V.mokuro"));
            let hour_ago = SystemTime::now() - Duration::from_secs(3600);
            file.unwrap().set_modified(hour_ago).unwrap();
        })
        .await;
        server.start();
        eventually("the first look", || !server.notices().is_empty()).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let notices = server.notices();
        assert!(
            notices[0].contains("Bunko renames it once OCR can run"),
            "{notices:?}"
        );
        let file = server.dir.path().join("storage/library/S/V.mokuro");
        assert!(file.exists());
    }

    /// OCR can run once this server's own is up, not while that starts or when it failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn when_ocr_can_run() {
        for (options, can) in [
            (ServeOptions::default(), false),
            (with_ocr(OwnOcr::Starts), false),
            (with_ocr(OwnOcr::Fails), false),
            (with_ocr(OwnOcr::Up), true),
        ] {
            let server = Server::with(&options, LibraryBackend::Local, None, |_| {}).await;
            let ocr = &server.services.ocr;
            ocr.start(server.stop.clone());
            let up = tokio::time::timeout(Duration::from_secs(3), ocr.until_it_can_run()).await;
            assert_eq!(up.is_ok(), can);
            assert_eq!(bunko_core::mem::block_in_place(|| ocr.can_run()), can);
        }
    }

    /// The library is told of a file that went, whether a watcher sees it or not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_series_of_a_file_that_went_is_compiled_again() {
        let server = Server::new(LibraryBackend::Local, None, |library| {
            for series in ["S", "T"] {
                put(library, &format!("{series}/V.cbz"), &cbz(1));
                put(library, &format!("{series}/V.mokuro"), GOOD);
            }
            put(library, "S/V.mokuro", DAMAGED);
        })
        .await;
        // The library is not started: nothing watches.
        server.services.ocr.start(server.stop.clone());
        server.services.ocr.until_it_can_run().await;
        let library = &server.services.library;
        let mut watch = SidecarWatch::of(&server.services);
        for _ in 0..unusable::TRIES {
            assert!(!library.series_regeneration_pending("S"));
            watch = server.look(watch).await.0;
        }
        assert!(library.series_regeneration_pending("S"));
        assert!(!library.series_regeneration_pending("T"));
    }

    /// The new name is no sidecar's, by rule 2 and for a client: it is listed as any
    /// file, stays when the volume is deleted, and goes with its folder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_renamed_file_is_no_sidecar() {
        use bunko_core::sidecar_names::{SidecarClass, classify, volume_stems};
        let names = ["V.mokuro.unreadable", "V.mokuro.gz.unreadable-2"];
        for name in names {
            let class = classify(name, &volume_stems(["V.cbz"]));
            assert_eq!(class, SidecarClass::Orphan, "{name}");
        }
        let server = Server::new(LibraryBackend::Local, None, |library| {
            put(library, "S/V.cbz", &cbz(1));
            put(library, "S/V.mokuro", GOOD);
            put(library, "S/W.cbz", &cbz(1));
            for name in names {
                put(library, &format!("S/{name}"), BROKEN);
            }
        })
        .await;
        let series = server.dir.path().join("storage/library/S");
        let listed = server.send("PROPFIND", "/mokuro-reader/S").await;
        assert_eq!(listed.0, 207);
        for name in names {
            assert!(listed.1.contains(name), "{name}: {}", listed.1);
        }
        let deleted = server.send("DELETE", "/mokuro-reader/S/V.cbz").await;
        assert!(deleted.0 < 300, "{deleted:?}");
        assert!(!series.join("V.mokuro").exists());
        for name in names {
            assert!(series.join(name).exists(), "{name}");
        }
        let deleted = server.send("DELETE", "/mokuro-reader/S").await;
        assert!(deleted.0 < 300, "{deleted:?}");
        assert!(!series.exists());
    }

    /// In a connected folder a file Bunko cannot use is shown and stays as it is.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connected_folder_is_only_reported_on() {
        let files = [
            ("S/U.mokuro", BAD_BYTE),
            ("S/V.mokuro", DAMAGED),
            ("S/W.mokuro", GOOD),
            ("S/X.mokuro", GOOD),
            ("S/Y.fast.mokuro", DAMAGED),
        ];
        let server = Server::new(LibraryBackend::Folder, None, |folder| {
            for name in ["U", "V", "W", "X", "Y"] {
                put(folder, &format!("S/{name}.cbz"), &cbz(1));
            }
            for (rel, bytes) in files {
                put(folder, rel, bytes);
            }
            // A folder that takes the name, and macOS's companion files.
            put(folder, "S/Z.cbz", &cbz(1));
            put(folder, "S/Z.mokuro/inside.txt", b"x");
            put(folder, "S/._V.cbz", b"Mac OS X");
            put(folder, "S/._V.mokuro", b"Mac OS X");
            mode(&folder.join("S/W.mokuro"), 0o000);
        })
        .await;
        if everything_is_allowed(server.dir.path()) {
            return;
        }
        server.compile().await;
        let folder = server.dir.path().join("connected");
        let library = server.services.core.layout.library();
        let locks: PathLocks = Arc::new(DavLocks(Default::default()));
        let changed = RefCell::new(Vec::new());
        let at = At {
            library: &library,
            db: Some(&server.services.db),
            locks: &locks,
            rows: &rows(),
            changed: &|path| changed.borrow_mut().push(path.to_path_buf()),
            ocr: &|| true,
            check: &unusable::read,
        };
        let mut looks = Looks::default();
        let mut notice = || {
            bunko_core::mem::block_in_place(|| looks.report(&at));
            let problems = looks.problems();
            assert_eq!(problems.len(), 1, "{problems:?}");
            named(problems[0]["hint"].as_str().unwrap()).to_string()
        };
        for _ in 0..6 {
            assert_eq!(
                notice(),
                "them.\nS/U.mokuro: has characters that are not UTF-8.\nS/V.mokuro: damaged.\nS/W.mokuro: cannot be read (Bunko may not read S/W.mokuro).\nS/Z.mokuro: a folder has this name."
            );
        }
        assert!(changed.borrow().is_empty());
        mode(&folder.join("S/W.mokuro"), 0o644);
        for (rel, bytes) in files {
            assert_eq!(std::fs::read(folder.join(rel)).unwrap(), bytes, "{rel}");
        }
        assert_eq!(
            notice(),
            "them.\nS/U.mokuro: has characters that are not UTF-8.\nS/V.mokuro: damaged.\nS/Z.mokuro: a folder has this name."
        );
        // Its series is compiled again.
        assert_eq!(*changed.borrow(), [library.join("S/W.mokuro")]);
    }

    /// A file the metadata pass could not read, and that can be read at the first look: its
    /// series is compiled again, asked for once.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connected_file_readable_at_the_first_look_gets_its_text() {
        let server = Server::new(LibraryBackend::Folder, None, |folder| {
            put(folder, "S/V.cbz", &cbz(1));
            put(folder, "S/V.mokuro", GOOD);
            mode(&folder.join("S/V.mokuro"), 0o000);
        })
        .await;
        if everything_is_allowed(server.dir.path()) {
            return;
        }
        server.compile().await;
        let db = &server.services.db;
        assert_eq!(db.entries_without_their_sidecar().unwrap().len(), 1);
        mode(&server.dir.path().join("connected/S/V.mokuro"), 0o644);
        let library = server.services.core.layout.library();
        let locks: PathLocks = Arc::new(DavLocks(Default::default()));
        let changed = RefCell::new(Vec::new());
        let at = At {
            library: &library,
            db: Some(db),
            locks: &locks,
            rows: &rows(),
            changed: &|path| changed.borrow_mut().push(path.to_path_buf()),
            ocr: &|| true,
            check: &unusable::read,
        };
        let mut looks = Looks::default();
        for _ in 0..3 {
            bunko_core::mem::block_in_place(|| looks.report(&at));
            assert!(looks.problems().is_empty(), "{:?}", looks.problems());
            assert_eq!(*changed.borrow(), [library.join("S/V.mokuro")]);
        }
        server.compile().await;
        assert!(db.entries_without_their_sidecar().unwrap().is_empty());
    }

    /// The same in a cloud library. A file that is fine is not read, a damaged one once,
    /// and while the provider is away there is no look.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cloud_library_is_only_reported_on() {
        let fake = Arc::new(FakeBackend::drive_like());
        for name in ["V", "W"] {
            fake.reader_put(&format!("mokuro-reader/S/{name}.cbz"), &cbz(1));
        }
        let bad = fake.reader_put("mokuro-reader/S/V.mokuro", DAMAGED);
        fake.reader_put("mokuro-reader/S/W.mokuro", GOOD);
        let server = Server::new(LibraryBackend::GDrive, Some(&fake), |_| {}).await;
        server.compile().await;
        server.start();
        eventually("the first look", || !server.notices().is_empty()).await;
        let watch = SidecarWatch::of(&server.services);
        let (watch, notices) = server.look(watch).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(named(&notices[0]), "it.\nS/V.mokuro: damaged.");
        fake.reset_calls();
        let mut watch = watch;
        for _ in 0..5 {
            let (next, now) = server.look(watch).await;
            assert_eq!(now, notices);
            watch = next;
        }
        assert_eq!(fake.calls(FakeOp::Read), 0, "{:?}", fake.read_log());
        assert!(fake.trashed_log().is_empty() && fake.deleted_log().is_empty());
        assert_eq!(fake.content(&bad.pid).unwrap(), DAMAGED);
        assert!(fake.node_at("mokuro-reader/S/V.mokuro").is_some());

        // The sign-in runs out: what the last look found stays on the page.
        fake.fail_next(FakeOp::Changes, bunko_remote::backend::BErr::AuthRevoked);
        let storage = server.services.storage.clone().unwrap();
        storage.fake_store().unwrap().feed().poll_now();
        eventually("the lost sign-in", || {
            storage.health() == bunko_store::Health::NeedsReauth
        })
        .await;
        let db = &server.services.db;
        db.forget_volume_uuids_under_prefix("S").unwrap();
        let (_, now) = server.look(watch).await;
        assert_eq!(now, notices);
        assert_eq!(fake.calls(FakeOp::Read), 0);
    }

    /// Names a storage can hold and no path can: the page names the file as Bunko shows it.
    /// What the storage itself says comes first, and each file has a line of its own. A
    /// second spelling of a series, which waits for its merge, is left out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_with_a_marked_name_is_reported_as_shown() {
        let fake = Arc::new(FakeBackend::drive_like());
        fake.reader_put("mokuro-reader/Re:Zero/Re:Zero 1.cbz", &cbz(1));
        fake.reader_put("mokuro-reader/Re:Zero/Re:Zero 1.mokuro", DAMAGED);
        let root = fake.node_at("mokuro-reader").unwrap().pid;
        let folder = fake.reader_mkdir_in(&root, "Ranma 1/2").pid;
        fake.reader_put_in(&folder, "Ranma 1/2 1.cbz", &cbz(1));
        fake.reader_put_in(&folder, "Ranma 1/2 1.mokuro", DAMAGED);
        for series in ["Straße", "STRASSE"] {
            fake.reader_put(&format!("mokuro-reader/{series}/V.cbz"), &cbz(1));
            fake.reader_put(&format!("mokuro-reader/{series}/V.mokuro"), DAMAGED);
        }
        let server = Server::new(LibraryBackend::GDrive, Some(&fake), |_| {}).await;
        server.compile().await;
        let (_, notices) = server.look(SidecarWatch::of(&server.services)).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(
            named(&notices[0]),
            "them.\nRanma 1\u{241B}／2/Ranma 1\u{241B}／2 1.mokuro: damaged.\nRe:Zero/Re:Zero 1.mokuro: damaged."
        );
        // The next upload has to be this one: what the look at the library wrote is up.
        let storage = server.services.storage.as_ref().unwrap();
        let t0 = std::time::Instant::now();
        while storage.owed().pending > 0 {
            assert!(t0.elapsed() < Duration::from_secs(20), "uploads still owed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Refused for good: an entry among the storage's conflicts.
        fake.fail_next(FakeOp::Upload, bunko_remote::BErr::TooLarge);
        let staged = server.dir.path().join("result");
        std::fs::write(&staged, GOOD).unwrap();
        let to = server
            .services
            .core
            .layout
            .library()
            .join("Re:Zero/2.mokuro");
        let refused = bunko_core::mem::block_in_place(|| {
            let origin = bunko_store::Origin::Ocr { claim: "c".into() };
            let (mode, now) = (bunko_store::Mode::CreateNew, bunko_store::Durability::Sync);
            let how = bunko_store::WriteIntent::new(mode, origin, now);
            bunko_store::fs::publish(&staged, &to, &how)
        });
        assert!(refused.is_err());
        let status =
            bunko_core::mem::block_in_place(|| server.services.storage_control.status_json());
        let kinds: Vec<&str> = status["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["storage-conflict", "ocr-files-blocking"]);
    }
}
