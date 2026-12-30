//! Personal correction layers (D27): `<Vol>.edit[-n].mokuro` is one account's own.
//!
//! A library path whose name reads as a personal layer (its id folded, sidecar names rule
//! 2) and is no listed archive's primary resolves per caller: the cloud-root owner's
//! is the physical file beside the archive (a cloud-direct reader shares it), any other
//! account's is its overlay `users/<u>/edits/<library rel>`. Nobody sees another
//! account's copy, anonymous sees none. A listing shows one only beside its `.cbz`.
//!
//! Overlays follow their volume ([`PersonalOverlays`]): an archive or folder that moves
//! or merges takes every account's overlays along, a collision moving in as the next
//! free `edit-<n>`; a deleted archive or folder takes them with it. An archive renamed
//! over DAV also takes the cloud-root owner's physical correction along.
//!
//! An overlay's folders and file are named after the library's, and on Windows a name
//! the disk does not take is written another way ([`bunko_core::local_names`]). Every
//! name read from `users/` is turned back into the library's before it is compared.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use bunko_core::local_names::{library_name, local_name};
use bunko_core::reader_tree;
use bunko_core::sidecar_names::legacy::{Reading, Released, released_reading};
use bunko_core::sidecar_names::{self, LayerClass, SidecarClass};
use bunko_store::fs;

use crate::paths;
use crate::write_locks::PathWriteLocks;

/// Below `users/<u>/`: the account's overlays, laid out like the library.
pub const EDITS_DIR: &str = "edits";

/// A correction (or curated) layer PUT is at most this big.
pub const MAX_LAYER_BYTES: u64 = 32 << 20;

/// `(stem, id, gz)` when `name` reads as a personal layer, listing-free; the id folded
/// (rule 2: `V.EDIT.mokuro` is layer `edit`).
pub(crate) fn personal_name(name: &str) -> Option<(&str, Cow<'_, str>, bool)> {
    sidecar_names::split_layer(name)
        .filter(|(_, id, _)| sidecar_names::layer_class(id) == LayerClass::Personal)
}

/// The name a new layer file `name` of a library folder listing `names` is given
/// (sidecar names rule 2, R9): `<listed archive stem>.<folded id>.mokuro[.gz]`, so
/// `V.EDIT.mokuro` and `V.ed\u{200B}it.mokuro` are written as `V.edit.mokuro` (the
/// archive's own stem when one is listed, else the name's): the one spelling released
/// Mokuro Readers pair with the volume too, whatever else the folder lists.
pub(crate) fn canonical_name<'a>(name: &'a str, names: &[String]) -> Cow<'a, str> {
    let Some((raw_stem, id, gz)) = sidecar_names::split_layer(name) else {
        return Cow::Borrowed(name);
    };
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let stem = sidecar_names::Folder::new(&refs)
        .display_archive(name)
        .and_then(sidecar_names::cbz_stem)
        .unwrap_or(raw_stem);
    let written = format!("{stem}.{id}.mokuro{}", if gz { ".gz" } else { "" });
    if written == name {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(written)
    }
}

/// Does the folder listing `names` list `name` in some spelling?
fn lists(names: &[String], name: &str) -> bool {
    let folded = crate::fold_name(name);
    names.iter().any(|n| crate::fold_name(n) == folded)
}

/// The spelling of the cloud-root owner's physical correction `name` in a library folder
/// listing `names`: a listed one keeps its own (the request path has it already,
/// [`crate::path_case`]), a new one takes its [`canonical_name`].
pub(crate) fn physical_name<'a>(name: &'a str, names: &[String]) -> Cow<'a, str> {
    if lists(names, name) {
        Cow::Borrowed(name)
    } else {
        canonical_name(name, names)
    }
}

/// The names of a library folder's FILES (through the store: an index read on a cloud
/// library), staging files left out. A folder is never an archive nor a sidecar (rule
/// 2): a directory named `V.edit.cbz` makes no `V.edit.mokuro` a primary. Blocking.
pub(crate) fn names_in(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| !e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !paths::is_staging_name(n))
        .collect()
}

/// The entries of a folder under `users/<u>/edits`: the library's name of each, and its
/// own name on this disk. Blocking.
pub(crate) fn overlay_entries(dir: &Path) -> Vec<(String, fs::DirEntry)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| {
            let name = library_name(&e.file_name().to_string_lossy()).into_owned();
            (name, e)
        })
        .collect()
}

/// The folded `.cbz` stems of a folder's names (rule 2).
pub(crate) fn stems_of(names: &[String]) -> HashSet<String> {
    sidecar_names::volume_stems(names.iter().map(String::as_str))
}

/// `users/<u>/edits`, or `None` for a username that cannot be a directory.
pub(crate) fn edits_base(users: &Path, username: &str) -> Option<PathBuf> {
    reader_tree::safe_username(username).then(|| users.join(username).join(EDITS_DIR))
}

