//! Removing a file, a volume or a series.
//!
//! Bunko says "deleted" only when the storage said yes to every file, and nothing of the volume
//! is listed any more. What it said yes to and a network share lists until nobody has it open
//! is gone too ([`fs::is_going`]). A link goes itself, never what it leads to. A volume goes as
//! its text, cover and OCR layers, then the archive, then the corrections beside it, but nothing
//! goes while one of them cannot, or one of another volume of a series that goes
//! ([`fs::removable`]). What Bunko knows of it (its uploader, its id, its OCR records,
//! everybody's corrections) is forgotten with the archive. When it breaks off, the next try
//! takes the rest, by what its folder lists ([`left_of`]).
//!
//! What somebody removed outside Bunko counts as deleted too, while the library shows that
//! its place is there ([`crate::hooks::DavHooks::is_gone`]). What is left of it goes, but
//! nothing that is recorded of it is forgotten here: that is for the feed of a connected
//! storage. Such a storage is asked itself first, as the library lists what Bunko saw there
//! last. A volume that Bunko has a record of, and that can as well be on a disk that is away,
//! was not deleted: whoever deletes it gets an error, never "it is not there", and nothing of
//! it goes.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use bunko_core::sidecar_names::{self, Folder, LayerClass, Suffix};
use bunko_store::{conflict, fs, mount, unavailable};
use http::StatusCode;
use serde_json::json;

use super::write::{frozen_inside, hold, leaving_files, read_numbered};
use super::{
    Effects, Req, audit, check_dav_locks, file_audit_target, folder_audit_target,
    forget_ocr_records, is_cbz, ownership_holds, personal_audit_target, primary_leaving,
};
use crate::Inner;
use crate::paths::{self, Target};
use crate::resource::{FileKind, Resource, Stat};
use crate::response::{self, DELETE_RETRY_AFTER, DavError, DavResult, Resp};
use crate::sidecars::{self, Versions};

/// Nobody can say that something was deleted: a 503 that Mokuro Reader shows at once.
pub(super) fn not_now(why: String) -> DavError {
    DavError {
        retry_after: Some(DELETE_RETRY_AFTER),
        ..DavError::from_io(&unavailable(why))
    }
}

/// The answer to a DELETE of `path`, where nothing is. It is gone only when nothing of it is
/// listed: what is left of a volume goes first. Blocking.
pub(super) fn missing(inner: &Inner, req: &Req, path: &str) -> DavResult<Resp> {
    let found = gone(inner, req, path)?;
    if !found.left.is_empty() {
        finish(inner, req, path, found)?;
    }
    Ok(response::empty(StatusCode::NO_CONTENT))
}

/// What is gone. Of an archive: what its folder still lists of it.
struct Gone {
    rel: String,
    archive: PathBuf,
    left: Vec<PathBuf>,
}

/// Is `path`, where nothing is, gone? An error when it is not, or nobody can say. Blocking.
fn gone(inner: &Inner, req: &Req, path: &str) -> DavResult<Gone> {
    let not_found = DavError::new(StatusCode::NOT_FOUND, path);
    let Target::Library(rel) = paths::classify(&paths::normalize(path)) else {
        return Err(not_found);
    };
    let library = &inner.roots.library;
    let Some(phys) = inner.roots.library_member(library, &rel) else {
        return Err(not_found);
    };
    let nothing = || nothing_at(inner, req, &rel);
    let was_nothing = nothing()?;
    let its = inner.roots.library_rel(&phys);
    let its = its.as_ref().unwrap_or(&rel);
    let hidden = hidden_in(inner, req, its)?;
    let mut names = vec![phys.clone()];
    let (mut archive, mut left) = (phys.clone(), Vec::new());
    if was_nothing && is_cbz(&phys) {
        read_numbered(inner, req, &as_listed(inner, &rel))?;
        (archive, left) = left_now(inner, req, &rel, &HashSet::new())?;
        // Its name as Bunko knows it.
        names.extend(hidden.iter().map(|volume| library.join(volume)));
    }
    let hidden = !hidden.is_empty();
    let by_a_delete = || !left.is_empty() && req.ctx.hooks.left_by_a_delete(its, &left);
    // Asked again after that: its disk can have come back in between.
    let gone = was_nothing
        && ((hidden || is_of_a_volume(&phys)) && req.ctx.hooks.is_gone(its)
            || !hidden && (archive_went(&phys) || by_a_delete()))
        && nothing()?;
    if gone {
        not_in_the_storage(its, &names)?;
        // The same goes for what is left of it: the last look shows neither.
        if left.is_empty() && is_cbz(&phys) {
            (archive, left) = left_now(inner, req, &rel, &HashSet::new())?;
        }
        return Ok(Gone { rel, archive, left });
    }
    if hidden {
        return Err(not_now(format!("{its}: the library does not list it now")));
    }
    // It can have come back before its volumes were looked for.
    if was_nothing {
        nothing()?;
    }
    Err(not_found)
}

