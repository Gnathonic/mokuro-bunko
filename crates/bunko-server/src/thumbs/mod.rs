//! Library housekeeping that 0.5.2's OCR worker did beside OCR (spec ocr-ppocr-layout
//! §9, ocr-scheduling §5.1; `watcher.py` `_run_thumbnail_loop`,
//! `_remove_corrupt_sidecars`; `processor.py` `ensure_thumbnail`):
//!
//! * **Cover thumbnails.** Every poll interval (`ocr.poll_interval`, shared with the
//!   OCR scan) every `*.cbz` under the library that has neither `<stem>.webp` nor
//!   `<stem>.nocover` gets a cover. A cover beside an archive is never remade, however
//!   old: a client uploads a volume's cover before its archive, so a cover older than
//!   its archive is the usual case, and a volume is replaced by deleting it (which takes
//!   its cover and marker) and uploading it again. The cover made is the first name of
//!   the archive's plain sorted namelist with an image suffix, `ImageOps.contain(250×350, LANCZOS)`, lossy WebP
//!   q85 m6 (`bunko-thumb`). No image, a damaged archive or a missing member writes
//!   the `<stem>.nocover` marker. One cover at a time, on a blocking thread; the decode
//!   is capped ([`MAX_DECODE_BYTES`]) so a hostile "cover" cannot take a small host's
//!   memory. The file is written to a staging name and renamed (0.5.2 wrote it in
//!   place).
//!   A cover that does not decode is logged and, as in 0.5.2, gets no marker; unlike
//!   0.5.2 it is not retried every poll: it is remembered (by size and mtime) until
//!   the archive changes or the server restarts. The same holds for an archive that
//!   could not be opened or read.
//! * **Corrupt sidecars** are found by [`check_sidecar`]; what is done with them, and
//!   with those that cannot be read, is `ocr::unusable`'s. Valid is what the metadata
//!   pass can use (`bunko_library::sidecar::compile_sidecar`: Python's `json.load`, past
//!   one byte-order mark), and a text that can still be got out of a file by hand never
//!   gets it deleted.
//!
//! Neither pass enters a frozen case-variant group (`bunko_core::fold_groups`: its
//! members, the files rule 2 gives their archives, member folders) nor a series
//! spelled like a reader's per-user name; a cover or marker is written under the
//! WebDAV write locks of its archive and of its name.
//!
//! **A cloud library** (0.8 §8, D13, D14): covers are made as archives arrive (the
//! store's change events, plus one walk of its index at start and after a `Rescan`),
//! never by a periodic walk; there is no corrupt-sidecar sweep (report-only on
//! remote); and `.nocover` is not a file in the cloud but a local-only record,
//! [`NoCoverSet`], kept in `<base>/cloud/<store-id>/nocover.json` until the store's
//! durable `local_row` table offers `nocover` rows (it keeps only staging rows today).
//! A `.nocover` file a copied-in library brought is still honoured, except beside an
//! archive of JPEG XL pages (a build before 0.7.5 could not read those).
//! An archive an open case merge is moving gets its cover only after the merge (it
//! is looked at again every [`MERGE_RETRY`]): the merge moves the archive before its
//! cover, and a cover made in between would meet the moving one as a duplicate.
//!
//! **A cover never outlives its archive.** A reader renaming a volume moves its cover
//! first and the archive last; a cover made in between, from the archive still under
//! the old name, would be left beside nothing once the archive moves (and the reader
//! then takes it for a volume it does not have). So a cover this process made lately
//! ([`MADE_KEPT`]) goes with its archive: a file MOVE of the archive (DAV, or a move in
//! the cloud) takes it along to the new name, or removes it when the new name has a
//! cover already, and a deleted archive takes it too, as does one that a WebDAV MOVE
//! replaces. A WebDAV request does this before it answers; a change seen in the cloud,
//! just after, on one thread that runs these in order (never on the store's events
//! thread). A cover a client wrote, or replaced since, stays where it is (sidecars are
//! pinned on a MOVE). While a MOVE is on its way (from just before its rename until that
//! follow-up ran) the cover worker leaves the archive's new name alone, and looks at it
//! again after: a cover it made there would meet the one moving along.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_core::sidecar_names::split_mokuro;
use bunko_db::Database;
use bunko_store::{Durability, Mode, Origin, WriteIntent, fs};
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Suffixes a cover may have: `_extract_cover_image_data`'s (no `.avif`), plus JPEG XL.
pub const COVER_EXTENSIONS: [&str; 9] = [
    ".jpg", ".jpeg", ".png", ".gif", ".bmp", ".webp", ".tiff", ".tif", ".jxl",
];
/// Decode budget of one cover (pixel buffers).
pub const MAX_DECODE_BYTES: u64 = 192 * 1024 * 1024;
/// Largest cover member read into memory.
pub const MAX_MEMBER_BYTES: u64 = 64 * 1024 * 1024;
/// Longest cover side accepted.
pub const MAX_SIDE: u32 = 20_000;
/// How soon a cloud library looks again at an archive that a case merge was moving.
const MERGE_RETRY: Duration = Duration::from_secs(5);
/// How soon at one that another write had: that is over in a moment, mostly.
const WRITE_RETRY: Duration = Duration::from_secs(1);

/// How long a cover this process made follows its archive. A reader renaming a volume
/// moves what it listed before it began, the cover before the archive, so a cover made
/// since is one it does not know to move; a rename takes seconds, not minutes.
const MADE_KEPT: Duration = Duration::from_secs(10 * 60);

/// The longest a MOVE's notice keeps the cover worker off the archive's new name. The
/// notice is withdrawn as soon as the MOVE is over (its hook ran, or its rename
/// failed); this only bounds one that somehow never is.
const MOVING_KEPT: Duration = Duration::from_secs(10 * 60);

/// A case merge is moving `p` ([`crate::ocr::owed::merge_busy`]).
type Busy<'a> = &'a dyn Fn(&Path) -> bool;

/// The covers this process published lately: cover path -> (size, when). Its lock is
/// held from the archive's last check to the record, and by the archive's MOVE and
/// DELETE hooks, so a move lands either before the cover is published (no cover) or
/// after it is recorded (the hook takes it along). Beside them, the new names of the
/// archives a MOVE is bringing in ([`Moving`]).
#[derive(Default)]
pub struct MadeCovers(
    Mutex<HashMap<PathBuf, (u64, Instant)>>,
    Moving,
    /// The WebDAV write locks (the folded per-name lock a PUT and the OCR install
    /// take), once the server has set them ([`Thumbnails::set_locks`]).
    std::sync::OnceLock<crate::ocr::types::PathLocks>,
    /// The archives another write held when their cover's turn came, or replaced since they
    /// were read: the pass that makes the covers hands them back for a later one.
    Mutex<Vec<PathBuf>>,
);

/// A write lock on a cover or marker name could not be had: a WebDAV write holds it.
struct NameHeld;

/// The new names of the archives a MOVE is bringing in, from just before the rename
/// until the move's cover hook ran (or the rename failed). The archive is under its
/// new name before that hook runs, and the store may already have announced it there
/// (a cloud library's rename emits the change before it returns), which wakes the
/// cover worker: a cover made then would meet the one the hook moves along, and on a
/// cloud library one of the two nodes would be lost. So the worker passes such a name
/// over and is sent back to it once the move is over (the hook may have brought no
/// cover). Its locks are leaves: nothing is taken while one is held, so the store's
/// events thread may take them, and the cover lock may be held around them.
#[derive(Default)]
struct Moving {
    names: Mutex<HashMap<PathBuf, MovingName>>,
    /// Looks at an archive again: a cloud library's cover loop
    /// ([`Thumbnails::spawn_remote`]). Locally the next scan does.
    again: Mutex<Option<Again>>,
}

type Again = Arc<dyn Fn(PathBuf) + Send + Sync>;

/// One new name being moved to, keyed like a cover record ([`MadeCovers::key`]).
struct MovingName {
    /// Moves to it still on their way.
    moves: usize,
    /// The cover worker came for it meanwhile, or the move's hook gave its cover up.
    passed: bool,
    /// An archive was there before.
    replaces: bool,
    since: Instant,
}

impl Moving {
    /// `cbz` is the new name of an archive a MOVE is bringing in: the cover worker
    /// passes it over, and is sent back to it when the move is over. Called after the
    /// archive was found there: the MOVE registered before its rename began.
    fn passes_over(&self, cbz: &Path) -> bool {
        if self.names.lock().is_empty() {
            return false;
        }
        let key = MadeCovers::key(cbz);
        match self.names.lock().get_mut(&key) {
            Some(n) if n.since.elapsed() < MOVING_KEPT => {
                n.passed = true;
                true
            }
            _ => false,
        }
    }
}

/// A MOVE's notice ([`MadeCovers::moving`]): withdrawn when dropped, and then the cover
/// worker is sent back to the archive if it came for it meanwhile or the move's hook gave
/// its cover up.
pub struct MoveGuard {
    made: Arc<MadeCovers>,
    key: PathBuf,
    to: PathBuf,
}

impl Drop for MoveGuard {
    fn drop(&mut self) {
        let passed = {
            let mut names = self.made.1.names.lock();
            match names.get_mut(&self.key) {
                Some(n) if n.moves > 1 => {
                    n.moves -= 1;
                    false
                }
                Some(_) => names.remove(&self.key).is_some_and(|n| n.passed),
                None => false,
            }
        };
        let again = self.made.1.again.lock().clone();
        if passed && let Some(again) = again {
            again(self.to.clone());
        }
    }
}

impl MadeCovers {
    /// The WebDAV write lock on `path` (folded: every spelling of the name), so a cover
    /// or marker is never written while a client writes that name in any spelling.
    /// `Ok(None)` when no locks were set (a test, a tool).
    fn write_lock(&self, path: &Path) -> Result<Option<Box<dyn Send>>, NameHeld> {
        match self.2.get() {
            None => Ok(None),
            Some(locks) => locks.try_lock(path).map(Some).ok_or(NameHeld),
        }
    }

    /// The WebDAV write lock on the archive `cbz`, asked for before that of the file to
    /// write beside it: a DELETE of the volume always holds the archive's, but not always
    /// that file's. Held for the write itself only, after another look at the archive, and
    /// never waited for: whoever has it can be waiting for the cover lock. When another
    /// write has it, the archive gets its turn later.
    fn lock_archive(&self, cbz: &Path) -> Result<Option<Box<dyn Send>>, NameHeld> {
        self.write_lock(cbz)
            .inspect_err(|_| self.3.lock().push(cbz.to_path_buf()))
    }

    /// No other write has the archive, or not for long: a new one is announced while its
    /// upload still holds it. Nothing is held here.
    fn archive_free(&self, cbz: &Path) -> bool {
        for _ in 0..20 {
            if self.write_lock(cbz).is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.lock_archive(cbz).is_ok()
    }

    /// The archive `cbz` is the one that was read, by its stamp. Another one in its place
    /// gets its turn later, like one that another write has.
    fn is_still(&self, cbz: &Path, read: Stamp) -> bool {
        let now = stamp(cbz);
        if now.is_some_and(|now| now != read) {
            self.3.lock().push(cbz.to_path_buf());
        }
        now == Some(read) && !fs::is_removed(cbz)
    }

    /// The record of `cover` is kept under its folder as the disk names it, plus its
    /// name. The cover worker finds archives under the library root as configured; a
    /// WebDAV MOVE or DELETE names them under the root bunko-dav canonicalized. The two
    /// differ on Windows always (the `\\?\` final path, 8.3 names expanded) and on any
    /// host whose root goes through a link (macOS temp folders: `/var` is
    /// `/private/var`): keyed as given, the hook never found the cover it made. A cloud
    /// library's paths are mount paths, one spelling already, and are kept as given
    /// (so no store lookup runs under the lock).
    fn key(cover: &Path) -> PathBuf {
        if bunko_store::store_for(cover).is_some_and(|s| s.caps().remote) {
            return cover.to_path_buf();
        }
        match (cover.parent(), cover.file_name()) {
            (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => {
                fs::canonicalize(dir).map_or_else(|_| cover.to_path_buf(), |d| d.join(name))
            }
            _ => cover.to_path_buf(),
        }
    }

    /// Forget the covers made longer ago than [`MADE_KEPT`].
    fn prune(made: &mut HashMap<PathBuf, (u64, Instant)>) {
        made.retain(|_, (_, at)| at.elapsed() < MADE_KEPT);
    }

    /// The cover made for `cbz`, now gone, and its size, if it is still the one made
    /// (by size): its record is taken. `None` while the archive is there (a replaced
    /// one), and for a folder (`Series/` is not the archive `Series.cbz`).
    fn take_left(
        made: &mut HashMap<PathBuf, (u64, Instant)>,
        cbz: &Path,
    ) -> Option<(PathBuf, u64)> {
        Self::prune(made);
        if !is_cbz(cbz) {
            return None;
        }
        let cover = cover_path(cbz)?;
        let key = Self::key(&cover);
        // Still listed under exactly this name (an archive replaced, not gone). A listing,
        // not a lookup: after a case-only rename the old name still opens on a
        // case-insensitive disk.
        if !made.contains_key(&key) || listed_exactly(cbz) {
            return None;
        }
        let (size, _) = made.remove(&key)?;
        fs::metadata(&cover)
            .is_ok_and(|m| m.is_file() && m.len() == size)
            .then_some((cover, size))
    }

    /// A MOVE is about to bring an archive in under `to`: until the guard is dropped the
    /// cover worker leaves `to` alone ([`Moving`]). Never waits for the cover lock (the
    /// store's events thread calls it).
    pub fn moving(self: &Arc<Self>, to: &Path) -> MoveGuard {
        let key = Self::key(to);
        let replaces = fs::is_file(to);
        let now = Instant::now();
        let mut names = self.1.names.lock();
        names.retain(|_, n| now.duration_since(n.since) < MOVING_KEPT);
        let n = names.entry(key.clone()).or_insert(MovingName {
            moves: 0,
            passed: false,
            replaces: false,
            since: now,
        });
        n.moves += 1;
        n.replaces |= replaces;
        n.since = now;
        drop(names);
        MoveGuard {
            made: self.clone(),
            key,
            to: to.to_path_buf(),
        }
    }

    /// When `cover` is one this process made and is still as made (by size), it is
    /// removed and its record taken; anything else stays. On a cloud library a removal
    /// cancels the cover's upload if it has not left, and waits out one on its way (then
    /// deletes what it left): the name is free when it returns.
    fn remove_own(made: &mut HashMap<PathBuf, (u64, Instant)>, cover: &Path) {
        let key = Self::key(cover);
        let Some(&(size, _)) = made.get(&key) else {
            return;
        };
        if !fs::metadata(cover).is_ok_and(|m| m.is_file() && m.len() == size) {
            return;
        }
        match fs::remove_file(cover) {
            Ok(()) => {
                made.remove(&key);
            }
            Err(e) => warn!(
                "could not replace the cover {} with the one of the archive moved there: {e}",
                cover.display()
            ),
        }
    }

    /// The archive `from` was moved to `to`: the cover made for it goes along, or goes
    /// when `to` has a cover already (the reader moved its own there first). A case
    /// merge moves covers itself.
    ///
    /// A cover at `to` that this process made gives way to the one moving along: the
    /// move replaced an archive Bunko had covered, or (a move seen in the cloud, whose
    /// notice comes only as its hooks run) the cover worker, woken by the archive's
    /// arrival under `to`, covered it first. Either way that cover is Bunko's, not the
    /// reader's: on a cloud library keeping it deleted the node the reader knew and
    /// uploaded the same picture again as a new one, and a replaced archive's cover
    /// would stay beside the archive moved over it. For a WebDAV MOVE the worker never
    /// covers `to` before this hook ran ([`Moving`]).
    ///
    /// Called under the write locks of the MOVE, so no DELETE of `to` comes in between.
    pub fn archive_moved(&self, from: &Path, to: &Path) {
        self.cover_follows(from, to, None);
    }

    /// [`Self::archive_moved`] for a move seen in the cloud, which has no locks: the
    /// archive's is taken here, and the archive looked at again under it: `moved` is its
    /// stamp as the move was told of. Another write that keeps it, or another archive in its
    /// place, has the cover made again later.
    fn archive_moved_in_the_cloud(&self, from: &Path, to: &Path, moved: Option<Stamp>) {
        self.archive_free(to);
        self.cover_follows(from, to, Some(moved));
    }

    /// `moved`: with the archive's lock, and only for the archive of this stamp.
    fn cover_follows(&self, from: &Path, to: &Path, moved: Option<Option<Stamp>>) {
        if crate::ocr::owed::merge_busy(from) || crate::ocr::owed::merge_busy(to) {
            return;
        }
        let mut made = self.0.lock();
        let Some((cover, size)) = Self::take_left(&mut made, from) else {
            // No cover was made for it yet. One that Bunko made at `to` is of the archive it
            // replaced. (After a move seen in the cloud it can be this archive's already.)
            if moved.is_none()
                && self.replaces(to)
                && let Some(replaced) = cover_path(to)
                && let Ok(_guard) = self.write_lock(&replaced)
            {
                Self::remove_own(&mut made, &replaced);
                self.look_again(to);
            }
            return;
        };
        let archive = moved.map_or(Ok(None), |_| self.write_lock(to));
        if archive.is_err() || moved.is_some_and(|m| m.is_none() || stamp(to) != m) {
            return self.give_up(&cover, to);
        }
        // The cover `to` may have, as Bunko writes it (the listed spelling, else the
        // archive's): none when every listed spelling is another archive's (a hidden
        // case variant's own cover). Then the made cover goes: a second spelling is
        // never made beside that file.
        let Some(dest) = bunko_library::sidecar::sibling(to, ".webp") else {
            return self.give_up(&cover, to);
        };
        // A case-only rename (`vol 1.cbz` to `Vol 1.cbz`): the cover is the one the new
        // name resolves to. It is respelled like the archive, never removed.
        if dest == cover || fs::same_file(&cover, &dest) {
            let respelled = bunko_library::sidecar::with_suffix(to, ".webp");
            let at = if respelled != cover && fs::rename(&cover, &respelled).is_ok() {
                respelled
            } else {
                cover
            };
            made.insert(Self::key(&at), (size, Instant::now()));
            return;
        }
        // The name is taken under the WebDAV write lock of the cover's name, every
        // spelling (as a cover is published): a client's PUT of it in any spelling cannot
        // interleave. Held, a client is writing that cover, and the client's wins.
        let Ok(_guard) = self.write_lock(&dest) else {
            return self.give_up(&cover, to);
        };
        // A cover Bunko made at `to`, still as made, gives way; under the lock the name
        // is looked up again from the listing (one listed since is the cover's name).
        Self::remove_own(&mut made, &dest);
        let dest = bunko_library::sidecar::sibling(to, ".webp");
        if let Some(dest) = dest
            && !listed_exactly(&dest)
        {
            match fs::rename(&cover, &dest) {
                Ok(()) => {
                    made.insert(Self::key(&dest), (size, Instant::now()));
                    return;
                }
                Err(e) => warn!(
                    "could not move the cover {} along with its archive: {e}",
                    cover.display()
                ),
            }
        }
        self.give_up(&cover, to);
    }

    /// The made cover of an archive moved to `to` cannot go along: it goes, and the cover
    /// worker looks at `to` once the move is over, in case that leaves it without one.
    /// A client still writing the cover's name then keeps the worker off, as ever.
    fn give_up(&self, cover: &Path, to: &Path) {
        if let Err(e) = fs::remove_file(cover) {
            warn!(
                "could not remove the cover of a moved archive {}: {e}",
                cover.display()
            );
        }
        self.look_again(to);
    }

    /// The move to `to` replaces another archive.
    fn replaces(&self, to: &Path) -> bool {
        let key = Self::key(to);
        self.1.names.lock().get(&key).is_some_and(|n| n.replaces)
    }

    /// The cover worker looks at `to` once the move there is over.
    fn look_again(&self, to: &Path) {
        let key = Self::key(to);
        if let Some(n) = self.1.names.lock().get_mut(&key) {
            n.passed = true;
        }
    }

    /// Archives a DELETE or MOVE took away: the covers made for them go too.
    pub fn archives_removed(&self, paths: &[PathBuf]) {
        self.archives_removed_with(paths, &|| {});
    }

    /// [`Self::archives_removed`], calling `before_remove` between the look at a cover
    /// and its removal (tests land a MOVE there).
    fn archives_removed_with(&self, paths: &[PathBuf], before_remove: &dyn Fn()) {
        for cbz in paths {
            if crate::ocr::owed::merge_busy(cbz) {
                continue;
            }
            // Held until the file is gone: a MOVE may bring another archive in under this
            // name meanwhile, and its hook takes a cover without a record for the reader's.
            let mut made = self.0.lock();
            let Some((cover, _)) = Self::take_left(&mut made, cbz) else {
                continue;
            };
            before_remove();
            if let Err(e) = fs::remove_file(&cover) {
                warn!(
                    "could not remove the cover of a removed archive {}: {e}",
                    cover.display()
                );
            }
        }
    }
}

/// `p`'s folder lists exactly its name.
fn listed_exactly(p: &Path) -> bool {
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
        return false;
    };
    match fs::read_dir(dir) {
        Ok(entries) => entries.flatten().any(|e| e.file_name() == name),
        // Unlistable: an archive that opens is there.
        Err(_) => fs::exists(p),
    }
}

/// A `.cbz` name, in any spelling.
fn is_cbz(p: &Path) -> bool {
    p.file_name()
        .is_some_and(|n| bunko_library::sidecar::is_cbz_name(&n.to_string_lossy()))
}

/// `<stem>.webp` as the folder lists it for the archive (`V.WEBP`;
/// [`bunko_library::sidecar::cover_path`]), `None` when it lists none: whether a cover
/// is there is decided from the listing, never by opening a built name a host might
/// resolve to another spelling. For reads only: every writer asks
/// [`bunko_library::sidecar::sibling`] itself and writes nothing on `None`.
pub fn cover_path(cbz: &Path) -> Option<PathBuf> {
    bunko_library::sidecar::cover_path(cbz)
}

/// `<stem>.nocover` as the folder lists it for the archive: a cover was looked for
/// and there is none. `None` when no marker is listed for it (as [`cover_path`]).
pub fn nocover_path(cbz: &Path) -> Option<PathBuf> {
    bunko_library::sidecar::nocover_marker_path(cbz)
}

/// `needs_thumbnail`.
pub fn needs_thumbnail(cbz: &Path) -> bool {
    needs_thumbnail_with(cbz, None)
}

/// [`needs_thumbnail`], with a cloud library's local `.nocover` records.
pub fn needs_thumbnail_with(cbz: &Path, nocover: Option<&NoCoverSet>) -> bool {
    fs::is_file(cbz)
        && is_cbz(cbz)
        // Shadowed by another spelling of itself, or its cover's name is another
        // volume's: nothing is written for it.
        && bunko_library::sidecar::sibling(cbz, ".webp").is_some()
        && !cover_path(cbz).is_some_and(|cover| written_for(&cover, cbz))
        && !marked_nocover(cbz, nocover.is_some())
        && nocover.is_none_or(|n| !n.contains(cbz))
}

/// A `<stem>.nocover` file beside the archive. In a cloud folder
/// such a file never comes from this build (its markers are [`NoCoverSet`] records,
/// D14) but from a library copied in, and one a build before JPEG XL covers left for
/// an archive holding `.jxl` images is not believed: the local library's marker is
/// removed at start ([`clear_jxl_nocovers`]), the cloud one is left where it is and
/// a missing cover is recorded locally as usual.
fn marked_nocover(cbz: &Path, cloud: bool) -> bool {
    nocover_path(cbz).is_some_and(|marker| written_for(&marker, cbz)) && !(cloud && holds_jxl(cbz))
}

/// `side` (a cover or a `.nocover` marker) is there for `cbz`, whatever its age. Never
/// judged by time: a client uploads a volume's cover before its archive, so a cover
/// older than its archive is the usual case (a reader's own, often made by hand), and
/// a volume is replaced by deleting it, which takes its cover and marker along.
fn written_for(side: &Path, _cbz: &Path) -> bool {
    fs::metadata(side).is_ok()
}

/// D14: the `.nocover` markers of a cloud library, as local-only records keyed by the
/// archive's library path and version `(size, mtime_ns)` (a new version of the archive
/// is looked at again). Persisted as JSON in the store's own directory; a stand-in for
/// the store's `local_row` table, which holds only staging rows so far.
pub struct NoCoverSet {
    file: PathBuf,
    library: PathBuf,
    set: Mutex<HashSet<(String, u64, i128)>>,
    /// Paths of the records found in `file` at load whose archive [`Self::clear_jxl`]
    /// has not looked at yet (an earlier build's records; one this build writes is
    /// its own verdict).
    unchecked: Mutex<HashSet<String>>,
}

impl NoCoverSet {
    /// The set kept in `file` for the library at `library` (empty when unreadable).
    // unmounted: `file` is in the store's local directory, not in the library.
    #[allow(clippy::disallowed_methods)]
    pub fn load(file: PathBuf, library: PathBuf) -> NoCoverSet {
        let set: HashSet<(String, u64, i128)> = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<(String, u64, String)>>(&b).ok())
            .map(|rows| {
                rows.into_iter()
                    .filter_map(|(p, s, m)| Some((p, s, m.parse().ok()?)))
                    .collect()
            })
            .unwrap_or_default();
        let unchecked = set.iter().map(|(p, _, _)| p.clone()).collect();
        NoCoverSet {
            file,
            library,
            set: Mutex::new(set),
            unchecked: Mutex::new(unchecked),
        }
    }

