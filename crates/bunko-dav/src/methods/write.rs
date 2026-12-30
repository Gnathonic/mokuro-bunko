//! DELETE, MKCOL, COPY and MOVE (spec §8.3.5–8.3.7), with the destructive 0.5.2 quirks
//! 14.1–14.3 fixed: cross-class moves/copies are refused (403), a file never replaces a
//! collection or vice versa (409), and the virtual roots are never moved, copied or
//! deleted (403).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bunko_store::fs;
use http::StatusCode;
use serde_json::json;
use tokio::time::Instant;

use super::remove::{
    archives_out_of_sight, delete_file, delete_resource, finish_for_copy, gone_before, hidden_in,
    missing, not_now, series_is_hidden,
};
use super::{
    Effects, Req, audit, blocking, check_dav_locks, eval_if, file_audit_target,
    folder_audit_target, folder_changed, forget_ocr_records, is_cbz, is_virtual_root, lookup,
    lookup_entry, ownership_holds, personal_audit_target, personal_grant_holds, primary_leaving,
    write_lock_conflict,
};
use crate::hooks::left_names;
use crate::paths::{self, PathClass};
use crate::propfind::resource_key;
use crate::resource::{FileKind, Resource, Stat};
use crate::response::{self, DEFAULT_RETRY_AFTER, DELETE_RETRY_AFTER, DavError, DavResult, Resp};
use crate::write_locks::{LockKeys, WriteLockGuard};
use crate::{Inner, sidecars};
use bunko_core::names;
use bunko_core::reader_tree::{self, HistoryShape};
use bunko_core::sidecar_names::{self, LayerClass, SidecarClass, Suffix};

/// What a request keeps from one try to the next ([`answer`]).
#[derive(Default)]
pub(crate) struct Turn {
    /// The locks it waited for, until [`hold`] takes them.
    guard: Option<WriteLockGuard>,
    /// What it would have removed when it came ([`leaving`]).
    seen: Option<HashSet<(PathBuf, String)>>,
    /// The locks its last try did not get.
    refused: Option<Refused>,
    /// The numbered texts of the archive it removes, each with its version ([`read_numbered`]).
    pub numbered: Option<Vec<(PathBuf, String)>>,
}

struct Refused {
    /// `None`: no use to wait for them.
    keys: Option<LockKeys>,
    target: (&'static str, String),
    operation: &'static str,
    destination: Option<String>,
}

/// Answer a DELETE, MKCOL, COPY or MOVE. One whose write locks another write holds has
/// changed nothing yet ([`hold`] comes before every change): it waits for them without
/// holding anything, and is then answered from the start, this time under its locks, so
/// that nothing read before the wait counts. When they do not come free in time: 423.
pub(crate) async fn answer(inner: &Arc<Inner>, req: &Req) -> DavResult<Resp> {
    let mut since = None;
    loop {
        let result = match req.method.as_str() {
            "DELETE" => delete(inner, req).await.map_err(|e| DavError {
                retry_after: match e.retry_after {
                    Some(DEFAULT_RETRY_AFTER) => Some(DELETE_RETRY_AFTER),
                    after => after,
                },
                ..e
            }),
            "MKCOL" => mkcol(inner, req).await,
            method => copy_move(inner, req, method == "MOVE").await,
        };
        let Some(refused) = req.turn.lock().refused.take() else {
            return result;
        };
        let since = *since.get_or_insert_with(Instant::now);
        let guard = match &refused.keys {
            Some(keys) => inner.write_locks.wait(keys, since).await,
            None => None,
        };
        let Some(guard) = guard else {
            return Err(write_lock_conflict(
                req,
                refused.target,
                refused.operation,
                refused.destination.as_deref(),
            ));
        };
        req.turn.lock().guard = Some(guard);
        if let Some(resp) = super::refusal(inner, req).await {
            return Ok(resp);
        }
    }
}

/// The write locks of `paths` for the whole of a request that removes or replaces what `goes`
/// ([`leaving`]): taken before its first change, and never waited for here. An error ends
/// this try, and [`answer`] waits. A request that waited removes only what was there when it
/// came: with a file uploaded or replaced since, all of it stays (423). The numbered texts of
/// an archive that goes are locked with it ([`read_numbered`]). Blocking.
pub(super) fn hold(
    inner: &Inner,
    req: &Req,
    paths: &[&Path],
    goes: HashSet<(PathBuf, String)>,
    target: (&'static str, String),
    operation: &'static str,
    destination: Option<&str>,
) -> DavResult<WriteLockGuard> {
    let mut turn = req.turn.lock();
    let texts = turn
        .numbered
        .iter()
        .flatten()
        .map(|(text, _)| text.as_path());
    let keys = LockKeys::of(&paths.iter().copied().chain(texts).collect::<Vec<_>>());
    let waited_for = turn.guard.take().filter(|g| g.is_of(&keys));
    let unseen = turn.seen.as_ref().is_some_and(|seen| !goes.is_subset(seen));
    if !unseen && let Some(guard) = waited_for.or_else(|| inner.write_locks.try_keys(&keys)) {
        return Ok(guard);
    }
    turn.seen.get_or_insert(goes);
    turn.refused = Some(Refused {
        keys: (!unseen).then_some(keys),
        target,
        operation,
        destination: destination.map(str::to_string),
    });
    Err(DavError::status(StatusCode::LOCKED))
}

/// Read the numbered texts of `phys` ([`crate::hooks::DavHooks::numbered_texts`]), when that is a
/// library archive that goes: once, before the request has any lock, as a storage elsewhere can
/// take long. An error when that does not give one now: nobody can say whether it goes, too.
/// Blocking.
pub(super) fn read_numbered(inner: &Inner, req: &Req, phys: &Path) -> DavResult<()> {
    let mut turn = req.turn.lock();
    let its_turn = turn.numbered.is_none() && turn.guard.is_none();
    if its_turn && is_cbz(phys) && inner.roots.library_rel(phys).is_some() {
        let texts = req.ctx.hooks.numbered_texts(phys);
        let texts = texts.map_err(|e| not_now(format!("{}: {e}", phys.display())))?;
        let version = |(text, meta)| (text, Stat::from_meta(&meta).file_etag());
        turn.numbered = Some(texts.into_iter().map(version).collect());
    }
    Ok(())
}

/// The files that go with `res`, each with its version, but none that Bunko writes itself
/// ([`bunko_writes`]): text and covers go with their volume, and a `deleted` one goes also
/// when Bunko has just made it again (Mokuro Reader deletes them before the volume). A
/// folder that cannot be listed is one of them. Asked before the locks: what the writer that
/// holds them brings is not the request's. Blocking.
fn leaving(res: &Resource, deleted: bool) -> HashSet<(PathBuf, String)> {
    let mut out = HashSet::new();
    let mut folders = Vec::new();
    match res {
        Resource::Virtual { .. } => {}
        Resource::File { phys, stat, .. } => {
            if !(deleted && made_by_bunko(phys)) {
                out.insert((phys.clone(), stat.file_etag()));
            }
            if is_cbz(phys) {
                let volume = sidecar_names::volume_stems([paths::file_name(phys).as_str()]);
                add_files(sidecars::siblings(phys), &volume, &mut out);
            }
        }
        Resource::Folder { phys, .. } => folders.push(phys.clone()),
    }
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            out.insert((folder, String::new()));
            continue;
        };
        let (below, files): (Vec<_>, Vec<_>) = entries
            .flatten()
            .partition(|e| e.file_type().is_ok_and(|t| t.is_dir()));
        folders.extend(below.iter().map(|e| e.path()));
        let files: Vec<PathBuf> = files.iter().map(|e| e.path()).collect();
        let names: Vec<String> = files.iter().map(|f| paths::file_name(f)).collect();
        let volumes = sidecar_names::volume_stems(names.iter().map(String::as_str));
        add_files(files, &volumes, &mut out);
    }
    out
}