/// Is nothing at `rel`, by any spelling of its name that is listed by now? An error when
/// something is there that a request reaches.
fn nothing_at(inner: &Inner, req: &Req, rel: &str) -> DavResult<bool> {
    use io::ErrorKind::{InvalidFilename, InvalidInput, NotADirectory, NotFound};
    let library = &inner.roots.library;
    let listed = crate::path_case::resolve_existing(library, rel, true);
    let Some(phys) = inner.roots.library_member(library, &listed) else {
        return Ok(false);
    };
    let path = format!("/{}/{listed}", paths::READER_ROOT);
    match fs::metadata(phys).map_err(|e| e.kind()) {
        Ok(_) if inner.roots.lookup(&path, req.caller()).is_some() => {
            Err(not_now(format!("{rel}: it was not found a moment ago")))
        }
        // One that Bunko shows nobody.
        Ok(_) => Ok(false),
        Err(NotFound | NotADirectory | InvalidFilename | InvalidInput) => {
            match paths::entry_under(library, &listed).is_some_and(|p| is_link(&p)) {
                true => Err(not_now(format!("{rel}: a link that leads to nothing"))),
                false => Ok(true),
            }
        }
        // A folder that may not be entered.
        Err(why) => Err(not_now(format!("{rel}: {why}"))),
    }
}

/// `rel`, by its folders as they are listed, below the library folder.
fn as_listed(inner: &Inner, rel: &str) -> PathBuf {
    let library = &inner.roots.library;
    let listed = crate::path_case::resolve_existing(library, rel, true);
    library.join(listed.trim_start_matches('/'))
}

/// The archive `rel`, which is not there, by its folder as that is listed, and what that one
/// lists of it but for what `went`: one look for both, below the library folder. An error when
/// the archive is listed. Blocking.
fn left_now(
    inner: &Inner,
    req: &Req,
    rel: &str,
    went: &HashSet<PathBuf>,
) -> DavResult<(PathBuf, Vec<PathBuf>)> {
    let archive = as_listed(inner, rel);
    match left_of(inner, req, &archive, went)? {
        Some(left) => Ok((archive, left)),
        None => Err(not_now(format!("{rel}: it was not found a moment ago"))),
    }
}

/// Remove what is left of the archive `path`, as its DELETE would: under the same locks, and
/// those of the files that go, and only for who may delete the volume. Under them it is looked
/// at again, and what is found then, no more, is what the caller must be allowed to remove. One
/// that came since is for the next try.
fn finish(inner: &Inner, req: &Req, path: &str, found: Gone) -> DavResult<()> {
    let key = paths::normalize(path);
    check_dav_locks(inner, req, &key, true)?;
    if let Some(parent) = paths::uri_parent(path) {
        check_dav_locks(inner, req, &paths::normalize(&parent), false)?;
    }
    let target = file_audit_target(inner, path, &found.archive);
    let held: Vec<&Path> = [&found.archive]
        .into_iter()
        .chain(&found.left)
        .map(PathBuf::as_path)
        .collect();
    let goes = leaving_files(&found.archive, found.left.clone());
    let _guard = hold(inner, req, &held, goes, target, "delete", None)?;
    let Gone { rel, left, .. } = gone(inner, req, path)?;
    if left.iter().any(|p| !held.contains(&p.as_path())) {
        return Err(more_came(&rel));
    }
    ownership_holds(req)?;
    let mut effects = Effects::default();
    let removed = remove_left(inner, req, &rel, &left, &mut effects);
    if removed.is_ok() {
        inner.locks.remove_tree(&key);
        inner.dead.remove_tree(&key);
    }
    effects.fire(inner, req);
    removed
}