    fn key(&self, cbz: &Path) -> Option<(String, u64, i128)> {
        let rel = crate::ocr::types::rel_of(&self.library, cbz)?;
        let (size, mtime) = stamp(cbz)?;
        Some((rel, size, mtime))
    }

    pub fn contains(&self, cbz: &Path) -> bool {
        self.key(cbz).is_some_and(|k| self.set.lock().contains(&k))
    }

    pub fn len(&self) -> usize {
        self.set.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Record that `cbz` (this version of it) has no cover.
    pub fn insert(&self, cbz: &Path) -> std::io::Result<()> {
        self.insert_read(cbz, stamp(cbz))
    }

    /// [`Self::insert`] for the version that was read, which another may have replaced.
    fn insert_read(&self, cbz: &Path, read: Option<Stamp>) -> std::io::Result<()> {
        let rel = crate::ocr::types::rel_of(&self.library, cbz);
        let Some((rel, (size, mtime))) = rel.zip(read) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the archive is not in the library",
            ));
        };
        let k = (rel, size, mtime);
        self.unchecked.lock().remove(&k.0);
        let rows = {
            let mut set = self.set.lock();
            // A path keeps one record: its newest version.
            set.retain(|(p, _, _)| *p != k.0);
            set.insert(k);
            Self::rows(&set)
        };
        self.save(&rows)
    }

    /// Drop the record of `cbz` (whatever its version): a case merge trashed or moved
    /// the archive (spec §5.9).
    pub fn remove(&self, cbz: &Path) -> std::io::Result<()> {
        let Some(rel) = crate::ocr::types::rel_of(&self.library, cbz) else {
            return Ok(());
        };
        self.unchecked.lock().remove(&rel);
        let rows = {
            let mut set = self.set.lock();
            let before = set.len();
            set.retain(|(p, _, _)| *p != rel);
            if set.len() == before {
                return Ok(());
            }
            Self::rows(&set)
        };
        self.save(&rows)
    }

    /// [`clear_jxl_nocovers`] for a cloud library: drop the record an earlier build
    /// kept for an archive that holds a `.jxl` image (a build before JPEG XL covers
    /// recorded it as having none), so this pass makes its cover. Each loaded record
    /// is looked at once, when its archive is in the library; one whose archive is
    /// not (yet: a store still syncing) waits for a later pass, so the cover loop runs
    /// this before every pass. Returns the archives whose record went.
    pub fn clear_jxl(&self) -> Vec<PathBuf> {
        let pending: Vec<String> = {
            let unchecked = self.unchecked.lock();
            if unchecked.is_empty() {
                return Vec::new();
            }
            let mut paths: Vec<String> = unchecked.iter().cloned().collect();
            paths.sort();
            paths
        };
        let mut gone = HashSet::new();
        for rel in pending {
            let cbz = self.library.join(&rel);
            // Listed under exactly the record's name: a record keyed by another
            // spelling matches no archive ([`Self::contains`]), and a cover made
            // for it would be a second spelling of the volume's.
            if !fs::is_file(&cbz) || !listed_exactly(&cbz) {
                continue;
            }
            self.unchecked.lock().remove(&rel);
            if holds_jxl(&cbz) {
                gone.insert(rel);
            }
        }
        if gone.is_empty() {
            return Vec::new();
        }
        for rel in &gone {
            info!("Looking for a JPEG XL cover again: {rel}");
        }
        let rows = {
            let mut set = self.set.lock();
            set.retain(|(p, _, _)| !gone.contains(p));
            Self::rows(&set)
        };
        if let Err(e) = self.save(&rows) {
            warn!("could not save the .nocover records: {e}");
        }
        let mut cleared: Vec<PathBuf> = gone.iter().map(|rel| self.library.join(rel)).collect();
        cleared.sort();
        cleared
    }

    fn rows(set: &HashSet<(String, u64, i128)>) -> Vec<(String, u64, String)> {
        let mut rows: Vec<_> = set
            .iter()
            .map(|(p, s, m)| (p.clone(), *s, m.to_string()))
            .collect();
        rows.sort();
        rows
    }

    // unmounted: `file` is in the store's local directory, not in the library.
    #[allow(clippy::disallowed_methods)]
    fn save(&self, rows: &[(String, u64, String)]) -> std::io::Result<()> {
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.file.with_extension("json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec(rows).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(&tmp, &self.file)
    }
}

fn suffix_lower(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') {
        Some(i) if i > 0 && i + 1 < base.len() => base[i..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// What looking for a cover found.
#[derive(Debug)]
pub enum Cover {
    /// The cover member's bytes.
    Image(Vec<u8>),
    /// No image in the archive, or it cannot be read as a zip: `.nocover`.
    None(String),
    /// The archive could not be opened or read (the file's own error): nothing is known
    /// of its images, so nothing is recorded.
    Unreadable(std::io::Error),
}

/// `_extract_cover_image_data`: the first name in code-point order whose suffix is
/// an image suffix (directories, `__MACOSX` and the embedded `<stem>.webp` included,
/// as in 0.5.2). Names are the zip crate's: UTF-8 when the bytes are UTF-8, CP437
/// otherwise (0.5.2 took flag-less names as CP437 even when they were UTF-8); a
/// name it cannot decode is not a candidate.
///
/// On a cloud library the archive is read with `bunko_library`'s central-directory
/// reader: the directory at the tail plus the one member, a few ranged reads. The
/// `zip` crate reads every member's local header while opening an archive, one ranged
/// read per page across the whole file.
pub fn cover_image(cbz: &Path) -> Cover {
    let remote = bunko_store::store_for(cbz).is_some_and(|s| s.caps().remote);
    cover_image_with(remote, || fs::File::open(cbz))
}

/// [`cover_image`] of the archive `open` opens. An error the file itself gave decides,
/// whatever the zip reader made of it.
fn cover_image_with<R: Read + Seek + Send + 'static>(
    remote: bool,
    open: impl Fn() -> std::io::Result<R>,
) -> Cover {
    let failed = FileError::default();
    let watched = {
        let failed = failed.clone();
        move || match open() {
            Ok(inner) => Ok(Watched {
                inner,
                failed: failed.clone(),
            }),
            Err(e) => Err(failed.keep(e)),
        }
    };
    let cover = if remote {
        cover_in_directory(watched)
    } else {
        cover_in_zip(watched)
    };
    match (cover, failed.take()) {
        (Cover::None(_), Some(e)) => Cover::Unreadable(e),
        (cover, _) => cover,
    }
}

/// [`cover_image`] of a local library's archive, through the `zip` crate.
fn cover_in_zip<R: Read + Seek>(open: impl Fn() -> std::io::Result<R>) -> Cover {
    let file = match open() {
        Ok(f) => f,
        Err(e) => return Cover::None(e.to_string()),
    };
    let mut zip = match zip::ZipArchive::new(std::io::BufReader::new(file)) {
        Ok(z) => z,
        Err(e) => return Cover::None(e.to_string()),
    };
    let mut names: Vec<(String, usize)> = zip
        .file_names()
        .enumerate()
        .filter_map(|(index, name)| Some((name.ok()?.into_owned(), index)))
        .filter(|(n, _)| COVER_EXTENSIONS.contains(&suffix_lower(n).as_str()))
        .collect();
    names.sort();
    let Some((_, first)) = names.into_iter().next() else {
        return Cover::None("no image".into());
    };
    let mut member = match zip.by_index(first) {
        Ok(m) => m,
        Err(e) => return Cover::None(e.to_string()),
    };
    if member.size() > MAX_MEMBER_BYTES {
        return Cover::Image(Vec::new());
    }
    let mut bytes = Vec::with_capacity(member.size() as usize);
    match (&mut member)
        .take(MAX_MEMBER_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        Ok(_) => Cover::Image(bytes),
        Err(e) => Cover::None(e.to_string()),
    }
}

/// [`cover_image`] of a cloud library's archive, through the central directory only: the
/// first sorted image name (of duplicate names the last entry, as the `zip` crate keeps)
/// and the same size cap.
/// Names decode as everywhere this reader is used, as CPython's `zipfile` does: a name
/// without the UTF-8 flag is CP437 even when its bytes are UTF-8 (macOS Archive
/// Utility's), which the `zip` crate reads as UTF-8, so the non-ASCII image names of
/// such an archive can sort differently here.
fn cover_in_directory<R: Read + Seek + Send + 'static>(
    open: impl Fn() -> std::io::Result<R>,
) -> Cover {
    use bunko_library::archive::zipdir::{self, ZipError};
    let entries = match open()
        .map_err(ZipError::from)
        .and_then(|mut file| zipdir::read_central_directory(&mut file))
    {
        Ok(e) => e,
        Err(e) => return Cover::None(e.to_string()),
    };
    let Some(first) = entries
        .iter()
        .map(|e| e.filename.as_str())
        .filter(|n| COVER_EXTENSIONS.contains(&suffix_lower(n).as_str()))
        .min()
    else {
        return Cover::None("no image".into());
    };
    let entry = entries
        .iter()
        .rfind(|e| e.filename == first)
        .expect("the name came from these entries");
    if entry.file_size > MAX_MEMBER_BYTES {
        return Cover::Image(Vec::new());
    }
    let member = match open()
        .map_err(ZipError::from)
        .and_then(|file| zipdir::open_member_in(file, entry))
    {
        Ok(m) => m,
        Err(e) => return Cover::None(e.to_string()),
    };
    let mut bytes = Vec::with_capacity(entry.file_size as usize);
    match member.take(MAX_MEMBER_BYTES + 1).read_to_end(&mut bytes) {
        Ok(_) => Cover::Image(bytes),
        Err(e) => Cover::None(e.to_string()),
    }
}

/// `ensure_thumbnail` for one archive: true when a cover was written (or was not
/// needed). On a cloud library a missing cover is recorded in `nocover` instead of a
/// `.nocover` file (D14). The cover is published only while `busy` is false, and
/// recorded in `made`.
fn ensure_cover(
    cbz: &Path,
    nocover: Option<&NoCoverSet>,
    busy: Busy,
    made: &MadeCovers,
) -> Result<bool, String> {
    if !needs_thumbnail_with(cbz, nocover) {
        return Ok(true);
    }
    // Not read while a MOVE brings it in (the publish below checks again, decisively).
    if made.1.passes_over(cbz) {
        return Ok(false);
    }
    // Nor while another write has it: nothing could be written beside it.
    if !made.archive_free(cbz) {
        return Ok(false);
    }
    // The archive that is read: what comes of it is for this one alone.
    let Some(read) = stamp(cbz) else {
        return Ok(false);
    };
    let name = cbz
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A storage can hold a volume and take no new file of such a name: known before the
    // volume is read for nothing. Not asked again until the archive changes, or a restart.
    if nocover.is_some()
        && let Some(cover) = bunko_library::sidecar::sibling(cbz, ".webp")
        && let Err(e) = fs::takes_name(&cover)
        && bunko_store::classify(&e) == bunko_store::ErrorClass::InvalidName
    {
        return Err(format!("The storage takes no cover for {name}: {e}"));
    }
    let bytes = match cover_image(cbz) {
        Cover::Image(b) => b,
        // Moved or deleted since it was listed.
        Cover::Unreadable(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        // Never recorded. A cloud library is not walked every poll: the archive is tried
        // again when it is next listed or announced. A local one's is held in memory, as
        // one whose cover does not decode.
        Cover::Unreadable(e) => {
            let failed = format!("Could not read {name} for its cover: {e}");
            if nocover.is_none() {
                return Err(failed);
            }
            warn!("{failed}");
            return Ok(false);
        }
        Cover::None(why) => {
            info!("No cover image found in: {name} ({why})");
            match nocover {
                Some(set) => {
                    set.insert_read(cbz, Some(read))
                        .map_err(|e| format!("could not record the missing cover: {e}"))?;
                    // Another one there now may have a picture.
                    made.is_still(cbz, read);
                }
                // Never a marker another archive's listed `.nocover` would be, nor one
                // in a frozen case-variant group; written under the WebDAV write locks
                // of the archive and of its name, both looked at again under them.
                None => {
                    if let Some(marker) = bunko_library::sidecar::sibling(cbz, ".nocover") {
                        let Ok(_archive) = made.lock_archive(cbz) else {
                            return Ok(false);
                        };
                        let Ok(_guard) = made.write_lock(&marker) else {
                            return Ok(false);
                        };
                        // Not when it was deleted since, or another one has its name: that
                        // one was not read.
                        if made.is_still(cbz, read)
                            && bunko_library::sidecar::sibling(cbz, ".nocover").as_ref()
                                == Some(&marker)
                        {
                            fs::File::create(marker)
                                .map_err(|e| format!("could not write the .nocover marker: {e}"))?;
                        }
                    }
                }
            }
            return Ok(false);
        }
    };
    let webp = bunko_thumb::make_thumbnail_limited(&bytes, MAX_DECODE_BYTES, MAX_SIDE)
        .map_err(|e| format!("Failed to generate thumbnail for {name}: {e}"))?;
    drop(bytes);
    if !publish_cover(cbz, read, &webp, busy, made)? {
        return Ok(false);
    }
    // A marker the archive no longer needs: one that landed while the cover was made,
    // or a cloud folder's marker beside JPEG XL pages, which is not believed.
    match nocover {
        Some(set) => {
            if let Err(e) = set.remove(cbz) {
                warn!(
                    "could not drop the .nocover record of {}: {e}",
                    cbz.display()
                );
            }
        }
        None => {
            // Under the write lock, the marker is looked up again and must still be the
            // one the folder lists for the archive (decided from the listing, never by
            // opening the name).
            if let Some(marker) = bunko_library::sidecar::sibling(cbz, ".nocover")
                && let Ok(_guard) = made.write_lock(&marker)
                && bunko_library::sidecar::sibling(cbz, ".nocover").as_ref() == Some(&marker)
                && listed_exactly(&marker)
                && let Err(e) = fs::remove_file(&marker)
            {
                warn!("could not remove the stale {}: {e}", marker.display());
            }
        }
    }
    info!(
        "Created thumbnail: {}",
        cover_path(cbz)
            .and_then(|c| c.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    );
    Ok(true)
}

/// Write `webp` as the cover of `cbz`, whose stamp was `read` when the picture was taken from
/// it; false when that archive was gone, or another had its name. A reader renaming a
/// volume moves its cover first and the archive last, and its series rename then moves
/// both again: a cover made from the archive while it moved would land where nothing
/// is left, an orphan that keeps the old folder from ever emptying. False too when a
/// case merge opened on it meanwhile (`busy`): the merge moves its own cover in; and
/// while a MOVE brings the archive in under this name ([`Moving`]): the move takes its
/// cover along. A published cover is recorded in `made`, for the archive's move to
/// take along.
fn publish_cover(
    cbz: &Path,
    read: Stamp,
    webp: &[u8],
    busy: Busy,
    made: &MadeCovers,
) -> Result<bool, String> {
    publish_cover_with(cbz, read, webp, busy, made, &|_| {})
}

/// [`publish_cover`], calling `before_record` between the archive's last check and the
/// record (tests land a MOVE or DELETE there).
fn publish_cover_with(
    cbz: &Path,
    read: Stamp,
    webp: &[u8],
    busy: Busy,
    made: &MadeCovers,
    before_record: &dyn Fn(&Path),
) -> Result<bool, String> {
    let covers = made;
    let moving = &made.1;
    let mut made = made.0.lock();
    let Ok(_archive) = covers.lock_archive(cbz) else {
        // By a MOVE to this name: sent back to it as soon as that is over.
        moving.passes_over(cbz);
        return Ok(false);
    };
    if !covers.is_still(cbz, read) || busy(cbz) {
        return Ok(false);
    }
    // After the archive was found: a MOVE that brought it here registered before its
    // rename began, so it is seen; looked at before, it could be missed.
    if moving.passes_over(cbz) {
        return Ok(false);
    }
    let name = cbz
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(out) = bunko_library::sidecar::sibling(cbz, ".webp") else {
        return Ok(false);
    };
    // The WebDAV write lock of the cover's name, every spelling, as the OCR install
    // takes it for a sidecar: a client's PUT of the cover in another spelling cannot
    // interleave (it would be a second spelling on a case-sensitive disk, or written
    // over on an insensitive one). Held, the next scan tries again. Under it the name
    // is looked up again: one listed since is the cover's name.
    let Ok(_guard) = covers.write_lock(&out) else {
        return Ok(false);
    };
    if bunko_library::sidecar::sibling(cbz, ".webp").as_ref() != Some(&out) {
        return Ok(false);
    }
    // A cover there (a client's, landed meanwhile) stays, whatever its age.
    // Whether a cover is there is the listing's (a built name is never opened).
    if listed_exactly(&out) && fs::metadata(&out).is_ok() {
        return Ok(false);
    }
    let mode = Mode::CreateNew;
    // An upload's staging name, which no listing shows. New each time, so that it is never
    // a file already there; of a fixed length, for a volume with the longest of names.
    let tmp = out.with_file_name(format!(
        ".cover.webp.upload-{}.tmp",
        hex::encode(rand::random::<[u8; 6]>())
    ));
    let intent = WriteIntent::new(mode, Origin::Thumbs, Durability::Deferred);
    // A staging file (on a remote store: local until published; `fs::write` would
    // publish the temporary name itself), then one publish onto the cover's name.
    let failed = |e| format!("Failed to generate thumbnail for {name}: {e}");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(failed)?;
    // Made by this call, so from here on this call's to remove.
    let staged = {
        use std::io::Write as _;
        f.write_all(webp)
            .and_then(|()| f.flush())
            .and_then(|()| f.sync_all())
    };
    drop(f);
    staged
        .and_then(|()| fs::publish(&tmp, &out, &intent).map(|_| ()))
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            failed(e)
        })?;
    // Gone while the cover was published (in the storage itself: no WebDAV write moves or
    // deletes it now): take it back.
    let gone = !fs::exists(cbz);
    if gone {
        match fs::remove_file(&out) {
            Ok(()) => return Ok(false),
            // Recorded, so that it goes with the news of the archive's removal.
            Err(e) => warn!(
                "could not remove the cover of an archive that is gone, {}: {e}",
                out.display()
            ),
        }
    }
    before_record(cbz);
    MadeCovers::prune(&mut made);
    made.insert(MadeCovers::key(&out), (webp.len() as u64, Instant::now()));
    Ok(!gone)
}

