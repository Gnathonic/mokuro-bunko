//! Deleting the model files of earlier releases from a role's store (`<storage>/models`).
//!
//! A release that renames or drops a model leaves the old file in the storage, and most
//! ways to a new release (a new Docker image, a package, the install script, a replaced
//! folder) run nothing of ours. So every start looks, in the background
//! ([`clean_up`]), and `mokuro-bunko models prune` does the same by hand.
//!
//! One [`Plan`] says what goes, for the start, the command and its dry run:
//!
//! * a file an earlier release put there: its path and its sha256 are an `old` row of
//!   `shipped_models.txt` (no build of this release uses that path), and its `.verified`
//!   stamp after it;
//! * a partial download or unpack at exactly the place the store makes one, not written to
//!   for days.
//!
//! So a wrong guess can only cost a download. Everything else that is no model of this
//! release stays and is listed ([`Plan::kept`]), the unpacked packages of earlier releases
//! too: nothing says which of their files are as they came. Links and the owner's override
//! folders (`MOKURO_MODELS_DIR` and the like) are not looked into. A store that does not
//! read to its end gives no plan.

use crate::pack_removal::Kept;
use bunko_core::say_once;
use bunko_core::temp_names::{self, Kind};
use bunko_ocr::models::{self, StoreOptions, part_of, stamp_of};
use bunko_update::auto::Marker;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tracing::info;

const DAY: Duration = Duration::from_secs(24 * 3600);
/// How long a partial download of a model of this release is kept to go on from.
const RESUME_FOR: Duration = Duration::from_secs(14 * DAY.as_secs());

/// In the store: held by whoever deletes in it, whatever storage it was reached through.
const LOCK_FILE: &str = ".clean-up.lock";

/// Where packages that were not unpacked by the store are, one folder for each
/// (`<name>-<16 hex>`; `bunko-torch`'s `unpack.rs`).
const UNPACKED: &str = "torch/.unpacked";

/// Every model file a release put in the store (written by `tools/shipped_models.py`):
/// `now|old <sha256> <size> <path> [<the folder a package is unpacked to>]`. `old`: this
/// release has no such path, whatever features it is built with.
const SHIPPED: &str = include_str!("shipped_models.txt");

/// One row of [`SHIPPED`].
#[derive(Debug, Clone)]
struct Shipped {
    now: bool,
    sha256: String,
    size: u64,
    path: String,
    unpack_to: Option<String>,
}

fn shipped() -> Vec<Shipped> {
    SHIPPED
        .lines()
        .filter_map(|line| {
            let mut words = line.split(' ');
            Some(Shipped {
                now: words.next()? == "now",
                sha256: words.next()?.into(),
                size: words.next()?.parse().ok()?,
                path: words.next()?.into(),
                // (The manifests write it with a `/` at the end.)
                unpack_to: words.next().map(|to| text(Path::new(to))),
            })
        })
        .collect()
}

/// What a name in the store is.
#[derive(Debug, Clone, PartialEq)]
enum Known {
    /// A file or a package folder of this release, or the stamp of one.
    Current,
    /// What earlier releases put there: sha256 and size (more than one: it changed).
    Old(Vec<(String, u64)>),
    /// The package folder of an earlier release.
    OldPackage,
    /// The `.verified` stamp of an old file.
    OldStamp,
    /// A download, and how long it is left alone.
    Partial(Duration),
}

/// The names a [`Table`] knows, relative to the store, with `/`.
struct Table {
    names: HashMap<String, Known>,
    /// The folders above those names.
    folders: BTreeSet<String>,
    /// The folders packages are unpacked to.
    packages: BTreeSet<String>,
    /// Lower-case to the name as it is written, for a volume that ignores case.
    folded: HashMap<String, String>,
}

fn text(rel: &Path) -> String {
    let parts: Vec<_> = rel.iter().map(|c| c.to_string_lossy()).collect();
    parts.join("/")
}

