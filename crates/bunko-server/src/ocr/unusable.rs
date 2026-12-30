//! OCR files Bunko cannot use. OCR counts as done when its file is listed, whatever the
//! file holds ([`super::owed::row_done`]), so a file nobody can read would keep its volume
//! without text for good. [`Looks`] finds such files, at start and every [`LOOK_EVERY`];
//! the admin reads about them in the storage status ([`Looks::problems`]).
//!
//! A **blocker** is the listed file that makes an enabled model count as done
//! ([`super::owed::done_by`]). Other sidecars (corrections, hand-made layers, disabled
//! models) block nothing. On a library on this disk:
//!
//! * Nothing is renamed or deleted while no OCR can run ([`At::ocr`]), or while the archive
//!   of its volume is there but cannot be read: nothing would make the text again.
//! * Nor is a file with bad content, Bunko's own included, while the part of it that can
//!   still be read names pages the archive does not have: OCR could not make the text of
//!   those again. Both are asked at each look ([`File::waits_for_archive`]); the names are
//!   read again when the file is, or once the archive has another size or time.
//! * A damaged file (read whole, and no JSON) is deleted when Bunko can show that it is its
//!   own output, as it wrote it ([`bunkos_own`]). Any other may hold corrections: it is
//!   renamed when it is a blocker, else it stays, and the admin is told of it.
//! * A blocker with bytes in its text that are not UTF-8 is renamed, whoever wrote it.
//! * The look at start reads every sidecar, and deletes or renames those of these two
//!   kinds that were left unchanged for [`SETTLED`]. While no OCR can run (this server's
//!   own starts after that look) they wait for a later look at which it can. Any other
//!   file goes after [`TRIES`] looks in a row with the same size and time, so a file still
//!   being copied in is safe.
//! * A blocker that cannot be opened or read is renamed after as many looks.
//! * A blocker that is too large, no OCR file, or a whole text that can be repaired by hand
//!   (packed otherwise than its name says, UTF-16, …) stays, as does a folder that takes
//!   the name.
//!
//! The new name is `<name>.unreadable`. No reader and no OCR lookup takes it for a sidecar.
//! OCR then makes the text again. Bunko never puts a renamed file back; it says when one can
//! be read again. Nor does it delete one, but for a second copy of the same content under
//! the same name ([`Looks::renamed_before`]).
//!
//! A file is deleted or renamed only when, read once more, it is still what the look
//! found, with the archive and OCR asked again too, and never in a folder that could not
//! be listed to the end.
//!
//! With more than [`MAX_UNREAD`] files that cannot be read (renamed ones count too, and
//! folders that cannot be listed) the cause is the disk or a permission: nothing is
//! renamed or deleted. For what is done with a file for its content every sidecar a look
//! read counts; for the renames of those that cannot be read only blockers, or a few
//! personal layers would keep OCR waiting for good. And while the library holds
//! [`MAX_UNREAD`] renamed files, readable again or not, no more that cannot be read are
//! renamed: a fault that comes and goes would set the library aside in steps. Files with
//! damaged content are no such sign ([`bad_content`]): one renamed for that takes no place
//! among those, and none is stopped by them. Why a file was renamed is known until a
//! restart; from then on what it holds decides.
//!
//! Frozen case-variant groups (`bunko_core::fold_groups`) are left out, and the companion
//! files macOS writes ([`is_companion`]).
//!
//! A connected folder or cloud library is only reported on ([`Looks::report`], D13).

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bunko_core::generations::{Generation, enabled_generations};
use bunko_core::names::fold_name;
use bunko_core::sidecar_names::{Folder, split_mokuro};
use bunko_db::Database;
use bunko_library::{archive, compat, fsutil, sidecar};
use bunko_store::fs;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::owed::{self, PageSuffixes};
use super::page_names;
use super::types::{PathLocks, Stamp, rel_of};
use crate::thumbs::{SidecarCheck, check_sidecar_seen, stamp_of};

/// The time between two looks.
pub const LOOK_EVERY: Duration = Duration::from_secs(5 * 60);
/// Looks in a row, with the same size and time, before a file is renamed or deleted.
pub const TRIES: u32 = 4;
/// More files than this that cannot be read are one trouble, not that many files'.
pub const MAX_UNREAD: usize = 5;
/// The renamed files are read again every so many looks: once an hour.
pub const RENAMED_EVERY: u32 = 12;
/// Files a notice names.
const NAMED: usize = 5;
/// What a renamed file gets behind its whole name (`.unreadable-2` when that is taken, and
/// so on).
const SUFFIX: &str = ".unreadable";
/// What a new name begins with when its own beginning had to go to make room for
/// [`SUFFIX`]: the end tells one volume of a series from the next.
const CUT: char = '…';
/// How long a damaged file must have been left unchanged before the look at start deletes
/// or renames it: a later one may be a file somebody is still writing.
const SETTLED: Duration = Duration::from_secs(10 * 60);
/// How much older than its row a file Bunko wrote can be: a result waits for the volume's
/// locks between its last byte and its place in the library.
const WRITTEN_BEFORE: Duration = Duration::from_secs(60);
/// How much newer: the row has whole seconds, and some disks count in twos.
const WRITTEN_AFTER: Duration = Duration::from_secs(2);

/// What a look works on.
pub struct At<'a> {
    pub library: &'a Path,
    pub db: Option<&'a Database>,
    /// The lock WebDAV writes and OCR installs hold.
    pub locks: &'a PathLocks,
    /// The models (`ocr.generations`); the enabled ones have blockers.
    pub rows: &'a [Generation],
    /// Told of each file that left its name, or can be read again.
    pub changed: &'a dyn Fn(&Path),
    /// Whether something can make a text again now ([`super::OcrControl::can_run`]). Asked
    /// when there is a file to delete or rename.
    pub ocr: &'a dyn Fn() -> bool,
    /// How a file is read: [`read`] (tests: a small cap, a disk that fails).
    pub check: &'a dyn Fn(&Path) -> (SidecarCheck, Option<Stamp>),
}

