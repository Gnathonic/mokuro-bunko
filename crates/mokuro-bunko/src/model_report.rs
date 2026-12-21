//! What is in a role's model store (`<storage>/models`) that no build of this release
//! uses, for `mokuro-bunko models unused`. A release that renames or drops a model leaves
//! the old file there. The report only reads: what is deleted is the owner's decision.
//!
//! `shipped_models.txt` has every model file of this release and of the earlier ones. A
//! file at the path of an earlier release's model whose sha256 is that model's is called
//! so; anything else is only "unknown". No link is followed, and the owner's override
//! folders (`MOKURO_MODELS_DIR` and the like) are not looked into, nor counted.

use crate::folder::{self, Kind, Unread};
use bunko_ocr::models::{self, StoreOptions};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Every model file a release put in the store (written by `tools/shipped_models.py`):
/// `now|old <sha256> <size> <path> [<the folder a package is unpacked to>]`. `old`: this
/// release has no such path, whatever features it is built with.
const SHIPPED: &str = include_str!("shipped_models.txt");

/// Where packages that were not unpacked by the store are, one folder for each
/// (`bunko-torch`'s `unpack.rs`). Nothing says which of them are in use.
const UNPACKED: &str = "torch/.unpacked";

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
                unpack_to: words.next().map(|to| to.trim_end_matches('/').into()),
            })
        })
        .collect()
}

/// The names a store may have, relative to it, with `/`.
#[derive(Default)]
struct Names {
    /// Files and package folders of this release, and what the store writes beside them.
    current: BTreeSet<String>,
    /// The files of earlier releases: sha256 and size (more than one: it changed).
    old: HashMap<String, Vec<(String, u64)>>,
    /// The folders above all of those.
    folders: BTreeSet<String>,
    /// Lower-case to the name of this release, for a volume that ignores case.
    folded: HashMap<String, String>,
}

impl Names {
    fn new(rows: &[Shipped]) -> Names {
        let mut n = Names::default();
        for r in rows {
            if r.now {
                n.current.insert(r.path.clone());
                n.current.insert(format!("{}.verified", r.path));
                n.current.insert(format!("{}.part", r.path));
                n.current.extend(r.unpack_to.clone());
            } else {
                let of = (r.sha256.clone(), r.size);
                n.old.entry(r.path.clone()).or_default().push(of);
            }
        }
        n.folders.insert(UNPACKED.into());
        for name in n.current.iter().chain(n.old.keys()) {
            let mut name = name.as_str();
            while let Some((above, _)) = name.rsplit_once('/') {
                n.folders.insert(above.into());
                name = above;
            }
        }
        let known = n.folders.iter().chain(&n.current);
        n.folded = known.map(|k| (k.to_lowercase(), k.clone())).collect();
        n
    }

    /// `rel` as this release writes it: on a volume that ignores case, the same file may
    /// have another name on the disk.
    fn as_written(&self, root: &Path, rel: String) -> String {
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

/// What something in the store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    /// Its path and its sha256 are those of an earlier release's model.
    Earlier,
    UnknownFile,
    UnknownFolder,
    /// In [`UNPACKED`].
    UnpackedCopy,
    Link,
}

impl What {
    pub fn text(self) -> &'static str {
        match self {
            What::Earlier => "an earlier release's model",
            What::UnknownFile => "unknown file",
            What::UnknownFolder => "unknown folder",
            What::UnpackedCopy => "an unpacked copy of a package, possibly in use",
            What::Link => "a link (or no file at all), not followed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub size: u64,
    /// Some of it did not read: there is more than `size`.
    pub more: bool,
    pub what: What,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub items: Vec<Item>,
    /// Where the report has a hole.
    pub unread: Vec<Unread>,
}

/// What no build of this release uses in the store of `storage`. Reads whole files.
pub fn unused(storage: &Path) -> Report {
    let options = StoreOptions::from_env(storage);
    let folder = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(|v| bunko_core::storage::expand_user(Path::new(&v)))
    };
    let overrides = [
        options.override_dir,
        folder(models::TORCH_MODELS_DIR_ENV),
        folder(models::VULKAN_MODELS_DIR_ENV),
    ];
    look(&options.root, overrides.into_iter().flatten(), &shipped())
}

fn look(root: &Path, overrides: impl IntoIterator<Item = PathBuf>, rows: &[Shipped]) -> Report {
    let mut look = Look {
        root,
        overrides: overrides
            .into_iter()
            .filter_map(|o| std::fs::canonicalize(o).ok())
            .collect(),
        names: Names::new(rows),
        report: Report::default(),
    };
    match folder::kind(root) {
        Ok(Kind::Folder) => look.folder(root, ""),
        Ok(_) => look.add(root, What::Link),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => look.report.unread.push(Unread::new(root, &e)),
    }
    look.report
}

struct Look<'a> {
    root: &'a Path,
    /// The owner's folders, as they really are.
    overrides: Vec<PathBuf>,
    names: Names,
    report: Report,
}