impl Table {
    fn new(rows: &[Shipped]) -> Table {
        let mut names: HashMap<String, Known> = HashMap::new();
        let mut packages = BTreeSet::new();
        // The current ones last: they win.
        for now in [false, true] {
            for r in rows.iter().filter(|r| r.now == now) {
                let path = Path::new(&r.path);
                let keep = if now { RESUME_FOR } else { DAY };
                names.insert(text(&part_of(path)), Known::Partial(keep));
                if now {
                    names.insert(r.path.clone(), Known::Current);
                    names.insert(text(&stamp_of(path)), Known::Current);
                } else {
                    let of = (r.sha256.clone(), r.size);
                    match names.get_mut(&r.path) {
                        Some(Known::Old(all)) => all.push(of),
                        _ => drop(names.insert(r.path.clone(), Known::Old(vec![of]))),
                    }
                    names.insert(text(&stamp_of(path)), Known::OldStamp);
                }
                if let Some(to) = &r.unpack_to {
                    packages.insert(to.clone());
                    let known = if now {
                        Known::Current
                    } else {
                        Known::OldPackage
                    };
                    names.insert(to.clone(), known);
                }
            }
        }
        let above = |name: &String| {
            let up = Path::new(name).ancestors().skip(1).map(text);
            up.filter(|a| !a.is_empty()).collect::<Vec<_>>()
        };
        let mut folders: BTreeSet<String> = names.keys().flat_map(above).collect();
        folders.insert(UNPACKED.into());
        let current = |n: &&String| names.get(*n) == Some(&Known::Current);
        let all = names.keys().chain(&folders);
        let folded = all
            .clone()
            .chain(all.filter(current))
            .map(|n| (n.to_lowercase(), n.clone()))
            .collect();
        Table {
            names,
            folders,
            packages,
            folded,
        }
    }

    /// `rel` as this table writes it: on a volume that ignores case, the same file may
    /// have another name on the disk.
    fn name_of(&self, root: &Path, rel: String) -> String {
        match self.folded.get(&rel.to_lowercase()) {
            Some(n) if *n != rel && is_same(&root.join(n), &root.join(&rel)) => n.clone(),
            _ => rel,
        }
    }
}

/// Whether both names are one file (links not followed).
fn is_same(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |p: &Path| std::fs::symlink_metadata(p).map(|m| (m.dev(), m.ino()));
        matches!((id(a), id(b)), (Ok(a), Ok(b)) if a == b)
    }
    #[cfg(not(unix))]
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `<name>-<16 hex>`.
fn is_unpacked(name: &str) -> bool {
    name.rsplit_once('-')
        .is_some_and(|(of, id)| !of.is_empty() && temp_names::is_id(id))
}

/// `.<name>-<16 hex>.part-<process>-<nanoseconds>`.
fn is_unpacking(name: &str) -> bool {
    let parts = name
        .strip_prefix('.')
        .and_then(|n| n.rsplit_once(".part-"))
        .and_then(|(of, ids)| Some((of, ids.split_once('-')?)));
    parts.is_some_and(|(of, (pid, nanos))| is_unpacked(of) && digits(pid) && digits(nanos))
}

/// Why something goes; looked at again right before it does.
#[derive(Debug, Clone, PartialEq)]
enum Why {
    /// It has the sha256 of an old row, read when it was this old.
    Old(SystemTime),
    /// The stamp of an old file that goes before it, or is gone.
    Stamp,
    /// Not written to for so long.
    Partial(Duration),
}

/// Something to delete.
#[derive(Debug, Clone, PartialEq)]
pub struct Doomed {
    pub path: PathBuf,
    pub size: u64,
    why: Why,
}

/// What is to become of what is in a store and is no model of this release.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Plan {
    /// Goes: see the module docs.
    pub delete: Vec<Doomed>,
    /// Stays, until the owner deletes it by name ([`Store::delete_kept`]).
    pub kept: Vec<Kept>,
}

impl Plan {
    pub fn size(&self) -> u64 {
        self.delete.iter().map(|d| d.size).sum()
    }
}

/// What [`Store::carry_out`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Done {
    pub removed: Vec<PathBuf>,
    /// The bytes that are gone.
    pub freed: u64,
    pub failed: Vec<(PathBuf, String)>,
}

/// The models folder of a storage.
pub struct Store {
    storage: PathBuf,
    root: PathBuf,
    /// The owner's folders, as they really are.
    overrides: Vec<PathBuf>,
    table: Table,
}

impl Store {
    pub fn of(storage: &Path) -> Store {
        let options = StoreOptions::from_env(storage);
        let overrides = [
            options.override_dir,
            models::torch_override_dir(),
            models::vulkan_override_dir(),
        ];
        Store::new(storage, options.root, overrides, &shipped())
    }

    fn new(
        storage: &Path,
        root: PathBuf,
        overrides: impl IntoIterator<Item = Option<PathBuf>>,
        rows: &[Shipped],
    ) -> Store {
        let real = |p: PathBuf| std::fs::canonicalize(&p).unwrap_or(p);
        Store {
            storage: storage.to_path_buf(),
            root,
            overrides: overrides.into_iter().flatten().map(real).collect(),
            table: Table::new(rows),
        }
    }