/// A COPY brings an archive to `phys`, where nothing is. When a delete broke off there, what
/// it left goes first. The caller holds the write lock and fires the `effects`. Blocking.
pub(super) fn finish_for_copy(
    inner: &Inner,
    req: &Req,
    phys: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    let Some(rel) = inner.roots.library_rel(phys).filter(|_| is_cbz(phys)) else {
        return Ok(());
    };
    let (_, left) = left_now(inner, req, &rel, &effects.went)?;
    match !left.is_empty() && req.ctx.hooks.left_by_a_delete(&rel, &left) {
        true => remove_left(inner, req, &rel, &left, effects),
        false => Ok(()),
    }
}

/// Remove `left`, what is left of the archive `rel`, the corrections last. That one can come
/// back at any time: nothing more of it goes then.
fn remove_left(
    inner: &Inner,
    req: &Req,
    rel: &str,
    left: &[PathBuf],
    effects: &mut Effects,
) -> DavResult<()> {
    let (corrections, others) = corrections_of(Path::new(rel), left);
    for p in others.into_iter().chain(corrections) {
        if !nothing_at(inner, req, rel)? {
            return Err(not_now(format!("{rel}: it is there")));
        }
        let target = file_audit_target(inner, "", p);
        effects.touch(&target.1, Some(p));
        remove_file(p, effects)?;
        audit(req, "delete", target, None);
    }
    match left_now(inner, req, rel, &effects.went)?.1.is_empty() {
        true => Ok(()),
        false => Err(more_came(rel)),
    }
}

fn more_came(rel: &str) -> DavError {
    not_now(format!("{rel}: more of it came just now"))
}

/// A connected storage is asked itself whether it has one of `paths`, as what the library
/// lists there is of an earlier look. An error when it does, or does not say. Blocking.
fn not_in_the_storage(rel: &str, paths: &[PathBuf]) -> DavResult<()> {
    match fs::has_any(paths) {
        Ok(false) => Ok(()),
        Ok(true) => Err(not_now(format!("{rel}: the storage has it again"))),
        Err(e) => Err(not_now(format!("{rel}: {e}"))),
    }
}

/// The volumes at or below `rel` that Bunko has a record of and the library does not list.
/// If there are any, or nobody can say, the storage is looked at again soon: they can be
/// back for the next try.
pub(super) fn hidden_in(inner: &Inner, req: &Req, rel: &str) -> DavResult<Vec<String>> {
    let hidden = req.ctx.hooks.hidden_volumes(rel);
    if hidden.as_ref().is_none_or(|volumes| !volumes.is_empty()) {
        bunko_store::look_again(&inner.roots.library);
    }
    hidden.ok_or_else(|| not_now(format!("{rel}: nobody can say what is in it")))
}

/// The name of a text, a cover or a layer without its suffix, folded.
fn stem_of_its(phys: &Path) -> Option<String> {
    let name = paths::file_name(phys);
    [Suffix::MokuroGz, Suffix::Mokuro, Suffix::Webp]
        .into_iter()
        .find_map(|suffix| sidecar_names::strip_suffix_folded(&name, suffix.as_str()))
        .map(sidecar_names::fold)
}

/// Is `phys` named as an archive, or as the text, the cover or a layer of one?
fn is_of_a_volume(phys: &Path) -> bool {
    is_cbz(phys) || stem_of_its(phys).is_some()
}