/// [`leaving`] for `files`, which are left of the archive `phys`.
pub(super) fn leaving_files(phys: &Path, files: Vec<PathBuf>) -> HashSet<(PathBuf, String)> {
    let volume = sidecar_names::volume_stems([paths::file_name(phys).as_str()]);
    let mut out = HashSet::new();
    add_files(files, &volume, &mut out);
    out
}

/// [`bunko_writes`] for the file `phys`, by the volumes beside it.
fn made_by_bunko(phys: &Path) -> bool {
    let Some(Ok(entries)) = phys.parent().map(fs::read_dir) else {
        return false;
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|e| paths::file_name(&e.path()))
        .collect();
    let volumes = sidecar_names::volume_stems(names.iter().map(String::as_str));
    bunko_writes(&paths::file_name(phys), &volumes)
}

fn add_files(files: Vec<PathBuf>, volumes: &HashSet<String>, out: &mut HashSet<(PathBuf, String)>) {
    for file in files {
        if !bunko_writes(&paths::file_name(&file), volumes) {
            let version = fs::symlink_metadata(&file).map(|m| Stat::from_meta(&m).file_etag());
            out.insert((file, version.unwrap_or_default()));
        }
    }
}

/// Is `name` one that Bunko writes into a series folder itself: the text and the cover of
/// one of its `volumes` (their folded stems), or a file about the series? A correction and
/// the shared `curated` layer are people's.
fn bunko_writes(name: &str, volumes: &HashSet<String>) -> bool {
    match sidecar_names::classify(name, volumes) {
        SidecarClass::Primary { .. } => return true,
        SidecarClass::Layer { id, .. } => {
            return sidecar_names::layer_class(&id) == LayerClass::Other;
        }
        SidecarClass::Orphan => {}
    }
    let of_a_volume = |suffix: Suffix| {
        sidecar_names::strip_suffix_folded(name, suffix.as_str())
            .is_some_and(|stem| volumes.contains(&names::fold_name(stem)))
    };
    of_a_volume(Suffix::Webp)
        || of_a_volume(Suffix::NoCover)
        || paths::is_staging_name(name)
        || names::is_fixed_name(name, "series.json")
        || names::is_fixed_name(name, names::SERIES_QUEUE_FILE)
}

/// The audit target of what a request names.
fn audit_target(inner: &Inner, res: &Resource) -> (&'static str, String) {
    match res {
        Resource::File {
            path,
            kind: FileKind::Personal,
            ..
        } => personal_audit_target(path),
        Resource::File { path, phys, .. } => file_audit_target(inner, path, phys),
        _ => folder_audit_target(inner, res.path(), res.phys()),
    }
}

async fn delete(inner: &Arc<Inner>, req: &Req) -> DavResult<Resp> {
    if is_virtual_root(&req.path) {
        return Err(DavError::new(
            StatusCode::FORBIDDEN,
            "The library root cannot be deleted.",
        ));
    }
    let Some(res) = lookup_entry(inner, &req.path, req).await? else {
        let (inner, req) = (inner.clone(), req.clone());
        return blocking(move || missing(&inner, &req, &req.path)).await?;
    };
    personal_grant_holds(req, res.kind())?;
    if req.content_length() != 0 {
        return Err(DavError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "The server does not handle any body content.",
        ));
    }
    match (res.is_collection(), req.header("depth")) {
        (true, None | Some("infinity")) | (false, None | Some("0") | Some("infinity")) => {}
        _ => {
            return Err(DavError::new(
                StatusCode::BAD_REQUEST,
                "Invalid Depth header.",
            ));
        }
    }
    eval_if(inner, req, &res)?;
    let key = resource_key(&res, req.username());
    check_dav_locks(inner, req, &key, true)?;
    if let Some(parent) = paths::uri_parent(&req.path) {
        check_dav_locks(inner, req, &paths::normalize(&parent), false)?;
    }
    let (inner2, req2) = (inner.clone(), req.clone());
    blocking(move || {
        let Some(phys) = res.phys() else {
            return Err(DavError::status(StatusCode::FORBIDDEN));
        };
        let target = audit_target(&inner2, &res);
        if !res.is_collection() {
            read_numbered(&inner2, &req2, phys)?;
        }
        let goes = leaving(&res, true);
        let guard = hold(&inner2, &req2, &[phys], goes, target, "delete", None)?;
        if fs::symlink_metadata(phys).is_err() {
            drop(guard);
            return missing(&inner2, &req2, &req2.path);
        }
        // Under the locks: nobody can put anything else there any more.
        ownership_holds(&req2)?;
        let mut effects = Effects::default();
        let deleted = delete_resource(&inner2, &req2, &res, &mut effects);
        if deleted.is_ok() {
            inner2.locks.remove_tree(&key);
            inner2.dead.remove_tree(&key);
        }
        // Some of it can be gone after an error too.
        effects.fire(&inner2, &req2);
        deleted.map(|()| response::empty(StatusCode::NO_CONTENT))
    })
    .await?
}

async fn mkcol(inner: &Arc<Inner>, req: &Req) -> DavResult<Resp> {
    if req.content_length() != 0 {
        return Err(DavError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "The server does not handle any body content.",
        ));
    }
    if req.header("depth").is_some_and(|d| d != "0") {
        return Err(DavError::new(StatusCode::BAD_REQUEST, "Depth must be '0'."));
    }
    if lookup(inner, &req.path, req).await?.is_some() {
        return Err(DavError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "MKCOL can only be executed on an unmapped URL.",
        ));
    }
    let parent = match paths::uri_parent(&req.path) {
        Some(p) => lookup(inner, &p, req).await?,
        None => None,
    };
    let Some(parent) = parent.filter(Resource::is_collection) else {
        return Err(DavError::new(
            StatusCode::CONFLICT,
            "Parent must be an existing collection.",
        ));
    };
    check_dav_locks(inner, req, &resource_key(&parent, req.username()), false)?;
    let name = paths::uri_name(&req.path).to_string();
    // In the caller's own tree only the history collections can be created: `history`
    // and one level of device folders below it.
    if let paths::Target::Progress(rel) = paths::classify(&req.path)
        && reader_tree::history_shape_of_rel(&rel) != Some(HistoryShape::Collection)
    {
        return Err(DavError::new(StatusCode::FORBIDDEN, "Forbidden"));
    }
    let (inner2, req2) = (inner.clone(), req.clone());
    blocking(move || make_folder(&inner2, &req2, &parent, &name)).await??;
    Ok(response::status_page(StatusCode::CREATED, ""))
}

