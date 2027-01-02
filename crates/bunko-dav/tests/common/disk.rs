//! This computer's disk as a store that a test can make fail (also used by the server's
//! tests).
#![allow(clippy::disallowed_methods)] // the test plays the disk with std::fs

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bunko_store::{
    Caps, DirEntry, File, LibraryStore, LocalPath, LocalStore, Meta, MountGuard, OpenOptions,
    Published, ReadDir, RemoteEntry, RemoteMeta, Version, WatchGuard, WatchSink, WriteIntent,
};
use parking_lot::Mutex;

pub type Rule = Box<dyn FnMut(&str, &Path) -> io::Result<()> + Send>;

/// This computer's disk. The rule is asked before each `stat`, `list` (a folder), `remove` (a
/// file), `rmdir` and `tree` (a folder) and `rename` (the name it has), and whether something
/// is `removable`, and told of each `removed` file, each `felled` tree and each `look` asked
/// for. What it does not `really` remove stays after a yes. An archive that has to be in a
/// folder is `expected` before that goes. Asked whether it `has` a path that the library may
/// not list, it has nothing, unless the rule says `AlreadyExists`. `remote` only marks a store
/// elsewhere, so that the mount table is asked at all.
///
/// A file whose `read` the rule answers with an error is read by somebody: when it is removed,
/// it stays listed until nobody reads it any more, as on a network share. A folder whose
/// `device` it answers with an error is a disk of its own.
struct Disk {
    inner: LocalStore,
    remote: bool,
    rule: SharedRule,
    /// What was removed and is only listed yet.
    going: Mutex<HashMap<PathBuf, Meta>>,
}

impl Disk {
    fn ask(&self, op: &str, p: &Path) -> io::Result<()> {
        match self.rule.lock().as_mut() {
            Some(rule) => rule(op, p),
            None => Ok(()),
        }
    }

    fn is_read(&self, p: &Path) -> bool {
        self.ask("read", p).is_err()
    }

    /// The file `p`, when it was removed and is only listed yet.
    fn going(&self, p: &Path) -> Option<Meta> {
        let mut going = self.going.lock();
        if going.contains_key(p) && (!self.is_read(p) || self.inner.symlink_metadata(p).is_ok()) {
            going.remove(p);
        }
        going.get(p).cloned()
    }

    fn going_in(&self, dir: &Path) -> Vec<(PathBuf, Meta)> {
        let mut paths: Vec<PathBuf> = self.going.lock().keys().cloned().collect();
        paths.retain(|p| p.parent() == Some(dir));
        let with_meta = |p: PathBuf| self.going(&p).map(|meta| (p, meta));
        paths.into_iter().filter_map(with_meta).collect()
    }

    /// Nothing can be done at `p` until nobody reads it any more.
    fn is_free(&self, p: &Path) -> io::Result<()> {
        match self.going(p) {
            Some(_) => Err(io::ErrorKind::PermissionDenied.into()),
            None => Ok(()),
        }
    }

    fn its_device(&self, p: &Path, meta: Meta) -> Meta {
        if !meta.is_dir() || self.ask("device", p).is_ok() {
            return meta;
        }
        Meta::Remote(RemoteMeta {
            size: 0,
            mtime_ns: 0,
            ctime_s: 0,
            is_dir: true,
            dev: u64::MAX,
            ino: 1,
            cver: None,
            own: false,
            sha256: None,
        })
    }

    /// As `std::fs::remove_dir_all` (what is not found is skipped), one file at a time,
    /// the last name first.
    fn fell(&self, dir: &Path) -> io::Result<()> {
        let skip = |r: io::Result<()>| match r {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        };
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.flatten().collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
        for e in entries {
            if e.file_type()?.is_dir() {
                skip(self.fell(&e.path()))?;
            } else {
                skip(self.remove_file(&e.path()))?;
            }
        }
        skip(self.remove_dir(dir))
    }
}