/// Is `phys` named as the text, the cover or a layer of an archive that its folder does not
/// list any more? Mokuro Reader can delete the archive first and ask for these then, also when
/// that was the last one in the folder.
fn archive_went(phys: &Path) -> bool {
    let files = phys.parent().map(files_in);
    let (Some(stem), Some(Ok(files))) = (stem_of_its(phys), files) else {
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
    // In whatever spelling, but not a volume of that name beside the series.
    let hidden = req.ctx.hooks.hidden_volumes(&rel);
    hidden.is_none_or(|volumes| volumes.iter().any(|v| v.contains('/')))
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
            let mut gone = Vec::new();
            let found = volume_at(inner, req, phys)?;
            all_removable(std::slice::from_ref(&found), None, effects)?;
            let removed = remove_volume(inner, req, &found, effects, &mut gone).and_then(|()| {
                last_look(inner, req, phys, effects)
                    .inspect_err(|_| audit_left(inner, req, phys, effects, Versions::new()))
            });
            if !gone.is_empty() {
                forget_volume(inner, req, volume, effects);
            }
            removed?;
        }
        None => {
            remove_alone(phys, effects)?;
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
    remove_alone(phys, effects)?;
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

/// Remove the file `p`, once in a request: it can still be listed when the storage said yes.
fn remove_file(p: &Path, effects: &mut Effects) -> io::Result<()> {
    if !(effects.went.contains(p) && fs::is_going(p)) {
        let removed = fs::remove_file(p).or_else(|e| match cfg!(windows) && is_link(p) {
            // A link to a folder goes as one there.
            true => fs::remove_dir(p),
            false => Err(e),
        });
        said_yes(p, removed)?;
        effects.went.insert(p.to_path_buf());
    }
    Ok(())
}

/// Remove the file `p`, which is not one of a volume that goes: it is looked for at once.
fn remove_alone(p: &Path, effects: &mut Effects) -> io::Result<()> {
    remove_file(p, effects)?;
    match is_gone(p) {
        true => Ok(()),
        false => Err(there_again(p)),
    }
}

fn is_link(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink())
}

/// Is nothing at `p` any more, but for what is only listed still? Not when nobody can say.
fn is_gone(p: &Path) -> bool {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        _ => fs::is_going(p),
    }
}