/// The series folder `path` that a PUT goes into is not there. When the library does not list
/// volumes that Bunko knows in it, Mokuro Reader's look was answered as a folder, so it sends
/// no MKCOL: the folder is made here, as MKCOL does. `None`: it is not there.
pub(super) async fn series_for_put(
    inner: &Arc<Inner>,
    req: &Req,
    path: &str,
) -> DavResult<Option<Resource>> {
    let (inner2, req2, asked) = (inner.clone(), req.clone(), path.to_string());
    let made = blocking(move || {
        if !series_is_hidden(&req2, &asked) {
            return Ok(false);
        }
        let root = Resource::Virtual {
            path: format!("/{}", paths::READER_ROOT),
        };
        make_folder(&inner2, &req2, &root, paths::uri_name(&asked)).map(|()| true)
    })
    .await?;
    match (made, lookup(inner, path, req).await?) {
        (Ok(false), _) => Ok(None),
        // Another upload can have made it at the same moment.
        (_, Some(folder)) => Ok(Some(folder)),
        (made, None) => made.map(|_| None),
    }
}

/// Makes the folder `name` in `parent` for the account of `req`. Blocking.
fn make_folder(inner: &Inner, req: &Req, parent: &Resource, name: &str) -> DavResult<()> {
    // A series folder (a top-level library folder) is owned by the request that
    // created it (0.8).
    let series_folder = matches!(parent, Resource::Virtual { .. });
    let Some((dir, kind)) = inner
        .roots
        .member_path(parent, name, req.caller())
        .filter(|(_, kind)| *kind != FileKind::Personal)
    else {
        return Err(DavError::new(StatusCode::FORBIDDEN, "Forbidden"));
    };
    if kind == FileKind::Library {
        // An owner rule admitted it: ask again where the folder is made (OWN-6).
        ownership_holds(req)?;
    }
    if series_folder && kind == FileKind::Library {
        create_series_folder(inner, req, &dir)?;
    } else if kind == FileKind::Library {
        // The parent was checked above, but may have gone since: a MKCOL never
        // makes it again (an unowned series folder, made by nobody's MKCOL), it
        // answers 409 as RFC 4918 has it (OWN-6, as C9 for a PUT). A concurrent
        // MKCOL of the same folder is not an error. The name is held (the folded
        // write lock a PUT of it takes too) from the check to the create.
        let target = folder_audit_target(inner, parent.path(), parent.phys());
        let _guard = hold(inner, req, &[&dir], HashSet::new(), target, "mkdir", None)?;
        if other_spelling_listed(&dir, false) {
            return Err(mapped_url());
        }
        let made = fs::create_dir(&dir);
        match made {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(DavError::new(
                    StatusCode::CONFLICT,
                    "Parent must be an existing collection.",
                ));
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        // Also creates `users/<u>/` on an account's first use; a concurrent MKCOL of
        // the same collection is not an error.
        fs::create_dir_all(&dir)?;
    }
    let member = paths::join_uri(parent.path(), name);
    let target = match kind {
        FileKind::Progress => ("progress", paths::normalize(&member)),
        FileKind::Library | FileKind::Personal => {
            folder_audit_target(inner, parent.path(), parent.phys())
        }
    };
    audit(req, "mkdir", target, Some(json!({ "path": member })));
    let mut effects = Effects::default();
    effects.touch(&member, Some(&dir));
    effects.fire(inner, req);
    Ok(())
}

/// One series folder MKCOL at a time, from its create to its owner record: a store
/// whose create is a lookup and then a make (a cloud index) would otherwise let two
/// concurrent requests both create it, and the later one take it.
static SERIES_FOLDER_CREATE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// The write lock of `dest` for a PUT that did not get it: whoever makes a series folder holds
/// all that is in it until its owner is recorded. While one is being made, whichever it is, that
/// is waited for; then the lock is asked for once more, and no other write is waited for.
/// Blocking.
pub(super) fn lock_in_new_series(inner: &Inner, dest: &Path) -> Option<WriteLockGuard> {
    let _none_is_made = SERIES_FOLDER_CREATE.lock();
    inner.write_locks.try_lock(dest)
}

/// MKCOL of a top-level library folder. The request that creates it tells the hooks who
/// did; one that finds it there already (a concurrent MKCOL) is not an error and owns
/// nothing. Blocking.
fn create_series_folder(inner: &Inner, req: &Req, dir: &Path) -> DavResult<()> {
    let _one = SERIES_FOLDER_CREATE.lock();
    let target = folder_audit_target(inner, &format!("/{}", crate::paths::READER_ROOT), None);
    let _guard = hold(inner, req, &[dir], HashSet::new(), target, "mkdir", None)?;
    if other_spelling_listed(dir, true) {
        return Err(mapped_url());
    }
    let made = fs::create_dir(dir);
    let created = match made {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e.into()),
    };
    if created
        && let (Some(rel), Some(actor)) = (inner.roots.library_rel(dir), req.username())
        && !rel.is_empty()
    {
        req.ctx.hooks.series_folder_created(&rel, actor);
    }
    Ok(())
}

/// Whether `dest` may take what a MOVE or COPY brings, checked under the operation's
/// write locks, from the listings alone (every host answers alike):
///
/// * A MOVE that only changes the case of `src`'s name (to `dest`) is refused (409)
///   while its folder lists another spelling of that name besides `src` (a shadowed case
///   variant, which only a case-sensitive disk or a remote store holds): the name would
///   pass to that other entry, and every request for it would reach the wrong one.
/// * Any other destination in the library is refused (409) when its folder lists the
///   name in another spelling than the reachable `dest` itself
///   ([`crate::path_case::spelled_otherwise`]: one made since PathCase resolved the
///   request, a concurrent upload; a case-variant group was refused before, by the
///   freeze), or the caller's own corrections there do
///   ([`crate::personal::overlay_spells_otherwise`]). Bunko never makes a second
///   spelling of a name.
///
/// Blocking.
fn dest_spelling_allowed(
    inner: &Inner,
    req: &Req,
    src: Option<&Path>,
    dest: &Path,
) -> DavResult<()> {
    let (Some(parent), Some(dest_name)) =
        (dest.parent(), dest.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(());
    };
    if let Some(src) = src
        && let Some(src_name) = src.file_name().and_then(|n| n.to_str())
        && src.parent() == Some(parent)
        && src_name != dest_name
        && crate::fold_name(src_name) == crate::fold_name(dest_name)
    {
        let folded = crate::fold_name(src_name);
        let other = fs::read_dir(parent).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                e.file_name().to_str().is_some_and(|n| {
                    n != src_name
                        && crate::fold_name(n) == folded
                        && !(n == dest_name && crate::path_case::same_file(src, &parent.join(n)))
                })
            })
        });
        if other {
            return Err(DavError::new(
                StatusCode::CONFLICT,
                "Another spelling of this name already exists here; Bunko keeps one spelling \
                 per name: merge them first.",
            ));
        }
        return Ok(());
    }
    if !dest.starts_with(&inner.roots.library) {
        return Ok(());
    }
    if crate::path_case::spelled_otherwise(parent, dest_name, parent == inner.roots.library)
        || crate::personal::overlay_spells_otherwise(
            &inner.roots.library,
            &inner.roots.users,
            req.username(),
            dest,
        )
    {
        return Err(case_variant());
    }
    Ok(())
}