    fn is_overridden(&self, path: &Path) -> bool {
        !self.overrides.is_empty()
            && std::fs::canonicalize(path)
                .map_or(true, |p| self.overrides.iter().any(|o| p.starts_with(o)))
    }

    /// What goes and what stays. Err: some of the store does not read, so nothing of it
    /// may go.
    pub fn plan(&self, now: SystemTime) -> io::Result<Plan> {
        let mut plan = Plan::default();
        match std::fs::symlink_metadata(&self.root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(plan),
            Err(e) => return Err(e),
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                plan.kept.push(Kept {
                    path: self.root.clone(),
                    size: 0,
                    why: "a link: it is not looked into".into(),
                });
                return Ok(plan);
            }
        }
        if self.is_overridden(&self.root) {
            return Ok(plan);
        }
        self.look(&self.root, "", now, &mut plan)?;
        plan.kept.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(plan)
    }

    fn look(&self, dir: &Path, rel: &str, now: SystemTime, plan: &mut Plan) -> io::Result<()> {
        // Stamps after their files.
        let mut stamps: BTreeMap<String, Doomed> = BTreeMap::new();
        let mut going = BTreeSet::new();
        for (path, name, kind) in temp_names::entries(dir)? {
            let rel = match rel {
                "" => name.clone(),
                above => format!("{above}/{name}"),
            };
            let rel = self.table.name_of(&self.root, rel);
            let known = self.table.names.get(&rel);
            if known == Some(&Known::Current) || rel == LOCK_FILE || self.is_overridden(&path) {
                continue;
            }
            let mut keep = |why: &str| {
                plan.kept.push(Kept {
                    size: temp_names::size(&path),
                    path: path.clone(),
                    why: why.into(),
                });
            };
            match (kind, known) {
                (None, _) => keep("a link: it is not followed"),
                (Some(Kind::File), Some(Known::Old(all))) => {
                    let meta = std::fs::symlink_metadata(&path)?;
                    // The size first: a sha256 of gigabytes takes a while.
                    let mut like = all
                        .iter()
                        .filter(|(_, size)| *size == meta.len())
                        .peekable();
                    let sha256 = match like.peek() {
                        Some(_) => models::sha256_file(&path).map_err(io::Error::other)?,
                        None => String::new(),
                    };
                    if like.any(|(s, _)| *s == sha256) {
                        plan.delete.push(Doomed {
                            size: meta.len(),
                            why: Why::Old(meta.modified()?),
                            path,
                        });
                        going.insert(rel);
                    } else {
                        keep("it has the name of an earlier release's model, but not its content");
                    }
                }
                (Some(Kind::File), Some(Known::OldStamp)) => {
                    let stamp = Doomed {
                        size: std::fs::symlink_metadata(&path)?.len(),
                        path,
                        why: Why::Stamp,
                    };
                    let of = rel.strip_suffix(".verified").unwrap_or(&rel).to_string();
                    stamps.insert(of, stamp);
                }
                (Some(Kind::File), Some(Known::Partial(age))) => {
                    if temp_names::untouched_for(&path, *age, now) {
                        plan.delete.push(Doomed {
                            size: temp_names::size(&path),
                            why: Why::Partial(*age),
                            path,
                        });
                    }
                }
                (Some(Kind::Folder), Some(Known::OldPackage)) => {
                    keep("a model package of an earlier release");
                }
                (Some(Kind::Folder), _) if self.is_unpacking(&rel, &name) => {
                    if temp_names::untouched_for(&path, DAY, now) {
                        plan.delete.push(Doomed {
                            size: temp_names::size(&path),
                            why: Why::Partial(DAY),
                            path,
                        });
                    }
                }
                (Some(Kind::Folder), _) if self.table.folders.contains(&rel) => {
                    self.look(&path, &rel, now, plan)?;
                }
                (Some(Kind::Folder), _) if is_unpacked(&name) && is_in(&rel, UNPACKED) => {
                    keep("an unpacked model package; one that is still used is unpacked again");
                }
                _ => keep("not a model of a release"),
            }
        }
        for (of, stamp) in stamps {
            let gone = std::fs::symlink_metadata(self.root.join(&of))
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
            if going.contains(&of) || (gone && self.stamps_old(&of, &stamp.path)) {
                plan.delete.push(stamp);
            }
        }
        Ok(())
    }

    /// Whether the stamp at `path` is the one the store wrote for the old file `of`.
    fn stamps_old(&self, of: &str, path: &Path) -> bool {
        let Some(Known::Old(all)) = self.table.names.get(of) else {
            return false;
        };
        let stamp = std::fs::read_to_string(path).unwrap_or_default();
        let words: Vec<&str> = stamp.split_whitespace().collect();
        matches!(words[..], [sha256, size, _]
            if all.iter().any(|(s, n)| s == sha256 && n.to_string() == size))
    }

    /// Whether `rel` is where the unpacking of a package is written until it is complete:
    /// `.<name>.part-<process>` beside the package's folder, or in [`UNPACKED`].
    fn is_unpacking(&self, rel: &str, name: &str) -> bool {
        if is_in(rel, UNPACKED) {
            return is_unpacking(name);
        }
        name.strip_prefix('.')
            .and_then(|n| n.rsplit_once(".part-"))
            .is_some_and(|(of, pid)| {
                let folder = rel.strip_suffix(name).unwrap_or_default();
                digits(pid) && self.table.packages.contains(&format!("{folder}{of}"))
            })
    }

    /// The store, locked for a deletion. Err says why nothing may be deleted now.
    fn lock(&self) -> Result<std::fs::File, String> {
        if Marker::path(&self.storage).try_exists().unwrap_or(true) {
            return Err("an update of this storage is not settled".into());
        }
        temp_names::try_lock(&self.root.join(LOCK_FILE)).map_err(|e| e.to_string())
    }

    /// Whether `path` is in the store with nothing but real folders between.
    fn is_inside(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
            && path
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(&self.root))
                .all(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
    }

    /// Delete what `plan` says, each after another look at it, and the folders that
    /// leaves empty. Err: nothing was done.
    pub fn carry_out(&self, plan: &Plan, now: SystemTime) -> Result<Done, String> {
        let mut done = Done::default();
        if plan.delete.is_empty() {
            return Ok(done);
        }
        let _lock = self.lock()?;
        for d in &plan.delete {
            let meta = match std::fs::symlink_metadata(&d.path) {
                Ok(m) if self.is_inside(&d.path) => m,
                // Another clean-up was faster.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                _ => {
                    done.failed
                        .push((d.path.clone(), "it does not read".into()));
                    continue;
                }
            };
            let same = match &d.why {
                Why::Old(t) => {
                    meta.is_file() && meta.len() == d.size && meta.modified().is_ok_and(|m| m == *t)
                }
                Why::Stamp => {
                    let of = d.path.with_extension("");
                    meta.is_file() && std::fs::symlink_metadata(of).is_err()
                }
                Why::Partial(age) => temp_names::untouched_for(&d.path, *age, now),
            };
            if !same {
                continue;
            }
            let gone = if meta.is_dir() {
                temp_names::delete_folder(&d.path)
            } else {
                match std::fs::remove_file(&d.path) {
                    Ok(()) => meta.len(),
                    Err(e) => {
                        done.failed.push((d.path.clone(), e.to_string()));
                        continue;
                    }
                }
            };
            done.freed += gone;
            if d.path.exists() {
                done.failed
                    .push((d.path.clone(), "some of it is still there".into()));
                continue;
            }
            done.removed.push(d.path.clone());
            let above = d.path.ancestors().skip(1);
            for dir in above.take_while(|a| *a != self.root) {
                // As far as nothing else is in them.
                if std::fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
        Ok(done)
    }

    /// Delete `path`, which [`Plan::kept`] lists, because the owner asked for it by name
    /// (of a link, the link). Returns the bytes that are gone.
    pub fn delete_kept(&self, path: &Path) -> Result<u64, String> {
        let plan = self.plan(SystemTime::now()).map_err(|e| e.to_string())?;
        if path == self.root || !plan.kept.iter().any(|k| k.path == path) {
            return Err("it is not one of those that were kept".into());
        }
        let _lock = self.lock()?;
        let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if meta.is_dir() {
            return Ok(temp_names::delete_folder(path));
        }
        // On Windows a link to a folder is one itself.
        std::fs::remove_file(path)
            .or_else(|e| std::fs::remove_dir(path).map_err(|_| e))
            .map_err(|e| e.to_string())?;
        Ok(if meta.is_file() { meta.len() } else { 0 })
    }
}