/// Read a sidecar whole: what it is, and the size and time it had.
pub fn read(path: &Path) -> (SidecarCheck, Option<Stamp>) {
    check_sidecar_seen(path, sidecar::MAX_SIDECAR_BYTES)
}

/// The name a renamed file had: `V.mokuro` for `V.mokuro.unreadable-2`, the ending in any
/// spelling (rule 2, as every other).
pub(crate) fn name_before(name: &str) -> Option<&str> {
    let (before, _) = name.rsplit_once('.')?;
    let ending = fold_name(&name[before.len()..]);
    let rest = ending.strip_prefix(SUFFIX)?;
    let numbered = |n: &str| n.parse::<u32>().is_ok();
    (rest.is_empty() || rest.strip_prefix('-').is_some_and(numbered))
        .then_some(before)
        .filter(|before| split_mokuro(before).is_some())
}

/// A companion file macOS writes beside each file on a share or an exFAT disk
/// (`._V.cbz`, `._V.mokuro`): no volume and no text, whatever its name ends in.
fn is_companion(name: &str) -> bool {
    name.starts_with("._")
}

/// What the looks found so far. Kept in memory only: a restart starts the tries again.
#[derive(Default)]
pub struct Looks {
    looks: u32,
    files: BTreeMap<PathBuf, File>,
    renamed: BTreeMap<PathBuf, File>,
    /// More than [`MAX_UNREAD`] at the last look.
    too_many: bool,
    /// At the last look a file stayed only because no OCR could run.
    wait_for_ocr: bool,
    problems: Vec<Value>,
}

/// A file as the last look at it found it.
struct File {
    check: SidecarCheck,
    stamp: Option<Stamp>,
    /// How many looks in a row found it so, with that size and time.
    looks: u32,
    /// Whether the look at start found it so, and nothing has held it back since but that
    /// no OCR can run, or an archive that is there.
    since_start: bool,
    /// The archive whose OCR it blocks.
    archive: Option<PathBuf>,
    /// Whether its content is the trouble. A renamed file keeps the reason it was renamed
    /// for; after a restart that is judged by what it holds then.
    for_content: bool,
    /// What it waited for at the last look, all else let it go.
    waits: Option<Wait>,
    /// What [`lacking`] said, with the size and time of the archive then, while it waits.
    lacks: Option<(Option<Stamp>, Option<String>)>,
}

/// What can keep a file that would go: its volume's archive, or that no OCR can run.
#[derive(Clone, Copy, PartialEq)]
enum Wait {
    Archive,
    Ocr,
}

impl File {
    /// Whether `check` is what was found (the words of an error aside), with the same size
    /// and time.
    fn found(&self, check: &SidecarCheck, stamp: Option<Stamp>) -> bool {
        let kind = std::mem::discriminant::<SidecarCheck>;
        self.stamp == stamp && kind(&self.check) == kind(check)
    }

    /// Its looks count from the next one on.
    fn start_again(&mut self) {
        self.looks = 0;
        self.since_start = false;
    }

    /// Whether it was found so often enough, or, at start, a file with damaged content was
    /// left unchanged for long enough.
    fn time_has_come(&self, start: bool) -> bool {
        self.looks >= TRIES
            || (start && bad_content(&self.check) && self.stamp.is_some_and(settled))
    }

    /// [`waits_for_archive`], the names in the file read once for each archive.
    fn waits_for_archive(&mut self, path: &Path, cbz: &Path) -> Option<String> {
        let unread = archive_unread(cbz);
        if unread.is_some() || !bad_content(&self.check) {
            return unread;
        }
        let now = stamp_at(cbz);
        let why = match self.lacks.take() {
            Some((then, why)) if then == now => why,
            _ => match lacking(path, cbz) {
                Ok(why) => why,
                Err(e) => return Some(e),
            },
        };
        self.lacks = Some((now, why.clone()));
        why
    }
}

/// Whether the file could not be read, so that nothing is known of its content.
fn unreadable(file: &File) -> bool {
    matches!(file.check, SidecarCheck::Unreadable(_))
}

/// Whether the file was read whole and is damaged inside: that says nothing of the disk or
/// a permission.
fn bad_content(check: &SidecarCheck) -> bool {
    matches!(check, SidecarCheck::Invalid | SidecarCheck::BadCharacters)
}

/// Whether Bunko can show that a file is its own output, as Bunko wrote it: it has a row
/// (`ocr_sidecars`), which a write over WebDAV takes away, and is as old as the row.
/// Whoever else writes the file dates it later, or, with a copy that keeps its time
/// (`cp -p`, a file dropped on a share), as the copied one was. A folder that is moved
/// keeps both, a file copied or moved on its own has no row. Anything else may hold
/// corrections, also when there is no database to ask.
pub(super) fn bunkos_own(
    library: &Path,
    db: Option<&Database>,
    path: &Path,
    stamp: Option<Stamp>,
) -> bool {
    let row = || {
        let rel = rel_of(library, path)?;
        db?.ocr_sidecar_written_at(&rel).unwrap_or_else(|e| {
            warn!("could not look up who wrote {rel}: {e}");
            None
        })
    };
    let (Some((_, mtime_ns)), Some(written)) = (stamp, row()) else {
        return false;
    };
    let written_ns = i128::from(written) * 1_000_000_000;
    let ns = |d: Duration| d.as_nanos() as i128;
    (written_ns - ns(WRITTEN_BEFORE)..=written_ns + ns(WRITTEN_AFTER)).contains(&mtime_ns)
}

impl Looks {
    /// The notices of the last look, as `problems[]` has them.
    pub fn problems(&self) -> Vec<Value> {
        self.problems.clone()
    }

    /// Whether the last look left a file only because no OCR could run, that would have
    /// gone at start.
    pub fn wait_for_ocr(&self) -> bool {
        self.wait_for_ocr
    }