impl Look<'_> {
    fn add(&mut self, path: &Path, what: What) {
        let before = self.report.unread.len();
        let size = folder::measure(path, &mut self.report.unread).size;
        self.report.items.push(Item {
            path: path.to_path_buf(),
            size,
            more: self.report.unread.len() > before,
            what,
        });
    }

    fn folder(&mut self, dir: &Path, rel: &str) {
        let real = match std::fs::canonicalize(dir) {
            Ok(real) => real,
            Err(e) => return self.report.unread.push(Unread::new(dir, &e)),
        };
        if self.overrides.iter().any(|o| real.starts_with(o)) {
            return;
        }
        for (path, name, kind) in folder::entries(dir, &mut self.report.unread) {
            let rel = match rel {
                "" => name.clone(),
                above => format!("{above}/{name}"),
            };
            let rel = self.names.as_written(self.root, rel);
            let real = real.join(&name);
            let overridden = |o: &PathBuf| real.starts_with(o);
            if self.names.current.contains(&rel) || self.overrides.iter().any(overridden) {
                continue;
            }
            match kind {
                Kind::Other => self.add(&path, What::Link),
                Kind::File => match self.names.old.get(&rel).map(|old| is_one_of(&path, old)) {
                    Some(Ok(true)) => self.add(&path, What::Earlier),
                    Some(Err(why)) => self.report.unread.push(Unread::new(&path, &why)),
                    _ => self.add(&path, What::UnknownFile),
                },
                // A folder above one of the owner's is never listed whole: they would go
                // with it.
                Kind::Folder
                    if self.names.folders.contains(&rel)
                        || self.overrides.iter().any(|o| o.starts_with(&real)) =>
                {
                    self.folder(&path, &rel);
                }
                Kind::Folder if rel.rsplit_once('/').is_some_and(|(up, _)| up == UNPACKED) => {
                    self.add(&path, What::UnpackedCopy);
                }
                Kind::Folder => self.add(&path, What::UnknownFolder),
            }
        }
    }
}