/// Every file below `dir`, leaving out what a case-variant group freezes (its members,
/// the winner included, the files rule 2 gives their archives, everything inside a
/// member folder: [`bunko_core::fold_groups`]) and, at the library root (`top`), the
/// per-user names (a cloud progress user's `history/`, a series spelled like one). No
/// cover is made, no marker written and no sidecar deleted there.
fn walk(dir: &Path, top: bool, keep: &mut dyn FnMut(&Path)) {
    let Some((entries, groups)) = bunko_library::fsutil::listed_groups(dir, top) else {
        return;
    };
    for (name, is_dir) in entries {
        if groups.is_frozen(&name) {
            continue;
        }
        let path = dir.join(&name);
        if is_dir {
            walk(&path, false, keep);
        } else {
            keep(&path);
        }
    }
}

/// Every library `.cbz` still waiting for a cover (`_thumbnail_candidates`).
pub fn thumbnail_candidates(library: &Path) -> Vec<PathBuf> {
    thumbnail_candidates_with(library, None)
}

/// [`thumbnail_candidates`] under `dir`, with a cloud library's `.nocover` records.
/// Never an archive in the per-user tree (a cloud progress user's `history/`): that
/// account's file, no volume, and no cover is written beside it.
pub fn thumbnail_candidates_with(dir: &Path, nocover: Option<&NoCoverSet>) -> Vec<PathBuf> {
    let library = nocover.map_or(dir, |n| n.library.as_path());
    let mut out = Vec::new();
    walk(dir, dir == library, &mut |p| {
        if is_cbz(p)
            && !crate::ocr::types::is_per_user_path(library, p)
            && needs_thumbnail_with(p, nocover)
        {
            out.push(p.to_path_buf());
        }
    });
    out.sort();
    out
}

/// What a cloud library's cover loop has been told to look at.
#[derive(Default)]
struct Arrivals {
    /// Walk the whole library (start, `Rescan`).
    full: bool,
    /// Archives (or folders) that appeared.
    paths: BTreeSet<PathBuf>,
}

type Stamp = (u64, i128);

fn stamp(path: &Path) -> Option<Stamp> {
    fs::metadata(path).ok().map(|m| stamp_of(&m))
}

pub(crate) fn stamp_of(m: &bunko_store::Meta) -> Stamp {
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128);
    (m.len(), mtime)
}

/// The cover loop's state, shared with the queue page's `pending_thumbnails`.
#[derive(Default)]
pub struct Thumbnails {
    pending: AtomicI64,
    /// Covers that would not decode, or whose name the storage refuses, by archive stamp (not
    /// retried until it changes).
    failed: Mutex<HashMap<PathBuf, Stamp>>,
    /// A cloud library's `.nocover` records (set by [`Thumbnails::spawn_remote`]).
    nocover: std::sync::OnceLock<Arc<NoCoverSet>>,
    /// The covers made lately, which follow their archive.
    made: Arc<MadeCovers>,
    follow: FollowUps,
}

type FollowUp = Box<dyn FnOnce() + Send>;

/// Where the cover follow-ups of the WebDAV hooks run. A WebDAV request runs its own,
/// before it answers: a client listing right after a MOVE never sees a cover beside
/// nothing. The cloud's hooks run on the store's events thread, which must never wait
/// for a cover being published (a publish may wait for that thread): theirs are handed
/// to ONE thread, started on first use, which runs them in order, so a MOVE's "the
/// cover goes along" always comes before its "the archive is gone".
#[derive(Default)]
struct FollowUps(Mutex<Option<std::sync::mpsc::Sender<FollowUp>>>);

impl FollowUps {
    fn run(&self, f: impl FnOnce() + Send + 'static) {
        if !bunko_remote::store::on_events_thread() {
            return f();
        }
        let mut tx = self.0.lock();
        if tx.is_none() {
            let (send, recv) = std::sync::mpsc::channel::<FollowUp>();
            let started = std::thread::Builder::new()
                .name("bunko-cover-follow".into())
                .spawn(move || {
                    while let Ok(f) = recv.recv() {
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
                            tracing::error!("a cover follow-up panicked");
                        }
                    }
                });
            match started {
                Ok(_) => *tx = Some(send),
                Err(e) => {
                    warn!("could not start the cover follow-ups of moved archives: {e}");
                    return;
                }
            }
        }
        if let Some(tx) = &*tx {
            let _ = tx.send(Box::new(f));
        }
    }

    /// Wait until every follow-up handed over so far has run.
    fn flush(&self) {
        let Some(tx) = self.0.lock().clone() else {
            return;
        };
        let (done, ran) = std::sync::mpsc::sync_channel(1);
        let _ = tx.send(Box::new(move || {
            let _ = done.send(());
        }));
        let _ = ran.recv();
    }
}

/// The cover side of the WebDAV hooks (and the cloud's, which run them): add it with
/// `ServerDavHooks::add_listener`.
impl bunko_dav::DavHooks for Thumbnails {
    fn archive_moving(&self, _from: &Path, to: &Path) -> bunko_dav::HookGuard {
        bunko_dav::HookGuard::new(self.made.moving(to))
    }
    fn archive_moved(&self, from: &Path, to: &Path) {
        // A move seen in the cloud is followed up later, on another thread: until then
        // the cover worker leaves the new name to it, as during a WebDAV MOVE. Its
        // archive is in the index already, so a worker that got there first is met by
        // the follow-up (`MadeCovers::archive_moved`).
        let in_the_cloud = bunko_remote::store::on_events_thread();
        let moving = in_the_cloud.then(|| (self.made.moving(to), stamp(to)));
        let (made, f, t) = (self.made.clone(), from.to_path_buf(), to.to_path_buf());
        self.follow.run(move || {
            match &moving {
                Some((_, moved)) => made.archive_moved_in_the_cloud(&f, &t, *moved),
                None => made.archive_moved(&f, &t),
            }
            drop(moving);
        });
    }
    fn archives_removed(&self, paths: &[PathBuf]) {
        // Only an archive can have a cover made for it.
        let paths: Vec<PathBuf> = paths.iter().filter(|p| is_cbz(p)).cloned().collect();
        if paths.is_empty() {
            return;
        }
        let made = self.made.clone();
        self.follow.run(move || made.archives_removed(&paths));
    }
}

impl Thumbnails {
    /// The WebDAV write locks, taken for every cover and `.nocover` marker written (as
    /// the OCR install takes them for a sidecar). Set once, by the server.
    pub fn set_locks(&self, locks: crate::ocr::types::PathLocks) {
        let _ = self.made.2.set(locks);
    }

    /// Forget the `.nocover` record of `cbz` on a cloud library (a case merge trashed
    /// or moved the archive); nothing on a local one, where the marker is a file.
    pub fn forget_nocover(&self, cbz: &Path) {
        if let Some(n) = self.nocover.get()
            && let Err(e) = n.remove(cbz)
        {
            tracing::warn!(
                "could not drop the .nocover record of {}: {e}",
                cbz.display()
            );
        }
    }

    /// Wait until every follow-up of the cloud's hooks so far has run (for tests).
    #[doc(hidden)]
    pub fn flush_follow_ups(&self) {
        self.follow.flush();
    }

    /// Volumes still waiting for a cover, as of the last scan.
    pub fn pending(&self) -> i64 {
        self.pending.load(Ordering::Relaxed)
    }

    /// One pass over the library (`_scan_thumbnails_once`); returns covers written.
    pub fn scan_once(&self, library: &Path, stop: &CancellationToken) -> usize {
        let candidates = thumbnail_candidates(library);
        self.make_covers_with(candidates, None, stop, &crate::ocr::owed::merge_busy)
            .0
    }

    /// Covers for `candidates` (minus those that would not decode at this version):
    /// how many were written, and the archives left for later: a case merge (`busy`) or
    /// another write had them.
    fn make_covers_with(
        &self,
        candidates: Vec<PathBuf>,
        nocover: Option<&NoCoverSet>,
        stop: &CancellationToken,
        busy: Busy,
    ) -> (usize, Vec<PathBuf>) {
        let candidates: Vec<PathBuf> = {
            let failed = self.failed.lock();
            candidates
                .into_iter()
                .filter(|p| failed.get(p).is_none_or(|s| stamp(p).as_ref() != Some(s)))
                .collect()
        };
        self.pending
            .store(candidates.len() as i64, Ordering::Relaxed);
        if candidates.is_empty() {
            return (0, Vec::new());
        }
        info!("Found {} CBZ files missing thumbnails", candidates.len());
        let (mut made, mut deferred) = (0, Vec::new());
        for cbz in candidates {
            if stop.is_cancelled() {
                break;
            }
            if busy(&cbz) {
                deferred.push(cbz);
                self.pending.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let read = stamp(&cbz);
            match ensure_cover(&cbz, nocover, busy, &self.made) {
                Ok(true) => made += 1,
                // The merge opened while the cover was being made.
                Ok(false) if busy(&cbz) => deferred.push(cbz.clone()),
                Ok(false) => {}
                Err(e) => {
                    warn!("{e}");
                    // The one that was read, not one that replaced it since.
                    if let Some(s) = read {
                        self.failed.lock().insert(cbz.clone(), s);
                    }
                }
            }
            self.pending.fetch_sub(1, Ordering::Relaxed);
        }
        deferred.append(&mut self.made.3.lock());
        (made, deferred)
    }

    /// Run the loop until `stop`: a scan, then the OCR poll interval.
    pub fn spawn(
        self: &Arc<Self>,
        config: Arc<RwLock<Config>>,
        library: PathBuf,
        stop: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let (m, lib, s) = (me.clone(), library.clone(), stop.clone());
                let scan = bunko_core::mem::spawn_blocking(move || m.scan_once(&lib, &s));
                if let Err(e) = scan.await {
                    warn!("Thumbnail scan error: {e}");
                }
                let wait = config.read().ocr.poll_interval.max(1);
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(u64::from(wait))) => {}
                }
            }
        })
    }

    /// The cover loop of a cloud library mounted at `library` (no periodic walk): one
    /// walk of the store's index now and after every `Rescan`, then the archives its
    /// change events announce. `.nocover` records go to
    /// `<library's parent>/nocover.json` ([`NoCoverSet`]).
    pub fn spawn_remote(
        self: &Arc<Self>,
        library: PathBuf,
        stop: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        use bunko_store::WatchEvent;
        let file = library
            .parent()
            .map_or_else(|| PathBuf::from("nocover.json"), |d| d.join("nocover.json"));
        let nocover = Arc::new(NoCoverSet::load(file, library.clone()));
        let _ = self.nocover.set(nocover.clone());
        let queue = Arc::new((
            Mutex::new(Arrivals {
                full: true,
                ..Arrivals::default()
            }),
            tokio::sync::Notify::new(),
        ));
        // A new name passed over while a MOVE brought the archive in: looked at again
        // once the move is over.
        *self.made.1.again.lock() = Some({
            let q = queue.clone();
            Arc::new(move |p: PathBuf| {
                q.0.lock().paths.insert(p);
                q.1.notify_one();
            })
        });
        let guard = {
            let (q, root) = (queue.clone(), library.clone());
            let sink: bunko_store::WatchSink = Arc::new(move |ev: WatchEvent| {
                let mut a = q.0.lock();
                match ev {
                    WatchEvent::Added { path, .. }
                        if crate::ocr::types::is_per_user_path(&root, &path) =>
                    {
                        return;
                    }
                    WatchEvent::Added { path, is_dir } => {
                        if is_dir || is_cbz(&path) {
                            a.paths.insert(path);
                        } else {
                            return;
                        }
                    }
                    WatchEvent::Rescan => a.full = true,
                    WatchEvent::Removed { .. } => return,
                }
                drop(a);
                q.1.notify_one();
            });
            match bunko_store::store_for(&library).map(|s| s.watch(sink)) {
                Some(Ok(g)) => Some(g),
                Some(Err(e)) => {
                    warn!("Thumbnails: the library's change events are unavailable: {e}");
                    None
                }
                None => None,
            }
        };
        let me = self.clone();
        tokio::spawn(async move {
            let _watching = guard;
            loop {
                let work = std::mem::take(&mut *queue.0.lock());
                if !work.full && work.paths.is_empty() {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = queue.1.notified() => continue,
                    }
                }
                let (m, lib, s, n) = (me.clone(), library.clone(), stop.clone(), nocover.clone());
                let scan = bunko_core::mem::spawn_blocking(move || {
                    // JPEG XL volumes an older build recorded as having no cover get
                    // one (each record once its archive is in the index), in this
                    // pass whatever it was woken for.
                    let cleared = n.clear_jxl();
                    let candidates = if work.full {
                        thumbnail_candidates_with(&lib, Some(&n))
                    } else {
                        let mut out = BTreeSet::new();
                        for p in work.paths.iter().chain(&cleared) {
                            // Nothing in a frozen case-variant group, in any folder on
                            // the way (the walk below leaves out the rest).
                            if bunko_library::fsutil::frozen_path(&lib, p).is_some() {
                                continue;
                            }
                            if fs::is_dir(p) {
                                out.extend(thumbnail_candidates_with(p, Some(&n)));
                            } else if needs_thumbnail_with(p, Some(&n)) {
                                out.insert(p.clone());
                            }
                        }
                        out.into_iter().collect()
                    };
                    m.make_covers_with(candidates, Some(&n), &s, &crate::ocr::owed::merge_busy)
                });
                let deferred = match scan.await {
                    Ok((_, deferred)) => deferred,
                    Err(e) => {
                        warn!("Thumbnail scan error: {e}");
                        Vec::new()
                    }
                };
                if stop.is_cancelled() {
                    return;
                }
                // Looked at again once the merge or the write is likely done; no change
                // event announces that.
                if !deferred.is_empty() {
                    let merging = deferred.iter().any(|p| crate::ocr::owed::merge_busy(p));
                    let rest = if merging { MERGE_RETRY } else { WRITE_RETRY };
                    queue.0.lock().paths.extend(deferred);
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(rest) => {}
                    }
                }
            }
        })
    }
}

/// What the corrupt-sidecar sweep learnt about one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarCheck {
    Valid,
    /// Read whole, and not JSON as Python reads it (a damaged gzip included).
    Invalid,
    /// Read whole, and it begins and ends as an OCR file's text does, but there are bytes
    /// in it that are not UTF-8: damaged ones, or all of it is in another encoding
    /// (Shift_JIS).
    BadCharacters,
    /// Over [`bunko_library::sidecar::MAX_SIDECAR_BYTES`] (inflated): unreadable here, but
    /// not provably damaged, so it is left alone.
    TooLarge,
    /// Read whole, and JSON, but no object with a list of pages (`null`, `{}`), or no
    /// regular file: no OCR file, nor a damaged one, so it is left alone.
    NotOcr,
    /// Read whole, and an OCR file, but not packed as its name says (`gz`: it is
    /// compressed): whoever goes by the name cannot read it, nor is it damaged, so it is
    /// left alone.
    Misnamed {
        gz: bool,
    },
    /// Read whole, and an OCR file's text is there, but not as anyone reads it (why): it
    /// can be repaired by hand, so it is left alone.
    Repairable(&'static str),
    /// A folder of that name.
    Folder,
    /// The file could not be opened or read whole (the error's text): nothing is
    /// known of its content, so it is left alone.
    Unreadable(String),
    /// No longer there.
    Gone,
}

/// The error a file itself gave, kept beside whatever the readers above it make of it.
#[derive(Clone, Default)]
struct FileError(Arc<Mutex<Option<std::io::Error>>>);

impl FileError {
    /// Keep `e`; what comes back is passed on.
    fn keep(&self, e: std::io::Error) -> std::io::Error {
        let passed_on = e.kind().into();
        *self.0.lock() = Some(e);
        passed_on
    }

    fn take(&self) -> Option<std::io::Error> {
        self.0.lock().take()
    }
}

/// Keeps in `failed` the error the file itself gave. The gzip, zip and JSON readers above
/// it report damaged content as I/O errors too, so their error does not tell the two apart.
struct Watched<R> {
    inner: R,
    failed: FileError,
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                read => return read.map_err(|e| self.failed.keep(e)),
            }
        }
    }
}

impl<R: Seek> Seek for Watched<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos).map_err(|e| match e.kind() {
            // A position no file has, which a damaged archive asks for.
            std::io::ErrorKind::InvalidInput => e,
            _ => self.failed.keep(e),
        })
    }
}

/// Whether a sidecar can be read and holds an OCR file, by the metadata pass's rules.
/// `false` does not mean damaged: [`check_sidecar`] tells why.
pub fn is_valid_sidecar(path: &Path) -> bool {
    check_sidecar(path) == SidecarCheck::Valid
}

/// [`is_valid_sidecar`], telling "damaged" from "too large to read" and "could not be
/// read" (at most [`bunko_library::sidecar::MAX_SIDECAR_BYTES`] are inflated, streamed,
/// never held).
pub fn check_sidecar(path: &Path) -> SidecarCheck {
    check_sidecar_capped(path, bunko_library::sidecar::MAX_SIDECAR_BYTES)
}

fn check_sidecar_capped(path: &Path, cap: u64) -> SidecarCheck {
    check_sidecar_seen(path, cap).0
}

/// [`check_sidecar_capped`], with the size and mtime the file it judged had when it was
/// opened (the second look's, for one found [`SidecarCheck::Invalid`]). Whether it is
/// compressed is its name's to say, in any spelling, a renamed file's too.
pub(crate) fn check_sidecar_seen(path: &Path, cap: u64) -> (SidecarCheck, Option<Stamp>) {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let name = crate::ocr::unusable::name_before(name).unwrap_or(name);
    let gz = split_mokuro(name).is_some_and(|(_, gz)| gz);
    let seen = Cell::new(None);
    let check = check_sidecar_with(gz, cap, || {
        let file = fs::File::open(path)?;
        let meta = file.metadata()?;
        seen.set(Some(stamp_of(&meta)));
        Ok((file, meta.len()))
    });
    (check, seen.get())
}