    /// One look at a library on this disk: everything is read first, then acted on. How
    /// many damaged files it deleted.
    pub fn look(&mut self, at: &At, start: bool) -> usize {
        let mut listing = Listing::of(at);
        // At start, and then once an hour.
        let hourly = start || self.looks.is_multiple_of(RENAMED_EVERY);
        self.looks = self.looks.wrapping_add(1);
        if hourly {
            for (dir, e) in &listing.closed {
                let dir = dir.display();
                warn!("Could not list a folder, its sidecars are left alone: {dir}: {e}");
            }
        }
        self.read_sidecars(at, &mut listing, start, hourly);
        self.read_renamed(at, &mut listing, hourly || self.too_many);

        let blockers = self.files.iter().filter(|(_, f)| f.archive.is_some());
        let unread: Vec<(String, String)> = blockers
            .chain(&self.renamed)
            .filter(|(_, f)| unreadable(f))
            .filter_map(|(path, f)| Some((shown(at, path), trouble(&f.check)?)))
            .collect();
        let closed: Vec<(String, String)> = listing
            .closed
            .iter()
            .filter(|(dir, _)| !is_hidden(dir))
            .map(|(dir, e)| (shown(at, dir), format!("cannot be listed ({e})")))
            .collect();
        let all = self.files.values().chain(self.renamed.values());
        let keep_damaged = all.filter(|f| unreadable(f)).count() + closed.len() > MAX_UNREAD;
        // Closed folders alone are not about OCR files.
        let too_many = !unread.is_empty() && unread.len() + closed.len() > MAX_UNREAD;
        if too_many && !self.too_many {
            warn!("More than {MAX_UNREAD} sidecars cannot be read: none is renamed or deleted");
        }
        self.too_many = too_many;

        let mut blocking = listing.folders_shown(at);
        let mut kept = Vec::new();
        let mut waiting = Vec::new();
        // Files that waited for OCR go as at start, had it been able to run then.
        let waited = std::mem::take(&mut self.wait_for_ocr);
        // Asked for each file, until the answer is no.
        let mut ocr = true;
        let mut removed = 0;
        for (path, mut file) in std::mem::take(&mut self.files) {
            let bad = bad_content(&file.check);
            let own = file.check == SidecarCheck::Invalid
                && bunkos_own(at.library, at.db, &path, file.stamp);
            file.since_start |= start;
            if too_many || (keep_damaged && bad) {
                file.start_again();
            }
            let blocks = file.archive.is_some();
            let acts = own || (blocks && (bad || (unreadable(&file) && !too_many)));
            let cbz = file
                .archive
                .as_ref()
                .or_else(|| listing.archives.get(&path));
            let cbz = cbz.cloned();
            let cbz = cbz.as_deref();
            let acted = match (&file.archive, listing.closed(&path)) {
                // Damaged, and it may hold corrections: kept where it is.
                (None, _) if file.check == SidecarCheck::Invalid && !own => {
                    kept.push((shown(at, &path), "damaged".to_string()));
                    Err(String::new())
                }
                (_, Some(e)) if bad || unreadable(&file) => {
                    Err(format!(", and a folder above it cannot be listed ({e})"))
                }
                _ if bad && keep_damaged => Err(format!(
                    ". Bunko does not {} it while more than {MAX_UNREAD} OCR files or folders cannot be read (the log names them)",
                    if own { "delete" } else { "rename" }
                )),
                _ if !acts => Err(String::new()),
                _ => {
                    // It is there again soon, when it is being replaced.
                    if cbz.is_none() && file.waits == Some(Wait::Archive) {
                        file.start_again();
                    }
                    let start = start || (waited && file.since_start);
                    file.waits = None;
                    if let Some(why) = cbz.and_then(|cbz| file.waits_for_archive(&path, cbz)) {
                        file.waits = Some(Wait::Archive);
                        if !blocks {
                            waiting.push((shown(at, &path), format!("damaged{why}")));
                        }
                        Err(why)
                    } else {
                        ocr = ocr && (at.ocr)();
                        if ocr {
                            file.lacks = None;
                        } else {
                            file.waits = Some(Wait::Ocr);
                            self.wait_for_ocr |= file.time_has_come(file.since_start);
                        }
                        match cbz {
                            _ if !ocr => Err(format!(
                                ". Bunko {} it once OCR can run: this server runs none now, and no processor is connected",
                                if own { "deletes" } else { "renames" }
                            )),
                            Some(cbz) if !own => self.set_aside(at, &path, &file, cbz, start),
                            _ => delete(at, &path, &file, cbz, start),
                        }
                    }
                }
            };
            let Err(more) = acted else {
                removed += usize::from(own);
                continue;
            };
            // Above the limit those that cannot be read have a notice of their own.
            let shown_above = too_many && unreadable(&file);
            if let (Some(why), Some(_), false) = (trouble(&file.check), &file.archive, shown_above)
            {
                blocking.insert(shown(at, &path), why + &more);
            }
            self.files.insert(path, file);
        }
        let above = too_many.then(|| too_many_unread(closed, unread));
        self.problems = above.into_iter().chain(blocking_files(blocking)).collect();
        self.problems.extend(kept_files(&kept));
        self.problems.extend(waiting_files(&waiting));
        self.problems.extend(self.renamed_files(at));
        removed
    }

    /// One look at a connected folder or cloud library: folders that take a file's name,
    /// and the main files the metadata pass could not use, each read once per size and
    /// time. Opening a file there can mean a download, so no other is: not the layers,
    /// nor the main file of a volume the pass does not know (it knows
    /// `<Series>/<Volume>.cbz`). They are shown, never renamed or deleted.
    pub fn report(&mut self, at: &At) {
        let main = enabled_generations(at.rows).any(|r| r.primary);
        let entries = match at.db.filter(|_| main) {
            Some(db) => db.entries_without_their_sidecar().unwrap_or_else(|e| {
                warn!("could not list the sidecars the metadata pass could not use: {e}");
                Vec::new()
            }),
            None => Vec::new(),
        };
        let mut last = std::mem::take(&mut self.files);
        let mut blocking = Listing::of(at).folders_shown(at);
        for (volume, sidecar_key) in entries {
            // `<name>:<size>:<time>` (`compiler::sidecar_stat_key`).
            let Some(name) = sidecar_key.rsplitn(3, ':').nth(2) else {
                continue;
            };
            let path = at.library.join(volume).with_file_name(name);
            if is_companion(name) || fsutil::frozen_path(at.library, &path).is_some() {
                continue;
            }
            let last = last.remove(&path);
            // One that had a trouble at the last look is told of by `judge`.
            let known = last
                .as_ref()
                .map(|f| (f.stamp, trouble(&f.check).is_some()));
            let file = again_unless(last, at, &path, |f| !unreadable(f));
            // Its volume is not listed now, and keeps its entry.
            if file.check == SidecarCheck::Gone {
                continue;
            }
            // The pass could not use it, but it can be used now.
            if file.check == SidecarCheck::Valid
                && known.is_none_or(|(stamp, troubled)| !troubled && stamp != file.stamp)
            {
                (at.changed)(&path);
            }
            if let Some(why) = trouble(&file.check) {
                blocking.insert(shown(at, &path), why);
            }
            self.files.insert(path, file);
        }
        self.problems = blocking_files(blocking).into_iter().collect();
    }