/// Whether `rel` is right in the folder `dir`.
fn is_in(rel: &str, dir: &str) -> bool {
    rel.rsplit_once('/').is_some_and(|(above, _)| above == dir)
}

/// What every start does to the store of `storage`, off its way: carry out the plan, and
/// say in the log what became of it.
pub fn clean_up(storage: &Path) -> Done {
    let store = Store::of(storage);
    let plan = match store.plan(SystemTime::now()) {
        Ok(plan) => plan,
        Err(e) => {
            say_once::warn(&store.root, "look through", &e, "nothing was deleted there");
            return Done::default();
        }
    };
    if !plan.kept.is_empty() {
        info!(
            "{} item(s) ({}) in {} are no models of this release and stay: 'mokuro-bunko models prune --dry-run' lists them",
            plan.kept.len(),
            crate::cmd::models::size(plan.kept.iter().map(|k| k.size).sum()),
            store.root.display()
        );
    }
    let done = match store.carry_out(&plan, SystemTime::now()) {
        Ok(done) => done,
        Err(why) => {
            info!("The models of earlier releases stay for now: {why}");
            return Done::default();
        }
    };
    for p in &done.removed {
        info!("Deleted {} (no longer part of this release)", p.display());
    }
    for (p, why) in &done.failed {
        say_once::warn(
            p,
            "delete",
            &io::Error::other(why.clone()),
            "tried again at the next start",
        );
    }
    if done.freed > 0 {
        info!(
            "Models of earlier releases: {} freed",
            crate::cmd::models::size(done.freed)
        );
    }
    done
}

