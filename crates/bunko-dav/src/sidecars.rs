//! The files that belong to a volume archive and go when it goes (0.5.2
//! `ocr.generations.sidecar_siblings`, spec §8.3.5 / §8.9).

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use bunko_core::sidecar_names::{self, Folder, LayerClass};

use crate::paths;
use crate::resource::Stat;

/// Every sidecar of the archive `cbz`, as its folder lists them: every file
/// [`sidecar_names::sweep_set`] gives that volume (`<stem>.mokuro[.gz]`, `<stem>.webp`,
/// `<stem>.nocover` in any spelling rule 2 gives it, its layers). Only listed names:
/// a constructed `<stem>.mokuro` is never deleted on the chance that it exists, since a
/// host that folds names would open whatever spelling the folder holds, and a fold
/// group's other spelling is not this archive's (rule 2, R6). Folders
/// are no sidecars and archive nothing (rule 2). Nothing when the folder cannot be
/// listed.
///
/// Never a file that, with `cbz` gone, is a correction or curated layer of
/// another listed archive: an archive nested under a volume's name (`V.edit.cbz` beside
/// `V.cbz`) would otherwise take `V`'s own `V.edit.mokuro` or `V.curated.mokuro` with
/// it, for good.
pub fn siblings(cbz: &Path) -> Vec<PathBuf> {
    let Some(dir) = cbz.parent() else {
        return Vec::new();
    };
    let Ok(entries) = bunko_store::fs::read_dir(dir) else {
        return Vec::new();
    };
    let names = entries
        .flatten()
        .filter(|e| !e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let mut of_each = siblings_among(dir, names, &[paths::file_name(cbz)]);
    of_each.pop().unwrap_or_default()
}

/// [`siblings`] of each archive of `cbzs`, in the folder `dir` that lists the files `names`.
pub fn siblings_among(dir: &Path, mut names: Vec<String>, cbzs: &[String]) -> Vec<Vec<PathBuf>> {
    names.sort();
    names.dedup();
    let listed: Vec<&str> = names.iter().map(String::as_str).collect();
    let folder = Folder::new(&listed);
    let stem = |name: &str| sidecar_names::cbz_stem(name).map(sidecar_names::fold);
    let mut others = HashSet::new();
    let shared: HashSet<String> = listed
        .iter()
        .filter_map(|name| stem(name))
        .filter(|stem| !others.insert(stem.clone()))
        .collect();
    let siblings_of = |cbz: &String| {
        // `others` are the stems of every other archive here.
        let own = stem(cbz).filter(|own| names.binary_search(cbz).is_ok() && !shared.contains(own));
        if let Some(own) = &own {
            others.remove(own);
        }
        let files = folder.volume_files(cbz).into_iter().filter(|(leaving, _)| {
            !matches!(
                sidecar_names::layer_class_of_name(leaving, &others),
                Some(LayerClass::Personal | LayerClass::Curated)
            )
        });
        let files = files.map(|(name, _)| dir.join(name)).collect();
        others.extend(own);
        files
    };
    cbzs.iter().map(siblings_of).collect()
}

/// The files that the folder of the archive `cbz`, which is not there, still lists. `None`: it
/// lists the archive, in some spelling. There is nothing where that folder is not there, nor is
/// a file that `went` in this request and is only listed still ([`bunko_store::fs::is_going`]).
pub fn files_without(cbz: &Path, went: &HashSet<PathBuf>) -> io::Result<Option<Vec<String>>> {
    use io::ErrorKind::{NotADirectory, NotFound};
    let dir = cbz.parent().unwrap_or(cbz);
    let entries = match bunko_store::fs::read_dir(dir).and_then(|entries| entries.collect()) {
        Ok(entries) => entries,
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Vec::new(),
        Err(e) => return Err(e),
    };
    let entries = entries.iter().filter(|e: &&bunko_store::fs::DirEntry| {
        // A folder is no file of a volume.
        !e.file_type().is_ok_and(|t| t.is_dir())
    });
    let is_going = |p: &PathBuf| went.contains(p) && bunko_store::fs::is_going(p);
    let mut names: Vec<String> = entries
        .filter(|e| !is_going(&e.path()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    let archive = paths::file_name(cbz);
    if names
        .iter()
        .any(|name| crate::fold_name(name) == crate::fold_name(&archive))
    {
        return Ok(None);
    }
    Ok(Some(names))
}

/// Files by their names, each with its version.
pub type Versions = serde_json::Map<String, serde_json::Value>;

/// The version of each of `files`, by its name, but for one that cannot be read: what a delete
/// left of a volume, in its audit event (`left`).
pub fn left_versions(files: impl IntoIterator<Item = impl AsRef<Path>>) -> Versions {
    let version = |p: &Path| {
        let meta = bunko_store::fs::symlink_metadata(p).ok()?;
        let version = Stat::from_meta(&meta).file_etag();
        Some((paths::file_name(p), version.into()))
    };
    let files = files.into_iter();
    files.filter_map(|p| version(p.as_ref())).collect()
}

/// The archives that the text or layer `name`, which goes with the archive `cbz` beside it,
/// would belong to if they were listed: `V.x.cbz` for `V.x.mokuro`, a layer of `V.cbz`, and
/// `V.cbz` for the text of `V.edit.cbz`.
pub fn other_archives(cbz: &str, name: &str) -> Vec<String> {
    let own = sidecar_names::cbz_stem(cbz).map(sidecar_names::fold);
    let text_of = sidecar_names::split_mokuro(name).map(|(stem, _)| stem);
    let layer_of = sidecar_names::split_layer(name).map(|(stem, ..)| stem);
    let stems = text_of.into_iter().chain(layer_of);
    stems
        .filter(|stem| own != Some(sidecar_names::fold(stem)))
        .map(|stem| format!("{stem}.cbz"))
        .collect()
}

/// `<stem>` when `name` is a bare primary sidecar `<stem>.mokuro[.gz]` (any case).
pub fn primary_sidecar_stem(name: &str) -> Option<&str> {
    sidecar_names::split_mokuro(name).map(|(stem, _)| stem)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // fixtures are written with std::fs
mod tests {
    use super::*;

    #[test]
    fn layers_and_other_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for n in [
            "Vol 01.cbz",
            "Vol 01.5.cbz",
            "Vol 01.mokuro",
            "Vol 01.5.mokuro",
            "Vol 01.hayai-nova.mokuro.gz",
            "Vol 01.backup.2024.mokuro",
            "Vol 01.Upper.mokuro",
            "Vol 02.hayai.mokuro",
        ] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let got: Vec<String> = siblings(&d.join("Vol 01.cbz"))
            .iter()
            .map(|p| paths::file_name(p))
            .collect();
        assert!(got.contains(&"Vol 01.mokuro".to_string()));
        assert!(got.contains(&"Vol 01.hayai-nova.mokuro.gz".to_string()));
        assert!(!got.contains(&"Vol 01.5.mokuro".to_string()));
        assert!(!got.contains(&"Vol 01.backup.2024.mokuro".to_string()));
        // Rule 2 reads ids folded: layer `upper`.
        assert!(got.contains(&"Vol 01.Upper.mokuro".to_string()));
        assert!(!got.contains(&"Vol 02.hayai.mokuro".to_string()));
        assert!(!got.contains(&"Vol 01.cbz".to_string()));
        assert_eq!(primary_sidecar_stem("V.MOKURO"), Some("V"));
        assert_eq!(primary_sidecar_stem("V.mokuro.gz"), Some("V"));
        assert_eq!(primary_sidecar_stem("V.cbz"), None);
    }

    /// Rule 2's sweep: a folded stem is the archive's only while no archive here
    /// has that exact spelling (a case-sensitive store can hold both).
    #[test]
    fn folded_stems_only_without_an_exact_archive() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for n in ["Vol 01.cbz", "vol 01.hayai.mokuro", "VOL 01.MOKURO"] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let names = |cbz: &str| -> Vec<String> {
            siblings(&d.join(cbz))
                .iter()
                .map(|p| paths::file_name(p))
                .collect()
        };
        let got = names("Vol 01.cbz");
        assert!(got.contains(&"vol 01.hayai.mokuro".to_string()));
        assert!(got.contains(&"VOL 01.MOKURO".to_string()));

        // Archives that differ only in case: a listing only a case-sensitive store can
        // hold. Rule 2 is a function of the listing, so it is checked on the listing
        // itself, the same on every host.
        let listing = [
            "Vol 01.cbz",
            "vol 01.cbz",
            "VOL 01.cbz",
            "vol 01.hayai.mokuro",
            "VOL 01.MOKURO",
        ];
        let got = sidecar_names::sweep_set("Vol 01.cbz", &listing);
        assert!(!got.contains(&"vol 01.hayai.mokuro".to_string()));
        assert!(!got.contains(&"VOL 01.MOKURO".to_string()));
        assert!(
            sidecar_names::sweep_set("vol 01.cbz", &listing)
                .contains(&"vol 01.hayai.mokuro".to_string())
        );
        assert!(
            sidecar_names::sweep_set("VOL 01.cbz", &listing).contains(&"VOL 01.MOKURO".to_string())
        );
    }

    /// C11: an archive nested under a volume's name leaves that volume's correction
    /// and curated layers; folders are no archives.
    #[test]
    fn a_nested_archive_leaves_the_outer_volumes_layers() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for n in [
            "V.cbz",
            "V.edit.cbz",
            "V.edit.mokuro",
            "V.curated.cbz",
            "V.curated.mokuro",
            "V.hayai.cbz",
            "V.hayai.mokuro",
            "V.hayai.webp",
        ] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let names = |cbz: &str| -> Vec<String> {
            siblings(&d.join(cbz))
                .iter()
                .map(|p| paths::file_name(p))
                .collect()
        };
        // One listing answers for every archive in it.
        let listed: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let cbzs = ["V.curated.cbz", "V.cbz", "V.edit.cbz", "V.hayai.cbz"].map(String::from);
        for (cbz, of_it) in cbzs.iter().zip(siblings_among(d, listed, &cbzs)) {
            assert_eq!(of_it, siblings(&d.join(cbz)), "{cbz}");
        }
        assert!(!names("V.edit.cbz").contains(&"V.edit.mokuro".to_string()));
        assert!(!names("V.curated.cbz").contains(&"V.curated.mokuro".to_string()));
        // An engine id is no such layer: the nested volume's own primary goes with it.
        let hayai = names("V.hayai.cbz");
        assert!(hayai.contains(&"V.hayai.mokuro".to_string()));
        assert!(hayai.contains(&"V.hayai.webp".to_string()));
        // Alone, a dotted volume's primary goes with it.
        std::fs::remove_file(d.join("V.cbz")).unwrap();
        assert!(names("V.edit.cbz").contains(&"V.edit.mokuro".to_string()));
        // A folder named like an archive claims nothing.
        std::fs::create_dir(d.join("W.cbz")).unwrap();
        std::fs::write(d.join("W.curated.cbz"), b"x").unwrap();
        std::fs::write(d.join("W.curated.mokuro"), b"x").unwrap();
        assert!(names("W.curated.cbz").contains(&"W.curated.mokuro".to_string()));
    }

    /// Only listed names go with an archive: `Straße.mokuro` is not built and deleted
    /// on the chance it exists. The listed `STRASSE.mokuro` beside it is one entry with
    /// it on every host, and rule 2 gives it to `Straße.cbz`.
    #[test]
    fn only_listed_names_go_with_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for n in ["Stra\u{df}e.cbz", "STRASSE.mokuro", "V.cbz", "v.mokuro"] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let listed: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let straße: Vec<String> = siblings(&d.join("Stra\u{df}e.cbz"))
            .iter()
            .map(|p| paths::file_name(p))
            .collect();
        assert_eq!(straße, ["STRASSE.mokuro"]);
        assert!(straße.iter().all(|n| listed.contains(n)));
        let v: Vec<String> = siblings(&d.join("V.cbz"))
            .iter()
            .map(|p| paths::file_name(p))
            .collect();
        assert_eq!(v, ["v.mokuro"]);
        assert!(v.iter().all(|n| listed.contains(n)));
    }

    #[test]
    fn every_archive_extension_keeps_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for n in [
            "Vol 01.cbz",
            "Vol 01.5.zip",
            "Vol 01.5.mokuro",
            "Vol 01.7.mokuro",
        ] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let got: Vec<String> = siblings(&d.join("Vol 01.cbz"))
            .iter()
            .map(|p| paths::file_name(p))
            .collect();
        assert!(!got.contains(&"Vol 01.5.mokuro".to_string()));
        assert!(got.contains(&"Vol 01.7.mokuro".to_string()));
    }
}