    /// Every sidecar at start; later the blockers, and what an earlier look found damaged
    /// or could not read. A damaged file that blocks nothing, or that waits for its archive
    /// or for OCR, is read once an hour from the fourth look on.
    fn read_sidecars(&mut self, at: &At, listing: &mut Listing, start: bool, hourly: bool) {
        let mut last = std::mem::take(&mut self.files);
        for path in std::mem::take(&mut listing.sidecars) {
            let archive = listing.blockers.remove(&path);
            let was = last.remove(&path);
            let bad =
                |f: &File| matches!(f.check, SidecarCheck::Invalid | SidecarCheck::Unreadable(_));
            if !start && archive.is_none() && !was.as_ref().is_some_and(bad) {
                continue;
            }
            let stays = |f: &File| bad_content(&f.check) && f.looks >= TRIES;
            let waits = |f: &File| archive.is_none() || f.waits.is_some();
            let known = |f: &File| !hourly && stays(f) && waits(f);
            let file = again_unless(was, at, &path, known);
            if file.check == SidecarCheck::Gone {
                continue;
            }
            self.files.insert(path, File { archive, ..file });
        }
        self.files.extend(listing.not_given(last));
    }

    /// The renamed files, found by name; read when `again`, new or changed.
    fn read_renamed(&mut self, at: &At, listing: &mut Listing, again: bool) {
        let mut last = std::mem::take(&mut self.renamed);
        for path in std::mem::take(&mut listing.renamed) {
            let last = last.remove(&path);
            let reason = last.as_ref().map(|l| l.for_content);
            let mut file = again_unless(last, at, &path, |_| !again);
            file.for_content = reason.unwrap_or(file.for_content);
            if file.check != SidecarCheck::Gone {
                self.renamed.insert(path, file);
            }
        }
        self.renamed.extend(listing.not_given(last));
    }

    /// Rename a blocker once its time has come. `Err`: what the page says besides.
    fn set_aside(
        &mut self,
        at: &At,
        path: &Path,
        file: &File,
        cbz: &Path,
        start: bool,
    ) -> Result<(), String> {
        let renamed = self.renamed.values();
        let unread = renamed.filter(|f| unreadable(f) || !f.for_content);
        if !bad_content(&file.check) && unread.count() >= MAX_UNREAD {
            return Err(format!(
                ". Bunko does not rename it while {MAX_UNREAD} renamed files that it could not read, or that are whole again, are in the library"
            ));
        }
        let later = || Err(". Bunko renames it if this stays so".to_string());
        if !file.time_has_come(start) {
            return later();
        }
        let renamed = take_away(at, path, file, Some(cbz), || {
            if file.check == SidecarCheck::BadCharacters {
                keep_volume_id(at, path, cbz);
            }
            rename(at, path, file.stamp)
        });
        match renamed {
            Ok(Some(to)) => {
                let (from, to_name) = (path.display(), to.display());
                let why = trouble(&file.check).unwrap_or_default();
                warn!("Renamed a sidecar that cannot be used: {from} -> {to_name}: {why}");
                if let Some(first) = self.renamed_before(&to, file)
                    && fs::remove_file(&to).is_ok()
                {
                    let first = first.display();
                    info!("Removed {to_name}: {first} is the same file, renamed before");
                    return Ok(());
                }
                let check = file.check.clone();
                self.renamed.insert(
                    to,
                    File {
                        check,
                        archive: None,
                        waits: None,
                        lacks: None,
                        ..*file
                    },
                );
                Ok(())
            }
            Ok(None) => later(),
            Err(e) => {
                if start || file.looks == TRIES {
                    let path = path.display();
                    warn!("Failed to rename a sidecar that cannot be used, {path}: {e}");
                }
                Err(format!(" and cannot be renamed ({})", said(&e.to_string())))
            }
        }
    }

    /// The file renamed before that had the name of `to` and has its content, byte for byte.
    /// Whatever puts a bad file back again and again (a mirror) would else add a copy of it
    /// with every run.
    fn renamed_before(&self, to: &Path, file: &File) -> Option<&Path> {
        if !bad_content(&file.check) {
            return None;
        }
        let name = |p: &Path| p.file_name().and_then(OsStr::to_str).map(str::to_owned);
        let new = name(to)?;
        let size = |f: &File| f.stamp.map(|(size, _)| size);
        let same = |path: &Path| matches!((fs::read(path), fs::read(to)), (Ok(a), Ok(b)) if a == b);
        // A link holds nothing itself, and may lead to `to`.
        let link = |p: &Path| fs::symlink_metadata(p).map_or(true, |m| m.is_symlink());
        let mut renamed = self.renamed.iter();
        let first = renamed.find(|(path, f)| {
            // [`rename`] took a free name: one listed as that has gone since, and the disk
            // may give `to` for it, in any spelling.
            let other = |n: &String| fold_name(n) != fold_name(&new) && same_before(n, &new);
            path.parent() == to.parent()
                && size(f) == size(file)
                && name(path).as_ref().is_some_and(other)
                && (!link(path) || link(to))
                && same(path)
        });
        first.map(|(path, _)| path.as_path())
    }