/// The clean-ups of a start that may take a while (gigabytes to read and to delete), on a
/// thread of their own: of the backends folder `backends`, and of the models of `storage`.
pub fn in_background(storage: PathBuf, backends: PathBuf, ocr_on: bool, storages: Vec<PathBuf>) {
    let run = move || {
        let when = crate::pack_removal::When::Start { ocr_on };
        crate::pack_removal::sweep(&backends, when, &storages, SystemTime::now());
        clean_up(&storage);
    };
    if let Err(e) = std::thread::Builder::new()
        .name("clean-up".into())
        .spawn(run)
    {
        tracing::warn!("no clean-up at this start: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bunko_ocr::models::Manifest;

    fn write(p: &Path, bytes: impl AsRef<[u8]>) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn sha(text: &str) -> String {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        models::sha256_file(file.path()).unwrap()
    }

    fn row(now: bool, path: &str, text: &str, unpack_to: Option<&str>) -> Shipped {
        Shipped {
            now,
            sha256: sha(text),
            size: text.len() as u64,
            path: path.into(),
            unpack_to: unpack_to.map(Into::into),
        }
    }

    const OLD: &str = "vulkan/hayai/webgpu/old.onnx";
    const PACKAGE: &str = "torch/hayai/fp32/linux-cpu-v3";

    /// Releases with small files: `m.onnx`, `ctd/x.onnx` and a package of this one,
    /// [`OLD`] (two editions), `gone.json` and a package of earlier ones.
    fn rows() -> Vec<Shipped> {
        vec![
            row(true, "m.onnx", "current", None),
            row(true, "ctd/x.onnx", "current", None),
            row(true, "torch/hayai-v3.zip", "zip", Some(PACKAGE)),
            row(false, OLD, "first edition", None),
            row(false, OLD, "second one", None),
            row(false, "gone.json", "{}", None),
            row(
                false,
                "torch/hayai-v2.zip",
                "zip2",
                Some("torch/hayai/fp32/linux-cpu-v2"),
            ),
        ]
    }

    struct Fixture {
        tmp: tempfile::TempDir,
        store: Store,
    }

    impl Fixture {
        fn new() -> Fixture {
            Self::with([None])
        }

        fn with<const N: usize>(overrides: [Option<&str>; N]) -> Fixture {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("models");
            std::fs::create_dir_all(&root).unwrap();
            let overrides = overrides.map(|o| o.map(|o| tmp.path().join(o)));
            let store = Store::new(tmp.path(), root, overrides, &rows());
            Fixture { tmp, store }
        }

        fn root(&self) -> &Path {
            &self.store.root
        }

        fn put(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.root().join(rel);
            write(&p, text);
            p
        }

        /// The stamp the store writes for `rel`.
        fn stamp(&self, rel: &str, text: &str) -> PathBuf {
            self.put(
                &format!("{rel}.verified"),
                &format!("{} {} 1", sha(text), text.len()),
            )
        }

        /// What this release uses.
        fn current(&self) {
            for (rel, text) in [("m.onnx", "current"), ("ctd/x.onnx", "current")] {
                self.put(rel, text);
                self.stamp(rel, text);
            }
            self.put(&format!("{PACKAGE}/data/a.so"), "a");
            self.put(&format!("{PACKAGE}/.unpacked"), "stamp");
        }

        /// Plan and carry out `days` from now; the names that went. The dry run says the
        /// same, and the sum is what the disk got back.
        fn start(&self, days: u32) -> Vec<String> {
            let now = SystemTime::now() + DAY * days;
            let plan = self.store.plan(now).unwrap();
            let before = temp_names::size(self.root());
            let done = self.store.carry_out(&plan, now).unwrap();
            assert_eq!(done.failed, []);
            assert_eq!(done.freed, plan.size());
            assert_eq!(done.freed, before - temp_names::size(self.root()));
            let planned: Vec<_> = plan.delete.into_iter().map(|d| d.path).collect();
            assert_eq!(done.removed, planned);
            let root = self.root();
            let name = |p: &PathBuf| text(p.strip_prefix(root).unwrap());
            let mut names: Vec<String> = done.removed.iter().map(name).collect();
            names.sort();
            names
        }

        fn files(&self) -> Vec<(PathBuf, Option<Vec<u8>>)> {
            let all = temp_names::files(self.tmp.path()).unwrap();
            all.into_iter()
                .filter(|(p, _)| p.file_name().unwrap() != LOCK_FILE)
                .map(|(p, m)| {
                    let bytes = m.is_file().then(|| std::fs::read(&p).unwrap());
                    (p, bytes)
                })
                .collect()
        }

        fn kept(&self) -> Vec<String> {
            let kept = self.store.plan(SystemTime::now() + DAY * 90).unwrap().kept;
            let name = |k: Kept| text(k.path.strip_prefix(self.root()).unwrap());
            kept.into_iter().map(name).collect()
        }
    }

    /// The files earlier releases left go with their stamps and the folders that leaves
    /// empty, each time they are there, and nothing of this release does.
    #[test]
    fn the_models_of_earlier_releases_go() {
        let f = Fixture::new();
        f.current();
        let current = f.files();
        for round in 0..3 {
            let edition = ["first edition", "second one"][round % 2];
            f.put(OLD, edition);
            f.stamp(OLD, edition);
            f.put("gone.json", "{}");
            let gone = f.start(0);
            assert_eq!(gone, ["gone.json", OLD, &format!("{OLD}.verified")]);
            assert!(!f.root().join("vulkan").exists());
            assert_eq!(f.files(), current);
            assert_eq!(f.start(0), Vec::<String>::new());
        }
        // A stamp whose file went before it.
        f.stamp(OLD, "second one");
        assert_eq!(f.start(0), [format!("{OLD}.verified")]);
        assert_eq!(f.files(), current);
    }

    /// Whatever no release put there stays byte for byte, and is listed: somebody's file,
    /// also with a stamp or in a folder of the store's name; an old name with other bytes,
    /// of the same length too; packages of an earlier release; near misses.
    #[test]
    fn what_no_release_put_there_stays_and_is_reported() {
        let f = Fixture::new();
        f.current();
        let mut kept = vec![
            "mine.onnx",
            "mine.onnx.verified",
            "photos",
            "torch/hayai/fp32/linux-cpu-v2",
            "torch/hayai/fp32/linux-cpu-v9",
            "torch/hayai/fp32/.linux-cpu-v9.part-12",
            "torch/hayai/fp32/.linux-cpu-v3.part-12-notes",
            "torch/.unpacked/vision-0123456789abcdef",
            "torch/.unpacked/vision",
            "torch/.unpacked/.vision.part-1-2",
            "gone.json",
            OLD,
            "x.onnx.part",
        ];
        f.put("mine.onnx", "mine");
        f.stamp("mine.onnx", "mine");
        f.put("photos/2020/a.jpg", "a");
        f.put("gone.json", "[]");
        f.put(OLD, "second onE");
        f.stamp(OLD, "second one");
        f.put("x.onnx.part", "half");
        for package in kept.iter().filter(|k| k.starts_with("torch/")) {
            f.put(&format!("{package}/data/a.so"), "a");
            f.put(&format!("{package}/.unpacked"), &sha("zip2"));
        }
        let before = f.files();
        kept.sort();
        assert_eq!(f.kept(), kept);
        assert_eq!(f.start(90), Vec::<String>::new());
        assert_eq!(f.files(), before);
        // Until the owner names one.
        let photos = f.root().join("photos");
        assert!(f.store.delete_kept(&photos.join("2020")).is_err());
        assert!(f.store.delete_kept(&f.root().join("m.onnx")).is_err());
        assert!(f.store.delete_kept(f.root()).is_err());
        assert_eq!(f.store.delete_kept(&photos).unwrap(), 1);
        assert!(!photos.exists());
        assert_eq!(f.kept().len(), kept.len() - 1);
    }

    /// Partial downloads and unpacks go by the age of the newest file in them, and only
    /// where the store makes them. That does not wait for a new release.
    #[test]
    fn unfinished_downloads_go_after_a_while() {
        let f = Fixture::new();
        f.current();
        let current = f.files();
        for _ in 0..3 {
            f.put("m.onnx.part", "half");
            f.put(&format!("{OLD}.part"), "half");
            f.put("torch/hayai/fp32/.linux-cpu-v3.part-4711/data/a.so", "a");
            let generation = "torch/.unpacked/.vision-0123456789abcdef.part-1-2";
            f.put(&format!("{generation}/data/a.so"), "a");
            assert_eq!(f.start(0), Vec::<String>::new());
            let gone = f.start(2);
            assert_eq!(gone.len(), 3, "{gone:?}");
            assert!(f.root().join("m.onnx.part").exists(), "to go on from");
            assert_eq!(f.start(15), ["m.onnx.part"]);
            assert_eq!(f.files(), current);
        }
        // Still written to, whatever the time of its folder.
        let file = f.put("torch/hayai/fp32/.linux-cpu-v3.part-4711/data/a.so", "a");
        let file = std::fs::File::options().append(true).open(file).unwrap();
        file.set_modified(SystemTime::now() + DAY * 2).unwrap();
        assert_eq!(f.start(2), Vec::<String>::new());
    }

    /// The owner's override folders are not looked into, wherever they are.
    #[test]
    fn override_folders_are_out_of_reach() {
        for over in ["models", "", "models/vulkan", "models/vulkan/hayai"] {
            let f = Fixture::with([None, Some(over)]);
            // (Not there when the store was made: a folder of the fixture's own.)
            f.put(OLD, "second one");
            let store = Store::new(
                f.tmp.path(),
                f.root().to_path_buf(),
                [Some(f.tmp.path().join(over))],
                &rows(),
            );
            let plan = store.plan(SystemTime::now()).unwrap();
            assert_eq!(plan, Plan::default(), "{over}");
        }
        let f = Fixture::with([None, Some("elsewhere")]);
        f.put(OLD, "second one");
        assert_eq!(f.start(0), [OLD]);
    }

    /// No link is followed: not the store's folder, not one in it.
    #[cfg(unix)]
    #[test]
    fn nothing_behind_a_link_goes() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let real = f.tmp.path().join("other-disk");
        write(&real.join("hayai/webgpu/old.onnx"), "second one");
        write(&real.join("gone.json"), "{}");
        symlink(&real, f.root().join("vulkan")).unwrap();
        symlink(real.join("gone.json"), f.root().join("gone.json")).unwrap();
        let before = f.files();
        assert_eq!(f.kept(), ["gone.json", "vulkan"]);
        assert_eq!(f.start(90), Vec::<String>::new());
        assert_eq!(f.files(), before);
        // Asked for by name, the link goes, not what it points at.
        assert_eq!(f.store.delete_kept(&f.root().join("vulkan")).unwrap(), 0);
        assert!(real.join("hayai/webgpu/old.onnx").is_file());
        assert_eq!(f.kept(), ["gone.json"]);

        std::fs::remove_file(f.root().join("gone.json")).unwrap();
        std::fs::remove_dir_all(f.root()).unwrap();
        symlink(&real, f.root()).unwrap();
        let plan = f.store.plan(SystemTime::now()).unwrap();
        assert_eq!((plan.delete.len(), plan.kept.len()), (0, 1));
    }

    /// A store that does not read to its end loses nothing.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_folder_stops_it_all() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        f.put("gone.json", "{}");
        let ctd = f.put("ctd/x.onnx", "current").with_file_name("");
        std::fs::set_permissions(&ctd, std::fs::Permissions::from_mode(0o000)).unwrap();
        let root = std::fs::read_dir(&ctd).is_ok();
        let plan = f.store.plan(SystemTime::now());
        std::fs::set_permissions(&ctd, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(root || plan.is_err());
    }

    /// Nothing goes while an update may be undone, nor while another storage that shares
    /// the store cleans it up. What changed since it was looked at stays.
    #[test]
    fn nothing_goes_at_the_wrong_time() {
        let f = Fixture::new();
        let old = f.put("gone.json", "{}");
        let now = SystemTime::now();
        let plan = f.store.plan(now).unwrap();
        let marker = Marker::path(f.tmp.path());
        write(&marker, "{");
        assert!(
            f.store
                .carry_out(&plan, now)
                .unwrap_err()
                .contains("not settled")
        );
        std::fs::remove_file(&marker).unwrap();
        let lock = temp_names::try_lock(&f.root().join(LOCK_FILE)).unwrap();
        assert!(f.store.carry_out(&plan, now).is_err());
        assert!(old.is_file());
        drop(lock);
        write(&old, "[]");
        let file = std::fs::File::options().append(true).open(&old).unwrap();
        file.set_modified(now + DAY).unwrap();
        assert_eq!(f.store.carry_out(&plan, now).unwrap(), Done::default());
        assert!(old.is_file());
    }

    /// Without anything to delete a start writes nothing into the store.
    #[test]
    fn a_clean_store_is_not_touched() {
        let f = Fixture::new();
        f.current();
        f.start(90);
        assert!(!f.root().join(LOCK_FILE).exists());
        std::fs::remove_dir_all(f.root()).unwrap();
        assert_eq!(f.start(0), Vec::<String>::new());
        assert!(!f.root().exists(), "no store is made");
    }

    /// A volume that ignores case: a model of this release under a name an earlier one
    /// wrote otherwise is this release's. (Elsewhere, one file under two names is.)
    #[test]
    fn one_file_under_two_names_is_the_current_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("models");
        let rows = [
            row(true, "Model.onnx", "same", None),
            row(false, "model.onnx", "same", None),
        ];
        write(&root.join("Model.onnx"), "same");
        if !root.join("model.onnx").exists() {
            std::fs::hard_link(root.join("Model.onnx"), root.join("model.onnx")).unwrap();
        }
        let store = Store::new(tmp.path(), root, [], &rows);
        assert_eq!(store.plan(SystemTime::now()).unwrap(), Plan::default());
    }

    /// `shipped_models.txt` has every model file of this release as `now`, and no other
    /// as that. When this fails, a model was added, renamed or dropped: run
    /// `python3 tools/shipped_models.py` with the release tags fetched. It keeps the rows
    /// of what was dropped, which is all that lets a later start delete them.
    #[test]
    fn the_table_holds_every_model_of_this_release() {
        let table = shipped();
        assert_eq!(table.len(), SHIPPED.lines().count(), "every row reads");
        let manifest = Manifest::builtin();
        assert!(manifest.files.len() > 100);
        let find =
            |path: &str| -> Vec<&Shipped> { table.iter().filter(|r| r.path == path).collect() };
        for f in &manifest.files {
            let rows = find(&f.path);
            assert_eq!(rows.len(), 1, "{}", f.path);
            let r = rows[0];
            assert!(r.now, "{} is a model of this release", f.path);
            assert_eq!((&r.sha256, r.size), (&f.sha256, f.size), "{}", f.path);
            let folder = f.unpack_to.as_ref().map(|to| text(Path::new(to)));
            assert_eq!(r.unpack_to, folder, "{}", f.path);
        }
        #[cfg(all(feature = "gpl-models", feature = "nc-models"))]
        for r in table.iter().filter(|r| r.now) {
            assert!(
                manifest.files.iter().any(|f| f.path == r.path),
                "{} is a model of no build of this release any more",
                r.path
            );
        }
        // What an earlier release had is not lost from it.
        assert!(table.iter().filter(|r| !r.now).count() >= 15);
        for r in table.iter().filter(|r| !r.now) {
            assert!(find(&r.path).iter().all(|other| !other.now), "{}", r.path);
        }
    }

    /// Every model any build of this release names survives every start, whatever is
    /// configured; what the earlier releases had is found by its own name.
    #[test]
    fn every_model_of_this_release_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("models");
        let table = shipped();
        for r in &table {
            let at = match &r.unpack_to {
                Some(to) => root.join(to).join("data/a.so"),
                None => root.join(&r.path),
            };
            write(&at, "x");
            write(&stamp_of(&root.join(&r.path)), "x");
        }
        let store = Store::new(tmp.path(), root.clone(), [], &table);
        let now = SystemTime::now() + DAY * 90;
        let plan = store.plan(now).unwrap();
        assert_eq!(plan.delete, []);
        let old: BTreeSet<PathBuf> = table
            .iter()
            .filter(|r| !r.now)
            .map(|r| root.join(&r.path))
            .collect();
        let kept: BTreeSet<PathBuf> = plan.kept.into_iter().map(|k| k.path).collect();
        assert_eq!(kept, old, "their names with other bytes");
    }
}
