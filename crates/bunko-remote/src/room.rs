//! A store's disk budgets and the free space it keeps on its filesystem.
//!
//! **Budgets.** A budget the owner did not set is the smaller of its former default
//! and a share of the filesystem's size ([`Budgets::resolve`]), so the defaults
//! together fit a small disk; a value set explicitly is used as written.
//!
//! **The floor.** The store keeps [`Budgets::floor`] bytes free on its filesystem.
//! Before it writes cache content (a small file, an archive spool, a directory row)
//! or takes a file into the outbox, [`Room::make`] checks the free space; under the
//! floor it evicts unpinned complete spool files, then small-file blobs, least
//! recently used first, and when that is not enough the content is not admitted:
//! a read is served without caching it, a sequential read streams by ranged reads, a
//! waiting `local_path` waits, and an upload is refused with `StorageFull` (507).
//! Directory rows are never evicted for the floor (deleting index rows gives no disk
//! space back); they keep their own bound. The floor acts once when the store opens
//! and then only when the store is about to write: there is no background pass.
//!
//! **A full disk.** A write that fails for lack of room anyway (another program
//! filled the disk, SQLite found no room) goes through [`Room::attempt`]: the store evicts as
//! above and tries once more. Still no room: the write fails as `StorageFull` (a read
//! is still served, without caching), and the store reads as [`DiskState::Full`]
//! until a write succeeds or the floor is free again; no restart is needed.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use parking_lot::RwLock;

use crate::cache::{BlobCache, Key, Spool, SpoolEntry};
use crate::disk::{DiskProbe, no_space};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// The former defaults, the caps of the shares.
pub const CACHE_DEFAULT: u64 = GIB;
pub const SPOOL_DEFAULT: u64 = 4 * GIB;
pub const OUTBOX_MAX_DEFAULT: u64 = 8 * GIB;
pub const OUTBOX_HOLD_DEFAULT: u64 = 2 * GIB;
pub const ZIPDIR_DEFAULT: u64 = 256 * MIB;
/// The floor's bounds.
pub const FLOOR_MIN: u64 = 256 * MIB;
pub const FLOOR_MAX: u64 = 2 * GIB;
/// A disk that reports a size under this is read as one of unknown size: shares of it
/// would come out at or near 0.
pub const SIZED_MIN: u64 = 64 * MIB;

/// The budgets an owner set (`None`: sized to the disk).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Explicit {
    pub cache: Option<u64>,
    pub spool: Option<u64>,
    pub outbox_hold: Option<u64>,
    pub outbox_max: Option<u64>,
}

/// The budgets in force, bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    /// Small-file blobs (`cache_mb`).
    pub cache: u64,
    /// Archive spool (`spool_gb`).
    pub spool: u64,
    /// New OCR claims wait above this much in the outbox (`outbox_hold_mb`).
    pub outbox_hold: u64,
    /// Deferred writes beyond this much in the outbox are refused (`outbox_max_gb`).
    pub outbox_max: u64,
    /// The archive directory rows in `index.sqlite`.
    pub zipdir: u64,
    /// Free space kept on the filesystem.
    pub floor: u64,
    /// The filesystem's size they were sized to (`None`: unknown, former defaults).
    pub disk_total: Option<u64>,
}