/// Whether the file at `path` has the size and the sha256 of one of `old`.
fn is_one_of(path: &Path, old: &[(String, u64)]) -> Result<bool, String> {
    let size = std::fs::symlink_metadata(path)
        .map_err(|e| e.to_string())?
        .len();
    // The size first: a sha256 of gigabytes takes a while.
    if old.iter().all(|(_, s)| *s != size) {
        return Ok(false);
    }
    let sha256 = models::sha256_file(path).map_err(|e| e.to_string())?;
    Ok(old.iter().any(|(h, s)| *s == size && *h == sha256))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::tests::{link, picture};
    use bunko_ocr::models::Manifest;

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

    const PACKAGE: &str = "torch/hayai/fp32/linux-cpu-v3";

    /// Releases with small files: `m.onnx`, `ctd/x.onnx` and a package of this one, a
    /// model with two editions, `gone.json` and a package of earlier ones.
    fn rows() -> Vec<Shipped> {
        vec![
            row(true, "m.onnx", "current", None),
            row(true, "ctd/x.onnx", "current", None),
            row(true, "torch/hayai-v3.zip", "zip", Some(PACKAGE)),
            row(false, "vulkan/hayai/webgpu/old.onnx", "first edition", None),
            row(false, "vulkan/hayai/webgpu/old.onnx", "second one", None),
            row(false, "gone.json", "{}", None),
            row(
                false,
                "torch/hayai-v2.zip",
                "zip2",
                Some("torch/hayai/fp32/linux-cpu-v2"),
            ),
        ]
    }

    fn put(root: &Path, files: &[(&str, &str)]) {
        for (rel, text) in files {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
    }

    /// The report on `root` as (name, size, what); the look has changed nothing around it.
    fn seen(root: &Path, overrides: &[PathBuf]) -> (Vec<(String, u64, What)>, Vec<Unread>) {
        let around = root.parent().unwrap();
        let before = picture(around);
        let report = look(root, overrides.to_vec(), &rows());
        assert_eq!(picture(around), before);
        let name = |p: &Path| {
            let rel = p.strip_prefix(root).unwrap();
            let parts: Vec<_> = rel.iter().map(|c| c.to_string_lossy()).collect();
            parts.join("/")
        };
        let items = report.items.iter();
        (
            items.map(|i| (name(&i.path), i.size, i.what)).collect(),
            report.unread,
        )
    }

    fn rows_of(items: &[(&str, u64, What)]) -> Vec<(String, u64, What)> {
        items
            .iter()
            .map(|(n, s, w)| (n.to_string(), *s, *w))
            .collect()
    }

    /// What this release uses is not listed; a file of an earlier release is called one
    /// only with its own bytes at its own place; everything else is unknown.
    #[test]
    fn what_this_release_does_not_use_is_listed_and_named() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("models");
        put(
            &root,
            &[
                ("m.onnx", "current"),
                ("m.onnx.verified", "stamp"),
                ("m.onnx.part", "half"),
                ("ctd/x.onnx", "changed by the owner"),
                (&format!("{PACKAGE}/data/a.so"), "a"),
                (&format!("{PACKAGE}/my notes.txt"), "mine"),
                ("vulkan/hayai/webgpu/old.onnx", "second one"),
                ("vulkan/hayai/webgpu/old.onnx.verified", "my notes"),
                ("vulkan/hayai/webgpu/old.onnx.bak", "second one"),
                // The size of the earlier one, not its bytes.
                ("gone.json", "[]"),
                ("elsewhere/gone.json", "{}"),
                ("torch/hayai/fp32/linux-cpu-v2/data/a.so", "abc"),
                ("torch/.unpacked/vision-0123456789abcdef/data/a.so", "ab"),
                ("notes.txt", "mine"),
            ],
        );
        let (items, unread) = seen(&root, &[]);
        assert_eq!(unread, []);
        assert_eq!(
            items,
            rows_of(&[
                ("elsewhere", 2, What::UnknownFolder),
                ("gone.json", 2, What::UnknownFile),
                ("notes.txt", 4, What::UnknownFile),
                (
                    "torch/.unpacked/vision-0123456789abcdef",
                    2,
                    What::UnpackedCopy
                ),
                ("torch/hayai/fp32/linux-cpu-v2", 3, What::UnknownFolder),
                ("vulkan/hayai/webgpu/old.onnx", 10, What::Earlier),
                ("vulkan/hayai/webgpu/old.onnx.bak", 10, What::UnknownFile),
                (
                    "vulkan/hayai/webgpu/old.onnx.verified",
                    8,
                    What::UnknownFile
                ),
            ])
        );
        assert_eq!(
            look(&tmp.path().join("none"), [], &rows()),
            Report::default()
        );
    }

    /// The owner's folders are not looked into, nor listed as part of a folder around
    /// them, however deep; nor is one the store itself is in.
    #[test]
    fn the_owner_s_override_folders_are_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("models");
        put(
            &root,
            &[
                ("mine/active/gone.json", "{}"),
                ("mine/active/deep/x.onnx", "x"),
                ("mine/other.txt", "other"),
                ("vulkan/hayai/webgpu/old.onnx", "second one"),
            ],
        );
        let active = root.join("mine").join("active");
        assert_eq!(
            seen(&root, &[active.clone(), root.join("vulkan")]).0,
            rows_of(&[("mine/other.txt", 5, What::UnknownFile)])
        );
        assert_eq!(seen(&root, &[tmp.path().to_path_buf()]).0, []);
        // Named through a link.
        let named = tmp.path().join("named");
        link(&active, &named);
        let (items, _) = seen(&root, &[named]);
        assert!(
            items.iter().all(|(n, ..)| !n.contains("active")),
            "{items:?}"
        );
        assert_eq!(items.len(), 2);
    }

    /// Links are named and not followed, the store itself included: nothing behind one is
    /// listed, measured or called a model.
    #[test]
    fn links_are_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, other) = (tmp.path().join("models"), tmp.path().join("other"));
        put(&root, &[("m.onnx", "current"), ("notes/a.txt", "a")]);
        put(
            &other,
            &[("hayai/webgpu/old.onnx", "second one"), ("gone.json", "{}")],
        );
        link(&other, &root.join("vulkan"));
        link(&other, &root.join("notes").join("other"));
        let (items, unread) = seen(&root, &[]);
        assert_eq!(unread, []);
        let what: Vec<_> = items.iter().map(|(n, _, w)| (n.as_str(), *w)).collect();
        assert_eq!(
            what,
            [("notes", What::UnknownFolder), ("vulkan", What::Link)]
        );
        let linked = tmp.path().join("linked");
        link(&root, &linked);
        let items = look(&linked, [], &rows()).items;
        assert_eq!(items.len(), 1);
        assert_eq!((&items[0].path, items[0].what), (&linked, What::Link));
    }

    /// What does not read is said, whether the store knows the folder or not, and what
    /// it is part of counts as "at least".
    #[cfg(unix)]
    #[test]
    fn what_does_not_read_is_said() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("models");
        put(
            &root,
            &[
                ("ctd/x.onnx", "current"),
                ("notes/deep/a.txt", "a"),
                ("notes/b.txt", "bb"),
                ("gone.json", "{}"),
                ("vulkan/hayai/webgpu/old.onnx", "second one"),
            ],
        );
        let shut = [
            root.join("ctd"),
            root.join("gone.json"),
            root.join("notes").join("deep"),
        ];
        let mode = |bits| {
            for p in &shut {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(bits)).unwrap();
            }
        };
        mode(0o000);
        let reads = std::fs::read_dir(&shut[0]).is_ok();
        let report = look(&root, [], &rows());
        mode(0o755);
        if reads {
            return; // As root, everything does.
        }
        let unread: Vec<_> = report.unread.iter().map(|u| u.path.clone()).collect();
        assert_eq!(unread, shut);
        let items: Vec<_> = report
            .items
            .iter()
            .map(|i| (i.what, i.size, i.more))
            .collect();
        assert_eq!(
            items,
            [(What::UnknownFolder, 2, true), (What::Earlier, 10, false)]
        );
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
        put(&root, &[("Model.onnx", "same")]);
        if !root.join("model.onnx").exists() {
            std::fs::hard_link(root.join("Model.onnx"), root.join("model.onnx")).unwrap();
        }
        assert_eq!(look(&root, [], &rows), Report::default());
    }

    /// `shipped_models.txt` has every model file of this release as `now`, and no other
    /// as that. When this fails, a model was added, renamed or dropped: run
    /// `python3 tools/shipped_models.py` with the release tags fetched. It keeps the rows
    /// of what was dropped, which is all that lets a later release name them.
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
            let folder = f
                .unpack_to
                .as_ref()
                .map(|to| to.trim_end_matches('/').to_string());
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
}