    fn renamed_files(&self, at: &At) -> Option<Value> {
        let files: Vec<(String, String)> = self
            .renamed
            .iter()
            .map(|(path, file)| {
                let state = match trouble(&file.check) {
                    // What its new name says.
                    Some(why) if unreadable(file) || bad_content(&file.check) => why,
                    Some(why) => format!("can be read again, but is {why}"),
                    None => "can be read again".into(),
                };
                (shown(at, path), state)
            })
            .collect();
        let (text, keeps) = match files.len() {
            0 => return None,
            1 => (
                "1 OCR file could not be used, so Bunko renamed it".to_string(),
                "Any corrections are in the renamed file only. Bunko never deletes it or puts it back. To put it back",
            ),
            n => (
                format!("{n} OCR files could not be used, so Bunko renamed them"),
                "Any corrections are in the renamed files only. Bunko never deletes them or puts them back. To put one back",
            ),
        };
        let begins = |p: &PathBuf| p.file_name()?.to_str()?.chars().next();
        let cut = if self.renamed.keys().any(|p| begins(p) == Some(CUT)) {
            " If a name begins with “…” in place of its beginning, it was too long: put its beginning back too."
        } else {
            ""
        };
        let hint = format!(
            "OCR can make this text again. {keeps} once it is repaired, move the new file out of the library and take {SUFFIX} off its name.{cut}\n{}",
            named(&files)
        );
        Some(json!({"kind": "ocr-files-renamed", "severity": "warn", "text": text, "hint": hint}))
    }
}

/// The names a look goes by, from one listing of each folder.
#[derive(Default)]
struct Listing {
    sidecars: Vec<PathBuf>,
    /// Each blocker with its archive.
    blockers: HashMap<PathBuf, PathBuf>,
    /// Each sidecar that has an archive, with that.
    archives: HashMap<PathBuf, PathBuf>,
    /// Folders that take the name of a file an enabled model still has to write.
    folders: Vec<PathBuf>,
    renamed: Vec<PathBuf>,
    /// The folders that could not be listed to the end, with the error. OCR goes by the
    /// names they did give, so those are judged and shown; but nothing in them is renamed
    /// or deleted, as a better file or another spelling may be missing.
    closed: Vec<(PathBuf, String)>,
}

impl Listing {
    fn of(at: &At) -> Self {
        let rows: Vec<&Generation> = enabled_generations(at.rows).collect();
        let mut out = Self::default();
        out.add(at.library, true, &rows);
        out.sidecars.sort();
        out
    }

    fn add(&mut self, dir: &Path, top: bool, rows: &[&Generation]) {
        let (entries, groups, failed) = fsutil::listed_groups_so_far(dir, top);
        // One moved or deleted since its parent was listed is no trouble.
        if let Some(e) = failed.filter(|e| e.kind() != io::ErrorKind::NotFound) {
            let e = said(&e.to_string()).to_string();
            self.closed.push((dir.to_path_buf(), e));
        }
        let of_kind = |dir: bool| entries.iter().filter(move |(_, d)| *d == dir);
        let files: Vec<&str> = of_kind(false).map(|(n, _)| n.as_str()).collect();
        let folder = Folder::new(&files);
        let taking: Vec<(String, &String)> = of_kind(true)
            .filter(|(n, _)| split_mokuro(n).is_some())
            .map(|(n, _)| (fold_name(n), n))
            .collect();
        for (name, is_dir) in &entries {
            if groups.is_frozen(name) || (!is_dir && is_companion(name)) {
                continue;
            }
            let path = dir.join(name);
            if *is_dir {
                self.add(&path, false, rows);
            } else if split_mokuro(name).is_some() {
                if let Some(cbz) = folder.display_archive(name) {
                    self.archives.insert(path.clone(), dir.join(cbz));
                }
                self.sidecars.push(path);
            } else if name_before(name).is_some() {
                self.renamed.push(path);
            } else if sidecar::is_cbz_name(name) && !name.starts_with(fs::CASE_RENAME_PREFIX) {
                for row in rows {
                    if let Some(file) = owed::done_by(name, row, &folder) {
                        self.blockers.insert(dir.join(file), path.clone());
                        continue;
                    }
                    // Nothing is owed while a folder has this name, or the main file's.
                    for suffix in [".mokuro", &row.sidecar_suffix()] {
                        let plain = fold_name(&format!("{}{suffix}", sidecar::py_stem(name)));
                        let gz = format!("{plain}.gz");
                        let taking = taking.iter().filter(|(f, _)| *f == plain || *f == gz);
                        self.folders.extend(taking.map(|(_, n)| dir.join(n)));
                    }
                }
            }
        }
    }

    /// Why the folder of `path`, or one above it, could not be listed.
    fn closed(&self, path: &Path) -> Option<&str> {
        let above = |(dir, _): &&(PathBuf, String)| path.starts_with(dir);
        self.closed.iter().find(above).map(|(_, e)| e.as_str())
    }

    /// Those of `last` (what an earlier look found and this one did not come by) that a
    /// folder did not give because its listing failed: they are not gone.
    fn not_given(&self, mut last: BTreeMap<PathBuf, File>) -> BTreeMap<PathBuf, File> {
        last.retain(|path, _| self.closed(path).is_some());
        last
    }

    /// The folders that take a file's name, as [`blocking_files`] has them.
    fn folders_shown(&self, at: &At) -> BTreeMap<String, String> {
        let why = trouble(&SidecarCheck::Folder).unwrap_or_default();
        let folders = self.folders.iter();
        folders.map(|p| (shown(at, p), why.clone())).collect()
    }
}

/// A system's own folder (`.Trashes`, `.Spotlight-V100`), which no permission opens.
fn is_hidden(dir: &Path) -> bool {
    let name = dir.file_name().and_then(|n| n.to_str());
    name.is_some_and(|n| n.starts_with('.'))
}

/// `last` while `path` keeps its size and time and `keep` allows it, else [`judge`].
fn again_unless(last: Option<File>, at: &At, path: &Path, keep: impl Fn(&File) -> bool) -> File {
    match last {
        Some(f) if keep(&f) && f.stamp == stamp_at(path) => f,
        last => judge(at, path, last.as_ref()),
    }
}