/// `users/<u>/edits/<rel>`, which must stay inside `users/<u>/edits` (symlinks followed).
/// `rel` is a library rel in the library's own spelling. Every segment that names an
/// existing overlay folder or file in any spelling takes its listed spelling, so one
/// volume's correction is one file on every host, whatever case the library or the
/// request spells it in; except an overlay spelling the library lists as an entry of its
/// own (a case variant a case-sensitive disk holds, shadowed): those are that entry's
/// corrections, never another's ([`resolve_existing`]).
pub(crate) fn overlay_path(
    library: &Path,
    users: &Path,
    username: &str,
    rel: &str,
) -> Option<PathBuf> {
    let base = edits_base(users, username)?;
    let rel = resolve_existing(library, &base, rel)?;
    let resolved = paths::resolve_under(users, &format!("{username}/{EDITS_DIR}/{rel}"))?;
    resolved.starts_with(&base).then_some(resolved)
}

/// Does `username`'s overlay folder for the library folder of `dest` (a library path)
/// list `dest`'s name in another spelling (`V.edit.mokuro` for a library file
/// `v.EDIT.mokuro`)? The account's listings show its overlay beside the library, so a
/// library file of that name would be a second spelling of one in its view: refused,
/// as a second spelling in the library itself is. From the listing, on every host.
pub(crate) fn overlay_spells_otherwise(
    library: &Path,
    users: &Path,
    username: Option<&str>,
    dest: &Path,
) -> bool {
    let (Some(username), Some(rel)) = (username, paths::relative_posix(dest, library)) else {
        return false;
    };
    let (folder, name) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
    let Some(dir) = overlay_path(library, users, username, folder) else {
        return false;
    };
    let folded = crate::fold_name(name);
    names_in(&dir).iter().any(|n| {
        let n = library_name(n);
        n != name && crate::fold_name(&n) == folded
    })
}

/// `rel` (a library rel, each segment the library's listed spelling of the entry, or
/// of one gone) below the overlay base `base`, every segment that names an existing
/// overlay entry in its listed spelling (any case), as it is on this disk, and every
/// other one under its [`local_name`]. An overlay folder spelled otherwise
/// than the segment that the library lists, beside the segment, as a folder of its own
/// belongs to that folder and is never taken: on a case-sensitive disk holding both
/// `Kingdom/` and `kingdom/`, `edits/kingdom/` stays `kingdom/`'s whatever happens to
/// `Kingdom/`, before or after it goes. Decided from listings only, so every host
/// answers alike.
///
/// `None` while such a folder is the only overlay folder of that name: the segment's
/// own would be a second spelling of it, which the disk under `users/` may fold into
/// that very folder (APFS, NTFS, casefold). Nothing is read, written, moved or deleted
/// there for the segment's entry until the shadowed folder is merged (or gone, when
/// its overlay folder becomes the name's).
fn resolve_existing(library: &Path, base: &Path, rel: &str) -> Option<String> {
    if rel.split('/').any(|p| p == "." || p == "..") {
        return Some(rel.to_string());
    }
    let mut parts: Vec<String> = rel.split('/').map(|p| local_name(p).into_owned()).collect();
    let mut library_dir = Some(library.to_path_buf());
    let mut overlay_dir = base.to_path_buf();
    let last = parts.iter().rposition(|p| !p.is_empty());
    for ((index, part), segment) in parts.iter_mut().enumerate().zip(rel.split('/')) {
        if segment.is_empty() {
            continue;
        }
        // Scan the overlay folder first: when it does not exist or has no case-variant
        // match (the overwhelming majority of requests), skip listing `library_dir`.
        let folded = crate::fold_name(segment);
        // The library's name of each, and its name on this disk.
        let alike: Vec<(String, String)> = overlay_entries(&overlay_dir)
            .into_iter()
            .filter(|(n, _)| n == segment || crate::fold_name(n) == folded)
            .filter_map(|(n, e)| Some((n, e.file_name().into_string().ok()?)))
            .collect();
        if alike.is_empty() {
            break;
        }
        // Only scan the library folder when an overlay entry has a different spelling
        // than `segment` (exact matches are always ours).
        let listed_here: Vec<String> = if alike.iter().any(|(n, _)| n != segment) {
            let mut here: Vec<String> = library_dir
                .as_deref()
                .and_then(|d| fs::read_dir(d).ok())
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .filter_map(|e| e.file_name().into_string().ok())
                        .collect()
                })
                .unwrap_or_default();
            // One that was moved in the storage is not ours, until its corrections follow.
            here.extend(
                library_dir
                    .iter()
                    .flat_map(|d| bunko_store::moving_in(d, segment)),
            );
            here
        } else {
            Vec::new()
        };
        // The correction file itself: an overlay spelled otherwise that rule 2 gives
        // to another archive of the library folder (a hidden case variant's own
        // correction, named by its exact stem) is that archive's, never this one's.
        let others_file = |n: &String| {
            Some(index) == last
                && personal_name(segment).is_some()
                && library_dir
                    .as_deref()
                    .is_some_and(|d| owned_by_another(d, segment, n))
        };
        let (mut ours, theirs): (Vec<_>, Vec<_>) = alike
            .into_iter()
            .partition(|(n, _)| n == segment || (!listed_here.contains(n) && !others_file(n)));
        if ours.is_empty() && !theirs.is_empty() {
            return None;
        }
        ours.sort();
        let exact = ours.iter().position(|(n, _)| n == segment);
        let chosen = ours.into_iter().nth(exact.unwrap_or(0));
        library_dir = library_dir.map(|d| d.join(segment));
        let Some((_, chosen)) = chosen else {
            break;
        };
        overlay_dir.push(&chosen);
        *part = chosen;
    }
    Some(parts.join("/"))
}