/// 409: the destination's folder lists its name in another spelling.
fn case_variant() -> DavError {
    DavError::new(
        StatusCode::CONFLICT,
        "Another spelling of this name is listed here (made since this request was \
         resolved, or one of your own corrections); Bunko keeps one spelling per name: \
         send the request again to reach it.",
    )
}

/// 409: a folder holding a frozen case-variant group is never deleted or replaced
/// whole.
pub(super) fn frozen_inside() -> DavError {
    DavError::new(
        StatusCode::CONFLICT,
        "This folder holds case variants of one name; Bunko changes none of them until \
         they are merged by hand (doctor names them).",
    )
}

/// The freeze, checked again under the write lock of a folder MOVE or COPY: neither
/// `paths` (library paths) is frozen nor holds a case-variant group (one made since
/// the request was let through).
fn not_frozen_now(inner: &Inner, paths: &[&Path]) -> DavResult<()> {
    for path in paths {
        if let Some(rel) = inner.roots.library_rel(path)
            && let Some(frozen) = crate::path_case::frozen(&inner.roots.library, &rel)
        {
            return Err(DavError::new(StatusCode::CONFLICT, frozen.describe()));
        }
        if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
            && crate::path_case::frozen_inside(path).is_some()
        {
            return Err(frozen_inside());
        }
    }
    Ok(())
}

/// 405: a MKCOL of a name that is mapped (in another spelling).
fn mapped_url() -> DavError {
    DavError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "MKCOL can only be executed on an unmapped URL.",
    )
}

/// The folder lists `dir`'s name in another spelling than `dir`'s own: one made after
/// PathCase resolved this request (a concurrent MKCOL or upload), or a hidden one. That
/// entry is this name (one name is one entry on every host): nothing is made, and the
/// MKCOL answers as for a mapped URL (405). `top`: `dir` is a series folder. Blocking.
fn other_spelling_listed(dir: &Path, top: bool) -> bool {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str()))
    else {
        return false;
    };
    crate::path_case::spelled_otherwise(parent, name, top)
}

/// The `Destination` header as a decoded path (split first, decoded after:
/// [`paths::Destination`]), with the host check of spec §8.3.7.
pub(crate) fn destination_path(req: &Req) -> DavResult<String> {
    let raw = req.header("destination").ok_or_else(|| {
        DavError::new(
            StatusCode::BAD_REQUEST,
            "Missing required Destination header.",
        )
    })?;
    let dest = paths::Destination::split(raw);
    if let Some(netloc) = dest.authority {
        let netloc = netloc.to_ascii_lowercase();
        let host = req
            .header("host")
            .map(str::to_ascii_lowercase)
            .or_else(|| req.uri.authority().map(|a| a.as_str().to_ascii_lowercase()));
        let fwd = req.header("x-forwarded-host").map(str::to_ascii_lowercase);
        if !netloc.is_empty() && Some(&netloc) != host.as_ref() && Some(&netloc) != fwd.as_ref() {
            return Err(DavError::new(
                StatusCode::BAD_GATEWAY,
                "Source and destination must have the same host name.",
            ));
        }
    }
    let decoded = dest
        .decoded_path()
        .ok_or_else(|| DavError::new(StatusCode::BAD_REQUEST, "Invalid Destination header."))?;
    if !decoded.starts_with('/') {
        return Err(DavError::new(
            StatusCode::BAD_GATEWAY,
            "Inter-realm copy/move is not supported.",
        ));
    }
    Ok(decoded)
}