impl Budgets {
    /// The budgets for a filesystem of `total` bytes: what `e` sets, else the
    /// smaller of the former default and a share of `total` (blobs 5 %, spool 15 %,
    /// outbox 15 % with its hold a quarter of that, directory rows 2 %); the floor
    /// is 5 % of `total` within [`FLOOR_MIN`], [`FLOOR_MAX`].
    /// A total under [`SIZED_MIN`] (0 included) is an unreadable disk, as `None`: no
    /// budget is ever sized to 0.
    pub fn resolve(e: Explicit, total: Option<u64>) -> Budgets {
        let total = total.filter(|&t| t >= SIZED_MIN);
        let share = |default: u64, pct: u64| total.map_or(default, |t| default.min(t / 100 * pct));
        let outbox_max = e.outbox_max.unwrap_or(share(OUTBOX_MAX_DEFAULT, 15));
        let outbox_hold = e
            .outbox_hold
            .unwrap_or(OUTBOX_HOLD_DEFAULT.min(outbox_max / 4))
            .min(outbox_max);
        Budgets {
            cache: e.cache.unwrap_or(share(CACHE_DEFAULT, 5)),
            spool: e.spool.unwrap_or(share(SPOOL_DEFAULT, 15)),
            outbox_hold,
            outbox_max,
            zipdir: share(ZIPDIR_DEFAULT, 2),
            floor: total.map_or(FLOOR_MIN, |t| (t / 100 * 5).clamp(FLOOR_MIN, FLOOR_MAX)),
            disk_total: total,
        }
    }
}

/// How a store's disk is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskState {
    /// The floor is free.
    Ok,
    /// Under the floor: caches are evicted, new content waits or is not cached,
    /// uploads are refused.
    Low,
    /// A write failed for lack of room even after evicting.
    Full,
    /// The disk's size or free space cannot be read: no floor is kept. The budgets
    /// stay as they were sized at open ([`DiskReport::sized_to`]), or are the former
    /// defaults when the disk could not be read then either.
    Unknown,
}

impl DiskState {
    pub fn as_str(self) -> &'static str {
        match self {
            DiskState::Ok => "ok",
            DiskState::Low => "low",
            DiskState::Full => "full",
            DiskState::Unknown => "unknown",
        }
    }
}

/// One part of the store's disk use against its budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub bytes: u64,
    /// `None`: the part has no budget of its own.
    pub budget: Option<u64>,
}

/// How much of a folder could be read for its figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed {
    /// Every file in it.
    Full,
    /// It was listed, but some entries could not be read: the figure is of the others.
    Partial,
    /// It could not be listed: there is no figure.
    Unreadable,
}

impl Listed {
    pub fn as_str(self) -> &'static str {
        match self {
            Listed::Full => "full",
            Listed::Partial => "partial",
            Listed::Unreadable => "unreadable",
        }
    }
}