/// Does rule 2, over the library folder `dir`'s files, give the overlay name `other` to
/// an archive that `segment` (a correction name) is not the correction of? Then `other`
/// is that archive's correction (`v.edit.mokuro` is the hidden `v.cbz`'s beside a
/// reachable `V.cbz`), however alike the two names fold.
fn owned_by_another(dir: &Path, segment: &str, other: &str) -> bool {
    let mut names = names_in(dir);
    names.retain(|n| sidecar_names::cbz_stem(n).is_some());
    let archives = names.clone();
    names.push(segment.to_string());
    names.push(other.to_string());
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let folder = sidecar_names::Folder::new(&refs);
    archives.iter().any(|archive| {
        let files = folder.volume_files(archive);
        files.iter().any(|(n, _)| *n == other) && !files.iter().any(|(n, _)| *n == segment)
    })
}

/// A library file that is a personal correction.
///
/// Both paths are library-relative, the folder as resolved on disk. Its archive may be
/// missing: such a correction is never listed nor written, but it is still the caller's.
#[derive(Debug, Clone)]
pub(crate) struct PersonalFile {
    /// The cloud-root owner's, a physical file of the folder ([`physical_name`]).
    pub rel: String,
    /// Any other account's, below its `edits/` ([`canonical_name`]): a file made by hand
    /// in the shared folder (`V.EDIT.mokuro`) never lends it its spelling. One the
    /// overlay folder lists already keeps its own ([`overlay_path`]).
    pub overlay: String,
}

/// The listed file that is one name with the layer `name`, `name` itself not listed,
/// when Mokuro Reader 1.11 and 1.12 pair it with no volume (`V.EDIT.mokuro`,
/// `STRASSE.curated.mokuro` beside `Straße.cbz`): a client that asks for `name` does not
/// see that file, and neither would anyone else on such a reader.
fn unpaired_spelling<'n>(name: &str, names: &'n [String]) -> Option<&'n str> {
    if names.iter().any(|n| n == name) {
        return None;
    }
    let folded = crate::fold_name(name);
    let listed = names.iter().find(|n| crate::fold_name(n) == folded)?;
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    (released_reading(Released::Rule1, listed, &refs) == Reading::Orphan).then_some(listed)
}

/// What a PUT of `name` (as the client spelled it) into the library folder `names` must
/// pass (D27, plan §1 "Overlay and curated PUT"): `None` for a file the rules do not
/// cover. `owner`: the caller is the cloud-root owner, whose correction is a file of the
/// folder itself, as the curated layer is everyone's.
pub(crate) fn layer_put_rule(
    name: &str,
    names: &[String],
    owner: bool,
) -> Option<Result<(), LayerRefusal>> {
    let (_, id, gz) = sidecar_names::split_layer(name)?;
    if !matches!(
        sidecar_names::layer_class(&id),
        LayerClass::Personal | LayerClass::Curated
    ) {
        return None;
    }
    let stems = stems_of(names);
    Some(match sidecar_names::classify(name, &stems) {
        // A dotted volume's own primary (rule 4).
        SidecarClass::Primary { .. } => return None,
        _ if gz => Err(LayerRefusal::Gzip),
        // A new one has the plain suffix (critique C18).
        _ if !name.ends_with(".mokuro") && !names.iter().any(|n| n == name) => {
            Err(LayerRefusal::NoVolume)
        }
        SidecarClass::Layer { id, .. } => {
            let shared = owner || sidecar_names::layer_class(&id) == LayerClass::Curated;
            match unpaired_spelling(name, names).filter(|_| shared) {
                Some(listed) => Err(LayerRefusal::Respell {
                    listed: listed.to_string(),
                    to: canonical_name(name, names).into_owned(),
                }),
                None => Ok(()),
            }
        }
        SidecarClass::Orphan => Err(LayerRefusal::NoVolume),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LayerRefusal {
    Gzip,
    NoVolume,
    /// The shared folder lists the file as `listed`, which the client does not see as
    /// this layer: to be renamed to `to` first ([`unpaired_spelling`]).
    Respell {
        listed: String,
        to: String,
    },
}

/// Is this body a correction layer: a JSON object with a `pages` array and no
/// `ocr_engine` (an edit is never model output)? A leading BOM is tolerated (rule 7).
pub(crate) fn is_layer_body(bytes: &[u8]) -> bool {
    use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

    struct Probe {
        pages: bool,
        engine: bool,
    }
    struct Pages;
    impl<'de> serde::Deserialize<'de> for Pages {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Pages;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Pages, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(Pages)
                }
            }
            d.deserialize_seq(V)
        }
    }
    impl<'de> serde::Deserialize<'de> for Probe {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Probe;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Probe, A::Error> {
                    let mut probe = Probe {
                        pages: false,
                        engine: false,
                    };
                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "pages" => {
                                map.next_value::<Pages>()?;
                                probe.pages = true;
                            }
                            "ocr_engine" => {
                                map.next_value::<IgnoredAny>()?;
                                probe.engine = true;
                            }
                            _ => {
                                map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }
                    Ok(probe)
                }
            }
            d.deserialize_map(V)
        }
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    serde_json::from_slice::<Probe>(bytes).is_ok_and(|p| p.pages && !p.engine)
}