/// What `path` is now. A file that was read whole and is not damaged is only opened while
/// it keeps its size and time.
fn judge(at: &At, path: &Path, last: Option<&File>) -> File {
    let (check, stamp) = match (fs::metadata(path), last) {
        (Ok(meta), _) if meta.is_dir() => (SidecarCheck::Folder, Some(stamp_of(&meta))),
        // Never opened: a named pipe would hold the look for good.
        (Ok(meta), _) if !meta.is_file() => (SidecarCheck::NotOcr, Some(stamp_of(&meta))),
        (Ok(meta), Some(last))
            if last.stamp == Some(stamp_of(&meta))
                && !unreadable(last)
                && !bad_content(&last.check)
                && fs::File::open(path).is_ok() =>
        {
            (last.check.clone(), last.stamp)
        }
        _ => read_now(at, path),
    };
    if last.is_none_or(|l| l.check != check) {
        log(path, &check);
    }
    // A permission that was given back is no change a watcher sees.
    if check == SidecarCheck::Valid && last.is_some_and(|l| trouble(&l.check).is_some()) {
        (at.changed)(path);
    }
    let same = last.filter(|l| l.found(&check, stamp));
    File {
        looks: 1 + same.map_or(0, |l| l.looks),
        since_start: same.is_some_and(|l| l.since_start),
        for_content: bad_content(&check),
        check,
        stamp,
        archive: None,
        waits: last.and_then(|l| l.waits),
        lacks: None,
    }
}

/// What reading `path` gives now, a link without a target told from a file that is gone.
fn read_now(at: &At, path: &Path) -> (SidecarCheck, Option<Stamp>) {
    match (at.check)(path) {
        (SidecarCheck::Gone, _) if fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) => {
            let why = "a link without a target".to_string();
            (SidecarCheck::Unreadable(why), stamp_at(path))
        }
        (check, stamp) => (check, stamp.or_else(|| stamp_at(path))),
    }
}

/// The size and time of the file at `path`, or of a link whose target cannot be asked.
fn stamp_at(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).or_else(|_| fs::symlink_metadata(path));
    meta.ok().map(|m| stamp_of(&m))
}

/// Unchanged for [`SETTLED`], and not dated in the future.
fn settled((_, mtime_ns): Stamp) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128);
    now - mtime_ns >= SETTLED.as_nanos() as i128
}

/// Delete a damaged file of Bunko's own once its time has come. `Err`: as
/// [`Looks::set_aside`].
fn delete(
    at: &At,
    path: &Path,
    file: &File,
    cbz: Option<&Path>,
    start: bool,
) -> Result<(), String> {
    let later = || Err(". Bunko deletes it if this stays so".to_string());
    if !file.time_has_come(start) {
        return later();
    }
    match take_away(at, path, file, cbz, || remove(at, path, file.stamp)) {
        Ok(Some(())) => {
            info!("Removed corrupt mokuro sidecar: {}", path.display());
            Ok(())
        }
        Ok(None) => later(),
        Err(e) => {
            if start || file.looks == TRIES {
                warn!("Failed to remove corrupt sidecar {}: {e}", path.display());
            }
            Err(format!(" and cannot be deleted ({})", said(&e.to_string())))
        }
    }
}

/// The one step for both, a delete and a rename. The look may have read the file long
/// ago, and a share can give wrong bytes once: it is read again, and only what is found
/// again is acted on, while its volume's archive and OCR still allow it. Under the WebDAV
/// write lock no upload and no OCR install replaces the file between this and `act`; under
/// the archive's no DELETE of the volume comes while the file has another name.
/// `Ok(None)`: not now; a later look tries again.
fn take_away<T>(
    at: &At,
    path: &Path,
    file: &File,
    cbz: Option<&Path>,
    act: impl FnOnce() -> io::Result<Option<T>>,
) -> io::Result<Option<T>> {
    // The archive first, as everywhere.
    let _archive_guard = match cbz.map(|cbz| at.locks.try_lock(cbz)) {
        Some(None) => {
            info!(
                "Volume is being written, sidecar left for now: {}",
                path.display()
            );
            return Ok(None);
        }
        held => held,
    };
    let Some(_guard) = at.locks.try_lock(path) else {
        info!("Sidecar is being written, left for now: {}", path.display());
        return Ok(None);
    };
    let still = || {
        let (check, stamp) = read_now(at, path);
        file.found(&check, stamp)
            && cbz.is_none_or(|cbz| waits_for_archive(path, file, cbz).is_none())
            && (at.ocr)()
    };
    let changed =
        stamp_at(path) != file.stamp || fsutil::is_frozen_path(at.library, path)? || !still();
    let done = if changed { None } else { act()? };
    if done.is_none() {
        info!(
            "Sidecar left for now, something changed since it was read: {}",
            path.display()
        );
        return Ok(None);
    }
    if let (Some(db), Some(rel)) = (at.db, rel_of(at.library, path))
        && let Err(e) = db.forget_ocr_sidecar(&rel)
    {
        warn!("could not forget the provenance of {rel}: {e}");
    }
    (at.changed)(path);
    Ok(done)
}

/// Delete `path` by way of the name [`rename`] gives it, which tells whether it is still
/// the file that was read.
fn remove(at: &At, path: &Path, stamp: Option<Stamp>) -> io::Result<Option<()>> {
    let Some(away) = rename(at, path, stamp)? else {
        return Ok(None);
    };
    let removed = fs::remove_file(&away);
    if removed.is_err() {
        put_back(&away, path);
    }
    removed.map(Some)
}

/// Remember the id in a volume's main file that leaves its name, as when one is deleted over
/// WebDAV: the new text gets it. Readers keep the progress in the volume by it, and they
/// read past a character that is not UTF-8.
fn keep_volume_id(at: &At, path: &Path, cbz: &Path) {
    let id = || {
        let (stem, _) = split_mokuro(path.file_name()?.to_str()?)?;
        let volume = sidecar::py_stem(cbz.file_name()?.to_str()?);
        // A layer's id is not the volume's.
        if fold_name(stem) != fold_name(volume) {
            return None;
        }
        let bytes = sidecar::read_sidecar_bytes(path).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let text: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        let id = text.get("volume_uuid")?.as_str()?;
        (!id.contains(char::REPLACEMENT_CHARACTER)).then(|| id.to_string())
    };
    if let (Some(db), Some(volume), Some(id)) = (at.db, rel_of(at.library, cbz), id())
        && let Err(e) = db.remember_volume_uuid(&volume, &id)
    {
        warn!("could not remember the id of {volume}: {e}");
    }
}