/// [`check_sidecar_capped`] of the file `open` opens (called once per look), with its
/// length. Only a file read whole, to that length, is ever [`SidecarCheck::Invalid`].
fn check_sidecar_with<R: Read>(
    gz: bool,
    cap: u64,
    open: impl Fn() -> std::io::Result<(R, u64)>,
) -> SidecarCheck {
    use bunko_library::sidecar::{compile_sidecar_from, read_capped_from};
    let not_read = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => SidecarCheck::Gone,
        _ => SidecarCheck::Unreadable(e.to_string()),
    };
    let failed = FileError::default();
    let file = match open() {
        Ok((_, len)) if len > cap => return SidecarCheck::TooLarge,
        Ok((inner, _)) => std::io::BufReader::new(Watched {
            inner,
            failed: failed.clone(),
        }),
        Err(e) => return not_read(e),
    };
    // What the metadata pass can use is valid, and nothing else.
    match (compile_sidecar_from(file, gz, cap), failed.take()) {
        (Some(text), _) => return compiled(&text),
        (None, Some(e)) => return not_read(e),
        (None, None) => {}
    }
    // The second look, for the reason, reads the file into memory (never past the cap).
    let read = open().and_then(|(file, len)| Ok((read_capped_from(file, len, cap)?, len)));
    match read {
        // A share can end a read early without an error, and a file can be cut or grow.
        Ok((raw, len)) if raw.len() as u64 != len => {
            let read = raw.len();
            SidecarCheck::Unreadable(format!("the read gave {read} of {len} bytes"))
        }
        Ok((raw, _)) => refused(raw, gz, cap),
        Err(e) if too_large(&e) => SidecarCheck::TooLarge,
        Err(e) => not_read(e),
    }
}

fn too_large(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::FileTooLarge
}

/// A text the metadata pass can use: an OCR file when it has a list of pages.
fn compiled(text: &bunko_library::sidecar::CompiledSidecar) -> SidecarCheck {
    match text.pages {
        Some(_) => SidecarCheck::Valid,
        None => SidecarCheck::NotOcr,
    }
}

/// Compressed more often than this is no text.
pub(crate) const MAX_PACKED: u32 = 4;

/// Why the metadata pass refuses `data`, a whole file (so any error is its content's). A
/// text that is still there in some form may hold corrections, and is not called damaged.
fn refused(mut data: Vec<u8>, gz: bool, cap: u64) -> SidecarCheck {
    use bunko_library::sidecar::{JsonText, compile_sidecar_from, gunzip_whole_members};
    let (mut packed, mut more) = (0, false);
    while packed < MAX_PACKED && data.starts_with(b"\x1f\x8b") {
        let again = packed > 0;
        match gunzip_whole_members(&data, if again { cap.min(MAX_ODD) } else { cap }) {
            Ok((text, behind)) => {
                data = text;
                more |= behind;
                packed += 1;
            }
            Err(e) if too_large(&e) && again => return SidecarCheck::Repairable(PACKED_AGAIN),
            Err(e) if too_large(&e) => return SidecarCheck::TooLarge,
            Err(_) => return SidecarCheck::Invalid,
        }
    }
    let as_named = packed == u32::from(gz);
    let utf16 = utf16_unit(&data).is_some();
    if utf16 && data.len() as u64 > MAX_ODD {
        return SidecarCheck::Repairable(NOT_UTF8);
    }
    let (text, utf8) = decoded(data);
    // A text in UTF-16, or behind a second mark, is whole.
    let not_utf8 = if utf8 || utf16 {
        SidecarCheck::Repairable(NOT_UTF8)
    } else {
        SidecarCheck::BadCharacters
    };
    // One byte-order mark is read past, as by whoever reads the file.
    let marks = text.chars().take_while(|c| *c == '\u{feff}').count();
    let text = text.trim_start_matches('\u{feff}');
    match bunko_library::sidecar::judge_text(text) {
        JsonText::ObjectAndMore => SidecarCheck::Repairable(MORE_BEHIND),
        JsonText::Object if more => SidecarCheck::Repairable(MORE_BEHIND),
        JsonText::Object if !utf8 || marks > 1 => not_utf8,
        JsonText::Object if packed > 1 => SidecarCheck::Repairable(PACKED_AGAIN),
        JsonText::Object if !as_named => SidecarCheck::Misnamed { gz: packed == 1 },
        // Nothing wrong: the first look was given other bytes.
        JsonText::Object => match compile_sidecar_from(text.as_bytes(), false, cap) {
            Some(text) => compiled(&text),
            None => SidecarCheck::NotOcr,
        },
        JsonText::Other if as_named => SidecarCheck::NotOcr,
        // Shift_JIS, Big5 and GBK have characters whose second byte is a backslash, which
        // breaks the text for this look alone. A cut one lacks its end.
        JsonText::Broken if !utf8 && text.starts_with('{') && text.trim_end().ends_with('}') => {
            not_utf8
        }
        // Nested deeper than Bunko reads.
        JsonText::Broken
            if text.starts_with('{')
                && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok() =>
        {
            SidecarCheck::NotOcr
        }
        JsonText::Other | JsonText::Broken => SidecarCheck::Invalid,
    }
}

/// How much of a text in a form Bunko never writes (compressed again, UTF-16) is held in
/// memory to judge it, beside the file as read. A longer one is not judged, and stays.
pub(crate) const MAX_ODD: u64 = 64 * 1024 * 1024;

const MORE_BEHIND: &str = "longer than its text, with other data behind it";
const NOT_UTF8: &str = "not saved as plain UTF-8";
const PACKED_AGAIN: &str = "compressed more than once";

/// How to read `data` as UTF-16, if it looks like that: by its mark, or by a `{` of two
/// bytes.
pub(crate) fn utf16_unit(data: &[u8]) -> Option<fn([u8; 2]) -> u16> {
    match data {
        [0xff, 0xfe, ..] | [b'{', 0, ..] => Some(u16::from_le_bytes),
        [0xfe, 0xff, ..] | [0, b'{', ..] => Some(u16::from_be_bytes),
        _ => None,
    }
}

/// What stands in a [`decoded`] text for a byte that was not UTF-8: a character that JSON
/// takes in a string and file names do not use.
pub(crate) const LOST: char = '\u{7f}';

/// `data` as text, and whether it was UTF-8. UTF-16 is decoded; other bytes that are no
/// UTF-8 become [`LOST`], so that the rest can be judged.
pub(crate) fn decoded(mut data: Vec<u8>) -> (String, bool) {
    if let Some(unit) = utf16_unit(&data) {
        let units = data.as_chunks::<2>().0.iter().map(|pair| unit(*pair));
        let chars = char::decode_utf16(units).map(|c| c.unwrap_or(LOST));
        return (chars.collect(), false);
    }
    let (mut utf8, mut from) = (true, 0);
    while let Err(e) = std::str::from_utf8(&data[from..]) {
        let at = from + e.valid_up_to();
        from = e.error_len().map_or(data.len(), |n| at + n);
        data[at..from].fill(LOST as u8);
        utf8 = false;
    }
    (String::from_utf8(data).unwrap_or_default(), utf8)
}

/// Upgrade from 0.7.4 and older, which could not read JPEG XL and so marked a volume
/// of JPEG XL pages `.nocover`: drop the marker of every archive holding a `.jxl`
/// image, so the next scan makes its cover. One-shot at startup; returns how many
/// markers went. A cloud library's records are [`NoCoverSet::clear_jxl`]'s. The marker
/// is the one the folder lists in any spelling (`V.NOCOVER`); nothing is removed for
/// an archive another spelling shadows, nor a marker another archive's name owns
/// ([`bunko_library::sidecar::sibling`]).
pub fn clear_jxl_nocovers(library: &Path) -> usize {
    let mut marked = Vec::new();
    walk(library, true, &mut |p| {
        if is_cbz(p)
            && let Some(marker) = bunko_library::sidecar::sibling(p, ".nocover")
            && listed_exactly(&marker)
            && fs::is_file(&marker)
        {
            marked.push((p.to_path_buf(), marker));
        }
    });
    marked.sort();
    let mut cleared = 0;
    for (cbz, marker) in marked {
        if !holds_jxl(&cbz) {
            continue;
        }
        match fs::remove_file(&marker) {
            Ok(()) => {
                cleared += 1;
                info!("Looking for a JPEG XL cover again: {}", cbz.display());
            }
            Err(e) => warn!(
                "could not remove the .nocover marker of {}: {e}",
                cbz.display()
            ),
        }
    }
    cleared
}

/// Whether the archive opens and has a `.jxl` member. Read through its central
/// directory only (on a cloud library, the store's cached tail).
fn holds_jxl(cbz: &Path) -> bool {
    bunko_library::archive::zipdir::list_entries(cbz)
        .is_ok_and(|entries| entries.iter().any(|e| suffix_lower(&e.filename) == ".jxl"))
}

/// `_remove_corrupt_sidecars`: delete the damaged library sidecars that `db` shows to be
/// Bunko's own output; returns how many. The look at start ([`crate::ocr::unusable`]) with
/// no model in view: it leaves alone what may hold corrections, what cannot be read, what
/// was changed lately, and what a WebDAV write holds (`locks`).
pub fn remove_corrupt_sidecars(
    library: &Path,
    db: Option<&Database>,
    locks: &crate::ocr::types::PathLocks,
) -> usize {
    remove_corrupt_sidecars_with(library, db, locks, &|_| {})
}