impl LibraryStore for Disk {
    fn root(&self) -> &Path {
        self.inner.root()
    }
    fn caps(&self) -> Caps {
        Caps {
            remote: self.remote,
            ..self.inner.caps()
        }
    }
    fn metadata(&self, p: &Path) -> io::Result<Meta> {
        self.ask("stat", p)?;
        match self.going(p) {
            Some(meta) => Ok(meta),
            None => Ok(self.its_device(p, self.inner.metadata(p)?)),
        }
    }
    fn symlink_metadata(&self, p: &Path) -> io::Result<Meta> {
        self.ask("stat", p)?;
        match self.going(p) {
            Some(meta) => Ok(meta),
            None => Ok(self.its_device(p, self.inner.symlink_metadata(p)?)),
        }
    }
    fn read_dir(&self, p: &Path) -> io::Result<ReadDir> {
        self.ask("list", p)?;
        let entries = self.inner.read_dir(p)?;
        let going = self.going_in(p);
        if going.is_empty() {
            return Ok(entries);
        }
        let going = going.into_iter().map(|(path, meta)| {
            let name = path.file_name().unwrap().to_owned();
            Ok(DirEntry::Remote(RemoteEntry { path, name, meta }))
        });
        let entries: Vec<_> = entries.chain(going).collect();
        Ok(ReadDir::Remote(entries.into_iter()))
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
        self.is_free(p)?;
        self.inner.open_with(p, o)
    }
    fn publish(&self, a: &Path, b: &Path, w: &WriteIntent) -> io::Result<Published> {
        self.is_free(b)?;
        self.inner.publish(a, b, w)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.is_free(b)?;
        self.ask("rename", a)?;
        self.inner.rename(a, b)
    }
    fn copy(&self, a: &Path, b: &Path) -> io::Result<u64> {
        self.is_free(b)?;
        self.inner.copy(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.ask("remove", p)?;
        self.is_free(p)?;
        if self.ask("really", p).is_ok() {
            let meta = self.inner.symlink_metadata(p)?;
            self.inner.remove_file(p)?;
            if self.is_read(p) {
                self.going.lock().insert(p.to_path_buf(), meta);
            }
        }
        self.ask("removed", p)
    }
    fn remove_dir(&self, p: &Path) -> io::Result<()> {
        self.ask("rmdir", p)?;
        if !self.going_in(p).is_empty() {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        match self.ask("really", p) {
            Ok(()) => self.inner.remove_dir(p),
            Err(_) => Ok(()),
        }
    }
    fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
        self.ask("tree", p)?;
        if self.inner.symlink_metadata(p)?.is_symlink() {
            return self.inner.remove_dir_all(p);
        }
        self.fell(p)?;
        self.ask("felled", p)
    }
    fn remove_dir_with(&self, p: &Path, archives: &[PathBuf]) -> io::Result<()> {
        for archive in archives {
            self.ask("expected", archive)?;
            if !archive.exists() {
                return Err(bunko_store::unavailable("an archive is not there"));
            }
        }
        self.remove_dir_all(p)
    }
    fn create_dir(&self, p: &Path) -> io::Result<()> {
        self.inner.create_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.inner.create_dir_all(p)
    }
    fn watch(&self, s: WatchSink) -> io::Result<WatchGuard> {
        self.inner.watch(s)
    }
    fn removable(&self, p: &Path) -> io::Result<()> {
        self.ask("removable", p)?;
        self.inner.removable(p)
    }
    fn has_any(&self, paths: &[PathBuf]) -> io::Result<bool> {
        for p in paths {
            match self.ask("has", p) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(true),
                answer => answer?,
            }
        }
        Ok(false)
    }
    fn look_again(&self) {
        let _ = self.ask("look", self.root());
    }
}

/// The rule the disk under `lib` asks while the guards live.
pub type SharedRule = Arc<Mutex<Option<Rule>>>;

/// Mounts a [`Disk`] over the library folder `lib`, as one elsewhere when `remote`: its
/// listings are Bunko's index of it then. `elsewhere` is any other folder.
pub fn mount(lib: &Path, elsewhere: &Path, remote: bool) -> (SharedRule, [MountGuard; 2]) {
    let rule: SharedRule = Arc::default();
    let store = |root: &Path, remote, rule| {
        bunko_store::mount(Arc::new(Disk {
            inner: LocalStore::new(root),
            remote,
            rule,
            going: Mutex::default(),
        }))
    };
    let guards = [
        store(elsewhere, true, Arc::default()),
        store(lib, remote, rule.clone()),
    ];
    (rule, guards)
}