fn away(p: &Path) -> impl Fn(io::Error) -> io::Error + '_ {
    |e| match e.kind() {
        io::ErrorKind::NotFound => unavailable(format!("{}: {e}", p.display())),
        // An earlier request removed it.
        _ if fs::is_going(p) => unavailable(format!("{}: somebody still reads it", p.display())),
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

/// The archive `phys` with all that goes with it, as its folder lists that now.
fn volume_at(inner: &Inner, req: &Req, phys: &Path) -> io::Result<Volume> {
    let files = files_in(phys.parent().unwrap_or(phys))?;
    Ok((phys.to_path_buf(), goes_with(inner, req, phys, files)))
}

/// What is left of the archive `cbz`, which is not there, but for what `went` in this request.
/// `None`: it is listed.
fn left_of(
    inner: &Inner,
    req: &Req,
    cbz: &Path,
    went: &HashSet<PathBuf>,
) -> io::Result<Option<Vec<PathBuf>>> {
    let files = sidecars::files_without(cbz, went)?;
    Ok(files.map(|files| goes_with(inner, req, cbz, files)))
}

/// The numbered texts that the request read ([`read_numbered`]), each with its version.
fn numbered_texts(req: &Req) -> impl Iterator<Item = (PathBuf, String)> + use<> {
    let texts = req.turn.lock().numbered.clone();
    texts.unwrap_or_default().into_iter()
}

/// What goes with the archive `cbz` of the `files` that its folder lists: its siblings, or when
/// it is not one of them what is left of it ([`Folder::left_files`]), and the numbered texts
/// that the request read before it held them ([`read_numbered`]). What can be a file of another
/// volume that Bunko knows and the library does not list now stays.
fn goes_with(inner: &Inner, req: &Req, cbz: &Path, mut files: Vec<String>) -> Vec<PathBuf> {
    let (dir, name) = (cbz.parent().unwrap_or(cbz), paths::file_name(cbz));
    let its_among = |files: &[String]| -> Vec<PathBuf> {
        if files.contains(&name) {
            let of_it = std::slice::from_ref(&name);
            return sidecars::siblings_among(dir, files.to_vec(), of_it).concat();
        }
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let left = Folder::new(&files).left_files(&name).into_iter();
        left.map(|file| dir.join(file)).collect()
    };
    let mut its = its_among(&files);
    let as_read = |text: &Path, version: &str| {
        let now = fs::metadata(text).map(|m| Stat::from_meta(&m).file_etag());
        files.iter().any(|file| dir.join(file) == text) && now.is_ok_and(|now| now == version)
    };
    let numbered = numbered_texts(req).filter(|(text, version)| as_read(text, version));
    let mut numbered: Vec<PathBuf> = numbered.map(|(text, _)| text).collect();
    let away = archives_out_of_sight(inner, req, cbz, its.iter().chain(&numbered));
    if !away.is_empty() {
        files.extend(away);
        // A text of its own name is its own, if Bunko knows it, too.
        let rel = inner.roots.library_rel(cbz);
        if rel.is_some_and(|rel| req.ctx.hooks.is_volume_out_of_sight(&rel)) {
            files.push(name.clone());
        }
        let still = its_among(&files);
        its.retain(|file| still.contains(file));
    }
    let volumes = files.iter().filter_map(|file| {
        let mut suffixes = sidecar_names::ARCHIVE_EXTENSIONS.iter();
        let stem = suffixes.find_map(|suffix| sidecar_names::strip_suffix_folded(file, suffix));
        stem.map(sidecar_names::fold)
    });
    let volumes: HashSet<String> = volumes.collect();
    numbered.retain(|text| !stem_of_its(text).is_some_and(|stem| volumes.contains(&stem)));
    its.extend(numbered);
    its
}

/// The archives beside `cbz` that one of its `files` would belong to
/// ([`sidecars::other_archives`]), and that Bunko knows and the library does not list now, or
/// nobody can say.
pub(super) fn archives_out_of_sight<'a>(
    inner: &Inner,
    req: &Req,
    cbz: &Path,
    files: impl Iterator<Item = &'a PathBuf>,
) -> Vec<String> {
    let name = paths::file_name(cbz);
    let others = files.flat_map(|file| sidecars::other_archives(&name, &paths::file_name(file)));
    let (names, rels): (Vec<String>, Vec<String>) = others
        .filter_map(|other| {
            let rel = inner.roots.library_rel(&cbz.with_file_name(&other))?;
            Some((other, rel))
        })
        .unzip();
    if rels.is_empty() {
        return Vec::new();
    }
    let away = req.ctx.hooks.are_volumes_out_of_sight(&rels);
    let of_each = names.into_iter().zip(away);
    of_each
        .filter_map(|(name, away)| away.then_some(name))
        .collect()
}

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
    folders.retain(|dir| !is_link(dir));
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

/// Which of `files` are corrections of `archive`, that nobody can make again, and which are
/// not.
fn corrections_of<'a>(
    archive: &Path,
    files: &'a [PathBuf],
) -> (Vec<&'a PathBuf>, Vec<&'a PathBuf>) {
    let volume = sidecar_names::volume_stems([paths::file_name(archive).as_str()]);
    files.iter().partition(|p| {
        let class = sidecar_names::layer_class_of_name(&paths::file_name(p), &volume);
        matches!(class, Some(LayerClass::Personal | LayerClass::Curated))
    })
}

fn there_again(p: &Path) -> io::Error {
    unavailable(format!("{}: it is there", p.display()))
}