async fn copy_move(inner: &Arc<Inner>, req: &Req, is_move: bool) -> DavResult<Resp> {
    let user = req.username();
    if is_virtual_root(&req.path) {
        return Err(DavError::new(
            StatusCode::FORBIDDEN,
            "The library root cannot be moved or copied.",
        ));
    }
    let src = lookup(inner, &req.path, req)
        .await?
        .ok_or_else(|| DavError::new(StatusCode::NOT_FOUND, &req.path))?;
    personal_grant_holds(req, src.kind())?;
    let mut dest_path = destination_path(req)?;
    let overwrite = match req
        .header("overwrite")
        .map(str::to_ascii_uppercase)
        .as_deref()
    {
        None | Some("T") => true,
        Some("F") => false,
        Some(_) => {
            return Err(DavError::new(
                StatusCode::BAD_REQUEST,
                "Invalid Overwrite header.",
            ));
        }
    };
    let depth_infinity = if src.is_collection() {
        match req.header("depth") {
            None | Some("infinity") => true,
            Some("0") if !is_move => false,
            Some("0") => {
                return Err(DavError::new(
                    StatusCode::BAD_REQUEST,
                    "Depth header for MOVE collection must be 'infinity'.",
                ));
            }
            Some(_) => {
                return Err(DavError::new(
                    StatusCode::BAD_REQUEST,
                    "Invalid Depth header.",
                ));
            }
        }
    } else {
        match req.header("depth") {
            None | Some("0") | Some("infinity") => false,
            Some(_) => {
                return Err(DavError::new(
                    StatusCode::BAD_REQUEST,
                    "Invalid Depth header.",
                ));
            }
        }
    };
    if src.is_collection() {
        dest_path = format!("{}/", dest_path.trim_end_matches('/'));
    }

    // The reading history is written file by file and never rearranged: nothing moves
    // or copies into, out of or inside it.
    if paths::is_history_path(&req.path) || paths::is_history_path(&dest_path) {
        return Err(DavError::new(
            StatusCode::FORBIDDEN,
            "Reading history cannot be moved or copied.",
        ));
    }
    // 14.1 / 14.3: both ends in the same class (library or progress), never a virtual root.
    let src_class = paths::class_of(&req.path);
    let dest_class = paths::class_of(&dest_path);
    if !matches!(src_class, PathClass::Library | PathClass::Progress) || dest_class != src_class {
        return Err(DavError::new(
            StatusCode::FORBIDDEN,
            "Source and destination must both be library paths, or both progress files.",
        ));
    }

    let src_norm = paths::normalize(&req.path);
    let dest_norm = paths::normalize(&dest_path);
    // A MOVE to the source's own path spelled in another case renames it (0.5.3). On a
    // case-insensitive filesystem the destination opens the source itself: reported as
    // existing, `Overwrite: T` would delete it first -- the very file or folder being
    // renamed (0.5.3 `_is_rename_of_source`).
    let renames_source = is_move
        && src_norm != dest_norm
        && crate::fold_name(&src_norm) == crate::fold_name(&dest_norm);
    let mut dest = match is_move || !src.is_collection() {
        true => lookup_entry(inner, &dest_path, req).await?,
        // A folder is copied into the one that a link leads to.
        false => lookup(inner, &dest_path, req).await?,
    };
    if renames_source
        && let (Some(s), Some(d)) = (src.phys(), dest.as_ref().and_then(Resource::phys))
    {
        let (s, d) = (s.to_path_buf(), d.to_path_buf());
        if blocking(move || crate::path_case::same_file(&s, &d)).await? {
            dest = None;
        }
    }
    // A case-fixing MOVE whose destination still exists is another entry: a second
    // spelling of the name (only a case-sensitive disk or a remote store holds one).
    // Bunko keeps one spelling per name, and `Overwrite: T` would delete the other
    // spelling's content (or, where `same_file` cannot tell, the source itself).
    if renames_source && dest.is_some() {
        return Err(DavError::new(
            StatusCode::CONFLICT,
            "Another spelling of this name already exists here; Bunko keeps one spelling \
             per name: merge them first.",
        ));
    }
    let dest_parent = match paths::uri_parent(&dest_path) {
        Some(p) => lookup(inner, &p, req).await?,
        None => None,
    };
    let Some(dest_parent) = dest_parent.filter(Resource::is_collection) else {
        return Err(DavError::new(
            StatusCode::CONFLICT,
            "Destination parent must be a collection.",
        ));
    };
    eval_if(inner, req, &src)?;
    if let Some(d) = &dest {
        eval_if(inner, req, d)?;
    }
    if is_move {
        check_dav_locks(inner, req, &resource_key(&src, user), true)?;
        if let Some(p) = paths::uri_parent(&req.path) {
            check_dav_locks(inner, req, &paths::normalize(&p), false)?;
        }
    }
    match &dest {
        None => check_dav_locks(inner, req, &resource_key(&dest_parent, user), false)?,
        Some(d) => check_dav_locks(inner, req, &resource_key(d, user), true)?,
    }
    if src_norm == dest_norm {
        return Err(DavError::new(
            StatusCode::FORBIDDEN,
            "Cannot copy/move source onto itself",
        ));
    }
    if paths::is_equal_or_child(&src_norm, &dest_norm) {
        return Err(DavError::new(
            StatusCode::FORBIDDEN,
            "Cannot copy/move source below itself",
        ));
    }
    if dest.is_some() && !overwrite {
        return Err(DavError::new(
            StatusCode::PRECONDITION_FAILED,
            "Destination already exists and Overwrite is set to false",
        ));
    }
    // 14.2: a file never replaces a collection, nor a collection a file.
    if let Some(d) = &dest
        && d.is_collection() != src.is_collection()
    {
        return Err(DavError::new(
            StatusCode::CONFLICT,
            "Source and destination must both be files or both be collections.",
        ));
    }

    let dest_name = paths::uri_name(&dest_path).to_string();
    let (inner2, req2) = (inner.clone(), req.clone());
    let dest_exists = dest.is_some();
    let work = move |effects: &mut Effects| -> DavResult<StatusCode> {
        let Some((dest_phys, dest_kind)) =
            inner2
                .roots
                .destination_path(&dest_parent, &dest_name, req2.caller())
        else {
            return Err(DavError::new(StatusCode::FORBIDDEN, "Forbidden"));
        };
        personal_grant_holds(&req2, Some(dest_kind))?;
        // A correction is the caller's own (D27): it moves or copies to another
        // correction name only, and nothing else becomes one.
        if (src.kind() == Some(FileKind::Personal)) != (dest_kind == FileKind::Personal) {
            return Err(DavError::new(
                StatusCode::FORBIDDEN,
                "Corrections can only move between correction files.",
            ));
        }
        // What is there goes as what the name is now, a correction or the library's file.
        if dest.as_ref().is_some_and(|d| d.kind() != Some(dest_kind)) {
            return Err(folder_changed());
        }
        // Stored under the one spelling a PUT takes: a plain `.mokuro` (critique C18).
        if dest_kind == FileKind::Personal {
            if sidecar_names::strip_suffix_folded(&dest_name, ".gz").is_some() {
                return Err(DavError::new(
                    StatusCode::FORBIDDEN,
                    "Corrections are saved as plain .mokuro files.",
                ));
            }
            if !dest_name.ends_with(".mokuro") {
                return Err(DavError::new(
                    StatusCode::CONFLICT,
                    "A correction's name must end in .mokuro.",
                ));
            }
        }
        // The virtual paths differed; the files may not (`a//x`, `a/./x`, a symlink, a
        // case-insensitive filesystem). Overwriting the source with itself deletes it. A
        // rename that only changes the case is the source on a case-insensitive filesystem
        // and a rename does the right thing there.
        if let Some(src_phys) = src.phys()
            && !renames_source
        {
            if same_physical(src_phys, &dest_phys) {
                return Err(DavError::new(
                    StatusCode::FORBIDDEN,
                    "Cannot copy/move source onto itself",
                ));
            }
            if src.is_collection() && physically_below(&dest_phys, src_phys) {
                return Err(DavError::new(
                    StatusCode::FORBIDDEN,
                    "Cannot copy/move source below itself",
                ));
            }
            // What the source lacks goes from the destination first: the source with it.
            if src.is_collection() && dest.is_some() && physically_below(src_phys, &dest_phys) {
                return Err(DavError::new(
                    StatusCode::FORBIDDEN,
                    "Cannot copy/move a folder onto one it is in",
                ));
            }
        }
        // One hold for all of it: the destination never goes, nor does a part of a folder
        // arrive, before the rest is free to follow.
        let both = is_move || dest_kind == FileKind::Personal;
        let target = if both {
            audit_target(&inner2, &src)
        } else if src.is_collection() {
            folder_audit_target(&inner2, &dest_norm, Some(&dest_phys))
        } else {
            file_audit_target(&inner2, &dest_norm, &dest_phys)
        };
        let ends: Vec<&Path> = src
            .phys()
            .filter(|_| both)
            .into_iter()
            .chain([dest_phys.as_path()])
            .chain(dest.as_ref().and_then(Resource::phys))
            .collect();
        // What a copy replaces goes with all that is its.
        let replaced = dest.as_ref().filter(|d| !is_move && !d.is_collection());
        if let Some(replaced) = replaced.and_then(Resource::phys) {
            read_numbered(&inner2, &req2, replaced)?;
        }
        let guard = hold(
            &inner2,
            &req2,
            &ends,
            dest.as_ref().map(|d| leaving(d, false)).unwrap_or_default(),
            target,
            if is_move { "move" } else { "copy" },
            Some(&dest_norm),
        )?;
        let status = match &src {
            Resource::File {
                path,
                phys,
                kind: FileKind::Personal,
                ..
            } => {
                if let Some(d) = &dest {
                    // As for a library file or folder: the account may own the cloud
                    // folder, and its corrections are files there.
                    if !is_move || phys.file_name() != dest_phys.file_name() {
                        fs::takes_name(&dest_phys)?;
                    }
                    fs::still_there(phys)?;
                    delete_resource(&inner2, &req2, d, effects)?;
                }
                move_personal(
                    &inner2,
                    &req2,
                    (path, phys),
                    (&dest_norm, &dest_phys),
                    is_move,
                    effects,
                )?;
                // A file MOVE answers 204 like the library's (WsgiDAV `handle_move`).
                if is_move || dest_exists {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::CREATED
                }
            }
            Resource::File { path, phys, .. } => {
                if is_move {
                    move_file(&inner2, &req2, path, phys, &dest_norm, &dest_phys, effects)?;
                    // A natively handled file MOVE answers 204 (WsgiDAV `handle_move`).
                    StatusCode::NO_CONTENT
                } else {
                    if let Some(d) = &dest {
                        // The copy is a new file under that name: a store that does not
                        // take it, or has no original any more, says so while the old one
                        // is still there.
                        fs::takes_name(&dest_phys)?;
                        fs::still_there(phys)?;
                        delete_resource(&inner2, &req2, d, effects)?;
                    } else if overwrite {
                        finish_for_copy(&inner2, &req2, &dest_phys, effects)?;
                    }
                    copy_file(&inner2, &req2, phys, &dest_norm, &dest_phys, effects)?;
                    if dest_exists {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::CREATED
                    }
                }
            }
            Resource::Folder { path, phys, .. } => {
                if is_move {
                    if let Some(d) = &dest {
                        // As for a copy; a folder that keeps its name brings it along.
                        if phys.file_name() != dest_phys.file_name() {
                            fs::takes_name(&dest_phys)?;
                        }
                        fs::still_there(phys)?;
                        delete_resource(&inner2, &req2, d, effects)?;
                        effects.forget_deleted(&req2);
                    }
                    move_folder(&inner2, &req2, path, phys, &dest_norm, &dest_phys, effects)?;
                } else {
                    copy_folder(
                        &inner2,
                        &req2,
                        &src,
                        &dest,
                        &dest_norm,
                        &dest_phys,
                        depth_infinity,
                        effects,
                    )?;
                }
                if dest_exists {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::CREATED
                }
            }
            Resource::Virtual { .. } => return Err(DavError::status(StatusCode::FORBIDDEN)),
        };
        drop(guard);
        if is_move {
            let key = resource_key(&src, req2.username());
            inner2.locks.remove_tree(&key);
        }
        Ok(status)
    };
    let (inner, req) = (inner.clone(), req.clone());
    let status = blocking(move || {
        let mut effects = Effects::default();
        let status = work(&mut effects);
        // Some of the destination can be gone after an error too.
        effects.fire(&inner, &req);
        status
    })
    .await??;
    Ok(if status == StatusCode::NO_CONTENT {
        response::empty(status)
    } else {
        response::status_page(status, "")
    })
}