/// Give a file the name back that [`rename`] took from it.
fn put_back(away: &Path, path: &Path) {
    if let Err(e) = rename_to_free(away, path) {
        let (path, away) = (path.display(), away.display());
        warn!("Failed to give a sidecar its name back, {away} -> {path}: {e}");
    }
}

/// Rename `from` to `to`, which was not there a moment ago; where the system can, never
/// over a file that is there by now (`AlreadyExists`).
fn rename_to_free(from: &Path, to: &Path) -> io::Result<()> {
    if bunko_remote::folder::rename_noreplace(from, to)? {
        return Ok(());
    }
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(_) => fs::rename(from, to),
    }
}

/// Give `path` the first name with [`SUFFIX`] that is free: its folder, listed to the end,
/// has it in no spelling, and asked for the name itself says there is no such file. A name
/// the disk has no room for loses its beginning ([`shorter`]).
///
/// Whoever writes there without WebDAV's lock (a share, a sync tool) may have put a good
/// file in its place since it was read: whatever has another size or time than `stamp`
/// goes back (`Ok(None)`).
fn rename(at: &At, path: &Path, stamp: Option<Stamp>) -> io::Result<Option<PathBuf>> {
    let dir = path.parent().unwrap_or_else(|| Path::new(""));
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    let mut suffix = SUFFIX.to_string();
    let mut n = 1;
    loop {
        let mut to = name.clone();
        to.push(&suffix);
        let fold = fold_name(&to.to_string_lossy());
        let to = path.with_file_name(to);
        // Listed under the lock: a name a client is writing counts as taken.
        if let Some(_guard) = at.locks.try_lock(&to) {
            let mut taken = false;
            for entry in fs::read_dir(dir)? {
                taken |= fold_name(&entry?.file_name().to_string_lossy()) == fold;
            }
            match fs::symlink_metadata(&to) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::InvalidFilename => {
                    name = shorter(&name).ok_or(e)?;
                    continue;
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                Err(_) if taken => {}
                Err(_) => match rename_to_free(path, &to) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                    Ok(()) if stamp_at(&to) == stamp => return Ok(Some(to)),
                    Ok(()) => {
                        put_back(&to, path);
                        return Ok(None);
                    }
                },
            }
        }
        n += 1;
        suffix = format!("{SUFFIX}-{n}");
    }
}

/// `name` without its first character, [`CUT`] in its place; `None` once nothing is left of
/// the volume's name.
fn shorter(name: &OsStr) -> Option<OsString> {
    let name = name.to_str()?;
    let mut rest = name.strip_prefix(CUT).unwrap_or(name).chars();
    rest.next()?;
    split_mokuro(rest.as_str())?;
    Some(format!("{CUT}{}", rest.as_str()).into())
}

/// Whether two renamed files had one name. Of a name that [`shorter`] cut only the end is
/// left, and how much of it depends on the number behind [`SUFFIX`].
fn same_before(a: &str, b: &str) -> bool {
    let (Some(a), Some(b)) = (name_before(a), name_before(b)) else {
        return false;
    };
    let ends = |cut: &str, whole: &str| {
        let end = cut.strip_prefix(CUT);
        end.is_some_and(|end| whole.strip_prefix(CUT).unwrap_or(whole).ends_with(end))
    };
    fold_name(a) == fold_name(b) || ends(a, b) || ends(b, a)
}

/// Why OCR could not read the volume either, `None` when its archive opens and has pages.
fn archive_trouble(cbz: &Path) -> Option<String> {
    match owed::read_page_suffixes(cbz) {
        Ok(PageSuffixes::Read(pages)) if !pages.is_empty() => None,
        Ok(PageSuffixes::Read(_)) => Some("it has no pages".into()),
        Ok(PageSuffixes::Unreadable) => Some("damaged".into()),
        Err(e) => Some(said(&e.to_string()).to_string()),
    }
}

/// What about the volume's archive keeps a file where it is, `None` when nothing does.
/// Without the archive OCR cannot make the text again. Nor can it make that of pages the
/// archive lacks ([`lacking`]).
fn waits_for_archive(path: &Path, file: &File, cbz: &Path) -> Option<String> {
    archive_unread(cbz).or_else(|| {
        let bad = bad_content(&file.check);
        bad.then(|| lacking(path, cbz).unwrap_or_else(Some))?
    })
}

const UNREAD: &str = ", and the volume's archive cannot be read either";

fn archive_unread(cbz: &Path) -> Option<String> {
    archive_trouble(cbz).map(|e| format!("{UNREAD} ({e})"))
}

/// The pages that the part of a damaged file that can still be read names and the archive
/// lacks: the file is all there is of their text, and a reader may still show it. `Err`:
/// what could not be read to tell.
fn lacking(path: &Path, cbz: &Path) -> Result<Option<String>, String> {
    let mut read = match page_names::read(path, sidecar::MAX_SIDECAR_BYTES) {
        Ok(read) => read,
        Err(e) => {
            let why = format!(" and cannot be read ({})", said(&e.to_string()));
            // That stays so while the file does.
            let too_large = e.kind() == io::ErrorKind::FileTooLarge;
            return if too_large { Ok(Some(why)) } else { Err(why) };
        }
    };
    let images = archive::reader_image_names(cbz).ok_or(UNREAD)?;
    let is_cover = archive::cover_names(cbz);
    read.names
        .retain(|name| !is_cover(&name.replace('\\', "/")));
    let about = match read.named {
        compat::Named::All => "",
        _ => "at least ",
    };
    let pages = match compat::count_missing_pages(&read.names, read.lost, &images, read.named) {
        0 => return Ok(None),
        1 => "1 page".to_string(),
        n => format!("{n} pages"),
    };
    Ok(Some(format!(
        ", and names {about}{pages} that the volume's archive does not have. Replace the archive with a complete one"
    )))
}

