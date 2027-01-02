//! One-time transfer of personal tracking and settings on conversion to
//! hosted mode. The library can be remote. Account folders are local.
use super::AdminState;
use crate::analytics::reading::files::{FileKind, kind_of};
use anyhow::{Context, Result, ensure};
use bunko_core::{
    Role,
    reader_tree::{self, HistoryShape},
};
use bunko_dav::{Caller, WriteLockGuard};
use bunko_db::UserStatus;
use bunko_store::{File, fs};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::{NamedTempFile, TempDir, TempPath};

struct Inventory {
    root: PathBuf,
    files: Vec<String>,
    version: Vec<u8>,
}

fn inventory(s: &AdminState) -> Result<Inventory> {
    ensure!(
        !s.core().config.read().server.serve_readers,
        "Bunko is already hosting this library."
    );
    ensure!(
        !s.storage_control.restart_pending(),
        "Restart Bunko before converting this library."
    );
    let layout = &s.core().layout;
    if layout.cloud_library() {
        ensure!(
            s.deps
                .storage
                .as_ref()
                .is_some_and(|h| h.connected() && h.wait_steady(Duration::ZERO)),
            "Wait for the library to finish syncing, then review the changes again."
        );
    }
    let root = fs::canonicalize(layout.library())?;
    let mut files = Vec::new();
    let mut todo = vec![String::new()];
    while let Some(parent) = todo.pop() {
        for entry in fs::read_dir(root.join(&parent))
            .context("Couldn’t check the library for personal files.")?
        {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.contains(['/', '\\']) || matches!(name.as_str(), "" | "." | "..") {
                continue;
            }
            let rel = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            let Some(canonical) = reader_tree::canonical_per_user_rel(&rel) else {
                continue;
            };
            // DAV permits arbitrary filenames inside a history device folder.
            // Only the files the reader actually tracks belong in the account.
            if reader_tree::history_shape_of_rel(&canonical) == Some(HistoryShape::Collection) {
                if entry.file_type()?.is_dir() {
                    todo.push(rel);
                }
            } else if (reader_tree::PER_USER_FILES.contains(&canonical.as_str())
                || matches!(
                    kind_of(&canonical),
                    FileKind::Month { .. } | FileKind::Legacy { .. } | FileKind::DeviceFacts { .. }
                ))
                && entry.file_type()?.is_file()
            {
                files.push(rel);
            }
        }
    }
    files.sort();
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&root)?);
    for rel in &files {
        let meta = fs::symlink_metadata(root.join(rel))?;
        ensure!(
            meta.is_file() && !meta.is_symlink(),
            "Check the personal files again."
        );
        hash.update(serde_json::to_vec(&(
            rel,
            meta.len(),
            meta.modified().ok(),
            meta.version().map(|v| v.as_str()),
        ))?);
    }
    Ok(Inventory {
        root,
        files,
        version: hash.finalize().to_vec(),
    })
}

struct Transfer {
    source: PathBuf,
    target: PathBuf,
    staged: Option<TempPath>,
}

pub(super) struct Plan {
    account: String,
    base: PathBuf,
    replacement: Option<TempDir>,
    inventory: Inventory,
    files: Vec<Transfer>,
    _locks: WriteLockGuard,
}

fn digest(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && !meta.is_symlink(),
        "Expected a regular file at {}.",
        path.display()
    );
    let mut file = File::open(path)?;
    file.will_read(0, u64::MAX);
    let mut hash = Hashing(Sha256::new());
    ensure!(
        io::copy(&mut file, &mut hash)? == meta.len(),
        "A file changed during conversion. Try again."
    );
    Ok(hash.0.finalize().to_vec())
}

/// digest 0.11 hashers are no `io::Write`: this feeds one from `io::copy`.
struct Hashing(Sha256);