/// Do `a` and `b` name the same file or folder on disk (equal paths, the same inode, or
/// the same canonical path)? Missing paths are only equal to themselves.
fn same_physical(a: &Path, b: &Path) -> bool {
    a == b || crate::path_case::same_file(a, b)
}

/// Is `dest` (which may not exist yet) inside the folder `src` on disk?
fn physically_below(dest: &Path, src: &Path) -> bool {
    let Ok(src) = fs::canonicalize(src) else {
        return dest.starts_with(src);
    };
    // The deepest existing ancestor of `dest`, canonical, with the rest re-attached.
    let mut probe = dest.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(&probe) {
            let mut full = canon;
            full.extend(tail.iter().rev());
            return full.starts_with(&src);
        }
        match (probe.file_name().map(|n| n.to_os_string()), probe.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                probe = parent.to_path_buf();
            }
            _ => return dest.starts_with(&src),
        }
    }
}

/// 0.5.2 `MokuroFileResource.handle_move`. Sidecars stay where they are (pinned).
fn move_file(
    inner: &Inner,
    req: &Req,
    src_v: &str,
    src: &Path,
    dest_v: &str,
    dest: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    let target = file_audit_target(inner, src_v, src);
    dest_spelling_allowed(inner, req, Some(src), dest)?;
    let old_rel = inner.roots.library_rel(src);
    let new_rel = inner.roots.library_rel(dest);
    primary_leaving(inner, req, src);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let volume = is_cbz(src) && is_cbz(dest) && old_rel.is_some() && new_rel.is_some();
    let out_of_sight = |new: &str| volume && req.ctx.hooks.is_volume_out_of_sight(new);
    let out_of_sight = new_rel.as_deref().is_some_and(out_of_sight);
    // Told before the rename and kept until its hook ran: a failed rename drops it here.
    let moving = volume.then(|| req.ctx.hooks.archive_moving(src, dest));
    fs::rename(src, dest)?;
    if volume {
        req.ctx.hooks.archive_moved(src, dest);
    }
    drop(moving);
    if is_cbz(src) {
        effects.note_removed(inner, src);
    }
    effects.note_arrived(inner, dest);
    if let (Some(old), Some(new)) = (old_rel.as_deref(), new_rel.as_deref()) {
        req.ctx.hooks.rename_volume_upload(old, new, out_of_sight);
        // Every account's corrections follow the archive, the cloud-root owner's
        // physical one included. The reader's own MOVE of its `<Old>.edit.mokuro`
        // then finds it already there.
        if is_cbz(src) {
            let overlays = inner.overlays();
            overlays.rename_volume(old, new);
            overlays.rename_physical(old, new, |name| {
                let file = [src.with_file_name(name)];
                !archives_out_of_sight(inner, req, src, file.iter()).is_empty()
            });
        }
        if volume {
            effects.deleted.extend(left_names(old, new));
        }
    }
    forget_ocr_records(req, old_rel.as_deref(), true);
    forget_ocr_records(req, new_rel.as_deref(), false);
    effects.touch(src_v, Some(src));
    effects.touch(dest_v, Some(dest));
    audit(req, "move", target, Some(json!({ "destination": dest_v })));
    Ok(())
}

/// MOVE or COPY of the caller's own correction to another of its correction names
/// (D27): the file only, no record of any kind.
fn move_personal(
    inner: &Inner,
    req: &Req,
    (src_v, src): (&str, &Path),
    (dest_v, dest): (&str, &Path),
    is_move: bool,
    effects: &mut Effects,
) -> DavResult<()> {
    let target = personal_audit_target(src_v);
    let operation = if is_move { "move" } else { "copy" };
    dest_spelling_allowed(inner, req, Some(src), dest)?;
    if is_move {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(src, dest)?;
        effects.touch_personal(inner, src_v, src);
    } else {
        copy_one(src, dest)?;
    }
    effects.touch_personal(inner, dest_v, dest);
    audit(
        req,
        operation,
        target,
        Some(json!({ "destination": dest_v })),
    );
    Ok(())
}

/// 0.5.2 file `copy_move_single(is_move=False)`: the copy is untracked (no owner row);
/// sidecars are not copied. Written to a staging file and renamed (never a torn file).
fn copy_file(
    inner: &Inner,
    req: &Req,
    src: &Path,
    dest_v: &str,
    dest: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    dest_spelling_allowed(inner, req, None, dest)?;
    copy_one(src, dest)?;
    effects.note_arrived(inner, dest);
    forget_ocr_records(req, inner.roots.library_rel(dest).as_deref(), false);
    effects.touch(dest_v, Some(dest));
    audit(
        req,
        "copy",
        file_audit_target(inner, dest_v, dest),
        Some(json!({ "destination": dest_v })),
    );
    Ok(())
}