/// The bytes of the files in `dir`, and how much of it that is. A folder that is not there
/// holds nothing.
pub(crate) fn files_bytes(dir: &Path) -> (u64, Listed) {
    match std::fs::read_dir(dir) {
        Ok(rd) => add_up(rd.map(|e| entry_len(&e?))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (0, Listed::Full),
        Err(_) => (0, Listed::Unreadable),
    }
}

/// The length of the file `e` is (`None`: it is no file, or was deleted since it was listed).
fn entry_len(e: &std::fs::DirEntry) -> std::io::Result<Option<u64>> {
    match e.metadata() {
        Ok(m) => Ok(m.is_file().then_some(m.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The lengths of the files among `entries` (`None`: not a file), and whether each entry
/// could be read.
fn add_up(entries: impl Iterator<Item = std::io::Result<Option<u64>>>) -> (u64, Listed) {
    let (mut bytes, mut listed) = (0, Listed::Full);
    for e in entries {
        match e {
            Ok(len) => bytes += len.unwrap_or(0),
            Err(_) => listed = Listed::Partial,
        }
    }
    (bytes, listed)
}

/// The store's disk at a glance (admin status, `doctor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskReport {
    /// The filesystem's size and free bytes (`None`: they cannot be read).
    pub total: Option<u64>,
    pub available: Option<u64>,
    /// Free space the store keeps (`None`: none while the disk cannot be read).
    pub floor: Option<u64>,
    /// The disk size the budgets were sized to at open (`None`: they are the former
    /// defaults where the config sets none).
    pub sized_to: Option<u64>,
    pub state: DiskState,
    /// Small-file blobs.
    pub blobs: Part,
    /// Archive spool (reserved bytes).
    pub spool: Part,
    /// Archive directory rows in `index.sqlite` (their bytes as stored).
    pub zipdir: Part,
    /// `index.sqlite` with its WAL (no budget: it holds the listing).
    pub index_file: Part,
    /// The files in the outbox folder, whatever their writes' state (waiting, uploaded,
    /// refused); the budget is `outbox_max_gb`, which limits [`Self::outbox_waiting`] only.
    pub outbox: Part,
    /// How much of the outbox folder `outbox.bytes` is of.
    pub outbox_listed: Listed,
    /// The writes that wait for the provider: what the budget limits.
    pub outbox_waiting: u64,
    /// New OCR claims wait above this much in the outbox.
    pub outbox_hold: u64,
}

/// A test's injected "no space": called with the write's name before each try;
/// `true` fails that try as the OS would.
pub type DiskFault = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The free space a store keeps, and the evictions that restore it.
pub(crate) struct Room {
    probe: DiskProbe,
    dir: PathBuf,
    pub(crate) floor: u64,
    spool: OnceLock<Weak<Spool>>,
    blobs: OnceLock<Weak<BlobCache>>,
    /// The disk's size was read at open: the floor is kept. Otherwise not (the
    /// budgets are the former defaults).
    measured: bool,
    /// The last probe failed (logged once until it reads again).
    unreadable: AtomicBool,
    /// Under the floor at the last look.
    low: AtomicBool,
    /// A write failed for lack of room after evicting, and none succeeded since.
    full: AtomicBool,
    fault: RwLock<Option<DiskFault>>,
}

impl Room {
    pub(crate) fn new(probe: DiskProbe, dir: PathBuf, floor: u64, measured: bool) -> Room {
        Room {
            probe,
            dir,
            floor,
            measured,
            unreadable: AtomicBool::new(false),
            spool: OnceLock::new(),
            blobs: OnceLock::new(),
            low: AtomicBool::new(false),
            full: AtomicBool::new(false),
            fault: RwLock::new(None),
        }
    }

    pub(crate) fn set_fault(&self, f: Option<DiskFault>) {
        *self.fault.write() = f;
    }

    /// A test's pause point: the injected hook is called with `what` (outside the
    /// lock, so it may block) and its answer is ignored.
    pub(crate) fn pause_point(&self, what: &str) {
        let f = self.fault.read().clone();
        if let Some(f) = f {
            f(what);
        }
    }

    /// The injected "no space" for `what`, if a test set one.
    pub(crate) fn injected(&self, what: &str) -> io::Result<()> {
        match &*self.fault.read() {
            Some(f) if f(what) => Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!("{what}: no space left on device (injected)"),
            )),
            _ => Ok(()),
        }
    }

    /// Run the write `f` (named `what`, wanting about `need` bytes). When it fails for
    /// lack of room, evict down to the floor plus `need` and try once more; failing
    /// again for lack of room, the store is [`DiskState::Full`] and the error is
    /// `StorageFull`. Must not be called with the spool's entries locked.
    pub(crate) fn attempt<T>(
        &self,
        what: &str,
        need: u64,
        mut f: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        let mut run = || {
            self.injected(what)?;
            f()
        };
        let first = match run() {
            Err(e) if no_space(&e) => e,
            r => return self.settled(r),
        };
        tracing::warn!("{what}: no room on the disk ({first}); evicting and trying again");
        self.make_after_refusal(need);
        match run() {
            Err(e) if no_space(&e) => Err(self.full(what, e)),
            r => self.settled(r),
        }
    }

    fn settled<T>(&self, r: io::Result<T>) -> io::Result<T> {
        if r.is_ok() {
            self.full.store(false, Ordering::Relaxed);
        }
        r
    }

    /// A write `what` failed for lack of room after evicting: the store is full until
    /// a write succeeds or the floor is free. The error is `StorageFull`.
    pub(crate) fn full(&self, what: &str, e: io::Error) -> io::Error {
        if !self.full.swap(true, Ordering::Relaxed) {
            tracing::error!(
                "{what}: {} ({e}); the store serves without caching",
                bunko_core::no_room::TEXT
            );
        }
        // The server's own disk, not the library storage: an OS error says so by
        // itself; anything else is marked.
        if e.kind() == io::ErrorKind::StorageFull
            && (e.raw_os_error().is_some() || bunko_store::is_local_disk_full(&e))
        {
            e
        } else {
            bunko_store::local_disk_full(format!("{what}: {e}"))
        }
    }

    /// A write somewhere outside [`Room::attempt`] (the feed's index) failed for lack
    /// of room: evict down to the floor, so its next try has room, and read as full.
    pub(crate) fn hit_full(&self, what: &str) {
        self.full.store(true, Ordering::Relaxed);
        tracing::warn!("{what}: no room on the disk; evicting");
        self.make_after_refusal(0);
    }

    /// The disk's state now. Full after a failed write until a write succeeds (here a
    /// small test write, so freeing space elsewhere ends it without waiting for the
    /// next cache fill); low under the floor.
    pub(crate) fn state(&self) -> (DiskState, Option<crate::disk::Space>) {
        let space = self.space();
        let above = space.is_none_or(|s| s.available >= self.floor);
        self.low.store(!above, Ordering::Relaxed);
        if self.full.load(Ordering::Relaxed) && self.test_write().is_ok() {
            self.full.store(false, Ordering::Relaxed);
            tracing::info!("the disk has room again");
        }
        let state = if self.full.load(Ordering::Relaxed) {
            DiskState::Full
        } else if !above {
            DiskState::Low
        } else if space.is_none() {
            DiskState::Unknown
        } else {
            DiskState::Ok
        };
        (state, space)
    }

    /// Write and remove a 4 KiB file in the store's folder.
    fn test_write(&self) -> io::Result<()> {
        self.injected("disk test write")?;
        let p = self.dir.join(".disk-test-write");
        let r = std::fs::write(&p, [0u8; 4096]);
        let _ = std::fs::remove_file(&p);
        r
    }

    /// The caches [`Room::make`] evicts from.
    pub(crate) fn attach(&self, spool: &Arc<Spool>, blobs: &Arc<BlobCache>) {
        let _ = self.spool.set(Arc::downgrade(spool));
        let _ = self.blobs.set(Arc::downgrade(blobs));
    }

    /// The free bytes on the filesystem (`None`: it cannot be read; the floor is
    /// then not enforced).
    pub(crate) fn available(&self) -> Option<u64> {
        self.space().map(|s| s.available)
    }

    /// The disk now: `None` when it was not measured at open, or cannot be read (a
    /// failed probe, a total under [`SIZED_MIN`]) now. A free count of 0 with a real total is a
    /// full disk, not an unknown one.
    fn space(&self) -> Option<crate::disk::Space> {
        if !self.measured {
            return None;
        }
        let r = match self.probe.space(&self.dir) {
            Ok(s) if s.total >= SIZED_MIN => Ok(s),
            Ok(s) => Err(format!("its size reads as {} bytes", s.total)),
            Err(e) => Err(e.to_string()),
        };
        match r {
            Ok(s) => {
                if self.unreadable.swap(false, Ordering::Relaxed) {
                    tracing::info!("{}'s disk can be read again", self.dir.display());
                }
                Some(s)
            }
            Err(e) => {
                if !self.unreadable.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "{}'s disk cannot be read ({e}): no free-space floor until it can",
                        self.dir.display()
                    );
                }
                None
            }
        }
    }

    /// Whether `len` bytes are more than the whole disk holds above the floor: no
    /// eviction could make room for them. `false` when the disk is not measured.
    pub(crate) fn never_fits(&self, len: u64) -> bool {
        self.space()
            .is_some_and(|s| len > s.total.saturating_sub(self.floor))
    }

    /// Whether the floor is free now, or would be once every unpinned complete spool
    /// file and every blob were evicted. Evicts nothing: the floor acts when the store
    /// writes. `true` when the disk is not measured.
    pub(crate) fn could_clear_floor(&self) -> bool {
        let Some(a) = self.available() else {
            return true;
        };
        if a >= self.floor {
            return true;
        }
        let spool = self
            .spool
            .get()
            .and_then(Weak::upgrade)
            .map_or(0, |s| s.evictable_bytes());
        let blobs = self
            .blobs
            .get()
            .and_then(Weak::upgrade)
            .map_or(0, |b| b.stats().1);
        a.saturating_add(spool).saturating_add(blobs) >= self.floor
    }

    /// Whether the free space was under the floor at the last look.
    pub(crate) fn low(&self) -> bool {
        self.low.load(Ordering::Relaxed)
    }

    /// Evict the least recently used unpinned complete spool file, else the least
    /// recently used blob. `false`: there is none.
    fn evict_one(&self, held: Option<&mut HashMap<Key, Arc<SpoolEntry>>>) -> bool {
        let spool = self.spool.get().and_then(Weak::upgrade);
        let spooled = match (held, &spool) {
            (Some(m), Some(s)) => s.evict_lru_in(m),
            (None, Some(s)) => s.evict_lru(),
            _ => false,
        };
        spooled
            || self
                .blobs
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|b| b.evict_lru())
    }

    /// The OS refused a write for lack of room: evict at least one item (its reading
    /// may still show room: a quota, blocks kept for the administrator) and then down
    /// to the floor plus `need`.
    fn make_after_refusal(&self, need: u64) {
        // An eviction that failed would pick the same item again.
        if self.evict_one(None) {
            self.make(need, None);
        }
    }

    /// Make room for `need` more bytes above the floor: evict unpinned complete spool
    /// files, then blobs, least recently used first, until they fit. `held`: the
    /// spool's entries, when the caller holds their lock. `false`: they do not fit.
    pub(crate) fn make(
        &self,
        need: u64,
        mut held: Option<&mut HashMap<Key, Arc<SpoolEntry>>>,
    ) -> bool {
        loop {
            let Some(a) = self.available() else {
                return true;
            };
            if a >= self.floor.saturating_add(need) {
                self.low.store(a < self.floor, Ordering::Relaxed);
                return true;
            }
            if !self.evict_one(held.as_deref_mut()) {
                // Once per stay under the floor: the scheduler asks every second.
                if !self.low.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "{} bytes do not fit: {a} bytes free, {} kept free, nothing left to evict",
                        need,
                        self.floor
                    );
                }
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An entry that cannot be read leaves a figure of the others, said to be partial; a
    /// folder that cannot be listed has none.
    #[test]
    fn a_folder_figure_says_what_it_could_not_read() {
        let err = || Err(io::Error::other("unreadable"));
        assert_eq!(
            add_up([Ok(Some(3)), Ok(None), Ok(Some(4))].into_iter()),
            (7, Listed::Full)
        );
        assert_eq!(
            add_up([Ok(Some(3)), err(), Ok(Some(4))].into_iter()),
            (7, Listed::Partial)
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1"), b"abc").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert_eq!(files_bytes(dir.path()), (3, Listed::Full));
        assert_eq!(files_bytes(&dir.path().join("none")), (0, Listed::Full));
        assert_eq!(files_bytes(&dir.path().join("1")).1, Listed::Unreadable);
    }

    /// An uploaded write's file goes while the folder is walked: the figure is complete all
    /// the same.
    #[test]
    fn a_file_deleted_after_it_was_listed_is_no_file_that_could_not_be_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1"), b"abc").unwrap();
        let listed: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        std::fs::remove_file(dir.path().join("1")).unwrap();
        let (_, whole) = add_up(listed.into_iter().map(|e| entry_len(&e?)));
        assert_eq!(whole, Listed::Full);
    }

    fn gb(n: f64) -> u64 {
        (n * 1e9) as u64
    }

    #[test]
    fn unset_budgets_are_shares_of_a_small_disk_and_former_defaults_of_a_large_one() {
        let small = Budgets::resolve(Explicit::default(), Some(gb(10.0)));
        assert_eq!(small.cache, gb(10.0) / 100 * 5);
        assert_eq!(small.spool, gb(10.0) / 100 * 15);
        assert_eq!(small.outbox_max, gb(10.0) / 100 * 15);
        assert_eq!(small.outbox_hold, small.outbox_max / 4);
        assert_eq!(small.zipdir, gb(10.0) / 100 * 2);
        assert_eq!(small.floor, gb(10.0) / 100 * 5);
        let sum = small.cache + small.spool + small.outbox_max + small.zipdir + small.floor;
        assert!(sum < gb(10.0) / 2, "{sum}");

        let mid = Budgets::resolve(Explicit::default(), Some(gb(40.0)));
        assert_eq!(
            (mid.cache, mid.spool, mid.zipdir, mid.floor),
            (
                CACHE_DEFAULT,
                SPOOL_DEFAULT,
                ZIPDIR_DEFAULT,
                gb(40.0) / 100 * 5
            )
        );
        assert_eq!(mid.outbox_max, gb(40.0) / 100 * 15);
        assert_eq!(mid.outbox_hold, mid.outbox_max / 4);

        let large = Budgets::resolve(Explicit::default(), Some(gb(1000.0)));
        assert_eq!(
            (
                large.cache,
                large.spool,
                large.outbox_max,
                large.outbox_hold,
                large.zipdir,
                large.floor
            ),
            (
                CACHE_DEFAULT,
                SPOOL_DEFAULT,
                OUTBOX_MAX_DEFAULT,
                OUTBOX_HOLD_DEFAULT,
                ZIPDIR_DEFAULT,
                FLOOR_MAX
            )
        );

        let tiny = Budgets::resolve(Explicit::default(), Some(gb(2.0)));
        assert_eq!(tiny.floor, FLOOR_MIN);
        // A disk that reports a size of 0, or one too small for its shares to come
        // out above 0, is an unknown one: never a budget of 0.
        for t in [0, 99, SIZED_MIN - 1] {
            assert_eq!(
                Budgets::resolve(Explicit::default(), Some(t)),
                Budgets::resolve(Explicit::default(), None),
                "{t}"
            );
        }
        let least = Budgets::resolve(Explicit::default(), Some(SIZED_MIN));
        assert_eq!(least.disk_total, Some(SIZED_MIN));
        assert!(
            [
                least.cache,
                least.spool,
                least.outbox_max,
                least.outbox_hold,
                least.zipdir
            ]
            .iter()
            .all(|&b| b > 0),
            "{least:?}"
        );
        // Unknown size: the former defaults, the smallest floor.
        let unknown = Budgets::resolve(Explicit::default(), None);
        assert_eq!((unknown.spool, unknown.floor), (SPOOL_DEFAULT, FLOOR_MIN));
    }

    #[test]
    fn explicit_budgets_are_used_as_written() {
        let e = Explicit {
            cache: Some(3 * GIB),
            spool: Some(6 * GIB),
            outbox_hold: Some(GIB),
            outbox_max: Some(5 * GIB),
        };
        let b = Budgets::resolve(e, Some(gb(10.0)));
        assert_eq!(
            (b.cache, b.spool, b.outbox_hold, b.outbox_max),
            (3 * GIB, 6 * GIB, GIB, 5 * GIB)
        );
        // A hold set alone stays under the outbox's sized maximum.
        let b = Budgets::resolve(
            Explicit {
                outbox_hold: Some(4 * GIB),
                ..Explicit::default()
            },
            Some(gb(10.0)),
        );
        assert_eq!(b.outbox_hold, b.outbox_max);
    }
}