/// The last look at the volume of `archive`, which is gone: what came to it meanwhile goes too,
/// and after a yes nothing of it is listed.
fn last_look(inner: &Inner, req: &Req, archive: &Path, effects: &mut Effects) -> io::Result<()> {
    let look = |effects: &Effects| {
        left_of(inner, req, archive, &effects.went)?.ok_or_else(|| there_again(archive))
    };
    let late = look(effects)?;
    late.iter().try_for_each(|p| remove_file(p, effects))?;
    match late.is_empty() || look(effects)?.is_empty() {
        true => Ok(()),
        false => Err(there_again(&late[0])),
    }
}

/// Before anything goes: an error when one file of these `volumes` cannot, or their `folder`, as
/// another program on Windows has it open. What went in this request is only listed still.
fn all_removable(volumes: &[Volume], folder: Option<&Path>, effects: &Effects) -> io::Result<()> {
    let files = volumes
        .iter()
        .flat_map(|(archive, its)| its.iter().chain([archive]));
    let files = files.filter(|p| !effects.went.contains(*p));
    let mut paths = files.map(PathBuf::as_path).chain(folder);
    paths.try_for_each(|p| fs::removable(p).map_err(away(p)))
}

/// Remove an archive and what is its, until one of them stays: what OCR can make again
/// first, and last the corrections, as long as the archive is not there again. That one is
/// `gone` when the storage said yes to it.
fn remove_volume(
    inner: &Inner,
    req: &Req,
    (archive, siblings): &Volume,
    effects: &mut Effects,
    gone: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let (corrections, others) = corrections_of(archive, siblings);
    others
        .into_iter()
        .try_for_each(|p| remove_file(p, effects))?;
    let before = sidecars::left_versions(&corrections);
    remove_file(archive, effects)?;
    gone.push(archive.clone());
    // Whatever comes next, OCR lets go of it.
    effects.note_removed(inner, archive);
    let mut corrections = corrections.into_iter();
    let removed = corrections.try_for_each(|p| match is_gone(archive) {
        true => remove_file(p, effects),
        false => Err(there_again(archive)),
    });
    removed.inspect_err(|_| audit_left(inner, req, archive, effects, before))
}

/// A delete broke off when `archive` was gone. The audit log has what it left, by which the
/// next one is known as its rest ([`crate::hooks::DavHooks::left_by_a_delete`]). When the
/// archive is there again, that is what did not go of the corrections that were beside it
/// `before`, as they were then: one that somebody sent or changed since is not its rest.
fn audit_left(inner: &Inner, req: &Req, archive: &Path, effects: &Effects, before: Versions) {
    let left = match left_of(inner, req, archive, &effects.went) {
        Ok(Some(left)) => sidecars::left_versions(&left),
        _ => {
            let went = |name: &String| effects.went.contains(&archive.with_file_name(name));
            before.into_iter().filter(|(name, _)| !went(name)).collect()
        }
    };
    let details = json!({ "complete": false, "left": left });
    let target = file_audit_target(inner, "", archive);
    audit(req, "delete", target, Some(details));
}