/// Copy bytes, permissions and times (Python `shutil.copy2`), atomically. A failed read
/// of the source is answered as a GET's is ([`DavError::from_read_io`]: a file changed
/// behind the index is a retry, not a 412).
fn copy_one(src: &Path, dest: &Path) -> DavResult<()> {
    let dir = dest
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent"))?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(
        ".{}.upload-copy{}.tmp",
        paths::file_name(dest),
        std::process::id()
    ));
    let result = (|| -> DavResult<()> {
        fs::copy(src, &temp).map_err(|e| DavError::from_read_io(&e))?;
        let meta = fs::metadata(src)?;
        let file = fs::File::options().write(true).open(&temp)?;
        let mut times = std::fs::FileTimes::new();
        if let Ok(m) = meta.modified() {
            times = times.set_modified(m);
        }
        if let Some(a) = meta.as_std().and_then(|m| m.accessed().ok()) {
            times = times.set_accessed(a);
        }
        file.set_times(times)?;
        drop(file);
        Ok(fs::rename(&temp, dest)?)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// 0.5.2 `MokuroFolderResource.move_recursive`: one rename of the whole tree, sidecars and
/// ownership move with it.
fn move_folder(
    inner: &Inner,
    req: &Req,
    src_v: &str,
    src: &Path,
    dest_v: &str,
    dest: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    let target = folder_audit_target(inner, src_v, Some(src));
    dest_spelling_allowed(inner, req, Some(src), dest)?;
    not_frozen_now(inner, &[src, dest])?;
    let old_prefix = inner.roots.library_rel(src);
    let new_prefix = inner.roots.library_rel(dest);
    let new = new_prefix.as_deref();
    let joins = new.is_some_and(|new| req.ctx.hooks.series_folder_moving(new));
    // Each volume's old and new name, and below: is the new one that of a volume out of sight?
    // Only a series that `joins`, or a folder in one, can have such names.
    let mut volumes = Vec::new();
    if let (Some(old_prefix), Some(new_prefix)) = (old_prefix.as_deref(), new) {
        for old in cbz_under(src) {
            let Some(old_rel) = inner.roots.library_rel(&old) else {
                continue;
            };
            let suffix = old_rel[old_prefix.len().min(old_rel.len())..].trim_start_matches('/');
            let new_rel = if suffix.is_empty() {
                new_prefix.to_string()
            } else {
                format!("{new_prefix}/{suffix}")
            };
            volumes.push((old_rel, new_rel));
        }
    }
    // Asked while the records are still under the old names.
    let news: Vec<String> = volumes.iter().map(|(_, new)| new.clone()).collect();
    let out_of_sight = match joins || new.is_some_and(|new| new.contains('/')) {
        true => req.ctx.hooks.are_volumes_out_of_sight(&news),
        false => vec![false; news.len()],
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(src, dest)?;
    effects.note_removed(inner, src);
    match (old_prefix.as_deref(), new_prefix.as_deref()) {
        (Some(old_prefix), Some(new_prefix)) => {
            for ((old, new), out_of_sight) in volumes.iter().zip(out_of_sight) {
                req.ctx.hooks.rename_volume_upload(old, new, out_of_sight);
                effects.deleted.extend(left_names(old, new));
            }
            req.ctx
                .hooks
                .rename_ocr_sidecars_under_prefix(old_prefix, new_prefix);
            req.ctx
                .hooks
                .rename_volume_uuids_under_prefix(old_prefix, new_prefix);
            req.ctx
                .hooks
                .series_folder_moved(old_prefix, new_prefix, joins);
            inner.overlays().rename_prefix(old_prefix, new_prefix);
        }
        (Some(old_prefix), None) => {
            req.ctx.hooks.forget_ocr_sidecars_under_prefix(old_prefix);
            req.ctx.hooks.forget_volume_uuids_under_prefix(old_prefix);
            req.ctx.hooks.series_folder_removed(old_prefix);
            inner.overlays().forget_prefix(old_prefix);
        }
        _ => {}
    }
    for cbz in cbz_under(dest) {
        effects.note_arrived(inner, &cbz);
    }
    effects.touch(src_v, Some(src));
    effects.touch(dest_v, Some(dest));
    audit(req, "move", target, Some(json!({ "destination": dest_v })));
    Ok(())
}

/// Every `.cbz` below `dir` (not following symlinked folders).
fn cbz_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(_) if is_cbz(&p) => out.push(p),
                _ => {}
            }
        }
    }
    out
}

/// Generic folder COPY: `Depth: infinity` copies the tree (files as file COPY); a
/// destination collection is not merged into (its members missing from the source go
/// first, RFC 4918 9.8.4); `Depth: 0` creates only the folder. The caller holds the
/// destination to the end ([`hold`]).
#[allow(clippy::too_many_arguments)]
fn copy_folder(
    inner: &Inner,
    req: &Req,
    src: &Resource,
    dest: &Option<Resource>,
    dest_v: &str,
    dest_phys: &Path,
    infinity: bool,
    effects: &mut Effects,
) -> DavResult<()> {
    let Some(src_phys) = src.phys() else {
        return Err(DavError::status(StatusCode::FORBIDDEN));
    };
    if dest.is_none() {
        dest_spelling_allowed(inner, req, None, dest_phys)?;
    }
    not_frozen_now(inner, &[src_phys, dest_phys])?;
    if infinity {
        takes_names_below(inner, src_phys, dest_phys)?;
        if let Some(existing) = dest {
            // All of it has to be in sight, before and after.
            let rel = inner.roots.library_rel(dest_phys);
            let gone = gone_before(inner, req, rel.as_deref())?;
            prune_unmatched(inner, req, existing, src_phys, dest_phys, effects)?;
            let hidden = rel.map_or(Ok(Vec::new()), |rel| hidden_in(inner, req, &rel))?;
            if let Some(volume) = hidden.iter().find(|volume| !gone.contains(volume)) {
                return Err(not_now(format!(
                    "{volume}: the library does not list it now"
                )));
            }
        }
    }
    fs::create_dir_all(dest_phys)?;
    effects.touch(dest_v, Some(dest_phys));
    if !infinity {
        return Ok(());
    }
    let mut stack: Vec<(PathBuf, PathBuf, String)> = vec![(
        src_phys.to_path_buf(),
        dest_phys.to_path_buf(),
        dest_v.trim_end_matches('/').to_string(),
    )];
    while let Some((from, to, vto)) = stack.pop() {
        let mut entries = listed(&from)?;
        entries.sort_by_key(|e| e.file_name());
        // Neither tree holds a case-variant group (the freeze refused the request
        // otherwise): one made since stops the copy.
        if !crate::path_case::hidden(&from, &listed_pairs(&entries)).is_empty() {
            return Err(frozen_inside());
        }
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            if paths::is_staging_name(&name) {
                continue;
            }
            // The destination member is the entry already there in any spelling (the
            // one a request reaches), as on a case-insensitive disk: never a second
            // spelling beside it, and never a hidden entry's name.
            let listed = crate::path_case::on_disk_name(&to, &name, false);
            if listed.is_none() && crate::path_case::spelled_otherwise(&to, &name, false) {
                return Err(case_variant());
            }
            let exists = listed.is_some();
            let at = listed.unwrap_or(name);
            let (f, t, v) = (e.path(), to.join(&at), format!("{vto}/{at}"));
            match listed_member(&f)? {
                Some(m) if m.is_dir() => {
                    if copies_folder(inner, &f, dest_phys) {
                        fs::create_dir_all(&t)?;
                        stack.push((f, t, v));
                    }
                }
                Some(_) => {
                    if exists {
                        fs::takes_name(&t)?;
                        delete_file(inner, req, &v, &t, effects)?;
                    }
                    copy_file(inner, req, &f, &v, &t, effects)?;
                }
                None => {}
            }
        }
    }
    Ok(())
}

