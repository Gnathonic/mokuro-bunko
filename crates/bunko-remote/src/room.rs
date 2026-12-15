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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::cache::{BlobCache, Key, Spool, SpoolEntry};
use crate::disk::DiskProbe;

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
    pub fn resolve(e: Explicit, total: Option<u64>) -> Budgets {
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

/// The free space a store keeps, and the evictions that restore it.
pub(crate) struct Room {
    probe: DiskProbe,
    dir: PathBuf,
    pub(crate) floor: u64,
    spool: OnceLock<Weak<Spool>>,
    blobs: OnceLock<Weak<BlobCache>>,
    /// Under the floor at the last look.
    low: AtomicBool,
}

impl Room {
    pub(crate) fn new(probe: DiskProbe, dir: PathBuf, floor: u64) -> Room {
        Room {
            probe,
            dir,
            floor,
            spool: OnceLock::new(),
            blobs: OnceLock::new(),
            low: AtomicBool::new(false),
        }
    }

    /// The caches [`Room::make`] evicts from.
    pub(crate) fn attach(&self, spool: &Arc<Spool>, blobs: &Arc<BlobCache>) {
        let _ = self.spool.set(Arc::downgrade(spool));
        let _ = self.blobs.set(Arc::downgrade(blobs));
    }

    /// The free bytes on the filesystem (`None`: it cannot be read; the floor is
    /// then not enforced).
    pub(crate) fn available(&self) -> Option<u64> {
        match self.probe.space(&self.dir) {
            Ok(s) => Some(s.available),
            Err(e) => {
                tracing::debug!("free space of {}: {e}", self.dir.display());
                None
            }
        }
    }

    /// Whether the free space was under the floor at the last look.
    pub(crate) fn low(&self) -> bool {
        self.low.load(Ordering::Relaxed)
    }

    /// Whether the filesystem has the floor free now (no eviction).
    pub(crate) fn above_floor(&self) -> bool {
        let a = self.available();
        let ok = a.is_none_or(|a| a >= self.floor);
        self.low.store(!ok, Ordering::Relaxed);
        ok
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
            let spool = self.spool.get().and_then(Weak::upgrade);
            let evicted = match (&mut held, &spool) {
                (Some(m), Some(s)) => s.evict_lru_in(m),
                (None, Some(s)) => s.evict_lru(),
                _ => false,
            } || self
                .blobs
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|b| b.evict_lru());
            if !evicted {
                self.low.store(true, Ordering::Relaxed);
                tracing::warn!(
                    "{} bytes do not fit: {a} bytes free, {} kept free, nothing left to evict",
                    need,
                    self.floor
                );
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