/// [`remove_corrupt_sidecars`], calling `before_removal` after each check of a file (tests
/// land another writer there).
fn remove_corrupt_sidecars_with(
    library: &Path,
    db: Option<&Database>,
    locks: &crate::ocr::types::PathLocks,
    before_removal: &dyn Fn(&Path),
) -> usize {
    let at = crate::ocr::unusable::At {
        library,
        db,
        locks,
        rows: &[],
        changed: &|_| {},
        ocr: &|| true,
        check: &|path| {
            let seen = check_sidecar_seen(path, bunko_library::sidecar::MAX_SIDECAR_BYTES);
            before_removal(path);
            seen
        },
    };
    crate::ocr::unusable::Looks::default().look(&at, true)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // fixtures are written with std::fs
mod tests {
    use super::*;

    /// [`super::publish_cover`] for the archive as it is now.
    fn publish_cover(
        cbz: &Path,
        webp: &[u8],
        busy: Busy,
        made: &MadeCovers,
    ) -> Result<bool, String> {
        stamp(cbz).map_or(Ok(false), |read| {
            super::publish_cover(cbz, read, webp, busy, made)
        })
    }

    /// The cover's name as these fixtures spell it (no other spelling is listed).
    fn cover_of(cbz: &Path) -> PathBuf {
        cbz.with_extension("webp")
    }

    /// The `.nocover` marker's name as these fixtures spell it.
    fn marker(cbz: &Path) -> PathBuf {
        cbz.with_extension("nocover")
    }
    use std::io::Write;

    #[test]
    fn a_nocover_record_is_dropped_by_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nocover.json");
        std::fs::write(
            &file,
            br#"[["kingdom/Vol 1.cbz", 3, "7"], ["Kingdom/Vol 1.cbz", 3, "7"]]"#,
        )
        .unwrap();
        let lib = dir.path().join("library");
        let set = NoCoverSet::load(file.clone(), lib.clone());
        assert_eq!(set.len(), 2);
        set.remove(&lib.join("kingdom/Vol 1.cbz")).unwrap();
        assert_eq!(set.len(), 1);
        let again = NoCoverSet::load(file, lib.clone());
        assert_eq!(again.len(), 1, "persisted");
        set.remove(&lib.join("Other/none.cbz")).unwrap();
        assert_eq!(set.len(), 1);
    }

    fn mtime(p: &Path) -> std::time::SystemTime {
        std::fs::metadata(p).unwrap().modified().unwrap()
    }

    fn set_mtime(p: &Path, t: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    /// A client uploads a volume's cover before its archive, so the cover is older than
    /// the archive it belongs to. It is that archive's cover: never remade.
    #[test]
    fn a_cover_uploaded_before_its_archive_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let vol = series.join("Vol 1.cbz");
        std::fs::write(series.join("Vol 1.webp"), b"a hand-made cover").unwrap();
        cbz(&vol, &[("p.png", &png(500, 700))]);
        set_mtime(&cover_of(&vol), mtime(&vol) - Duration::from_secs(600));
        assert!(thumbnail_candidates(&lib).is_empty());
        assert_eq!(
            Thumbnails::default().scan_once(&lib, &CancellationToken::new()),
            0
        );
        assert_eq!(std::fs::read(cover_of(&vol)).unwrap(), b"a hand-made cover");
    }

    /// A cover written after the archive (a reader's own upload): kept.
    #[test]
    fn a_cover_newer_than_its_archive_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let vol = series.join("Vol 1.cbz");
        cbz(&vol, &[("p.png", &png(500, 700))]);
        std::fs::write(cover_of(&vol), b"a client's cover").unwrap();
        set_mtime(&cover_of(&vol), mtime(&vol) + Duration::from_secs(5));
        assert!(thumbnail_candidates(&lib).is_empty());
        assert_eq!(
            Thumbnails::default().scan_once(&lib, &CancellationToken::new()),
            0
        );
        assert_eq!(std::fs::read(cover_of(&vol)).unwrap(), b"a client's cover");
    }

    /// The cover and the `.nocover` marker are written under the WebDAV write lock of
    /// their name (folded: every spelling), as the OCR install writes a sidecar: while a
    /// client's write of `v.WEBP` (or `V.NOCOVER`) holds it, nothing is written, and the
    /// next scan makes it.
    #[test]
    fn covers_and_markers_take_the_webdav_write_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let vol = series.join("V.cbz");
        cbz(&vol, &[("p.png", &png(500, 700))]);
        let bad = series.join("W.cbz");
        cbz(&bad, &[("notes.txt", b"x")]);
        let locks = bunko_dav::PathWriteLocks::new();
        let thumbs = Thumbnails::default();
        thumbs.set_locks(Arc::new(crate::ocr::types::DavLocks(locks.clone())));
        let stop = CancellationToken::new();
        {
            let _cover = locks.try_lock(&series.join("v.WEBP")).unwrap();
            let _marker = locks.try_lock(&series.join("w.NOCOVER")).unwrap();
            assert_eq!(thumbs.scan_once(&lib, &stop), 0);
            let mut names: Vec<String> = std::fs::read_dir(&series)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, ["V.cbz", "W.cbz"]);
        }
        assert_eq!(thumbs.scan_once(&lib, &stop), 1);
        assert!(series.join("V.webp").is_file());
        assert!(series.join("W.nocover").is_file());
    }

    /// Neither is anything written beside an archive another write holds. A cloud library,
    /// which is not walked again, gets the archive handed back for a later pass.
    #[test]
    fn covers_and_markers_wait_while_the_archive_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let (vol, bad) = (tmp.path().join("V.cbz"), tmp.path().join("W.cbz"));
        cbz(&vol, &[("p.png", &png(50, 70))]);
        cbz(&bad, &[("notes.txt", b"x")]);
        let locks = bunko_dav::PathWriteLocks::new();
        let thumbs = Thumbnails::default();
        thumbs.set_locks(Arc::new(crate::ocr::types::DavLocks(locks.clone())));
        let pass = |archives: Vec<PathBuf>| {
            let stop = CancellationToken::new();
            thumbs.make_covers_with(archives, None, &stop, &|_| false)
        };
        let both = vec![vol.clone(), bad.clone()];
        let held = [&vol, &bad].map(|p| locks.try_lock(p).unwrap());
        assert_eq!(pass(both.clone()), (0, both.clone()));
        assert_eq!(names_in(tmp.path()), ["V.cbz", "W.cbz"]);
        // The same when the write began while the cover was made.
        assert!(!publish_cover(&vol, &thumb(10), &|_| false, &thumbs.made).unwrap());
        let handed_back = std::mem::take(&mut *thumbs.made.3.lock());
        assert_eq!(handed_back, std::slice::from_ref(&vol));
        assert_eq!(names_in(tmp.path()), ["V.cbz", "W.cbz"]);
        drop(held);
        assert_eq!(pass(both), (1, vec![]));
        let all = ["V.cbz", "V.webp", "W.cbz", "W.nocover"];
        assert_eq!(names_in(tmp.path()), all);
    }

    /// The cover worker of a cloud library is back soon at an archive that another write had,
    /// and no other archive waits long for it meanwhile. In paused time, which stands still
    /// while a pass runs: only the worker's rests count.
    #[test]
    fn the_cloud_worker_is_back_soon_after_another_write() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("V.cbz");
        cbz(&archive, &[("p.png", &png(50, 70))]);
        let c = cloud(&[("Series/V.cbz", &std::fs::read(&archive).unwrap())]);
        let vol = c.root.join("Series/V.cbz");
        let locks = bunko_dav::PathWriteLocks::new();
        let thumbs = Arc::new(Thumbnails::default());
        thumbs.set_locks(Arc::new(crate::ocr::types::DavLocks(locks.clone())));
        let write = locks.try_lock(&vol).unwrap();
        let has_cover = async || {
            let vol = vol.clone();
            let look = bunko_core::mem::spawn_blocking(move || cover_path(&vol).is_some());
            look.await.unwrap()
        };
        let paused = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        paused.block_on(async {
            let stop = CancellationToken::new();
            let worker = thumbs.spawn_remote(c.root.clone(), stop.clone());
            // Its first pass is over then.
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(!has_cover().await);
            drop(write);
            let free = tokio::time::Instant::now();
            while !has_cover().await {
                assert!(free.elapsed() < Duration::from_secs(2), "still no cover");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            stop.cancel();
            worker.await.unwrap();
        });
    }

    /// A `.nocover` marker older than its archive still stands: the archive is not
    /// looked at again (a volume is replaced by deleting it, which takes the marker).
    #[test]
    fn a_nocover_marker_older_than_its_archive_stands() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let vol = series.join("Vol 1.cbz");
        cbz(&vol, &[("notes.txt", b"x")]);
        let thumbs = Thumbnails::default();
        let stop = CancellationToken::new();
        assert_eq!(thumbs.scan_once(&lib, &stop), 0);
        assert!(marker(&vol).is_file());

        set_mtime(&marker(&vol), mtime(&vol) - Duration::from_secs(600));
        assert!(thumbnail_candidates(&lib).is_empty());
        assert_eq!(thumbs.scan_once(&lib, &stop), 0);
        assert!(marker(&vol).is_file());
        assert!(!series.join("Vol 1.webp").exists());
    }

    /// An archive dated in the future (a fast clock, a copied mtime): its cover, older
    /// than it, is made once and not again on every scan.
    #[test]
    fn an_archive_dated_in_the_future_is_not_covered_again_and_again() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let vol = series.join("Vol 1.cbz");
        cbz(&vol, &[("p.png", &png(500, 700))]);
        set_mtime(
            &vol,
            std::time::SystemTime::now() + Duration::from_secs(3600),
        );
        let thumbs = Thumbnails::default();
        let stop = CancellationToken::new();
        assert_eq!(thumbs.scan_once(&lib, &stop), 1);
        assert_eq!(thumbs.scan_once(&lib, &stop), 0);
        assert!(thumbnail_candidates(&lib).is_empty());
    }

    /// A client's cover landed after the archive was judged coverless: publishing never
    /// overwrites it, whether it is newer or older than the archive.
    #[test]
    fn a_fresh_cover_written_meanwhile_is_not_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let vol = series.join("Vol 1.cbz");
        cbz(&vol, &[("p.png", &png(10, 10))]);
        std::fs::write(cover_of(&vol), b"a client's cover").unwrap();
        set_mtime(&cover_of(&vol), mtime(&vol) + Duration::from_secs(5));
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        assert!(!publish_cover(&vol, &webp, &|_| false, &MadeCovers::default()).unwrap());
        assert_eq!(std::fs::read(cover_of(&vol)).unwrap(), b"a client's cover");

        // Older than the archive (uploaded before it): still the client's, kept.
        set_mtime(&cover_of(&vol), mtime(&vol) - Duration::from_secs(5));
        assert!(!publish_cover(&vol, &webp, &|_| false, &MadeCovers::default()).unwrap());
        assert_eq!(std::fs::read(cover_of(&vol)).unwrap(), b"a client's cover");
    }

    fn cbz(path: &Path, members: &[(&str, &[u8])]) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        for (name, data) in members {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image::RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8, y as u8, 7]))
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    /// The archive moved away while its cover was being made (a reader renaming the
    /// volume, then its series): the cover is not written beside nothing, where it
    /// would keep the old folder from ever emptying.
    #[test]
    fn a_cover_is_not_published_for_an_archive_gone_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let here = series.join("Vol 1.cbz");
        cbz(&here, &[("a.png", &png(10, 10))]);
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        assert!(publish_cover(&here, &webp, &|_| false, &MadeCovers::default()).unwrap());
        assert!(cover_of(&here).exists());

        let gone = series.join("Vol 2.cbz");
        assert!(!publish_cover(&gone, &webp, &|_| false, &MadeCovers::default()).unwrap());
        assert!(!cover_of(&gone).exists());
        let names: Vec<_> = std::fs::read_dir(&series)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(!names.iter().any(|n| n.starts_with("Vol 2")), "{names:?}");
    }

    /// A case merge moving the archive (it has just come into the winning spelling's
    /// folder, its cover still in the loser's): no cover is made for it, or the one
    /// the merge moves in next would land beside it as a duplicate; it is handed back
    /// for after the merge.
    #[test]
    fn an_archive_a_case_merge_is_moving_gets_its_cover_after_the_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Kingdom");
        std::fs::create_dir_all(&series).unwrap();
        let moving = series.join("Vol 2.cbz");
        let other = series.join("Vol 1.cbz");
        cbz(&moving, &[("a.png", &png(10, 10))]);
        cbz(&other, &[("a.png", &png(10, 10))]);
        let thumbs = Thumbnails::default();
        let stop = CancellationToken::new();

        let busy = |p: &Path| p.ends_with("Vol 2.cbz");
        let (made, deferred) =
            thumbs.make_covers_with(vec![other.clone(), moving.clone()], None, &stop, &busy);
        assert_eq!((made, &deferred), (1, &vec![moving.clone()]));
        assert!(cover_of(&other).exists());
        assert!(!cover_of(&moving).exists());
        assert_eq!(thumbs.pending(), 0);

        // The merge opened while the cover was being made: it is not published.
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        assert!(!publish_cover(&moving, &webp, &busy, &MadeCovers::default()).unwrap());
        assert!(!cover_of(&moving).exists());

        // The merge done: the archive gets its cover.
        let (made, deferred) = thumbs.make_covers_with(deferred, None, &stop, &|_| false);
        assert_eq!((made, deferred), (1, vec![]));
        assert!(cover_of(&moving).exists());
    }

    /// A reader's MOVE of the archive lands while its cover is being published: the
    /// move's hook waits for the publish, which sees the archive gone, and no cover is
    /// left under either name. One that lands after the publish takes the cover along.
    #[test]
    fn a_move_landing_mid_publish_leaves_no_cover_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 1 renamed.cbz"));
        cbz(&from, &[("a.png", &png(10, 10))]);
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        let made = Arc::new(MadeCovers::default());

        let hook = Mutex::new(None);
        let mid_publish = |cbz: &Path| {
            // The archive's last check passed: the MOVE renames it, and its hook runs.
            std::fs::rename(cbz, &to).unwrap();
            let (made, from, to) = (made.clone(), from.clone(), to.clone());
            *hook.lock() = Some(std::thread::spawn(move || made.archive_moved(&from, &to)));
            false
        };
        assert!(!publish_cover(&from, &webp, &mid_publish, &made).unwrap());
        hook.lock().take().unwrap().join().unwrap();
        let names: Vec<_> = std::fs::read_dir(&series)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["Vol 1 renamed.cbz"]);

        // Published, then moved: the cover follows the archive.
        assert!(publish_cover(&to, &webp, &|_| false, &made).unwrap());
        let back = series.join("Vol 1.cbz");
        std::fs::rename(&to, &back).unwrap();
        made.archive_moved(&to, &back);
        let mut names: Vec<_> = std::fs::read_dir(&series)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["Vol 1.cbz", "Vol 1.webp"]);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A MOVE or DELETE of the archive lands after the check that follows the publish,
    /// before the cover is recorded: its hook waits for the record, then takes the
    /// cover along (or away). Without the lock the hook would find nothing recorded and
    /// leave the cover beside nothing.
    #[test]
    fn a_move_or_delete_landing_before_the_record_takes_the_cover() {
        for delete in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let series = tmp.path().join("Series");
            std::fs::create_dir_all(&series).unwrap();
            let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 1 renamed.cbz"));
            cbz(&from, &[("a.png", &png(10, 10))]);
            let webp =
                bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE)
                    .unwrap();
            let made = Arc::new(MadeCovers::default());
            let hook = Mutex::new(None);
            let before_record = |cbz: &Path| {
                if delete {
                    std::fs::remove_file(cbz).unwrap();
                } else {
                    std::fs::rename(cbz, &to).unwrap();
                }
                let (made, from, to) = (made.clone(), from.clone(), to.clone());
                let (done, finished) = std::sync::mpsc::channel();
                *hook.lock() = Some(std::thread::spawn(move || {
                    if delete {
                        made.archives_removed(&[from]);
                    } else {
                        made.archive_moved(&from, &to);
                    }
                    let _ = done.send(());
                }));
                // Unlocked, the hook would be done by now, before the record.
                let _ = finished.recv_timeout(Duration::from_millis(200));
            };
            let read = stamp(&from).unwrap();
            assert!(
                publish_cover_with(&from, read, &webp, &|_| false, &made, &before_record).unwrap()
            );
            hook.lock().take().unwrap().join().unwrap();
            let want: &[&str] = if delete {
                &[]
            } else {
                &["Vol 1 renamed.cbz", "Vol 1 renamed.webp"]
            };
            assert_eq!(names_in(&series), want, "delete: {delete}");
        }
    }

    /// A covered archive is announced as gone while a MOVE brings another one in under
    /// its name. The move's hook waits until the gone archive's cover is removed, and
    /// brings its own.
    #[test]
    fn a_move_over_an_archive_whose_cover_is_being_removed_keeps_its_cover() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 2.cbz"));
        let made = Arc::new(MadeCovers::default());
        for (cbz_path, width) in [(&from, 10), (&to, 20)] {
            cbz(cbz_path, &[("a.png", &png(width, 10))]);
            let webp =
                bunko_thumb::make_thumbnail_limited(&png(width, 10), MAX_DECODE_BYTES, MAX_SIDE)
                    .unwrap();
            assert!(publish_cover(cbz_path, &webp, &|_| false, &made).unwrap());
        }
        let picture = std::fs::read(cover_of(&from)).unwrap();
        std::fs::remove_file(&to).unwrap();
        let hook = Mutex::new(None);
        let before_remove = || {
            std::fs::rename(&from, &to).unwrap();
            let (made, from, to) = (made.clone(), from.clone(), to.clone());
            let (done, finished) = std::sync::mpsc::channel();
            *hook.lock() = Some(std::thread::spawn(move || {
                made.archive_moved(&from, &to);
                let _ = done.send(());
            }));
            // The hook is given time to run now; it has to wait for the removal.
            let _ = finished.recv_timeout(Duration::from_millis(200));
        };
        made.archives_removed_with(std::slice::from_ref(&to), &before_remove);
        hook.lock().take().unwrap().join().unwrap();
        assert_eq!(names_in(&series), ["Vol 2.cbz", "Vol 2.webp"]);
        assert_eq!(std::fs::read(cover_of(&to)).unwrap(), picture);
    }

    /// The archive's arrival under its new name woke the cover worker, which covered
    /// it before the move's hook ran: a move seen in the cloud, whose notice comes only
    /// with its hooks (a WebDAV MOVE's comes before its rename, and the worker waits:
    /// `a_moving_archives_new_name_is_left_to_its_move`; on Windows CI it used to win
    /// that race). The cover that came with the archive replaces that one and still
    /// goes along on the next move; on a cloud library keeping the worker's re-uploaded
    /// the cover as a new node and deleted the moved one (`cloud_bridge_put.rs`). A
    /// cover Bunko did not make at the new name (the reader moved its own first) stays.
    #[test]
    fn a_cover_made_under_the_new_name_before_the_hook_gives_way() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 1 renamed.cbz"));
        cbz(&from, &[("a.png", &png(10, 10))]);
        let thumb = |w| {
            bunko_thumb::make_thumbnail_limited(&png(w, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap()
        };
        let (moving, worker) = (thumb(10), thumb(12));
        assert_ne!(moving, worker);
        let made = MadeCovers::default();
        assert!(publish_cover(&from, &moving, &|_| false, &made).unwrap());
        std::fs::rename(&from, &to).unwrap();
        // The worker runs before the hook.
        assert!(publish_cover(&to, &worker, &|_| false, &made).unwrap());
        made.archive_moved(&from, &to);
        assert_eq!(
            names_in(&series),
            ["Vol 1 renamed.cbz", "Vol 1 renamed.webp"]
        );
        assert_eq!(
            std::fs::read(cover_path(&to).unwrap()).unwrap(),
            moving,
            "the moved cover"
        );
        let back = series.join("Vol 1.cbz");
        std::fs::rename(&to, &back).unwrap();
        made.archive_moved(&to, &back);
        assert_eq!(names_in(&series), ["Vol 1.cbz", "Vol 1.webp"]);
        assert_eq!(std::fs::read(cover_path(&back).unwrap()).unwrap(), moving);

        // The reader's own cover at the new name wins over the one Bunko made.
        std::fs::write(
            bunko_library::sidecar::with_suffix(&to, ".webp"),
            b"the reader's",
        )
        .unwrap();
        std::fs::rename(&back, &to).unwrap();
        made.archive_moved(&back, &to);
        assert_eq!(
            names_in(&series),
            ["Vol 1 renamed.cbz", "Vol 1 renamed.webp"]
        );
        assert_eq!(
            std::fs::read(cover_path(&to).unwrap()).unwrap(),
            b"the reader's"
        );
    }

    /// The move's hook takes the new name's cover under the WebDAV write lock of that
    /// name, in any spelling, as a published cover is: while a client writes it
    /// (`VOL 1 RENAMED.WEBP` locked), neither the cover Bunko made there gives way nor
    /// the moving one lands there; the client's write wins and the made cover goes.
    #[test]
    fn a_moves_cover_waits_for_no_client_writing_the_new_name() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 1 renamed.cbz"));
        cbz(&from, &[("a.png", &png(10, 10))]);
        let (moving, worker) = (thumb(10), thumb(12));
        let locks = bunko_dav::PathWriteLocks::new();
        let made = MadeCovers::default();
        let _ = made
            .2
            .set(Arc::new(crate::ocr::types::DavLocks(locks.clone())));
        assert!(publish_cover(&from, &moving, &|_| false, &made).unwrap());
        std::fs::rename(&from, &to).unwrap();
        assert!(publish_cover(&to, &worker, &|_| false, &made).unwrap());
        {
            let _client = locks.try_lock(&series.join("VOL 1 RENAMED.WEBP")).unwrap();
            made.archive_moved(&from, &to);
        }
        assert_eq!(
            names_in(&series),
            ["Vol 1 renamed.cbz", "Vol 1 renamed.webp"]
        );
        assert_eq!(
            std::fs::read(cover_path(&to).unwrap()).unwrap(),
            worker,
            "nothing at the locked name was touched"
        );
    }

    /// A cover that cannot go along with its archive (here a client is writing the cover's
    /// new name) goes, and the worker is sent to the archive once the move is over. The
    /// name is free by then (the client's write came to nothing), and it is covered.
    #[test]
    fn the_worker_looks_again_at_an_archive_whose_cover_was_given_up() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 2.cbz"));
        cbz(&from, &[("a.png", &png(10, 10))]);
        let locks = bunko_dav::PathWriteLocks::new();
        let made = Arc::new(MadeCovers::default());
        let _ = made
            .2
            .set(Arc::new(crate::ocr::types::DavLocks(locks.clone())));
        let again = Arc::new(Mutex::new(Vec::new()));
        *made.1.again.lock() = Some({
            let again = again.clone();
            Arc::new(move |p: PathBuf| again.lock().push(p))
        });
        assert!(publish_cover(&from, &thumb(10), &|_| false, &made).unwrap());
        let notice = made.moving(&to);
        std::fs::rename(&from, &to).unwrap();
        let client = locks.try_lock(&cover_of(&to)).unwrap();
        made.archive_moved(&from, &to);
        assert_eq!(names_in(&series), ["Vol 2.cbz"]);
        drop(client);
        assert!(again.lock().is_empty(), "not before the move is over");
        drop(notice);
        assert_eq!(*again.lock(), std::slice::from_ref(&to));
        assert!(ensure_cover(&to, None, &|_| false, &made).unwrap());
        assert_eq!(names_in(&series), ["Vol 2.cbz", "Vol 2.webp"]);
    }

    fn thumb(w: u32) -> Vec<u8> {
        bunko_thumb::make_thumbnail_limited(&png(w, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap()
    }

    /// A MOVE's notice keeps the cover worker off the archive's new name until the move
    /// is over: the store has the archive there before the move's hook runs (and may
    /// have announced it, waking the worker), and a cover made then would meet the one
    /// moving along. Windows CI showed it: the worker covered the new name first, and
    /// on a cloud library the moved cover's node was deleted for a new upload. The
    /// worker is sent back to a name it passed over once the notice is withdrawn,
    /// whether the hook ran or the rename failed; never for one it did not come for. A
    /// notice somehow never withdrawn lapses.
    #[test]
    fn a_moving_archives_new_name_is_left_to_its_move() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 1 renamed.cbz"));
        cbz(&from, &[("a.png", &png(10, 10))]);
        let (moving, worker) = (thumb(10), thumb(12));
        let made = Arc::new(MadeCovers::default());
        let again = Arc::new(Mutex::new(Vec::new()));
        *made.1.again.lock() = Some({
            let again = again.clone();
            Arc::new(move |p: PathBuf| again.lock().push(p))
        });
        assert!(publish_cover(&from, &moving, &|_| false, &made).unwrap());

        let notice = made.moving(&to);
        std::fs::rename(&from, &to).unwrap();
        // The worker, woken by the arrival, passes the new name over.
        assert!(!publish_cover(&to, &worker, &|_| false, &made).unwrap());
        assert!(!ensure_cover(&to, None, &|_| false, &made).unwrap());
        assert_eq!(names_in(&series), ["Vol 1 renamed.cbz", "Vol 1.webp"]);
        made.archive_moved(&from, &to);
        drop(notice);
        assert_eq!(
            names_in(&series),
            ["Vol 1 renamed.cbz", "Vol 1 renamed.webp"]
        );
        assert_eq!(
            std::fs::read(cover_path(&to).unwrap()).unwrap(),
            moving,
            "moved"
        );
        // Sent back once: the cover came with the archive, and stays.
        assert_eq!(*again.lock(), std::slice::from_ref(&to));
        assert!(!publish_cover(&to, &worker, &|_| false, &made).unwrap());
        assert_eq!(std::fs::read(cover_path(&to).unwrap()).unwrap(), moving);

        // A rename that failed drops its notice without the hook: sent back, the
        // worker covers the name.
        let other = series.join("Vol 2.cbz");
        cbz(&other, &[("a.png", &png(10, 10))]);
        let notice = made.moving(&other);
        assert!(!publish_cover(&other, &worker, &|_| false, &made).unwrap());
        drop(notice);
        assert_eq!(again.lock().last(), Some(&other));
        assert!(publish_cover(&other, &worker, &|_| false, &made).unwrap());

        // A notice the worker never met sends it nowhere.
        again.lock().clear();
        drop(made.moving(&series.join("Vol 3.cbz")));
        assert!(again.lock().is_empty());

        // A notice never withdrawn lapses.
        let third = series.join("Vol 3.cbz");
        cbz(&third, &[("a.png", &png(10, 10))]);
        let _kept = made.moving(&third);
        let long_ago = Instant::now()
            .checked_sub(MOVING_KEPT + Duration::from_secs(1))
            .expect("the clock goes back that far");
        for n in made.1.names.lock().values_mut() {
            n.since = long_ago;
        }
        assert!(publish_cover(&third, &worker, &|_| false, &made).unwrap());
    }

    /// The hooks' notice: a WebDAV MOVE's is up from `archive_moving` until its guard
    /// goes. A move seen in the cloud is followed up later on another thread: its notice
    /// goes up as the store's events thread hands the hook over (without waiting for
    /// the cover lock) and comes down once the follow-up ran.
    #[test]
    fn a_moves_notice_lasts_until_its_cover_hook_ran() {
        use bunko_dav::DavHooks as _;
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("Series");
        std::fs::create_dir_all(&series).unwrap();
        let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 1 renamed.cbz"));
        cbz(&from, &[("a.png", &png(10, 10))]);
        let thumbs = Arc::new(Thumbnails::default());
        assert!(publish_cover(&from, &thumb(10), &|_| false, &thumbs.made).unwrap());

        let notice = thumbs.archive_moving(&from, &to);
        assert!(thumbs.made.1.passes_over(&to));
        drop(notice);
        assert!(!thumbs.made.1.passes_over(&to));

        std::fs::rename(&from, &to).unwrap();
        {
            // Held: the follow-up cannot run yet.
            let _held = thumbs.made.0.lock();
            let (t, f, d) = (thumbs.clone(), from.clone(), to.clone());
            let (done, handed) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name(bunko_remote::store::EVENTS_THREAD.into())
                .spawn(move || {
                    t.archive_moved(&f, &d);
                    let _ = done.send(());
                })
                .unwrap();
            handed
                .recv_timeout(Duration::from_secs(5))
                .expect("the events thread does not wait for a cover");
            assert!(thumbs.made.1.passes_over(&to), "left to the follow-up");
        }
        thumbs.follow.flush();
        assert!(!thumbs.made.1.passes_over(&to), "withdrawn after it");
        assert_eq!(
            names_in(&series),
            ["Vol 1 renamed.cbz", "Vol 1 renamed.webp"]
        );
    }

    /// A cloud library over the in-memory provider, mounted, its first sync done.
    /// Deferred writes leave while `open` holds.
    struct Cloud {
        root: PathBuf,
        fake: Arc<bunko_remote::fake::FakeBackend>,
        store: Arc<bunko_remote::RemoteStore<bunko_remote::fake::FakeBackend>>,
        open: Arc<std::sync::atomic::AtomicBool>,
        _mount: bunko_store::MountGuard,
        _tmp: tempfile::TempDir,
    }

    const FOLDER: &str = "mokuro-reader";

    fn cloud(files: &[(&str, &[u8])]) -> Cloud {
        let fake = bunko_remote::fake::FakeBackend::drive_like();
        fake.reader_mkdir(FOLDER);
        for (rel, bytes) in files {
            fake.reader_put(&format!("{FOLDER}/{rel}"), bytes);
        }
        let fake = Arc::new(fake);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cloud/s/library");
        let mut cfg =
            bunko_remote::RemoteStoreConfig::new(&root, tmp.path().join("cloud/s"), FOLDER);
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = false;
        cfg.retry_base = Duration::from_millis(20);
        cfg.mount_id = 7;
        let store = bunko_remote::RemoteStore::open_shared(cfg, fake.clone()).unwrap();
        let open = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let open = open.clone();
            store.set_lease_gate(Arc::new(move || open.load(Ordering::Acquire)));
        }
        let mount = bunko_store::mount(store.clone() as Arc<dyn bunko_store::LibraryStore>);
        assert!(store.wait_steady(Duration::from_secs(20)));
        Cloud {
            root,
            fake,
            store,
            open,
            _mount: mount,
            _tmp: tmp,
        }
    }

    impl Cloud {
        fn node(&self, rel: &str) -> Option<bunko_remote::RNode> {
            self.fake.node_at(&format!("{FOLDER}/{rel}"))
        }

        fn idle(&self) {
            assert!(
                self.store.wait_outbox_idle(Duration::from_secs(20)),
                "{:?}",
                self.store.outbox()
            );
        }
    }

    /// Holds the provider's uploads at their start until opened (or dropped);
    /// `entered` hears of each one that started.
    struct UploadGate {
        shut: Arc<(Mutex<bool>, parking_lot::Condvar)>,
        entered: std::sync::mpsc::Receiver<()>,
    }

    impl UploadGate {
        fn shut(fake: &bunko_remote::fake::FakeBackend) -> UploadGate {
            let shut = Arc::new((Mutex::new(true), parking_lot::Condvar::new()));
            let (tx, entered) = std::sync::mpsc::channel();
            let (tx, held) = (Mutex::new(tx), shut.clone());
            fake.set_call_hook(Some(Arc::new(move |op| {
                if op != bunko_remote::fake::FakeOp::Upload {
                    return;
                }
                let _ = tx.lock().send(());
                let mut shut = held.0.lock();
                while *shut {
                    held.1.wait(&mut shut);
                }
            })));
            UploadGate { shut, entered }
        }

        fn open(&self) {
            *self.shut.0.lock() = false;
            self.shut.1.notify_all();
        }
    }

    impl Drop for UploadGate {
        fn drop(&mut self) {
            self.open();
        }
    }

    /// On a cloud library the cover worker covered the archive's new name before the
    /// move's hook ran (a move seen in the cloud; or the cover of a volume a MOVE then
    /// replaced), and that cover is still staged, on its way to the provider (the
    /// worker took it and the upload has begun), or landed: in each case it gives way
    /// and the moved cover's node takes the name, moved by id. The cover on its way was
    /// the Windows CI failure's last form (e97faa0's fix covered the other two): the
    /// store's remove left it pending, so the hook took the name for taken and deleted
    /// the moved node, and the worker's upload then landed as a new one.
    #[test]
    fn a_cover_bunko_made_under_the_new_name_gives_way_on_a_cloud_library() {
        for state in ["landed", "staged", "on its way"] {
            let c = cloud(&[("Series/Vol 1.cbz", b"an archive")]);
            let (from, to) = (
                c.root.join("Series/Vol 1.cbz"),
                c.root.join("Series/Vol 1 renamed.cbz"),
            );
            let (moving, worker) = (thumb(10), thumb(12));
            let made = Arc::new(MadeCovers::default());
            assert!(publish_cover(&from, &moving, &|_| false, &made).unwrap());
            c.idle();
            let cover = c.node("Series/Vol 1.webp").unwrap().pid;
            fs::rename(&from, &to).unwrap();
            let gate = (state == "on its way").then(|| UploadGate::shut(&c.fake));
            if state == "staged" {
                c.open.store(false, Ordering::Release);
            }
            // The worker covers the new name before the hook runs.
            assert!(publish_cover(&to, &worker, &|_| false, &made).unwrap());
            match &gate {
                Some(g) => g.entered.recv_timeout(Duration::from_secs(20)).unwrap(),
                None if state == "landed" => c.idle(),
                None => {}
            }
            let (tx, rx) = std::sync::mpsc::channel::<&str>();
            let settle = Mutex::new(tx.clone());
            c.store.set_failpoint(Some(Arc::new(move |at: &str| {
                if at == "settle" {
                    let _ = settle.lock().send("settle");
                }
                false
            })));
            let hook = {
                let (made, from, to) = (made.clone(), from.clone(), to.clone());
                std::thread::spawn(move || {
                    made.archive_moved(&from, &to);
                    let _ = tx.send("done");
                })
            };
            if let Some(g) = &gate {
                // The hook waits for the upload on its way before it frees the name.
                let first = rx.recv_timeout(Duration::from_secs(20)).unwrap();
                assert_eq!(first, "settle", "{state}");
                g.open();
            }
            hook.join().unwrap();
            c.open.store(true, Ordering::Release);
            c.idle();
            let named = c.node("Series/Vol 1 renamed.webp");
            assert_eq!(
                named.as_ref().map(|n| &n.pid),
                Some(&cover),
                "{state}: the moved cover's node"
            );
            assert_eq!(c.fake.content(&cover), Some(moving.clone()), "{state}");
            assert!(c.node("Series/Vol 1.webp").is_none(), "{state}");
            let uploads = c.fake.upload_log();
            if state == "staged" {
                assert_eq!(uploads, ["Vol 1.webp"], "never sent");
            } else {
                assert_eq!(uploads, ["Vol 1.webp", "Vol 1 renamed.webp"], "{state}");
                assert_eq!(c.fake.deleted_log().len(), 1, "{state}: the worker's went");
            }
            assert_eq!(
                fs::read(cover_path(&to).unwrap()).unwrap(),
                moving,
                "{state}: as the library reads it"
            );
        }
    }

    /// A folder removed or moved away is no archive: the cover made for a loose archive
    /// of the folder's name beside it (`Series.cbz` next to `Series/`) stays.
    #[test]
    fn a_folder_removed_leaves_the_cover_of_an_archive_named_like_it() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("Series")).unwrap();
        std::fs::create_dir_all(lib.join("Vol.1")).unwrap();
        let loose = lib.join("Series.cbz");
        let dotted = lib.join("Vol.cbz");
        cbz(&loose, &[("a.png", &png(10, 10))]);
        cbz(&dotted, &[("a.png", &png(10, 10))]);
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        let made = MadeCovers::default();
        assert!(publish_cover(&loose, &webp, &|_| false, &made).unwrap());
        assert!(publish_cover(&dotted, &webp, &|_| false, &made).unwrap());
        std::fs::remove_dir_all(lib.join("Series")).unwrap();
        std::fs::remove_dir_all(lib.join("Vol.1")).unwrap();
        made.archives_removed(&[lib.join("Series"), lib.join("Vol.1")]);
        assert_eq!(
            names_in(&lib),
            ["Series.cbz", "Series.webp", "Vol.cbz", "Vol.webp"]
        );
    }

    /// A case-only rename of an archive (`vol 1.cbz` to `Vol 1.cbz`) takes the cover
    /// Bunko made along, respelled like it, never removed: the same listing on every
    /// host. A move reported through another path form of the library (a symlinked
    /// root; macOS `/private/var`, Windows `\\?\`) finds the record too.
    #[test]
    fn a_case_only_rename_respells_the_cover_made_for_it() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let lib = real.join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let from = lib.join("S/vol 1.cbz");
        cbz(&from, &[("a.png", &png(10, 10))]);
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        let made = MadeCovers::default();
        assert!(publish_cover(&from, &webp, &|_| false, &made).unwrap());
        // The hooks report canonical paths.
        let canon = std::fs::canonicalize(&lib).unwrap();
        let to = canon.join("S/Vol 1.cbz");
        bunko_store::fs::rename(canon.join("S/vol 1.cbz"), &to).unwrap();
        made.archive_moved(&canon.join("S/vol 1.cbz"), &to);
        assert_eq!(names_in(&lib.join("S")), ["Vol 1.cbz", "Vol 1.webp"]);
        // And it goes along again, under its new name.
        let renamed = canon.join("S/Vol 2.cbz");
        bunko_store::fs::rename(&to, &renamed).unwrap();
        made.archive_moved(&to, &renamed);
        assert_eq!(names_in(&lib.join("S")), ["Vol 2.cbz", "Vol 2.webp"]);
    }

    /// An archive Bunko made a cover for moves onto a name whose cover is a hidden case
    /// variant's own (`v.webp` beside the hidden `v.cbz`): the made cover goes, and no
    /// second spelling (`V.webp`) is written beside the hidden one's. Where the disk
    /// keeps one spelling, `v.webp` is the moved archive's own and stays as it was.
    #[test]
    fn a_moved_archive_never_gets_a_cover_beside_a_hidden_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(lib.join("S")).unwrap();
        std::fs::create_dir_all(lib.join("A")).unwrap();
        std::fs::write(lib.join("S/v.cbz"), b"hidden").unwrap();
        std::fs::write(lib.join("S/v.webp"), b"hidden cover").unwrap();
        let from = lib.join("A/Vol.cbz");
        cbz(&from, &[("a.png", &png(10, 10))]);
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        let made = MadeCovers::default();
        assert!(publish_cover(&from, &webp, &|_| false, &made).unwrap());
        let to = lib.join("S/V.cbz");
        let two = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&to)
            .is_ok();
        let two = two && names_in(&lib.join("S")).contains(&"v.cbz".to_string());
        if two {
            std::fs::remove_file(&to).unwrap();
            bunko_store::fs::rename(&from, &to).unwrap();
        } else {
            std::fs::remove_file(lib.join("S/v.cbz")).unwrap();
            bunko_store::fs::rename(&from, &to).unwrap();
        }
        made.archive_moved(&from, &to);
        if two {
            assert_eq!(names_in(&lib.join("S")), ["V.cbz", "v.cbz", "v.webp"]);
        } else {
            assert_eq!(names_in(&lib.join("S")), ["V.cbz", "v.webp"]);
        }
        assert_eq!(
            std::fs::read(lib.join("S/v.webp")).unwrap(),
            b"hidden cover"
        );
        assert_eq!(names_in(&lib.join("A")), Vec::<String>::new());
    }

    /// The record of covers made is pruned as covers are made too, not only when an
    /// archive moves: a first scan of a large library does not keep one entry per
    /// volume for good.
    #[test]
    fn old_cover_records_are_pruned_as_covers_are_made() {
        let tmp = tempfile::tempdir().unwrap();
        let cbz_path = tmp.path().join("Vol 1.cbz");
        cbz(&cbz_path, &[("a.png", &png(10, 10))]);
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        let made = MadeCovers::default();
        let long_ago = Instant::now()
            .checked_sub(MADE_KEPT + Duration::from_secs(1))
            .expect("the clock goes back that far");
        made.0
            .lock()
            .insert(tmp.path().join("Old.webp"), (3, long_ago));
        assert!(publish_cover(&cbz_path, &webp, &|_| false, &made).unwrap());
        let kept: Vec<PathBuf> = made.0.lock().keys().cloned().collect();
        assert_eq!(kept, [MadeCovers::key(&cover_of(&cbz_path))]);
    }

    /// The cloud's hooks (on its events thread) hand a MOVE's two follow-ups over in
    /// order, and they run in that order: the cover follows the archive, never removed
    /// by the "archive gone" step first. The events thread never waits for the lock.
    #[test]
    fn the_cloud_hooks_follow_ups_run_in_order() {
        use bunko_dav::DavHooks as _;
        for round in 0..10 {
            let tmp = tempfile::tempdir().unwrap();
            let series = tmp.path().join("Series");
            std::fs::create_dir_all(&series).unwrap();
            let (from, to) = (series.join("Vol 1.cbz"), series.join("Vol 1 renamed.cbz"));
            cbz(&from, &[("a.png", &png(10, 10))]);
            let webp =
                bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE)
                    .unwrap();
            let thumbs = Arc::new(Thumbnails::default());
            assert!(publish_cover(&from, &webp, &|_| false, &thumbs.made).unwrap());
            let cover = std::fs::read(cover_of(&from)).unwrap();
            std::fs::rename(&from, &to).unwrap();
            {
                // Held: both follow-ups are handed over before either can run.
                let _held = thumbs.made.0.lock();
                let (t, from, to) = (thumbs.clone(), from.clone(), to.clone());
                let (done, handed) = std::sync::mpsc::channel();
                std::thread::Builder::new()
                    .name(bunko_remote::store::EVENTS_THREAD.into())
                    .spawn(move || {
                        t.archive_moved(&from, &to);
                        t.archives_removed(&[from]);
                        let _ = done.send(());
                    })
                    .unwrap();
                handed
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the events thread does not wait for a cover");
            }
            thumbs.follow.flush();
            assert_eq!(
                names_in(&series),
                ["Vol 1 renamed.cbz", "Vol 1 renamed.webp"],
                "round {round}"
            );
            assert_eq!(std::fs::read(cover_of(&to)).unwrap(), cover, "followed");
        }
    }

    /// Anywhere but on the events thread (a WebDAV request) the follow-up is done when
    /// the hook returns, so the MOVE answers with the cover already in place.
    #[test]
    fn a_dav_hook_follows_up_before_it_returns() {
        use bunko_dav::DavHooks as _;
        let tmp = tempfile::tempdir().unwrap();
        let (from, to) = (tmp.path().join("Vol 1.cbz"), tmp.path().join("Vol 2.cbz"));
        cbz(&from, &[("a.png", &png(10, 10))]);
        let webp =
            bunko_thumb::make_thumbnail_limited(&png(10, 10), MAX_DECODE_BYTES, MAX_SIDE).unwrap();
        let thumbs = Thumbnails::default();
        assert!(publish_cover(&from, &webp, &|_| false, &thumbs.made).unwrap());
        std::fs::rename(&from, &to).unwrap();
        thumbs.archive_moved(&from, &to);
        thumbs.archives_removed(&[from]);
        assert_eq!(names_in(tmp.path()), ["Vol 2.cbz", "Vol 2.webp"]);
    }

    #[test]
    fn covers_markers_and_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        // Plain code-point order: "B/1.png" < "a.png"; the text file is skipped.
        cbz(
            &series.join("Vol 1.cbz"),
            &[
                ("a.png", &png(10, 10)),
                ("B/1.png", &png(500, 700)),
                ("0.txt", b"x"),
            ],
        );
        cbz(&series.join("Vol 2.cbz"), &[("notes.txt", b"x")]);
        std::fs::write(series.join("Vol 3.cbz"), b"not a zip").unwrap();
        cbz(&series.join("Vol 4.cbz"), &[("p.jpg", b"garbage")]);
        cbz(&series.join("Done.cbz"), &[("p.png", &png(10, 10))]);
        std::fs::write(series.join("Done.webp"), b"x").unwrap();

        let thumbs = Thumbnails::default();
        assert_eq!(thumbnail_candidates(&lib).len(), 4);
        let made = thumbs.scan_once(&lib, &CancellationToken::new());
        assert_eq!(made, 1);
        let webp = std::fs::read(series.join("Vol 1.webp")).unwrap();
        let img = image::load_from_memory(&webp).unwrap();
        assert_eq!((img.width(), img.height()), (250, 350), "the 500x700 page");
        assert!(series.join("Vol 2.nocover").is_file());
        assert!(series.join("Vol 3.nocover").is_file());
        // An undecodable cover: no marker, and not retried while unchanged.
        assert!(!series.join("Vol 4.nocover").exists());
        assert!(!series.join("Vol 4.webp").exists());
        assert_eq!(thumbs.pending(), 0);
        assert_eq!(thumbs.scan_once(&lib, &CancellationToken::new()), 0);
        assert_eq!(thumbnail_candidates(&lib).len(), 1);
        // Replaced by a good archive: tried again.
        let again = series.join("Vol 4.cbz");
        cbz(&again, &[("p.png", &png(300, 200))]);
        let file = std::fs::File::options().write(true).open(&again).unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        file.set_modified(later).unwrap();
        drop(file);
        // Somebody's own file, of the name an older version wrote each cover to.
        std::fs::write(series.join("Vol 4.webp.tmp"), b"mine").unwrap();
        assert_eq!(thumbs.scan_once(&lib, &CancellationToken::new()), 1);
        let names = std::fs::read_dir(&series).unwrap();
        let temps: Vec<_> = names
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert_eq!(temps, ["Vol 4.webp.tmp"]);
        assert_eq!(
            std::fs::read(series.join("Vol 4.webp.tmp")).unwrap(),
            b"mine"
        );
    }

    /// The per-user tree at the root (a cloud progress user's `history/`) is no volume:
    /// no cover is written into it. A series folder's own `history/` still is one.
    #[test]
    fn the_per_user_tree_gets_no_covers() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("history/dev-1")).unwrap();
        std::fs::create_dir_all(lib.join("Series/history")).unwrap();
        cbz(&lib.join("history/dev-1/x.cbz"), &[("p.png", &png(20, 30))]);
        cbz(
            &lib.join("Series/history/v.cbz"),
            &[("p.png", &png(20, 30))],
        );
        assert_eq!(
            thumbnail_candidates(&lib),
            vec![lib.join("Series/history/v.cbz")]
        );
        // A cloud library's walk of an arrived folder knows the library from its records.
        let nocover = NoCoverSet::load(tmp.path().join("nocover.json"), lib.clone());
        assert!(thumbnail_candidates_with(&lib.join("history"), Some(&nocover)).is_empty());
    }

    /// Regression (upgrade test): neither 0.5.3 nor 0.7 made a cover for `Vol.CBZ`: the
    /// walk asked for exactly `.cbz` though every other archive check ignores case.
    #[test]
    fn upper_case_archives_get_covers() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        cbz(&series.join("Vol 1.CBZ"), &[("p.png", &png(20, 30))]);
        cbz(&series.join("Vol 2.Cbz"), &[("p.png", &png(20, 30))]);
        assert_eq!(thumbnail_candidates(&lib).len(), 2);
        let thumbs = Thumbnails::default();
        assert_eq!(thumbs.scan_once(&lib, &CancellationToken::new()), 2);
        assert!(series.join("Vol 1.webp").is_file());
        assert!(series.join("Vol 2.webp").is_file());
        assert!(thumbnail_candidates(&lib).is_empty());
    }

    /// Regression: a volume whose pages are all JPEG XL got a `.nocover` marker
    /// ("no image") instead of a cover.
    #[test]
    fn jxl_volumes_get_covers() {
        let page = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        cbz(
            &series.join("Vol 1.cbz"),
            &[("v/002.jxl", &page), ("v/001.jxl", &page)],
        );
        let thumbs = Thumbnails::default();
        assert_eq!(thumbs.scan_once(&lib, &CancellationToken::new()), 1);
        assert!(!series.join("Vol 1.nocover").exists());
        let img =
            image::load_from_memory(&std::fs::read(series.join("Vol 1.webp")).unwrap()).unwrap();
        assert_eq!(
            (img.width(), img.height()),
            bunko_thumb::contain_size(24, 16, bunko_thumb::THUMBNAIL_BOX)
        );
    }

    /// Upgrade: 0.7.4 and older could not read JPEG XL, so they marked a volume of JPEG
    /// XL pages `.nocover` ("no image"), and the marker stops every later look. Those
    /// markers go; the others stay.
    #[test]
    fn jxl_nocover_markers_are_cleared() {
        let page = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        cbz(&series.join("Vol 1.cbz"), &[("v/001.jxl", &page)]);
        cbz(&series.join("Vol 2.CBZ"), &[("v/001.JXL", &page)]);
        cbz(&series.join("Vol 3.cbz"), &[("notes.txt", b"x")]);
        std::fs::write(series.join("Vol 4.cbz"), b"not a zip").unwrap();
        for stem in ["Vol 1", "Vol 2", "Vol 3", "Vol 4", "Orphan"] {
            std::fs::write(series.join(format!("{stem}.nocover")), b"").unwrap();
        }
        assert_eq!(clear_jxl_nocovers(&lib), 2);
        assert!(!series.join("Vol 1.nocover").exists());
        assert!(!series.join("Vol 2.nocover").exists());
        for stem in ["Vol 3", "Vol 4", "Orphan"] {
            assert!(series.join(format!("{stem}.nocover")).is_file(), "{stem}");
        }
        let thumbs = Thumbnails::default();
        assert_eq!(thumbs.scan_once(&lib, &CancellationToken::new()), 2);
        assert!(series.join("Vol 1.webp").is_file());
        assert!(series.join("Vol 2.webp").is_file());
        assert_eq!(clear_jxl_nocovers(&lib), 0);
    }

    /// The marker cleared is the one the folder lists in any spelling (`V.NOCOVER`),
    /// and the cover made after it is that volume's only cover: no second spelling.
    #[test]
    fn jxl_nocover_markers_are_cleared_in_any_spelling() {
        let page = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("Series");
        std::fs::create_dir_all(&series).unwrap();
        cbz(&series.join("Vol 1.cbz"), &[("v/001.jxl", &page)]);
        std::fs::write(series.join("Vol 1.NOCOVER"), b"").unwrap();
        assert_eq!(clear_jxl_nocovers(&lib), 1);
        let thumbs = Thumbnails::default();
        assert_eq!(thumbs.scan_once(&lib, &CancellationToken::new()), 1);
        let mut names: Vec<String> = std::fs::read_dir(&series)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["Vol 1.cbz", "Vol 1.webp"]);
    }

    /// A record kept under another spelling of its archive's name matches no archive:
    /// it is not taken for the volume listed now (whose cover pass already looks).
    #[test]
    fn a_jxl_nocover_record_of_another_spelling_is_left() {
        let page = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("S");
        std::fs::create_dir_all(&series).unwrap();
        let file = tmp.path().join("nocover.json");
        let old = series.join("old.cbz");
        cbz(&old, &[("v/001.jxl", &page)]);
        let earlier = NoCoverSet::load(file.clone(), lib.clone());
        earlier.insert(&old).unwrap();
        drop(earlier);
        std::fs::remove_file(&old).unwrap();
        cbz(&series.join("OLD.cbz"), &[("v/001.jxl", &page)]);
        let set = NoCoverSet::load(file, lib);
        assert!(set.clear_jxl().is_empty());
        assert_eq!(set.len(), 1);
    }

    /// [`NoCoverSet::clear_jxl`] looks at each record an earlier run kept once its
    /// archive is in the library: a record whose archive is not there yet (a cloud
    /// store still syncing) waits for a later pass, and a record this run wrote is
    /// its own verdict.
    #[test]
    fn jxl_nocover_records_wait_for_their_archive() {
        let page = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl"),
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let series = lib.join("S");
        std::fs::create_dir_all(&series).unwrap();
        let file = tmp.path().join("nocover.json");
        let (old, plain, late) = (
            series.join("old.cbz"),
            series.join("plain.cbz"),
            series.join("late.cbz"),
        );
        cbz(&old, &[("v/001.jxl", &page)]);
        cbz(&plain, &[("notes.txt", b"x")]);
        cbz(&late, &[("v/001.jxl", &page)]);
        let earlier = NoCoverSet::load(file.clone(), lib.clone());
        for a in [&old, &plain, &late] {
            earlier.insert(a).unwrap();
        }
        drop(earlier);
        std::fs::remove_file(&late).unwrap();

        let set = NoCoverSet::load(file.clone(), lib.clone());
        assert_eq!(set.clear_jxl(), std::slice::from_ref(&old));
        assert_eq!(set.len(), 2);
        assert!(
            set.clear_jxl().is_empty(),
            "the late archive is not there yet"
        );
        cbz(&late, &[("v/001.jxl", &page)]);
        assert_eq!(set.clear_jxl(), std::slice::from_ref(&late));
        assert_eq!(set.len(), 1);
        assert!(set.contains(&plain));
        // This run found no cover in `old` either: that record stays.
        set.insert(&old).unwrap();
        assert!(set.clear_jxl().is_empty());
        assert!(set.contains(&old));
        assert_eq!(NoCoverSet::load(file, lib).len(), 2, "saved");
    }

    /// An archive whose suffix only the fold shows gets a cover like any other.
    #[test]
    fn an_archive_suffix_the_fold_shows_wants_a_cover() {
        let tmp = tempfile::tempdir().unwrap();
        let page = png(40, 60);
        for name in ["A.cbz", "B.CBZ", "C.cb\u{200B}z"] {
            let path = tmp.path().join(name);
            cbz(&path, &[("001.png", &page)]);
            assert!(needs_thumbnail(&path), "{name:?}");
        }
    }

    #[test]
    fn corrupt_sidecars_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        std::fs::write(lib.join("S/ok.mokuro"), br#"{"pages": []}"#).unwrap();
        std::fs::write(lib.join("S/nan.mokuro"), br#"{"x": NaN}"#).unwrap();
        std::fs::write(lib.join("S/sur.mokuro"), br#"{"x": "\ud800"}"#).unwrap();
        std::fs::write(lib.join("S/bad.mokuro"), br#"{"pages": ["#).unwrap();
        std::fs::write(lib.join("S/bad.layer.mokuro"), b"\xff\xfe").unwrap();
        std::fs::write(lib.join("S/other.mokuro.tmp"), b"{").unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(br#"{"a": 1}"#).unwrap();
        std::fs::write(lib.join("S/ok.mokuro.gz"), gz.finish().unwrap()).unwrap();
        std::fs::write(lib.join("S/bad.mokuro.gz"), b"not gzip").unwrap();
        // One byte-order mark is read past, as by whoever reads the file; two are not.
        let marked = b"\xef\xbb\xbf{\"pages\": []}";
        std::fs::write(lib.join("S/bom.mokuro"), marked).unwrap();
        std::fs::write(lib.join("S/bom.mokuro.gz"), gzipped(marked)).unwrap();
        let twice = b"\xef\xbb\xbf\xef\xbb\xbf{\"pages\": []}";
        std::fs::write(lib.join("S/bom2.mokuro"), twice).unwrap();
        for name in ["bom.mokuro", "bom.mokuro.gz", "bom2.mokuro"] {
            let path = lib.join("S").join(name);
            let read = bunko_library::sidecar::load_sidecar(&path).data.is_some();
            assert_eq!(is_valid_sidecar(&path), read, "{name}");
        }
        settle(&lib.join("S"));
        let own = all_bunkos_own(&lib);
        assert_eq!(remove_corrupt_sidecars(&lib, Some(&own), &no_locks()), 3);
        let mut left: Vec<String> = std::fs::read_dir(lib.join("S"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "bom.mokuro",
                "bom.mokuro.gz",
                "bom2.mokuro",
                "nan.mokuro",
                "ok.mokuro",
                "ok.mokuro.gz",
                "other.mokuro.tmp",
                "sur.mokuro"
            ]
        );
    }

    /// A sidecar in any spelling of its suffix is looked at, and read as its spelling
    /// says: a good gzipped `D.MOKURO.GZ` stays. So does one with a BOM.
    #[test]
    fn corrupt_sidecars_are_found_in_every_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let gz = |body: &[u8]| {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gz.write_all(body).unwrap();
            gz.finish().unwrap()
        };
        std::fs::write(lib.join("S/A.MOKURO"), br#"{"pages": []}"#).unwrap();
        std::fs::write(lib.join("S/B.MOKURO"), br#"{"pages": ["#).unwrap();
        std::fs::write(lib.join("S/C.mokuro.g\u{200D}z"), b"not gzip").unwrap();
        std::fs::write(lib.join("S/D.MOKURO.GZ"), gz(br#"{"a": 1}"#)).unwrap();
        std::fs::write(lib.join("S/E.MOKURO"), b"\xEF\xBB\xBF{\"pages\": []}").unwrap();
        std::fs::write(lib.join("S/F.mokuro.gz"), gz(b"\xEF\xBB\xBF{}")).unwrap();
        settle(&lib.join("S"));
        let own = all_bunkos_own(&lib);
        assert_eq!(remove_corrupt_sidecars(&lib, Some(&own), &no_locks()), 2);
        let mut left: Vec<String> = std::fs::read_dir(lib.join("S"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["A.MOKURO", "D.MOKURO.GZ", "E.MOKURO", "F.mokuro.gz"]);
    }

    /// An uploaded sidecar of 100k nested `[` holding a `NaN` (which serde refuses and
    /// Python allows) went on to the layout parser, which recursed per level: the sweep
    /// at every start overflowed the stack and aborted the server, until the file was
    /// removed by hand. Now it is removed as corrupt; a moderately nested one with a
    /// `NaN` is kept. Run on a 2 MiB stack, a tokio blocking thread's.
    #[test]
    fn deeply_nested_sidecars_are_removed_not_a_crash() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let nest = |depth: usize| format!("{}NaN{}", "[".repeat(depth), "]".repeat(depth));
        std::fs::write(lib.join("S/deep.mokuro"), nest(100_000)).unwrap();
        std::fs::write(lib.join("S/nested.mokuro"), nest(200)).unwrap();
        settle(&lib.join("S"));
        let (lib2, own) = (lib.clone(), all_bunkos_own(&lib));
        let removed = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || remove_corrupt_sidecars(&lib2, Some(&own), &no_locks()))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!lib.join("S/deep.mokuro").exists());
        assert!(lib.join("S/nested.mokuro").is_file());
    }

    /// Regression (review finding): a 1.5 MB gzip of whitespace inflated to 1.5 GiB in
    /// memory here. Inflation stops at the cap, and an over-cap sidecar is left in place
    /// (it is not provably damaged), while small damaged ones are still removed.
    #[test]
    fn over_cap_sidecars_are_not_inflated_or_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("V.mokuro.gz");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(b"{\"pages\": [").unwrap();
        gz.write_all(&vec![b' '; 4 << 20]).unwrap();
        gz.write_all(b"]}").unwrap();
        std::fs::write(&path, gz.finish().unwrap()).unwrap();
        assert_eq!(check_sidecar_capped(&path, 1 << 20), SidecarCheck::TooLarge);
        assert_eq!(check_sidecar_capped(&path, 8 << 20), SidecarCheck::Valid);
        let plain = tmp.path().join("W.mokuro");
        std::fs::write(&plain, vec![b' '; 2 << 20]).unwrap();
        assert_eq!(
            check_sidecar_capped(&plain, 1 << 20),
            SidecarCheck::TooLarge
        );
        assert_eq!(check_sidecar_capped(&plain, 4 << 20), SidecarCheck::Invalid);
    }

    fn no_locks() -> crate::ocr::types::PathLocks {
        Arc::new(bunko_library::service::NoPathLocks)
    }

    fn an_hour_ago() -> std::time::SystemTime {
        std::time::SystemTime::now() - Duration::from_secs(3600)
    }

    /// Date every file of `dir` an hour back: nobody is writing them any more.
    fn settle(dir: &Path) {
        for e in std::fs::read_dir(dir).unwrap() {
            set_mtime(&e.unwrap().path(), an_hour_ago());
        }
    }

    /// A database that has every file of `S` as Bunko's own output, as Bunko wrote it.
    fn all_bunkos_own(lib: &Path) -> Database {
        let file = lib.with_file_name("mokuro.db");
        let db = Database::open(&file).unwrap();
        let raw = rusqlite::Connection::open(&file).unwrap();
        for e in std::fs::read_dir(lib.join("S")).unwrap() {
            let e = e.unwrap();
            let rel = format!("S/{}", e.file_name().to_string_lossy());
            let written = mtime(&e.path()).duration_since(std::time::UNIX_EPOCH);
            db.record_ocr_sidecar(&bunko_db::OcrSidecar {
                sidecar_path: rel.clone(),
                ..Default::default()
            })
            .unwrap();
            let set = "UPDATE ocr_sidecars SET written_at = datetime(?, 'unixepoch') \
                       WHERE sidecar_path = ?";
            raw.execute(set, (written.unwrap().as_secs() as i64, rel))
                .unwrap();
        }
        db
    }

    fn gzipped(text: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(text).unwrap();
        gz.finish().unwrap()
    }

    /// The warnings a sweep writes.
    #[cfg(unix)]
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    #[cfg(unix)]
    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A sidecar Bunko may not read, in a folder it may write: the file and its record
    /// stay and the log says so once, while a damaged one beside it goes with its record.
    #[cfg(unix)]
    #[test]
    fn sidecars_that_may_not_be_read_are_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let locked = ["S/good.mokuro", "S/good.mokuro.gz", "S/odd.fast.mokuro"];
        std::fs::write(lib.join(locked[0]), br#"{"pages": []}"#).unwrap();
        std::fs::write(lib.join(locked[1]), gzipped(br#"{"pages": []}"#)).unwrap();
        std::fs::write(lib.join(locked[2]), br#"{"pages": ["#).unwrap();
        std::fs::write(lib.join("S/bad.mokuro"), br#"{"pages": ["#).unwrap();
        settle(&lib.join("S"));
        let db = all_bunkos_own(&lib);
        let mode = |bits| {
            for rel in locked {
                let bits = std::fs::Permissions::from_mode(bits);
                std::fs::set_permissions(lib.join(rel), bits).unwrap();
            }
        };
        mode(0o000);
        if std::fs::File::open(lib.join(locked[0])).is_ok() {
            eprintln!("skipped: this user (root) reads every file");
            return;
        }
        let log = Log::default();
        let to = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || to.clone())
            .finish();
        // With one subscriber, `tracing` asks only the thread that reaches a line first
        // whether it is wanted, and another test's may be that one; with two it asks both.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let removed = tracing::subscriber::with_default(subscriber, || {
            remove_corrupt_sidecars(&lib, Some(&db), &no_locks())
        });
        assert_eq!(removed, 1);
        assert!(!lib.join("S/bad.mokuro").exists());
        assert!(db.get_ocr_sidecar("S/bad.mokuro").unwrap().is_none());
        let log = String::from_utf8(log.0.lock().clone()).unwrap();
        for rel in locked {
            assert!(lib.join(rel).exists(), "{rel}");
            assert!(db.get_ocr_sidecar(rel).unwrap().is_some(), "{rel}");
            let path = format!("{}: ", lib.join(rel).display());
            let said: Vec<&str> = log.lines().filter(|l| l.contains(&path)).collect();
            assert_eq!(said.len(), 1, "{rel}: {log}");
            assert!(said[0].contains("WARN"), "{log}");
            assert!(said[0].contains("left alone"), "{log}");
        }
        // Readable again, each is judged by what it holds.
        mode(0o644);
        assert_eq!(remove_corrupt_sidecars(&lib, Some(&db), &no_locks()), 1);
        assert!(!lib.join(locked[2]).exists());
        assert!(lib.join(locked[0]).exists() && lib.join(locked[1]).exists());
    }

    /// Gives `data`, one short read at a time, and fails with `error` at byte `at` (a
    /// file of `data` when `at` is `None`).
    struct Failing<'a> {
        data: &'a [u8],
        pos: usize,
        at: Option<usize>,
        error: std::io::ErrorKind,
        interrupted: bool,
    }

    impl Read for Failing<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.interrupted = !self.interrupted;
            if self.interrupted {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            if self.at == Some(self.pos) {
                return Err(self.error.into());
            }
            let end = self.at.unwrap_or(self.data.len());
            let n = buf.len().min(end - self.pos).min(7);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// The check of a file holding `data` whose look number `look` (from 0) fails with
    /// `error` at byte `at`.
    fn check_failing(
        data: &[u8],
        gz: bool,
        look: usize,
        at: usize,
        error: std::io::ErrorKind,
    ) -> SidecarCheck {
        let looks = std::cell::Cell::new(0);
        check_sidecar_with(gz, 1 << 20, || {
            let this = looks.replace(looks.get() + 1);
            let file = Failing {
                data,
                pos: 0,
                at: (this == look).then_some(at),
                error,
                interrupted: false,
            };
            Ok((file, data.len() as u64))
        })
    }

    /// A read that fails part-way says nothing of the content, whatever kind of error the
    /// file gives (the gzip reader's own words for damage among them) and wherever it
    /// happens; an interrupted read goes on.
    #[test]
    fn a_failed_read_is_not_damage() {
        use std::io::ErrorKind as K;
        let unreadable = |c: &SidecarCheck| matches!(c, SidecarCheck::Unreadable(_));
        let valid: &[u8] = br#"{"pages": [NaN], "title": "a longer text"}"#;
        // No UTF-8, so the second look reads the file again.
        let odd: &[u8] = b"{\"pages\": [], \"title\": \"a longer \xfftext\"}";
        let bad: &[u8] = br#"{"pages": [], "title": "a longer text"#;
        for error in [
            K::Other,
            K::PermissionDenied,
            K::InvalidData,
            K::InvalidInput,
        ]
        .into_iter()
        .chain([K::UnexpectedEof, K::FileTooLarge, K::WouldBlock])
        {
            for gz in [false, true] {
                let file = |text: &[u8]| if gz { gzipped(text) } else { text.to_vec() };
                let data = file(valid);
                for at in 0..data.len() {
                    let got = check_failing(&data, gz, 0, at, error);
                    assert!(unreadable(&got), "{error:?} gz {gz} at {at}: {got:?}");
                }
                // The first look finds something wrong, the second cannot be finished.
                for text in [odd, bad] {
                    let data = file(text);
                    for at in 0..data.len() {
                        let got = check_failing(&data, gz, 1, at, error);
                        // Told as the cap's own refusal: left alone too.
                        let left = unreadable(&got) || got == SidecarCheck::TooLarge;
                        assert!(left, "{error:?} gz {gz} at {at}: {got:?}");
                        assert_eq!(got == SidecarCheck::TooLarge, error == K::FileTooLarge);
                    }
                }
            }
        }
        // Read whole, each is judged by its content.
        for gz in [false, true] {
            let whole = |text: &[u8]| {
                let data = if gz { gzipped(text) } else { text.to_vec() };
                check_failing(&data, gz, 9, 0, K::Other)
            };
            assert_eq!(whole(valid), SidecarCheck::Valid);
            assert_eq!(whole(odd), SidecarCheck::BadCharacters);
            assert_eq!(whole(bad), SidecarCheck::Invalid);
        }
    }

    /// A file that cannot be opened (at either look) is not damaged; one that vanished
    /// after it was listed is gone, not an error.
    #[test]
    fn a_file_that_does_not_open_is_not_damage() {
        let odd: &[u8] = b"{\"pages\": [\"\xff\"]}";
        for look in [0, 1] {
            let check = |error: std::io::ErrorKind| {
                let looks = std::cell::Cell::new(0);
                check_sidecar_with(false, 1 << 20, || {
                    if looks.replace(looks.get() + 1) == look {
                        return Err(error.into());
                    }
                    Ok((odd, odd.len() as u64))
                })
            };
            let got = check(std::io::ErrorKind::Other);
            assert!(
                matches!(got, SidecarCheck::Unreadable(_)),
                "{look}: {got:?}"
            );
            assert_eq!(check(std::io::ErrorKind::NotFound), SidecarCheck::Gone);
        }
        let tmp = tempfile::tempdir().unwrap();
        let gone = check_sidecar(&tmp.path().join("V.mokuro"));
        assert_eq!(gone, SidecarCheck::Gone);
    }

    /// A long text in a form Bunko never writes is not taken into memory a second time to
    /// judge it: it stays. One compressed once is judged at any length up to the cap.
    #[test]
    fn a_long_text_in_an_odd_form_is_kept_unjudged() {
        let cap = 4 * MAX_ODD;
        let broken = vec![b'{'; MAX_ODD as usize + 2];
        let once = gzipped(&broken);
        assert_eq!(refused(once.clone(), true, cap), SidecarCheck::Invalid);
        assert_eq!(
            refused(gzipped(&once), true, cap),
            SidecarCheck::Repairable(PACKED_AGAIN)
        );
        let mut utf16 = broken;
        utf16[..2].copy_from_slice(&[0xff, 0xfe]);
        assert_eq!(
            refused(utf16, false, cap),
            SidecarCheck::Repairable(NOT_UTF8)
        );
    }

    /// A read that ends elsewhere than at the file's length (a share that drops it
    /// without an error, a file cut or grown meanwhile) is not the whole file.
    #[test]
    fn a_read_of_another_length_is_not_damage() {
        let unreadable = |c: &SidecarCheck| matches!(c, SidecarCheck::Unreadable(_));
        let good: &[u8] = br#"{"pages": [], "title": "a longer text"}"#;
        let bad: &[u8] = br#"{"pages": [], "title": "a longer text"#;
        for gz in [false, true] {
            let file = |text: &[u8]| if gz { gzipped(text) } else { text.to_vec() };
            for data in [file(good), file(bad)] {
                for end in 0..data.len() {
                    let len = data.len() as u64;
                    let got = check_sidecar_with(gz, 1 << 20, || Ok((&data[..end], len)));
                    assert!(unreadable(&got), "gz {gz} {end} of {len}: {got:?}");
                }
            }
            let data = file(bad);
            let len = data.len() as u64;
            let got = check_sidecar_with(gz, 1 << 20, || Ok((&data[..], len - 1)));
            assert!(unreadable(&got), "gz {gz} grown: {got:?}");
            let got = check_sidecar_with(gz, 1 << 20, || Ok((&data[..], len)));
            assert_eq!(got, SidecarCheck::Invalid);
        }
    }

    /// A whole text whose name says the wrong packing is no damaged one, and stays: only
    /// its name is wrong. A cut one is damaged whatever its name says.
    #[test]
    fn a_text_packed_otherwise_than_its_name_says_is_not_damaged() {
        let good: &[u8] = b"\xef\xbb\xbf{\"pages\": [NaN], \"title\": \"a longer text\"}";
        let check = |gz: bool, data: &[u8]| {
            check_sidecar_with(gz, 1 << 20, || Ok((data, data.len() as u64)))
        };
        let packed = gzipped(good);
        assert_eq!(check(true, good), SidecarCheck::Misnamed { gz: false });
        assert_eq!(check(false, &packed), SidecarCheck::Misnamed { gz: true });
        for end in 0..good.len() {
            assert_eq!(check(true, &good[..end]), SidecarCheck::Invalid, "{end}");
        }
        for end in 0..packed.len() {
            assert_eq!(check(false, &packed[..end]), SidecarCheck::Invalid, "{end}");
        }
        // No OCR file in any packing.
        assert_eq!(check(true, b"[]"), SidecarCheck::Invalid);
        assert_eq!(check(false, &gzipped(b"[]")), SidecarCheck::Invalid);
        // Too large to be judged.
        let long = gzipped(&vec![b' '; 2 << 20]);
        assert_eq!(check(false, &long), SidecarCheck::TooLarge);

        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        std::fs::write(lib.join("S/V.mokuro.gz"), good).unwrap();
        std::fs::write(lib.join("S/W.mokuro"), &packed).unwrap();
        settle(&lib.join("S"));
        assert_eq!(remove_corrupt_sidecars(&lib, None, &no_locks()), 0);
        assert_eq!(std::fs::read(lib.join("S/V.mokuro.gz")).unwrap(), good);
        assert_eq!(std::fs::read(lib.join("S/W.mokuro")).unwrap(), packed);
    }

    /// What the check calls valid is what the metadata pass can use, and a text that can
    /// still be got out of a file by hand is no damaged one. A text with bytes in it that
    /// are not UTF-8 is told from a whole one saved as UTF-16.
    #[test]
    fn a_text_that_can_be_repaired_by_hand_is_not_damaged() {
        let good = r#"{"title": "第一巻", "pages": [{"blocks": [{"lines": ["あい", "うえ"]}]}]}"#;
        let other = r#"{"title": "another, longer text", "pages": [], "note": "the older file"}"#;
        let good_gz = gzipped(good.as_bytes());
        let utf16 = |mark: &str, unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            let text = format!("{mark}{good}\r\n");
            text.encode_utf16().flat_map(unit).collect()
        };
        // The second byte of a character is a backslash in some code pages.
        let in_code_page = |a: &[u8], b: &[u8]| -> Vec<u8> {
            let (title, lines): (&[u8], &[u8]) =
                (b"{\"title\": \"", b"\", \"pages\": [{\"lines\": [\"");
            [title, a, lines, b, b"\", \"", a, b, b"\"]}]}\r\n"].concat()
        };
        let mark = "\u{feff}";
        let mut flipped = good.as_bytes().to_vec();
        let at = good.find('い').unwrap();
        flipped[at] ^= 0x40;
        let deep = |n: usize| {
            format!(
                r#"{{"pages": [], "x": {}{}}}"#,
                "[".repeat(n),
                "]".repeat(n)
            )
        };
        let join = |parts: &[&[u8]]| parts.concat();
        use SidecarCheck::{BadCharacters, Invalid, Misnamed, NotOcr, Repairable, Valid};
        let cases: Vec<(&str, &str, Vec<u8>, SidecarCheck)> = vec![
            ("whole", "mokuro", good.into(), Valid),
            ("a mark", "mokuro", format!("{mark}{good}").into(), Valid),
            ("NaN", "mokuro", br#"{"pages": [NaN]}"#.to_vec(), Valid),
            (
                "a lone surrogate",
                "mokuro",
                br#"{"pages": ["\ud800"]}"#.to_vec(),
                Valid,
            ),
            ("compressed", "mokuro.gz", good_gz.clone(), Valid),
            ("padded", "mokuro.gz", join(&[&good_gz, &[0; 512]]), Valid),
            (
                "one text over two members",
                "mokuro.gz",
                join(&[
                    &gzipped(&good.as_bytes()[..20]),
                    &gzipped(&good.as_bytes()[20..]),
                ]),
                Valid,
            ),
            (
                "packed twice",
                "mokuro.gz",
                gzipped(&good_gz),
                Repairable(PACKED_AGAIN),
            ),
            (
                "packed twice, plain",
                "mokuro",
                gzipped(&good_gz),
                Repairable(PACKED_AGAIN),
            ),
            (
                "packed four times",
                "mokuro.gz",
                gzipped(&gzipped(&gzipped(&good_gz))),
                Repairable(PACKED_AGAIN),
            ),
            ("no .gz", "mokuro", good_gz.clone(), Misnamed { gz: true }),
            (
                "bytes behind",
                "mokuro.gz",
                join(&[&good_gz, b"left over"]),
                Repairable(MORE_BEHIND),
            ),
            (
                "bytes behind, plain",
                "mokuro",
                join(&[&good_gz, b"left over"]),
                Repairable(MORE_BEHIND),
            ),
            (
                "a cut second member",
                "mokuro.gz",
                join(&[&good_gz, &gzipped(other.as_bytes())[..30]]),
                Repairable(MORE_BEHIND),
            ),
            (
                "two texts",
                "mokuro.gz",
                join(&[&good_gz, &gzipped(other.as_bytes())]),
                Repairable(MORE_BEHIND),
            ),
            (
                "a longer file written over",
                "mokuro",
                join(&[good.as_bytes(), &other.as_bytes()[30..]]),
                Repairable(MORE_BEHIND),
            ),
            ("a flipped bit", "mokuro", flipped.clone(), BadCharacters),
            (
                "a flipped bit, packed",
                "mokuro.gz",
                gzipped(&flipped),
                BadCharacters,
            ),
            (
                "a flipped bit behind a mark",
                "mokuro",
                join(&[mark.as_bytes(), &flipped]),
                BadCharacters,
            ),
            (
                "a flipped bit and bytes behind",
                "mokuro.gz",
                join(&[&gzipped(&flipped), b"left over"]),
                Repairable(MORE_BEHIND),
            ),
            (
                "UTF-16 LE",
                "mokuro",
                utf16(mark, u16::to_le_bytes),
                Repairable(NOT_UTF8),
            ),
            (
                "UTF-16 BE",
                "mokuro",
                utf16(mark, u16::to_be_bytes),
                Repairable(NOT_UTF8),
            ),
            (
                "UTF-16 without a mark",
                "mokuro",
                utf16("", u16::to_le_bytes),
                Repairable(NOT_UTF8),
            ),
            (
                "UTF-16 with a broken character",
                "mokuro",
                utf16(mark, |u| {
                    if u == 0x3044 {
                        [0, 0xd8]
                    } else {
                        u.to_le_bytes()
                    }
                }),
                Repairable(NOT_UTF8),
            ),
            (
                "UTF-16, packed",
                "mokuro.gz",
                gzipped(&utf16(mark, u16::to_le_bytes)),
                Repairable(NOT_UTF8),
            ),
            (
                "two marks",
                "mokuro",
                format!("{mark}{mark}{good}").into(),
                Repairable(NOT_UTF8),
            ),
            (
                "Shift_JIS",
                "mokuro",
                in_code_page(b"\x83\x5c", b"\x95\x5c"),
                BadCharacters,
            ),
            (
                "Shift_JIS, packed",
                "mokuro.gz",
                gzipped(&in_code_page(b"\x83\x5c", b"\x95\x5c")),
                BadCharacters,
            ),
            (
                "Big5",
                "mokuro",
                in_code_page(b"\xa5\x5c", b"\xa5\x5c"),
                BadCharacters,
            ),
            (
                "cut Shift_JIS",
                "mokuro",
                in_code_page(b"\x83\x5c", b"\x95\x5c")[..40].to_vec(),
                Invalid,
            ),
            ("deep", "mokuro", deep(400).into(), Valid),
            ("too deep", "mokuro", deep(100_000).into(), NotOcr),
            ("no pages", "mokuro", b"{}".to_vec(), NotOcr),
            (
                "pages that are no list",
                "mokuro",
                br#"{"pages": null}"#.to_vec(),
                NotOcr,
            ),
            ("cut", "mokuro", good.as_bytes()[..60].to_vec(), Invalid),
            (
                "cut, compressed",
                "mokuro.gz",
                good_gz[..40].to_vec(),
                Invalid,
            ),
            (
                "cut, packed twice",
                "mokuro.gz",
                gzipped(&good_gz[..40]),
                Invalid,
            ),
            (
                "cut UTF-16",
                "mokuro",
                utf16(mark, u16::to_le_bytes)[..60].to_vec(),
                Invalid,
            ),
            (
                "a cut text with bytes behind",
                "mokuro.gz",
                join(&[&gzipped(&good.as_bytes()[..60]), b"x"]),
                Invalid,
            ),
            ("nothing", "mokuro", Vec::new(), Invalid),
            ("zeros", "mokuro", vec![0; 200], Invalid),
        ];
        let tmp = tempfile::tempdir().unwrap();
        for (i, (what, ending, data, expected)) in cases.iter().enumerate() {
            let lib = tmp.path().join(i.to_string());
            std::fs::create_dir_all(lib.join("S")).unwrap();
            let path = lib.join("S").join(format!("V.{ending}"));
            std::fs::write(&path, data).unwrap();
            let got = check_sidecar(&path);
            assert_eq!(got, *expected, "{what}");
            // The other way round only a list of pages can be missing.
            let used = bunko_library::sidecar::compile_sidecar(&path);
            let used = used.is_some_and(|text| text.pages.is_some());
            assert_eq!(got == Valid, used, "{what}");
            // Nobody's: it stays, whatever it is. Bunko's own: a damaged one goes.
            settle(&lib.join("S"));
            assert_eq!(remove_corrupt_sidecars(&lib, None, &no_locks()), 0);
            assert_eq!(std::fs::read(&path).unwrap(), *data, "{what}");
            let own = all_bunkos_own(&lib);
            remove_corrupt_sidecars(&lib, Some(&own), &no_locks());
            let left = std::fs::read(&path).ok();
            assert_eq!(left.as_ref(), (got != Invalid).then_some(data), "{what}");
        }
        // Not told by its text: a bit anywhere in a file. Whatever is called valid is used.
        for bit in 0..good.len() * 8 {
            let mut data = good.as_bytes().to_vec();
            data[bit / 8] ^= 1 << (bit % 8);
            let got = check_sidecar_with(false, 1 << 20, || Ok((&data[..], data.len() as u64)));
            let used = bunko_library::sidecar::compile_sidecar_from(&data[..], false, 1 << 20);
            let used = used.is_some_and(|text| text.pages.is_some());
            assert_eq!(got == Valid, used, "bit {bit}");
        }
    }

    /// A damaged file may be one still being written: changed lately (or dated in the
    /// future), the look at start leaves it (`ocr::unusable` judges it again later).
    #[test]
    fn a_sidecar_changed_lately_is_left_at_start() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let good = br#"{"pages": [], "title": "a longer text"}"#;
        let copied = lib.join("S/copied.mokuro");
        let mut writer = std::fs::File::create(&copied).unwrap();
        writer.write_all(&good[..20]).unwrap();
        let future = lib.join("S/future.mokuro");
        std::fs::write(&future, b"{").unwrap();
        set_mtime(
            &future,
            std::time::SystemTime::now() + Duration::from_secs(3600),
        );
        std::fs::write(lib.join("S/old.mokuro"), b"{").unwrap();
        set_mtime(&lib.join("S/old.mokuro"), an_hour_ago());
        let own = all_bunkos_own(&lib);
        assert_eq!(remove_corrupt_sidecars(&lib, Some(&own), &no_locks()), 1);
        assert!(!lib.join("S/old.mokuro").exists());
        assert!(future.exists());
        writer.write_all(&good[20..]).unwrap();
        drop(writer);
        assert_eq!(std::fs::read(&copied).unwrap(), good);
        // Never finished: gone at a later start.
        std::fs::write(&copied, &good[..20]).unwrap();
        settle(&lib.join("S"));
        let own = all_bunkos_own(&lib);
        assert_eq!(remove_corrupt_sidecars(&lib, Some(&own), &no_locks()), 2);
    }

    /// Only the file that was judged is removed: not one put in its place since, nor
    /// one a WebDAV write holds in any spelling.
    #[test]
    fn a_sidecar_replaced_after_its_check_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let bad: &[u8] = br#"{"pages": [}"#;
        let same_size: &[u8] = br#"{"pages":[]}"#;
        let longer: &[u8] = br#"{"pages": [], "title": "t"}"#;
        assert_eq!(bad.len(), same_size.len());
        let old = an_hour_ago();
        let names = ["held", "longer", "same_size", "z_bad"];
        for name in names {
            let path = lib.join(format!("S/{name}.mokuro"));
            std::fs::write(&path, bad).unwrap();
            set_mtime(&path, old);
        }
        let own = all_bunkos_own(&lib);
        let dav = bunko_dav::PathWriteLocks::new();
        let locks: crate::ocr::types::PathLocks =
            Arc::new(crate::ocr::types::DavLocks(dav.clone()));
        let writing = dav.try_lock(&lib.join("S/HELD.mokuro")).unwrap();
        let removed = remove_corrupt_sidecars_with(&lib, Some(&own), &locks, &|path| {
            let (bytes, mtime) = match path.file_stem().unwrap().to_str().unwrap() {
                "longer" => (longer, old),
                "same_size" => (same_size, old + Duration::from_secs(1)),
                _ => return,
            };
            std::fs::write(path, bytes).unwrap();
            set_mtime(path, mtime);
        });
        assert_eq!(removed, 1);
        for name in names {
            let there = lib.join(format!("S/{name}.mokuro")).exists();
            assert_eq!(there, name != "z_bad", "{name}");
        }
        assert_eq!(dav.held_count(), 1, "the sweep's own locks are let go");
        drop(writing);
        assert_eq!(remove_corrupt_sidecars(&lib, Some(&own), &locks), 1);
        assert!(!lib.join("S/held.mokuro").exists());
    }

    /// An archive that may not be read gets no `.nocover` marker, and its cover once it
    /// can be; a file that is no zip gets its marker.
    #[cfg(unix)]
    #[test]
    fn an_archive_that_may_not_be_read_gets_no_nocover_marker() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let locked = lib.join("S/V.cbz");
        cbz(&locked, &[("p.png", &png(20, 30))]);
        std::fs::write(lib.join("S/W.cbz"), b"not a zip").unwrap();
        let mode = |bits| {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o000);
        if std::fs::File::open(&locked).is_ok() {
            eprintln!("skipped: this user (root) reads every file");
            return;
        }
        let stop = CancellationToken::new();
        assert_eq!(Thumbnails::default().scan_once(&lib, &stop), 0);
        assert!(!lib.join("S/V.nocover").exists());
        assert!(lib.join("S/W.nocover").exists());
        assert!(needs_thumbnail(&locked));
        mode(0o644);
        assert_eq!(Thumbnails::default().scan_once(&lib, &stop), 1);
        assert!(lib.join("S/V.webp").is_file());
    }

    /// The same on a cloud library, whose record of a missing cover is not a file: a
    /// read the provider refuses records nothing.
    #[test]
    fn a_failed_cloud_read_is_not_recorded_as_no_cover() {
        use bunko_remote::backend::BErr;
        let scratch = tempfile::tempdir().unwrap();
        let made = scratch.path().join("v.cbz");
        cbz(&made, &[("p.png", &png(20, 30))]);
        let bytes = std::fs::read(&made).unwrap();
        let t = cloud(&[("S/v.cbz", &bytes), ("S/w.cbz", b"not a zip")]);
        let nocover = NoCoverSet::load(scratch.path().join("nocover.json"), t.root.clone());
        let (v, w) = (t.root.join("S/v.cbz"), t.root.join("S/w.cbz"));
        let ensure = |p: &Path| ensure_cover(p, Some(&nocover), &|_| false, &MadeCovers::default());
        assert_eq!(ensure(&w), Ok(false));
        assert!(nocover.contains(&w));
        t.fake
            .fail_next(bunko_remote::fake::FakeOp::Read, BErr::AuthRevoked);
        assert_eq!(ensure(&v), Ok(false));
        assert!(!nocover.contains(&v));
        assert!(needs_thumbnail_with(&v, Some(&nocover)));
    }

    /// An archive in memory whose reads fail from byte `at` on.
    struct FailingZip {
        data: std::io::Cursor<Vec<u8>>,
        at: u64,
    }

    impl Read for FailingZip {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let left = self.at.saturating_sub(self.data.position());
            if left == 0 && !buf.is_empty() && self.at < self.data.get_ref().len() as u64 {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            self.data.read(&mut buf[..n])
        }
    }

    impl Seek for FailingZip {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.data.seek(pos)
        }
    }

    /// A seek to a position no file has (a damaged archive's offsets ask for one) is not
    /// kept as an error of the file.
    #[test]
    fn a_seek_no_file_allows_is_not_a_failed_read() {
        let failed = FileError::default();
        let mut file = Watched {
            inner: tempfile::tempfile().unwrap(),
            failed: failed.clone(),
        };
        file.seek(std::io::SeekFrom::End(-1)).unwrap_err();
        assert!(failed.take().is_none());
    }

    /// Wherever reading an archive fails, the answer is never "no cover"; an archive
    /// that is cut short, read to its end, has none.
    #[test]
    fn a_failed_read_of_an_archive_is_not_a_missing_cover() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("v.cbz");
        let page = png(20, 30);
        cbz(&path, &[("a.txt", b"text"), ("p.png", &page)]);
        let whole = std::fs::read(&path).unwrap();
        let end = whole.len() as u64;
        for remote in [false, true] {
            let cover = |data: &[u8], at: u64| {
                cover_image_with(remote, || {
                    let data = std::io::Cursor::new(data.to_vec());
                    Ok(FailingZip { data, at })
                })
            };
            for at in 0..end {
                let got = cover(&whole, at);
                assert!(
                    matches!(got, Cover::Unreadable(_)),
                    "remote {remote} at {at}: {got:?}"
                );
            }
            let got = cover(&whole, end);
            assert!(matches!(&got, Cover::Image(b) if *b == page), "{got:?}");
            for cut in 0..whole.len() {
                let got = cover(&whole[..cut], end);
                assert!(
                    matches!(got, Cover::None(_)),
                    "remote {remote} cut at {cut}: {got:?}"
                );
            }
            let got = cover_image_with(remote, || {
                Err::<FailingZip, _>(std::io::ErrorKind::PermissionDenied.into())
            });
            assert!(matches!(got, Cover::Unreadable(_)), "{got:?}");
        }
    }

    /// A gzip that ends early, or whose bytes are wrong, is damaged wherever it breaks.
    #[test]
    fn damaged_gzip_sidecars_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(lib.join("S")).unwrap();
        let whole = gzipped(br#"{"pages": [], "title": "a longer text"}"#);
        for end in 0..whole.len() {
            std::fs::write(lib.join(format!("S/{end}.mokuro.gz")), &whole[..end]).unwrap();
        }
        let mut wrong = whole.clone();
        let crc = wrong.len() - 8;
        wrong[crc] ^= 0xff;
        std::fs::write(lib.join("S/crc.mokuro.gz"), wrong).unwrap();
        std::fs::write(lib.join("S/whole.mokuro.gz"), &whole).unwrap();
        settle(&lib.join("S"));
        let own = all_bunkos_own(&lib);
        assert_eq!(
            remove_corrupt_sidecars(&lib, Some(&own), &no_locks()),
            whole.len() + 1
        );
        assert_eq!(std::fs::read_dir(lib.join("S")).unwrap().count(), 1);
        assert!(lib.join("S/whole.mokuro.gz").exists());
    }

    /// `data` with member `from` renamed to the raw bytes `to` (same length) in its local
    /// and central headers, and the UTF-8 flag (bit 11) set to `utf8`: the names real
    /// archives carry that the zip writer cannot write.
    fn renamed(mut data: Vec<u8>, from: &str, to: &[u8], utf8: bool) -> Vec<u8> {
        assert_eq!(from.len(), to.len());
        let (mut i, mut hits) = (0, 0);
        while i + 46 <= data.len() {
            let (flags, len, name) = match &data[i..i + 4] {
                b"PK\x03\x04" => (i + 6, i + 26, i + 30),
                b"PK\x01\x02" => (i + 8, i + 28, i + 46),
                _ => {
                    i += 1;
                    continue;
                }
            };
            let n = u16::from_le_bytes([data[len], data[len + 1]]) as usize;
            if &data[name..name + n] == from.as_bytes() {
                data[name..name + n].copy_from_slice(to);
                let f = u16::from_le_bytes([data[flags], data[flags + 1]]);
                let f = if utf8 { f | 0x800 } else { f & !0x800 };
                data[flags..flags + 2].copy_from_slice(&f.to_le_bytes());
                hits += 1;
            }
            i += 4;
        }
        assert_eq!(hits, 2, "{from}: one local and one central header");
        data
    }

    /// Member names in every encoding real archives use, none of them a valid flagged
    /// UTF-8 name: Shift-JIS and CP437 without the flag, UTF-8 without the flag (macOS
    /// Archive Utility), and bytes that are not UTF-8 under the flag.
    fn odd_names() -> [(&'static str, &'static [u8], bool); 4] {
        [
            ("sj.jpg", b"\x83\x41.jpg", false),
            ("cp.jpg", b"\x80\x81.jpg", false),
            ("mac.jpg", "\u{30a4}.jpg".as_bytes(), false),
            ("bd.jpg", b"\xff\xfe.jpg", true),
        ]
    }

    fn raw_named_cbz(path: &Path, members: &[(&str, &[u8], bool, &[u8])]) {
        let plain: Vec<(&str, &[u8])> = members.iter().map(|m| (m.0, m.3)).collect();
        cbz(path, &plain);
        let mut bytes = std::fs::read(path).unwrap();
        for (placeholder, raw, utf8, _) in members {
            bytes = renamed(bytes, placeholder, raw, *utf8);
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// zip 9's `name()` is fallible and the cover pick passes over a name it cannot
    /// decode; every real name encoding still decodes, so each is a cover candidate.
    #[test]
    fn covers_under_names_in_any_encoding() {
        let tmp = tempfile::tempdir().unwrap();
        for (placeholder, raw, utf8) in odd_names() {
            let path = tmp.path().join(format!("{placeholder}.cbz"));
            raw_named_cbz(&path, &[(placeholder, raw, utf8, b"the page")]);
            match cover_image(&path) {
                Cover::Image(bytes) => assert_eq!(bytes, b"the page", "{placeholder}"),
                other => panic!("{placeholder}: no cover ({other:?})"),
            }
        }
        // UTF-8 names without the flag (macOS Archive Utility) are ordered by what they
        // say: zip 2 read them as CP437, where "\u{30a2}" (E3 82 A2) sorts after
        // "\u{30a4}" (E3 82 A4), and took the second page for the cover.
        let path = tmp.path().join("mac.cbz");
        raw_named_cbz(
            &path,
            &[
                ("aaa.jpg", "\u{30a4}.jpg".as_bytes(), false, b"second"),
                ("bbb.jpg", "\u{30a2}.jpg".as_bytes(), false, b"first"),
            ],
        );
        match cover_image(&path) {
            Cover::Image(bytes) => assert_eq!(bytes, b"first"),
            other => panic!("no cover ({other:?})"),
        }
    }
}