/// Does a COPY onto `dest` go into the folder `f` of its source? Never into a symlink
/// leading out of the library, nor into a folder that holds `dest`.
fn copies_folder(inner: &Inner, f: &Path, dest: &Path) -> bool {
    fs::canonicalize(f).is_ok_and(|c| c.starts_with(&inner.roots.library) && !dest.starts_with(&c))
}

/// Does the store take the name of every file and folder that a COPY of `src` makes below
/// `dest`? Asked before anything there goes or is made, so that a refusal leaves all as it
/// is. A folder that is there already is not made: it keeps its name.
fn takes_names_below(inner: &Inner, src: &Path, dest: &Path) -> DavResult<()> {
    if !bunko_store::mount::is_remote(dest) {
        return Ok(());
    }
    let mut stack = vec![(src.to_path_buf(), dest.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        for e in listed(&from)? {
            let name = e.file_name().to_string_lossy().into_owned();
            let f = e.path();
            let Ok(is_dir) = fs::metadata(&f).map(|m| m.is_dir()) else {
                continue;
            };
            if paths::is_staging_name(&name) || (is_dir && !copies_folder(inner, &f, dest)) {
                continue;
            }
            // The entry it is copied onto. One of the other kind goes first
            // ([`prune_unmatched`]).
            let onto = crate::path_case::on_disk_name(&to, &name, false)
                .map(|listed| to.join(listed))
                .filter(|t| fs::metadata(t).is_ok_and(|m| m.is_dir() == is_dir));
            let there = is_dir && onto.is_some();
            let t = onto.unwrap_or_else(|| to.join(&name));
            if !there {
                fs::takes_name(&t)?;
            }
            if is_dir {
                stack.push((f, t));
            }
        }
    }
    Ok(())
}

/// All that a folder of a COPY lists. One that cannot be read is an error, never an empty
/// one: its members would be missing from the copy, or the destination's taken for
/// unmatched.
fn listed(dir: &Path) -> DavResult<Vec<fs::DirEntry>> {
    fs::read_dir(dir)
        .and_then(Iterator::collect)
        .map_err(|e| DavError::from_read_io(&e))
}

/// What a member is that the source of a COPY lists; `None`: a link to nothing. One that is
/// gone by now is an error: the whole folder can be (its disk went), so the copy would miss
/// it, and the destination's be taken for unmatched.
fn listed_member(path: &Path) -> DavResult<Option<bunko_store::Meta>> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound && fs::symlink_metadata(path).is_ok() =>
        {
            Ok(None)
        }
        Err(e) => Err(DavError::from_read_io(&e)),
    }
}

/// Delete the members of an existing destination collection that the source lacks.
fn prune_unmatched(
    inner: &Inner,
    req: &Req,
    existing: &Resource,
    src: &Path,
    dest: &Path,
    effects: &mut Effects,
) -> DavResult<()> {
    let base_v = existing.path().trim_end_matches('/').to_string();
    let mut stack = vec![(src.to_path_buf(), dest.to_path_buf(), base_v)];
    // What goes with an archive.
    let mut taken = HashSet::new();
    let mut prune = |dp: PathBuf, vp: String| {
        if is_cbz(&dp) {
            taken.extend(sidecars::siblings(&dp));
        }
        prune_one(inner, req, dp, vp, &taken, effects)
    };
    while let Some((s, d, v)) = stack.pop() {
        let source = listed_pairs(&listed(&s)?);
        let entries = listed(&d)?;
        let names: Vec<String> = entries
            .iter()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        // A case-variant group made since the request was let through stops the prune.
        if !crate::path_case::hidden(&d, &listed_pairs(&entries)).is_empty() {
            return Err(frozen_inside());
        }
        for (e, name) in entries.into_iter().zip(names) {
            if paths::is_staging_name(&name) {
                continue;
            }
            // Matched by a source member in any spelling (the one a request reaches
            // there), as on a case-insensitive disk.
            let Some(sp) = crate::path_case::reachable_in(&s, &source, &name)
                .filter(|listed| !paths::is_staging_name(listed))
                .map(|listed| s.join(listed))
            else {
                prune(e.path(), format!("{v}/{name}"))?;
                continue;
            };
            let (dp, vp) = (e.path(), format!("{v}/{name}"));
            let d_is_dir = fs::metadata(&dp).map(|m| m.is_dir()).unwrap_or(false);
            match listed_member(&sp)? {
                Some(m) if m.is_dir() == d_is_dir => {
                    if d_is_dir {
                        stack.push((sp, dp, vp));
                    }
                }
                _ => prune(dp, vp)?,
            }
        }
    }
    Ok(())
}

/// The UTF-8 names of listed `entries`, each with whether it is a folder.
fn listed_pairs(entries: &[fs::DirEntry]) -> Vec<(String, bool)> {
    entries
        .iter()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            Some((name, e.file_type().is_ok_and(|t| t.is_dir())))
        })
        .collect()
}

/// Delete one destination member [`prune_unmatched`] found unmatched, by its listed
/// path (the hooks get the rel of the entry that goes).
fn prune_one(
    inner: &Inner,
    req: &Req,
    dp: PathBuf,
    vp: String,
    taken: &HashSet<PathBuf>,
    effects: &mut Effects,
) -> DavResult<()> {
    let meta = match fs::metadata(&dp) {
        Ok(meta) => meta,
        // It went with its archive, or is a link to nothing.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && (taken.contains(&dp) || fs::symlink_metadata(&dp).is_ok()) =>
        {
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_now(format!("{vp}: it was listed a moment ago")));
        }
        Err(e) => return Err(e.into()),
    };
    let d_is_dir = meta.is_dir();
    let stat = crate::resource::Stat::from_meta(&meta);
    let res = if d_is_dir {
        Resource::Folder {
            path: vp,
            phys: dp,
            stat,
            kind: FileKind::Library,
        }
    } else {
        Resource::File {
            path: vp,
            phys: dp,
            stat,
            kind: FileKind::Library,
        }
    };
    delete_resource(inner, req, &res, effects)
}