/// The volume `rel` is gone: its records, and every account's corrections of it (the
/// owner's physical one went with the sidecars).
fn forget_volume(inner: &Inner, req: &Req, rel: &str, effects: &mut Effects) {
    req.ctx.hooks.forget_volume_upload(rel);
    req.ctx.hooks.forget_volume_uuid(rel);
    inner.overlays().forget_volume(rel);
    forget_ocr_records(req, Some(rel), true);
    effects.deleted.push(rel.to_string());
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
    let gone_before = gone_before(inner, req, rel.as_deref())?;
    // Once more: they can have come back in between.
    if !gone_before.is_empty() && volumes_below(phys)? != volumes {
        return Err(not_now(format!("{vpath}: its volumes changed just now")));
    }
    effects.touch(vpath, Some(phys));
    let mut gone = Vec::new();
    let removed = match whole {
        // The storage has to list each of them still, whatever the index shows by then.
        true => {
            let archives: Vec<PathBuf> = volumes.into_iter().map(|(p, _)| p).collect();
            let answer = said_yes(phys, fs::remove_dir_with(phys, &archives));
            if answer.is_ok() {
                gone = archives;
            }
            answer
        }
        false => {
            all_removable(&volumes, Some(phys), effects)?;
            let mut first = Ok(());
            for volume in volumes {
                first = first.and(remove_volume(inner, req, &volume, effects, &mut gone));
            }
            // Nor does one go unseen with the rest that came back since.
            if first.is_ok() && !gone_before.is_empty() {
                first = volumes_below(phys).and_then(|left| match left.is_empty() {
                    true => Ok(()),
                    false => Err(unavailable("a volume came back")),
                });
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
                forget_volume(inner, req, &rel, effects);
            }
            if !gone.is_empty() {
                let details = json!({ "complete": false, "volumes": gone.len() });
                audit(req, "delete", target, Some(details));
            }
            return Err(e.into());
        }
    }
    if !gone_before.is_empty() {
        // The series keeps its owner, too.
        for rel in gone.iter().filter_map(|p| inner.roots.library_rel(p)) {
            forget_volume(inner, req, &rel, effects);
        }
    } else if let Some(rel) = rel {
        req.ctx.hooks.forget_volume_uploads_under_prefix(&rel);
        req.ctx.hooks.forget_ocr_sidecars_under_prefix(&rel);
        req.ctx.hooks.forget_volume_uuids_under_prefix(&rel);
        req.ctx.hooks.series_folder_removed(&rel);
        inner.overlays().forget_prefix(&rel);
        effects.deleted.push(rel);
    }
    effects.note_removed(inner, phys);
    audit(req, "delete", target, None);
    Ok(())
}

/// The volumes of the folder `rel` that somebody removed outside Bunko: its other volumes go,
/// and they keep their records. An error when one can as well be on a disk that is away: the
/// folder does not go then, nor make way for another one. Blocking.
pub(super) fn gone_before(inner: &Inner, req: &Req, rel: Option<&str>) -> DavResult<Vec<String>> {
    let Some(rel) = rel else {
        return Ok(Vec::new());
    };
    let hidden = hidden_in(inner, req, rel)?;
    if hidden.is_empty() || req.ctx.hooks.is_gone(rel) {
        let volumes = hidden.iter().map(|volume| inner.roots.library.join(volume));
        not_in_the_storage(rel, &volumes.collect::<Vec<_>>())?;
        return Ok(hidden);
    }
    let hidden = hidden.len();
    let s = if hidden == 1 { "" } else { "s" };
    let why = format!("The storage does not show {hidden} volume{s} of this series.");
    Err(one_by_one(&why))
}

/// 403: Mokuro Reader deletes the volumes one by one then.
fn one_by_one(why: &str) -> DavError {
    let text = format!("{why} Nothing was deleted: delete its volumes one by one.");
    DavError::new(StatusCode::FORBIDDEN, text)
}

/// Remove what is left of the folder `dir` when its volumes are gone. The empty folder that a
/// disk is mounted on stays: that counts as gone.
fn remove_rest(dir: &Path) -> io::Result<()> {
    use io::ErrorKind::{DirectoryNotEmpty, ResourceBusy};
    let removed = fs::remove_dir_all(dir).or_else(|e| match e.kind() {
        // Another program put something into it meanwhile (`.DS_Store`).
        DirectoryNotEmpty => fs::remove_dir_all(dir),
        _ => Err(e),
    });
    let Err(e) = removed else {
        // One of several disks can have said it.
        return match is_gone(dir) {
            true => Ok(()),
            false => Err(there_again(dir)),
        };
    };
    let stays = fs::is_mounted(dir).unwrap_or(e.kind() == ResourceBusy);
    match e.kind() {
        _ if stays && list(dir).is_ok_and(|left| left.is_empty()) => Ok(()),
        // A network share keeps a file in it until nobody reads that any more.
        DirectoryNotEmpty | ResourceBusy => Err(unavailable(format!("{}: {e}", dir.display()))),
        _ => Err(away(dir)(e)),
    }
}