/// Every account's overlays, kept with the volumes they correct. Blocking.
#[derive(Debug, Clone)]
pub struct PersonalOverlays {
    library: PathBuf,
    users: PathBuf,
    locks: PathWriteLocks,
}

impl PersonalOverlays {
    pub(crate) fn new(library: PathBuf, users: PathBuf, locks: PathWriteLocks) -> Self {
        Self {
            library,
            users,
            locks,
        }
    }

    /// Each account's `edits` directory.
    fn bases(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(&self.users) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path().join(EDITS_DIR))
            .filter(|p| fs::is_dir(p))
            .collect()
    }

    /// `folder/stem` of an archive's library rel (`None`: no `.cbz`).
    fn split_archive(rel: &str) -> Option<(&str, &str)> {
        let rel = rel.trim_matches('/');
        let (folder, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        Some((folder, sidecar_names::cbz_stem(name)?))
    }

    /// Is the folder `dir` one of overlays, whose names are [`local_name`]s? (Else it is
    /// the library's.)
    fn is_overlay(&self, dir: &Path) -> bool {
        dir.starts_with(&self.users)
    }

    /// The entry of the folder `dir` that is `name` (a library name) in any spelling, by
    /// its name on this disk.
    fn entry_named(&self, dir: &Path, name: &str) -> Option<String> {
        if !self.is_overlay(dir) {
            return crate::path_case::on_disk_name(dir, name, false);
        }
        crate::path_case::on_disk_name(dir, &local_name(name), false).or_else(|| {
            // Two spellings of one name may be written unlike each other.
            let folded = crate::fold_name(name);
            overlay_entries(dir)
                .into_iter()
                .find(|(n, _)| crate::fold_name(n) == folded)
                .and_then(|(_, e)| e.file_name().into_string().ok())
        })
    }

    /// The files in `dir` (of overlays, or of the library) that are corrections of the
    /// archive `cbz_name` of the library folder `folder_rel`, as rule 2 sweeps them: an
    /// exact stem, or a folded one when no other archive there has that spelling. Each
    /// is its path and its layer id.
    fn owned(&self, dir: &Path, folder_rel: &str, cbz_name: &str) -> Vec<(PathBuf, String)> {
        let listed = names_in(dir).into_iter();
        let files: Vec<(String, PathBuf)> = if self.is_overlay(dir) {
            listed
                .map(|n| (library_name(&n).into_owned(), dir.join(n)))
                .collect()
        } else {
            listed.map(|n| (n.clone(), dir.join(n))).collect()
        };
        let overlays: Vec<(String, PathBuf)> = files
            .into_iter()
            .filter(|(n, _)| personal_name(n).is_some())
            .collect();
        if overlays.is_empty() {
            return Vec::new();
        }
        let folder = self.library.join(folder_rel);
        let mut names: Vec<String> = names_in(&folder)
            .into_iter()
            .filter(|n| {
                sidecar_names::ARCHIVE_EXTENSIONS
                    .iter()
                    .any(|e| sidecar_names::strip_suffix_folded(n, e).is_some())
            })
            .collect();
        // One that was moved in the storage has its corrections here until they follow.
        names.extend(bunko_store::moving_in(&folder, cbz_name));
        // The archive itself may already have gone (a delete) or moved (a rename).
        if !names.iter().any(|n| n == cbz_name) {
            names.push(cbz_name.to_string());
        }
        names.extend(overlays.iter().map(|(n, _)| n.clone()));
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let listing = sidecar_names::Folder::new(&refs);
        listing
            .volume_files(cbz_name)
            .into_iter()
            .filter_map(|(name, file)| match file {
                sidecar_names::VolumeFile::Layer { id, .. } => overlays
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, path)| (path.clone(), id.to_string())),
                _ => None,
            })
            .collect()
    }

    /// Move one overlay into `to_dir` as `<stem>.<id>.mokuro`, or the next free
    /// `edit-<n>` when that is taken in any spelling (merge.rs `free_layer`: nothing is
    /// lost). The destination when it moved, or the source itself when it is already
    /// there under that name.
    fn move_one(&self, from: &Path, to_dir: &Path, stem: &str, id: &str) -> Option<PathBuf> {
        if fs::create_dir_all(to_dir).is_err() {
            return None;
        }
        for n in 1u32.. {
            let id = match n {
                1 => id.to_string(),
                n => format!("edit-{n}"),
            };
            let name = format!("{stem}.{id}.mokuro");
            let dest = if self.is_overlay(to_dir) {
                to_dir.join(&*local_name(&name))
            } else {
                to_dir.join(&name)
            };
            // Already there: the same file under the same name.
            if dest.file_name() == from.file_name() && crate::path_case::same_file(from, &dest) {
                return Some(from.to_path_buf());
            }
            // Free in every spelling, or taken only by the source itself (a case-only
            // rename, which `fs::rename` carries out on every host).
            let free = || match self.entry_named(to_dir, &name) {
                None => true,
                Some(listed) => crate::path_case::same_file(from, &to_dir.join(listed)),
            };
            if !free() {
                continue;
            }
            let Some(_guard) = self.locks.try_lock_all(&[from, &dest]) else {
                tracing::warn!(
                    "[DAV] a correction is being written: {} stays where it is",
                    from.display()
                );
                return None;
            };
            // Taken meanwhile (a PUT that held its lock): the next one.
            if !free() {
                continue;
            }
            return match fs::rename(from, &dest) {
                Ok(()) => Some(dest),
                Err(e) => {
                    tracing::warn!("[DAV] moving the correction {}: {e}", from.display());
                    None
                }
            };
        }
        None
    }

    /// The library rels of the physical correction files: names that read as a personal
    /// layer and are no listed archive's primary (rule 4). On a library on this disk,
    /// and in a cloud library with no progress user, nobody sees them. Nothing a
    /// case-variant group freezes is among them ([`bunko_core::fold_groups`]: a member,
    /// the winner included, a file rule 2 gives an archive of the group, anything
    /// inside a member folder): adopting one would move it out of the group. Blocking
    /// (an index walk on a cloud library).
    pub fn physical_corrections(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut todo = vec![String::new()];
        while let Some(rel) = todo.pop() {
            let dir = self.library.join(&rel);
            let Some((entries, groups)) = crate::path_case::listed_groups(&dir, rel.is_empty())
            else {
                continue;
            };
            let names: Vec<String> = entries
                .iter()
                .filter(|(n, is_dir)| !is_dir && !paths::is_staging_name(n))
                .map(|(n, _)| n.clone())
                .collect();
            let stems = stems_of(&names);
            let child_of = |name: &str| {
                if rel.is_empty() {
                    name.to_string()
                } else {
                    format!("{rel}/{name}")
                }
            };
            for (name, is_dir) in &entries {
                if groups.is_frozen(name) {
                    continue;
                }
                let child = child_of(name);
                if *is_dir {
                    // A symlinked folder is not walked (the index's scan does not
                    // either; a link up the tree would loop).
                    let path = self.library.join(&child);
                    if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                        todo.push(child);
                    }
                } else if personal_name(name).is_some()
                    && !matches!(
                        sidecar_names::classify(name, &stems),
                        SidecarClass::Primary { .. }
                    )
                {
                    out.push(child);
                }
            }
        }
        out.sort();
        out
    }

    /// Give the physical correction `rel` to `username`: it moves to the same place in
    /// that account's overlays, as the next free `edit-<n>` when the account already
    /// has one there. False when it stayed (a write in progress, a bad name).
    pub fn adopt(&self, rel: &str, username: &str) -> bool {
        let rel = rel.trim_matches('/');
        // Never out of a frozen case-variant group (one made since the walk).
        if crate::path_case::frozen(&self.library, rel).is_some() {
            return false;
        }
        let (folder, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let name = canonical_name(name, &names_in(&self.library.join(folder)));
        let Some((stem, id, false)) = personal_name(&name) else {
            return false;
        };
        let Some(base) = edits_base(&self.users, username) else {
            return false;
        };
        let to_dir = if folder.is_empty() {
            base
        } else {
            match overlay_path(&self.library, &self.users, username, folder) {
                Some(dir) => dir,
                None => return false,
            }
        };
        self.move_one(&self.library.join(rel), &to_dir, stem, &id)
            .is_some()
    }

    /// The archive `old` (library rel) is now `new`: each account's overlays of it move
    /// along (renamed to the new stem).
    pub fn rename_volume(&self, old: &str, new: &str) {
        if old == new {
            return;
        }
        let (Some((old_folder, _)), Some((new_folder, new_stem))) =
            (Self::split_archive(old), Self::split_archive(new))
        else {
            return;
        };
        let old_name = paths::uri_name(old).to_string();
        for base in self.bases() {
            let Some(from_rel) = resolve_existing(&self.library, &base, old_folder) else {
                continue;
            };
            let dir = base.join(from_rel);
            let owned = self.owned(&dir, old_folder, &old_name);
            if owned.is_empty() {
                continue;
            }
            // Where the new folder's overlays would collide with a shadowed folder's,
            // they stay where they are (still found once that folder is gone).
            let Some(to_rel) = resolve_existing(&self.library, &base, new_folder) else {
                continue;
            };
            let to_dir = base.join(&to_rel);
            for (path, id) in &owned {
                self.move_one(path, &to_dir, new_stem, id);
            }
            if !old_folder.is_empty() && dir != to_dir {
                self.drop_if_empty(&dir);
            }
            // The receiving folder takes the library's spelling (a case merge or a case
            // fix of the folder): the overlay tree stays aligned with the library.
            self.respell(&base, &to_rel, new_folder);
        }
    }

    /// Rename the overlay folders of `have` (below `base`, as listed on this disk) whose
    /// spelling differs from that of `want` (a library rel) only in case, segment by
    /// segment, to `want`'s spelling. A distinct folder already spelled that way (a
    /// case-sensitive disk) takes the other's overlays instead ([`Self::merge_dir`]).
    fn respell(&self, base: &Path, have: &str, want: &str) {
        let have: Vec<&str> = have.split('/').filter(|s| !s.is_empty()).collect();
        let want: Vec<&str> = want.split('/').filter(|s| !s.is_empty()).collect();
        if have.len() != want.len() {
            return;
        }
        let mut parent = base.to_path_buf();
        for (h, w) in have.iter().zip(&want) {
            let name = library_name(h);
            if name == *w {
                parent.push(h);
                continue;
            }
            let to = parent.join(&*local_name(w));
            if crate::fold_name(&name) == crate::fold_name(w) {
                let from = parent.join(h);
                if fs::exists(&to) && !crate::path_case::same_file(&from, &to) {
                    self.merge_dir(&from, &to);
                } else {
                    let Some(_guard) = self.locks.try_lock_all(&[&from, &to]) else {
                        tracing::warn!(
                            "[DAV] corrections are being written under {}: its spelling stays",
                            from.display()
                        );
                        return;
                    };
                    if let Err(e) = fs::rename(&from, &to) {
                        tracing::warn!(
                            "[DAV] respelling the corrections folder {}: {e}",
                            from.display()
                        );
                        return;
                    }
                }
            }
            parent = to;
        }
    }

    /// The archive `old` (library rel) was renamed to `new` over DAV: the cloud-root
    /// owner's corrections of it, the physical files beside it, move along like the
    /// overlays do. Nobody else is shown them, so the renamer's reader cannot move them,
    /// and sidecars stay pinned. One that is `anothers`, by its name, stays. Not for a rename
    /// made in the cloud itself: a cloud-direct owner's reader moves its own files there.
    pub fn rename_physical(&self, old: &str, new: &str, anothers: impl Fn(&str) -> bool) {
        if old == new {
            return;
        }
        let (Some((old_folder, _)), Some((new_folder, new_stem))) =
            (Self::split_archive(old), Self::split_archive(new))
        else {
            return;
        };
        let dir = self.library.join(old_folder);
        for (path, id) in self.owned(&dir, old_folder, paths::uri_name(old)) {
            if !anothers(&paths::file_name(&path)) {
                self.move_one(&path, &self.library.join(new_folder), new_stem, &id);
            }
        }
    }

    /// Remove an overlay folder left empty (under its lock: a PUT into it holds its
    /// file's lock before it creates the folder).
    fn drop_if_empty(&self, dir: &Path) {
        if let Some(_guard) = self.locks.try_lock(dir) {
            let _ = fs::remove_dir(dir);
        }
    }

    /// The archive `rel` is gone: so are each account's overlays of it.
    pub fn forget_volume(&self, rel: &str) {
        let Some((folder, _)) = Self::split_archive(rel) else {
            return;
        };
        let name = paths::uri_name(rel).to_string();
        for base in self.bases() {
            let Some(rel) = resolve_existing(&self.library, &base, folder) else {
                continue;
            };
            let dir = base.join(rel);
            let owned = self.owned(&dir, folder, &name);
            for (path, _) in &owned {
                match self.locks.try_lock(path) {
                    Some(_guard) => {
                        let _ = fs::remove_file(path);
                    }
                    None => tracing::warn!(
                        "[DAV] a correction is being written: {} is kept",
                        path.display()
                    ),
                }
            }
            if !owned.is_empty() && !folder.is_empty() {
                self.drop_if_empty(&dir);
            }
        }
    }

    /// The folder `old` (library rel) is now `new`: each account's overlays below it
    /// move along, merging into what is already there.
    pub fn rename_prefix(&self, old: &str, new: &str) {
        let (old, new) = (old.trim_matches('/'), new.trim_matches('/'));
        if old == new || old.is_empty() || new.is_empty() {
            return;
        }
        let (new_parent, new_name) = new.rsplit_once('/').unwrap_or(("", new));
        for base in self.bases() {
            let Some(from) = resolve_existing(&self.library, &base, old) else {
                continue;
            };
            let from = base.join(from);
            if !fs::is_dir(&from) {
                continue;
            }
            // Into an existing folder of the new name in any spelling (never a shadowed
            // folder's), unless that is the source itself (a case fix: renamed to the
            // new spelling).
            let Some(to_parent) = resolve_existing(&self.library, &base, new_parent) else {
                continue;
            };
            let to_parent = base.join(to_parent);
            let renamed = to_parent.join(&*local_name(new_name));
            let to = match resolve_existing(&self.library, &base, new) {
                Some(to_rel) if !crate::path_case::same_file(&from, &base.join(&to_rel)) => {
                    base.join(to_rel)
                }
                Some(_) => renamed,
                // Only the source's own folder holds the new name in another spelling
                // (a case fix, or a case merge whose losing folder is gone): renamed.
                None if from.parent() == Some(to_parent.as_path())
                    && from.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        crate::fold_name(&library_name(n)) == crate::fold_name(new_name)
                    }) =>
                {
                    renamed
                }
                None => continue,
            };
            // Free, or the same directory spelled differently (a case-insensitive disk):
            // one rename.
            if !fs::exists(&to) || crate::path_case::same_file(&from, &to) {
                let Some(_guard) = self.locks.try_lock_all(&[&from, &to]) else {
                    tracing::warn!(
                        "[DAV] corrections are being written under {}",
                        from.display()
                    );
                    continue;
                };
                if let Some(parent) = to.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Err(e) = fs::rename(&from, &to) {
                    tracing::warn!("[DAV] moving the corrections of {}: {e}", from.display());
                }
                continue;
            }
            self.merge_dir(&from, &to);
        }
    }

    /// Move every overlay below `from` into the same place below `to`, then drop the
    /// emptied folders.
    fn merge_dir(&self, from: &Path, to: &Path) {
        for (name, entry) in overlay_entries(from) {
            let path = entry.path();
            if fs::is_dir(&path) {
                let into = self
                    .entry_named(to, &name)
                    .unwrap_or_else(|| local_name(&name).into_owned());
                self.merge_dir(&path, &to.join(into));
            } else if let Some((stem, id, _)) = personal_name(&name) {
                self.move_one(&path, to, stem, &id);
            }
        }
        let _ = fs::remove_dir(from);
    }

    /// The folder `rel` is gone: so is every account's overlay below it.
    pub fn forget_prefix(&self, rel: &str) {
        let rel = rel.trim_matches('/');
        if rel.is_empty() {
            return;
        }
        for base in self.bases() {
            let Some(dir) = resolve_existing(&self.library, &base, rel) else {
                continue;
            };
            let dir = base.join(dir);
            if !fs::is_dir(&dir) {
                continue;
            }
            match self.locks.try_lock(&dir) {
                Some(_guard) => {
                    let _ = fs::remove_dir_all(&dir);
                }
                None => tracing::warn!(
                    "[DAV] corrections are being written: {} is kept",
                    dir.display()
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_bodies() {
        assert!(is_layer_body(br#"{"pages": []}"#));
        assert!(is_layer_body(
            b"\xEF\xBB\xBF{\"pages\": [{\"x\": 1}], \"v\": {}}"
        ));
        for bad in [
            &b"[]"[..],
            b"{}",
            b"{\"pages\": {}}",
            b"{\"pages\": [], \"ocr_engine\": null}",
            b"{\"pages\": []",
            b"",
        ] {
            assert!(!is_layer_body(bad), "{}", String::from_utf8_lossy(bad));
        }
    }

    /// Names no Windows disk takes, on the disk this runs on: a correction is written,
    /// found, moved with its volume and its folder, and dropped with them.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn overlays_of_names_windows_refuses() {
        bunko_core::local_names::use_windows_rules();
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (library, users) = (base.join("library"), base.join("users"));
        std::fs::create_dir_all(&library).unwrap();
        std::fs::create_dir_all(&users).unwrap();
        let at = |rel: &str| overlay_path(&library, &users, "alice", rel).unwrap();
        for name in ["Re:Zero 1", "Who?", "NUL"] {
            let path = at(&format!("CON/{name}.edit.mokuro"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, name).unwrap();
        }
        let edits = edits_base(&users, "alice").unwrap();
        let listed = |folder: &str| {
            let mut names = names_in(&edits.join(folder));
            names.sort();
            names
        };
        assert_eq!(
            listed("␛067ON"),
            [
                "Re␛058Zero 1.edit.mokuro",
                "Who␛063.edit.mokuro",
                "␛078UL.edit.mokuro"
            ]
        );
        let overlays = PersonalOverlays::new(library.clone(), users.clone(), PathWriteLocks::new());
        overlays.rename_volume("CON/NUL.cbz", "CON/a|b*.cbz");
        overlays.rename_volume("CON/Who?.cbz", "What? /Aux.cbz");
        overlays.rename_prefix("CON", "con");
        let read = |rel: &str| std::fs::read_to_string(at(rel)).unwrap();
        assert_eq!(read("con/a|b*.edit.mokuro"), "NUL");
        assert_eq!(read("con/Re:Zero 1.edit.mokuro"), "Re:Zero 1");
        assert_eq!(read("What? /Aux.edit.mokuro"), "Who?");
        assert!(edits.join("␛099on").is_dir() && !edits.join("␛067ON").exists());
        // Merged into a folder that is there, then dropped: one volume, and the rest.
        overlays.rename_prefix("con", "What? ");
        assert_eq!(
            listed("What␛063␛032"),
            [
                "Re␛058Zero 1.edit.mokuro",
                "a␛124b␛042.edit.mokuro",
                "␛065ux.edit.mokuro"
            ]
        );
        assert!(!edits.join("␛099on").exists());
        overlays.forget_volume("What? /Re:Zero 1.cbz");
        assert_eq!(listed("What␛063␛032").len(), 2);
        overlays.forget_prefix("What? ");
        assert_eq!(listed(""), [""; 0]);
        assert!(std::fs::read_dir(&edits).unwrap().next().is_none());
    }

    /// The startup walk never descends a symlinked folder (like the index's scan): a
    /// link back up the tree would otherwise loop until the path is too long.
    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_correction_walk_skips_symlinked_folders() {
        let dir = tempfile::tempdir().unwrap();
        let (library, users) = (dir.path().join("library"), dir.path().join("users"));
        std::fs::create_dir_all(library.join("S")).unwrap();
        std::fs::create_dir_all(&users).unwrap();
        std::fs::write(library.join("S/V.cbz"), b"x").unwrap();
        std::fs::write(library.join("S/V.edit.mokuro"), b"{}").unwrap();
        std::os::unix::fs::symlink("..", library.join("S/all")).unwrap();
        let overlays = PersonalOverlays::new(library, users, PathWriteLocks::new());
        assert_eq!(overlays.physical_corrections(), ["S/V.edit.mokuro"]);
    }

    /// Nothing a case-variant group freezes is adopted: `S/` lists `V.cbz` and `v.cbz`
    /// (where the disk keeps both), so neither's correction moves, the winner's
    /// included; `T/` is an ordinary series.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_correction_walk_leaves_frozen_groups() {
        let dir = tempfile::tempdir().unwrap();
        let (library, users) = (dir.path().join("library"), dir.path().join("users"));
        std::fs::create_dir_all(library.join("S")).unwrap();
        std::fs::create_dir_all(library.join("T")).unwrap();
        std::fs::create_dir_all(&users).unwrap();
        std::fs::write(library.join("S/V.cbz"), b"x").unwrap();
        std::fs::write(library.join("S/V.edit.mokuro"), b"{}").unwrap();
        std::fs::write(library.join("T/W.cbz"), b"x").unwrap();
        std::fs::write(library.join("T/W.edit.mokuro"), b"{}").unwrap();
        let two = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(library.join("S/v.cbz"))
            .is_ok();
        let overlays = PersonalOverlays::new(library.clone(), users, PathWriteLocks::new());
        if two {
            assert_eq!(overlays.physical_corrections(), ["T/W.edit.mokuro"]);
            assert!(!overlays.adopt("S/V.edit.mokuro", "alice"));
            assert!(library.join("S/V.edit.mokuro").is_file());
        } else {
            assert_eq!(
                overlays.physical_corrections(),
                ["S/V.edit.mokuro", "T/W.edit.mokuro"]
            );
        }
    }

    #[test]
    fn put_rules() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let here = names(&["V.cbz", "D.edit.cbz", "Z.zip"]);
        let layer_put_rule = |name, names: &[String]| super::layer_put_rule(name, names, false);
        assert_eq!(layer_put_rule("V.edit.mokuro", &here), Some(Ok(())));
        assert_eq!(layer_put_rule("v.edit-3.mokuro", &here), Some(Ok(())));
        assert_eq!(layer_put_rule("V.curated.mokuro", &here), Some(Ok(())));
        assert_eq!(
            layer_put_rule("V.edit.mokuro.gz", &here),
            Some(Err(LayerRefusal::Gzip))
        );
        assert_eq!(
            layer_put_rule("V.edit.MOKURO", &here),
            Some(Err(LayerRefusal::NoVolume))
        );
        assert_eq!(
            layer_put_rule("Z.edit.mokuro", &here),
            Some(Err(LayerRefusal::NoVolume))
        );
        // Not a correction: a dotted volume's primary, another id.
        assert_eq!(layer_put_rule("D.edit.mokuro", &here), None);
        assert_eq!(layer_put_rule("V.hayai.mokuro", &here), None);
        // Sidecar names rule 2 reads ids folded: `V.EDIT.mokuro` is the correction.
        assert_eq!(layer_put_rule("V.EDIT.mokuro", &here), Some(Ok(())));
    }

    /// A layer the shared folder lists under a name Mokuro Reader 1.11 and 1.12 pair with
    /// no volume is not written by a client that asks for another spelling: the curated
    /// layer for everyone, a correction for the cloud-root owner alone. The listed
    /// spelling, whatever its suffix, is.
    #[test]
    fn put_rule_beside_a_spelling_readers_do_not_pair() {
        let here: Vec<String> = [
            "Stra\u{df}e.cbz",
            "STRASSE.curated.mokuro",
            "V.cbz",
            "V.EDIT.mokuro",
            "v.curated.MOKURO",
        ]
        .map(str::to_string)
        .to_vec();
        let respell = |listed: &str, to: &str| {
            Some(Err(LayerRefusal::Respell {
                listed: listed.into(),
                to: to.into(),
            }))
        };
        for owner in [false, true] {
            assert_eq!(
                layer_put_rule("stra\u{df}e.curated.mokuro", &here, owner),
                respell("STRASSE.curated.mokuro", "Stra\u{df}e.curated.mokuro")
            );
            for name in [
                "STRASSE.curated.mokuro",
                "V.curated.mokuro",
                "v.curated.MOKURO",
                "V.EDIT.mokuro",
                "V.edit-2.mokuro",
            ] {
                assert_eq!(layer_put_rule(name, &here, owner), Some(Ok(())), "{name}");
            }
        }
        assert_eq!(
            layer_put_rule("V.edit.mokuro", &here, true),
            respell("V.EDIT.mokuro", "V.edit.mokuro")
        );
        assert_eq!(layer_put_rule("V.edit.mokuro", &here, false), Some(Ok(())));
    }
}