fn log(path: &Path, check: &SidecarCheck) {
    let path = path.display();
    match check {
        SidecarCheck::Valid | SidecarCheck::Gone => {}
        SidecarCheck::Unreadable(e) => warn!("Could not read sidecar, left alone: {path}: {e}"),
        SidecarCheck::Invalid | SidecarCheck::BadCharacters => {
            let why = trouble(check).unwrap_or_default();
            info!("Found a sidecar that cannot be used: {path}: {why}")
        }
        SidecarCheck::TooLarge => warn!(
            "Sidecar too large to check (over {} MiB inflated), left alone: {path}",
            sidecar::MAX_SIDECAR_BYTES / (1024 * 1024)
        ),
        SidecarCheck::NotOcr | SidecarCheck::Folder => {
            warn!("Sidecar is no OCR file, left alone: {path}")
        }
        SidecarCheck::Misnamed { .. } | SidecarCheck::Repairable(_) => {
            let why = trouble(check).unwrap_or_default();
            warn!("Sidecar can only be repaired by hand, left alone: {path}: {why}")
        }
    }
}

// --- what the admin reads ---------------------------------------------------------------

/// A path as the notices name it: below the library.
fn shown(at: &At, path: &Path) -> String {
    rel_of(at.library, path).unwrap_or_else(|| path.display().to_string())
}

/// A system error without its number.
fn said(e: &str) -> &str {
    e.split(" (os error")
        .next()
        .unwrap_or(e)
        .trim_end_matches('.')
}

/// What keeps Bunko from using a file, `None` when nothing does.
fn trouble(check: &SidecarCheck) -> Option<String> {
    Some(match check {
        SidecarCheck::Valid | SidecarCheck::Gone => return None,
        SidecarCheck::Unreadable(e) => format!("cannot be read ({})", said(e)),
        SidecarCheck::Invalid => "damaged".into(),
        SidecarCheck::BadCharacters => "has characters that are not UTF-8".into(),
        SidecarCheck::TooLarge => {
            format!(
                "larger than {} MiB",
                sidecar::MAX_SIDECAR_BYTES / (1024 * 1024)
            )
        }
        SidecarCheck::NotOcr => "not an OCR file".into(),
        SidecarCheck::Misnamed { gz: true } => {
            "compressed, but its name has no .gz (add .gz to the name)".into()
        }
        SidecarCheck::Misnamed { gz: false } => {
            "not compressed, but its name has .gz (take .gz off the name)".into()
        }
        SidecarCheck::Repairable(why) => (*why).into(),
        SidecarCheck::Folder => "a folder has this name".into(),
    })
}

/// `<file>: <state>.` of the first [`NAMED`] files, then how many more there are, each on
/// a line of its own (the page keeps the line breaks).
fn named(files: &[(String, String)]) -> String {
    let mut out: Vec<String> = files
        .iter()
        .take(NAMED)
        .map(|(file, state)| format!("{file}: {state}."))
        .collect();
    if files.len() > NAMED {
        out.push(format!("and {} more.", files.len() - NAMED));
    }
    out.join("\n")
}

fn blocking_files(files: BTreeMap<String, String>) -> Option<Value> {
    let files: Vec<(String, String)> = files.into_iter().collect();
    let (text, waits) = match files.len() {
        0 => return None,
        1 => (
            "1 file blocks OCR: Bunko cannot use it".to_string(),
            "OCR for it waits until the file is repaired or moved out of the library. It may hold corrections, so keep a copy before you delete it.",
        ),
        n => (
            format!("{n} files block OCR: Bunko cannot use them"),
            "OCR for them waits until the files are repaired or moved out of the library. They may hold corrections, so keep a copy before you delete them.",
        ),
    };
    let hint = format!("{waits}\n{}", named(&files));
    Some(json!({"kind": "ocr-files-blocking", "severity": "fail", "text": text, "hint": hint}))
}

/// The damaged files that may hold corrections and block nothing.
fn kept_files(files: &[(String, String)]) -> Option<Value> {
    let (text, what) = match files.len() {
        0 => return None,
        1 => (
            "1 damaged OCR file may hold corrections, so Bunko keeps it".to_string(),
            "It does not hold up OCR. Repair it, or move it out of the library.",
        ),
        n => (
            format!("{n} damaged OCR files may hold corrections, so Bunko keeps them"),
            "They do not hold up OCR. Repair them, or move them out of the library.",
        ),
    };
    let hint = format!("{what}\n{}", named(files));
    Some(json!({"kind": "ocr-files-kept", "severity": "warn", "text": text, "hint": hint}))
}

/// Bunko's own damaged files that block nothing and stay for their volume's archive
/// ([`waits_for_archive`]).
fn waiting_files(files: &[(String, String)]) -> Option<Value> {
    let (text, what) = match files.len() {
        0 => return None,
        1 => (
            "1 damaged OCR file waits for its volume's archive".to_string(),
            "It does not hold up OCR. Once the archive is whole and OCR can run, Bunko deletes it.",
        ),
        n => (
            format!("{n} damaged OCR files wait for their volumes' archives"),
            "They do not hold up OCR. Once the archives are whole and OCR can run, Bunko deletes them.",
        ),
    };
    let hint = format!("{what}\n{}", named(files));
    Some(json!({"kind": "ocr-files-kept", "severity": "warn", "text": text, "hint": hint}))
}

fn too_many_unread(closed: Vec<(String, String)>, files: Vec<(String, String)>) -> Value {
    let (what, folders) = if closed.is_empty() {
        ("OCR files", "")
    } else {
        ("OCR files and folders", ", as do folders")
    };
    let text =
        format!("More than {MAX_UNREAD} {what} cannot be read, so Bunko changes none of them");
    let hint = format!(
        "This is usually a wrong file permission, or a problem with the disk or network share. Repair the files or move them out of the library; at {MAX_UNREAD} or fewer Bunko goes on by itself. Renamed files count too while they cannot be read{folders}. First ones:\n{}",
        named(&[closed, files].concat())
    );
    json!({"kind": "ocr-files-blocking", "severity": "fail", "text": text, "hint": hint})
}
