//! Removing a file, a volume or a series.
//!
//! Bunko says "deleted" only when the storage said yes to every file. A volume goes as its
//! text, cover and OCR layers, then the archive, then the corrections beside it: one that
//! breaks off before is still listed, and the next try takes the rest. What Bunko knows of
//! it (its uploader, its id, its OCR records, everybody's corrections) is forgotten last. A
//! volume that Bunko has a record of and the library does not list was not deleted: whoever
//! deletes it gets an error, never "it is not there".

use std::io;
use std::path::{Path, PathBuf};

use bunko_core::sidecar_names::{self, LayerClass, Suffix};
use bunko_store::{conflict, fs, mount, unavailable};
use http::StatusCode;
use serde_json::json;

use super::write::frozen_inside;
use super::{
    Effects, Req, audit, file_audit_target, folder_audit_target, forget_ocr_records, is_cbz,
    personal_audit_target, primary_leaving,
};
use crate::paths::{self, Target};
use crate::resource::{FileKind, Resource};
use crate::response::{self, DELETE_RETRY_AFTER, DavError, DavResult, Resp};
use crate::{Inner, sidecars};

/// Nobody can say that something was deleted: a 503 that Mokuro Reader shows at once.
pub(super) fn not_now(why: String) -> DavError {
    DavError {
        retry_after: Some(DELETE_RETRY_AFTER),
        ..DavError::from_io(&unavailable(why))
    }
}

/// The answer to a DELETE of `path`, where nothing is. Blocking.
pub(super) fn missing(inner: &Inner, req: &Req, path: &str) -> DavResult<Resp> {
    let not_found = DavError::new(StatusCode::NOT_FOUND, path);
    let Target::Library(rel) = paths::classify(&paths::normalize(path)) else {
        return Err(not_found);
    };
    let Some(phys) = inner.roots.library_member(&inner.roots.library, &rel) else {
        return Err(not_found);
    };
    use io::ErrorKind::{InvalidFilename, InvalidInput, NotADirectory, NotFound};
    let nothing = match fs::metadata(&phys).map_err(|e| e.kind()) {
        Ok(_) if inner.roots.lookup(path, req.caller()).is_some() => {
            return Err(not_now(format!("{rel}: it was not found a moment ago")));
        }
        // One that Bunko shows nobody.
        Ok(_) => false,
        Err(NotFound | NotADirectory | InvalidFilename | InvalidInput) => true,
        // A folder that may not be entered.
        Err(why) => return Err(not_now(format!("{rel}: {why}"))),
    };
    let rel = inner.roots.library_rel(&phys).unwrap_or(rel);
    if hidden_in(inner, req, &rel)? > 0 {
        return Err(not_now(format!("{rel}: the library does not list it now")));
    }
    if nothing && archive_went(&phys) {
        return Ok(response::empty(StatusCode::NO_CONTENT));
    }
    Err(not_found)
}

/// How many volumes at or below `rel` Bunko has a record of and the library does not list.
/// If there are any, or nobody can say, the storage is looked at again soon: they can be
/// back for the next try.
fn hidden_in(inner: &Inner, req: &Req, rel: &str) -> DavResult<usize> {
    let hidden = req.ctx.hooks.hidden_volumes(rel);
    if hidden.as_ref().is_none_or(|volumes| !volumes.is_empty()) {
        bunko_store::look_again(&inner.roots.library);
    }
    hidden
        .map(|volumes| volumes.len())
        .ok_or_else(|| not_now(format!("{rel}: nobody can say what is in it")))
}