impl io::Write for Hashing {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Use only real directories within this account, including for new history
// subfolders. A link inside users/ must never redirect a move.
fn check_parents(users: &Path, target: &Path) -> Result<()> {
    for dir in target.ancestors().skip(1).take_while(|p| *p != users) {
        match fs::symlink_metadata(dir) {
            Ok(meta) => ensure!(
                meta.is_dir() && !meta.is_symlink(),
                "Check the account folder at {}.",
                dir.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Stage without touching the originals or publishing to an account that
/// might not exist yet. A different file at any destination replaces the
/// whole account folder, so the incoming tree must include matching files too.
pub(super) fn prepare(s: &AdminState, account: Option<String>) -> Result<Option<Plan>> {
    let inventory = inventory(s)?;
    if inventory.files.is_empty() {
        return Ok(None);
    }
    let account = match account {
        Some(name) => name,
        None => {
            // A desktop library returning to hosted mode can already have
            // an admin. The app identity itself is not a user directory.
            let admins: Vec<_> = s
                .db()
                .list_users(Some(UserStatus::Active))?
                .into_iter()
                .filter(|u| u.role == Role::Admin)
                .collect();
            ensure!(
                admins.len() == 1,
                "Sign in as the administrator who owns this library to convert it."
            );
            admins[0].username.clone()
        }
    };
    ensure!(
        reader_tree::safe_username(&account),
        "Invalid administrator account."
    );
    let caller = Caller {
        username: &account,
        owns_cloud_root: false,
    };
    let users = fs::canonicalize(s.core().layout.users())?;
    let base = users.join(&account);
    ensure!(
        !inventory.root.starts_with(&base) && !base.starts_with(&inventory.root),
        "The library and account folders must be separate."
    );
    let dav = &s.deps.dav;
    // A conflicting transfer replaces the directory, so lock all of it,
    // including unrelated files that are absent from this library.
    let sources: Vec<_> = inventory
        .files
        .iter()
        .map(|rel| inventory.root.join(rel))
        .collect();
    let mut paths: Vec<_> = sources.iter().map(PathBuf::as_path).collect();
    paths.push(&base);
    let locks = dav
        .write_locks()
        .try_lock_all(&paths)
        .context("Personal files are in use. Try again after sync finishes.")?;
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for (rel, source) in inventory.files.iter().zip(sources) {
        let path = format!("/mokuro-reader/{rel}");
        let target = dav
            .physical_path(&path, Some(caller))
            .context("Couldn’t resolve the administrator’s account folder.")?;
        let expected =
            base.join(reader_tree::canonical_per_user_rel(rel).context("Unknown personal file.")?);
        let key = bunko_core::names::fold_name(&target.to_string_lossy());
        ensure!(
            target.starts_with(&base)
                && key == bunko_core::names::fold_name(&expected.to_string_lossy()),
            "Check the account path for {rel}."
        );
        ensure!(
            seen.insert(key),
            "Two files in the library map to {rel}. Resolve the duplicate and try again."
        );
        check_parents(&users, &target)?;
        files.push(Transfer {
            source,
            target,
            staged: None,
        });
    }
    let mut replace = false;
    for file in &mut files {
        let mut tmp = NamedTempFile::new_in(&users)?;
        let mut source = File::open(&file.source)?;
        source.will_read(0, u64::MAX);
        let len = source.metadata()?.len();
        ensure!(
            io::copy(&mut source, &mut tmp)? == len,
            "A file changed during conversion. Try again."
        );
        tmp.as_file().sync_all()?;
        let staged = tmp.into_temp_path();
        if !replace && fs::try_exists(&file.target)? && digest(&file.target)? != digest(&staged)? {
            replace = true;
        }
        file.staged = Some(staged);
    }
    let replacement = if replace {
        Some(tempfile::tempdir_in(&users)?)
    } else {
        None
    };
    Ok(Some(Plan {
        account,
        base,
        replacement,
        inventory,
        files,
        _locks: locks,
    }))
}

impl Plan {
    pub(super) fn publish(&mut self, s: &AdminState) -> Result<()> {
        ensure!(
            s.db()
                .get_user(&self.account)?
                .is_some_and(|u| u.role == Role::Admin && u.status == UserStatus::Active),
            "An active administrator account is required to convert the library."
        );
        ensure!(
            inventory(s)?.version == self.inventory.version,
            "The library changed during conversion. Try again."
        );
        let users = fs::canonicalize(s.core().layout.users())?;
        ensure!(
            self.base == users.join(&self.account),
            "The account folder changed. Try again."
        );
        for (file, rel) in self.files.iter_mut().zip(&self.inventory.files) {
            check_parents(&users, &file.target)?;
            let target = match &self.replacement {
                Some(dir) => dir.path().join("incoming").join(
                    reader_tree::canonical_per_user_rel(rel).context("Unknown personal file.")?,
                ),
                None => file.target.clone(),
            };
            if !fs::try_exists(&target)? {
                fs::create_dir_all(target.parent().context("Missing account folder.")?)?;
                file.staged
                    .take()
                    .context("Missing staged file.")?
                    .persist_noclobber(&target)?;
            }
            ensure!(
                digest(&file.source)? == digest(&target)?,
                "Couldn’t verify the administrator’s copy. The original files are still in the library."
            );
        }
        Ok(())
    }

    // The old directory is only discarded once its verified replacement is
    // in place. Roll back the first rename if the second fails.
    fn replace_account(&self, dir: TempDir) -> Result<()> {
        let previous = dir.path().join("previous");
        let incoming = dir.path().join("incoming");
        let meta = fs::symlink_metadata(&self.base)?;
        ensure!(
            meta.is_dir() && !meta.is_symlink(),
            "Check the administrator’s account folder."
        );
        fs::rename(&self.base, &previous)?;
        if let Err(err) = fs::rename(&incoming, &self.base) {
            if let Err(restore) = fs::rename(&previous, &self.base) {
                let _ = dir.keep();
                anyhow::bail!(
                    "Couldn’t restore the previous folder from {} ({restore}).",
                    previous.display()
                );
            }
            return Err(err.into());
        }
        dir.close()
            .context("Couldn’t remove the previous account folder.")?;
        Ok(())
    }

    pub(super) fn finish(mut self, s: &AdminState) -> Result<()> {
        ensure!(
            inventory(s)?.version == self.inventory.version,
            "The library changed during conversion. Try again."
        );
        if let Some(dir) = self.replacement.take() {
            self.replace_account(dir)?;
        }
        let paths: Vec<_> = self
            .inventory
            .files
            .iter()
            .map(|rel| format!("/mokuro-reader/{rel}"))
            .collect();
        s.deps.dav.invalidate_listing(&paths);
        for (file, rel) in self.files.iter().zip(&self.inventory.files) {
            fs::remove_file(&file.source)
                .with_context(|| format!("The administrator’s copy was saved, but {rel} could not be removed from the library. Try again."))?;
        }
        Ok(())
    }
}