/// Is `phys` named as the text, the cover or a layer of an archive that its folder does not
/// list any more? Mokuro Reader deletes the archive first and asks for these then.
fn archive_went(phys: &Path) -> bool {
    let name = paths::file_name(phys);
    let stem = [Suffix::MokuroGz, Suffix::Mokuro, Suffix::Webp]
        .into_iter()
        .find_map(|suffix| sidecar_names::strip_suffix_folded(&name, suffix.as_str()))
        .map(sidecar_names::fold);
    let (Some(stem), Some(Ok(files))) = (stem, phys.parent().map(files_in)) else {
        return false;
    };
    let volumes = sidecar_names::volume_stems(files.iter().map(String::as_str));
    let is_its = |volume: &String| {
        let rest = stem.strip_prefix(volume.as_str());
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    !volumes.iter().any(is_its)
}

/// Is `path` a series folder with volumes that the library does not list now, or can nobody
/// say? For one that is missing. Blocking.
pub(super) fn series_is_hidden(req: &Req, path: &str) -> bool {
    let rel = match paths::classify(&paths::normalize(path)) {
        Target::Library(rel) if !rel.contains('/') => rel,
        _ => return false,
    };
    let in_it = format!("{rel}/");
    let hidden = req.ctx.hooks.hidden_volumes(&rel);
    hidden.is_none_or(|volumes| volumes.iter().any(|v| v.starts_with(&in_it)))
}

/// Delete one file or folder with every side effect (0.5.2 `MokuroFileResource.delete` /
/// `MokuroFolderResource.delete`). The caller holds its write lock ([`super::write`]) and
/// fires the `effects`, after an error too. Blocking.
pub(super) fn delete_resource(
    inner: &Inner,
    req: &Req,
    res: &Resource,
    effects: &mut Effects,
) -> DavResult<()> {
    match res {
        Resource::Virtual { .. } => Ok(()),
        Resource::File {
            path,
            phys,
            kind: FileKind::Personal,
            ..
        } => delete_personal(inner, req, path, phys, effects),
        Resource::File { path, phys, .. } => delete_file(inner, req, path, phys, effects),
        Resource::Folder { path, phys, .. } => delete_folder(inner, req, path, phys, effects),
    }
}

/// Delete one file; a library archive with all that is its. As [`delete_resource`].
pub(super) fn delete_file(
    inner: &Inner,
    req: &Req,
    vpath: &str,
    phys: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    let rel = inner.roots.library_rel(phys);
    primary_leaving(inner, req, phys);
    effects.touch(vpath, Some(phys));
    // Only a library archive is a volume with sidecars and records.
    match rel.as_deref().filter(|_| is_cbz(phys)) {
        Some(volume) => {
            let dir = phys.parent().unwrap_or(phys);
            for found in volumes_in(dir, files_in(dir)?, vec![paths::file_name(phys)]) {
                remove_volume(inner, &found, effects)?;
            }
            forget_volume(inner, req, volume);
        }
        None => {
            said_yes(phys, fs::remove_file(phys))?;
            forget_ocr_records(req, rel.as_deref(), true);
        }
    }
    audit(req, "delete", file_audit_target(inner, vpath, phys), None);
    Ok(())
}

/// Delete the caller's own correction (D27): nothing else changes.
fn delete_personal(
    inner: &Inner,
    req: &Req,
    vpath: &str,
    phys: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    effects.touch_personal(inner, vpath, phys);
    said_yes(phys, fs::remove_file(phys))?;
    audit(req, "delete", personal_audit_target(vpath), None);
    Ok(())
}

/// What the removal of `p` answered. "Not found" is no yes: the disk can be away. Nor is a
/// yes of a connected storage that still has another one of that name.
fn said_yes(p: &Path, answer: io::Result<()>) -> io::Result<()> {
    answer.map_err(away(p))?;
    if mount::is_remote(p) && fs::exists(p) {
        let more = format!("{}: the storage has another one of this name", p.display());
        return Err(conflict(more));
    }
    Ok(())
}

fn away(p: &Path) -> impl Fn(io::Error) -> io::Error + '_ {
    |e| match e.kind() {
        io::ErrorKind::NotFound => unavailable(format!("{}: {e}", p.display())),
        _ => e,
    }
}

/// Every entry of the folder `dir`, or an error.
fn list(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    fs::read_dir(dir)
        .and_then(|entries| entries.collect())
        .map_err(away(dir))
}

/// The names of the files in `dir`.
fn files_in(dir: &Path) -> io::Result<Vec<String>> {
    let mut entries = list(dir)?;
    entries.retain(|e| !e.file_type().is_ok_and(|t| t.is_dir()));
    Ok(entries.iter().filter_map(name_of).collect())
}

/// `None`: no Unicode, so no request can ask for it.
fn name_of(e: &fs::DirEntry) -> Option<String> {
    e.file_name().into_string().ok()
}

/// An archive and what is its ([`sidecars::siblings`]).
type Volume = (PathBuf, Vec<PathBuf>);

/// The `archives` of the folder `dir`, which lists `files`.
fn volumes_in(dir: &Path, files: Vec<String>, archives: Vec<String>) -> Vec<Volume> {
    let siblings = sidecars::siblings_among(dir, files, &archives);
    let archives = archives.iter().map(|name| dir.join(name));
    archives.zip(siblings).collect()
}

/// Every volume below `dir`, following no link; an error when a folder cannot be read.
fn volumes_below(dir: &Path) -> io::Result<Vec<Volume>> {
    let mut volumes = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    // A COPY can replace a link to a folder: only the link goes.
    folders.retain(|dir| !fs::symlink_metadata(dir).is_ok_and(|m| m.is_symlink()));
    while let Some(folder) = folders.pop() {
        let mut files = Vec::new();
        for e in list(&folder)? {
            match e.file_type()?.is_dir() {
                true => folders.push(e.path()),
                false => files.extend(name_of(&e)),
            }
        }
        let archives = files.iter().filter(|f| is_cbz(Path::new(f)));
        let archives = archives.cloned().collect();
        volumes.extend(volumes_in(&folder, files, archives));
    }
    volumes.sort();
    Ok(volumes)
}

/// Remove an archive and what is its, until one of them stays: what OCR can make again
/// first, and last the corrections, which nobody can.
fn remove_volume(
    inner: &Inner,
    (archive, siblings): &Volume,
    effects: &mut Effects,
) -> io::Result<()> {
    let volume = sidecar_names::volume_stems([paths::file_name(archive).as_str()]);
    let is_correction = |p: &&PathBuf| {
        let class = sidecar_names::layer_class_of_name(&paths::file_name(p), &volume);
        matches!(class, Some(LayerClass::Personal | LayerClass::Curated))
    };
    let (corrections, others): (Vec<_>, Vec<_>) = siblings.iter().partition(is_correction);
    let remove = |p: &Path| said_yes(p, fs::remove_file(p));
    others.iter().try_for_each(|p| remove(p))?;
    remove(archive)?;
    // Whatever comes next, OCR lets go of it.
    effects.note_removed(inner, archive);
    corrections.iter().try_for_each(|p| remove(p))
}

/// The volume `rel` is gone: its records, and every account's corrections of it (the
/// owner's physical one went with the sidecars).
fn forget_volume(inner: &Inner, req: &Req, rel: &str) {
    req.ctx.hooks.forget_volume_upload(rel);
    req.ctx.hooks.forget_volume_uuid(rel);
    inner.overlays().forget_volume(rel);
    forget_ocr_records(req, Some(rel), true);
}

/// Delete a folder: a series, or one in it. As [`delete_resource`].
fn delete_folder(
    inner: &Inner,
    req: &Req,
    vpath: &str,
    phys: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    // A frozen case-variant group is never deleted (checked again under the lock: one made
    // since the request was let through).
    if crate::path_case::frozen_inside(phys).is_some() {
        return Err(frozen_inside());
    }
    let target = folder_audit_target(inner, vpath, Some(phys));
    let rel = inner.roots.library_rel(phys).filter(|r| !r.is_empty());
    // A connected storage takes a folder in one step.
    let whole = mount::is_remote(phys);
    // Before the records are asked: a disk that goes in between hides its volumes then.
    let volumes = volumes_below(phys)?;
    let hidden = rel
        .as_deref()
        .map_or(Ok(0), |rel| hidden_in(inner, req, rel))?;
    if hidden > 0 {
        let s = if hidden == 1 { "" } else { "s" };
        let why = format!("The storage does not show {hidden} volume{s} of this series.");
        return Err(one_by_one(&why));
    }
    effects.touch(vpath, Some(phys));
    let mut gone = Vec::new();
    let removed = match whole {
        // The storage has to list each of them still, whatever the index shows by then.
        true => {
            let archives: Vec<PathBuf> = volumes.into_iter().map(|(p, _)| p).collect();
            said_yes(phys, fs::remove_dir_with(phys, &archives))
        }
        false => {
            let mut first = Ok(());
            for volume in volumes {
                match remove_volume(inner, &volume, effects) {
                    Ok(()) => gone.push(volume.0),
                    Err(e) => first = first.and(Err(e)),
                }
            }
            first.and_then(|()| remove_rest(phys))
        }
    };
    match removed {
        Ok(()) => {}
        Err(e) if whole && e.kind() == io::ErrorKind::Unsupported => {
            return Err(one_by_one("The storage cannot delete this folder whole."));
        }
        Err(e) => {
            // The series keeps its owner.
            for rel in gone.iter().filter_map(|p| inner.roots.library_rel(p)) {
                forget_volume(inner, req, &rel);
            }
            if !gone.is_empty() {
                let details = json!({ "complete": false, "volumes": gone.len() });
                audit(req, "delete", target, Some(details));
            }
            return Err(e.into());
        }
    }
    if let Some(rel) = rel {
        req.ctx.hooks.forget_volume_uploads_under_prefix(&rel);
        req.ctx.hooks.forget_ocr_sidecars_under_prefix(&rel);
        req.ctx.hooks.forget_volume_uuids_under_prefix(&rel);
        req.ctx.hooks.series_folder_removed(&rel);
        inner.overlays().forget_prefix(&rel);
    }
    effects.note_removed(inner, phys);
    audit(req, "delete", target, None);
    Ok(())
}

/// 403: Mokuro Reader deletes the volumes one by one then.
fn one_by_one(why: &str) -> DavError {
    let text = format!("{why} Nothing was deleted: delete its volumes one by one.");
    DavError::new(StatusCode::FORBIDDEN, text)
}

/// Remove what is left of the folder `dir` when its volumes are gone. An empty folder that
/// stays is where a disk is mounted: that counts as gone.
fn remove_rest(dir: &Path) -> io::Result<()> {
    let removed = fs::remove_dir_all(dir).or_else(|e| match e.kind() {
        // Another program put something into it meanwhile (`.DS_Store`).
        io::ErrorKind::DirectoryNotEmpty => fs::remove_dir_all(dir),
        _ => Err(e),
    });
    if removed.is_err() && list(dir).is_ok_and(|left| left.is_empty()) {
        return Ok(());
    }
    removed.map_err(away(dir))
}
