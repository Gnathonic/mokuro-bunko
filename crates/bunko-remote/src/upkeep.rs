//! Upkeep of `index.sqlite`: the `zipdir` rows written before the directory-only rule
//! ([`crate::cache::directory_start`]) are trimmed, and the space that frees is given
//! back to the filesystem.
//!
//! **Trimming** runs in small batches ([`TRIM_BATCH`] rows), each one transaction
//! that also moves a cursor in `meta` (`zipdir_trim_at`); the rule marker
//! (`zipdir_rule`) is written by the batch that finds no rows left. So a stop or a
//! crash between batches loses nothing (the next run starts at the cursor), a failed
//! batch (a full disk) rolls back whole, and the cache connection's lock is held for
//! one batch at a time. A shrinking row frees its overflow pages to SQLite's free
//! list without writing them, so a batch adds a few pages per row to the WAL, which
//! a passive checkpoint after every batch lets SQLite reuse.
//!
//! **Compaction** (`VACUUM`, which also turns on incremental auto-vacuum) is what
//! makes the file smaller. It writes a copy of the live data (the WAL, and possibly
//! a temporary file), so it runs only when the filesystem has three times the live
//! data free plus [`COMPACT_SLACK`]; else the index stays larger than its contents
//! ([`IndexUpkeep::WaitingForRoom`], in the store's status) and the background upkeep
//! tries again later. SQLite reuses the free pages meanwhile, so the file does not
//! grow.

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::cache::{CacheDb, row_trim};
use crate::disk::DiskProbe;

/// The `zipdir` rule in force: 2, rows hold the directory only.
pub(crate) const ZIPDIR_RULE: &str = "2";
const RULE_KEY: &str = "zipdir_rule";
const CURSOR_KEY: &str = "zipdir_trim_at";
/// Rows per trimming transaction.
pub(crate) const TRIM_BATCH: usize = 16;
/// Compaction needs this much free room beyond three times the live data.
pub(crate) const COMPACT_SLACK: u64 = 64 << 20;
/// Free pages below this many bytes are not worth a compaction.
pub(crate) const COMPACT_MIN: u64 = 8 << 20;

/// What one trimming batch left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Batch {
    /// Rows may remain after the cursor.
    More,
    /// Every row follows the rule; the marker is written.
    Done,
}

fn meta_get(c: &Connection, k: &str) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0))
        .optional()
}

fn meta_set(c: &Connection, k: &str, v: &str) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO meta(k, v) VALUES(?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        params![k, v],
    )
    .map(drop)
}

/// Whether every `zipdir` row follows the rule in force.
pub(crate) fn trimmed(c: &Connection) -> rusqlite::Result<bool> {
    Ok(meta_get(c, RULE_KEY)?.as_deref() == Some(ZIPDIR_RULE))
}

/// Trim up to `rows` rows after the cursor, in one transaction with the cursor (or,
/// when none are left, the rule marker).
pub(crate) fn trim_batch(c: &Connection, rows: usize) -> rusqlite::Result<Batch> {
    if trimmed(c)? {
        return Ok(Batch::Done);
    }
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    let at: i64 = meta_get(&tx, CURSOR_KEY)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let batch: Vec<(i64, Vec<u8>)> = tx
        .prepare("SELECT rowid, cd FROM zipdir WHERE rowid > ?1 ORDER BY rowid LIMIT ?2")?
        .query_map(params![at, rows as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (rowid, cd) in &batch {
        let drop_n = row_trim(cd);
        if drop_n > 0 {
            tx.execute(
                "UPDATE zipdir SET cd = ?1 WHERE rowid = ?2",
                params![&cd[drop_n..], rowid],
            )?;
        }
    }
    let out = match batch.last() {
        Some((last, _)) if batch.len() == rows => {
            meta_set(&tx, CURSOR_KEY, &last.to_string())?;
            Batch::More
        }
        _ => {
            tx.execute("DELETE FROM meta WHERE k = ?1", [CURSOR_KEY])?;
            meta_set(&tx, RULE_KEY, ZIPDIR_RULE)?;
            Batch::Done
        }
    };
    tx.commit()?;
    Ok(out)
}

/// The page accounting of a database file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pages {
    pub size: u64,
    pub count: u64,
    pub free: u64,
}

impl Pages {
    pub(crate) fn read(c: &Connection) -> rusqlite::Result<Pages> {
        let q = |p: &str| c.query_row(&format!("PRAGMA {p}"), [], |r| r.get::<_, i64>(0));
        Ok(Pages {
            size: q("page_size")? as u64,
            count: q("page_count")? as u64,
            free: q("freelist_count")? as u64,
        })
    }

    pub(crate) fn live_bytes(&self) -> u64 {
        self.count.saturating_sub(self.free) * self.size
    }

    pub(crate) fn free_bytes(&self) -> u64 {
        self.free * self.size
    }
}

/// What a compaction attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compaction {
    /// Too little to give back.
    NotNeeded,
    /// The file was rewritten: `(bytes before, bytes after)` of its pages.
    Done(u64, u64),
    /// Not run: it needs `need` bytes free.
    NoRoom { need: u64 },
}

/// Compact the database when it holds [`COMPACT_MIN`] or more of free pages and
/// `available` bytes are free on its filesystem (see the module docs).
pub(crate) fn compact(c: &Connection, available: u64) -> rusqlite::Result<Compaction> {
    let p = Pages::read(c)?;
    if p.free_bytes() < COMPACT_MIN {
        return Ok(Compaction::NotNeeded);
    }
    let need = p
        .live_bytes()
        .saturating_mul(3)
        .saturating_add(COMPACT_SLACK);
    if available < need {
        return Ok(Compaction::NoRoom { need });
    }
    // Takes effect with the VACUUM: from then on freed pages can be given back in
    // place (`PRAGMA incremental_vacuum`) without another copy.
    c.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    c.execute_batch("VACUUM")?;
    c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let after = Pages::read(c)?;
    Ok(Compaction::Done(p.count * p.size, after.count * after.size))
}

/// The state of the index's upkeep, for the store's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexUpkeep {
    /// Nothing to do.
    Done,
    /// Archive directories from an older version are being trimmed.
    Trimming,
    /// The index file is larger than its contents; it shrinks once `need` bytes are
    /// free on its filesystem.
    WaitingForRoom { need: u64 },
    /// The last attempt failed (a full disk, a busy database): tried again later.
    Retrying,
}

/// The index file, for the store's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexStats {
    /// `index.sqlite`'s size on disk.
    pub file_bytes: u64,
    /// How much of it is free pages (given back by a compaction).
    pub reclaimable_bytes: u64,
    pub upkeep: IndexUpkeep,
}

/// A test hook called before each trimming batch (its number, from 0): an error
/// fails that batch as SQLite would.
pub type UpkeepHook = Arc<dyn Fn(u32) -> Option<rusqlite::Error> + Send + Sync>;

/// What one [`Upkeep::step`] left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Call again at once.
    More,
    /// Nothing left to do.
    Done,
    /// Try again later.
    Later,
}

/// The index upkeep of one store.
pub(crate) struct Upkeep {
    db: Arc<CacheDb>,
    path: PathBuf,
    disk: DiskProbe,
    state: Mutex<IndexUpkeep>,
    batches: Mutex<u32>,
    hook: Mutex<Option<UpkeepHook>>,
}

impl Upkeep {
    pub(crate) fn new(db: Arc<CacheDb>, path: PathBuf, disk: DiskProbe) -> Upkeep {
        Upkeep {
            db,
            path,
            disk,
            state: Mutex::new(IndexUpkeep::Trimming),
            batches: Mutex::new(0),
            hook: Mutex::new(None),
        }
    }

    pub(crate) fn set_hook(&self, h: Option<UpkeepHook>) {
        *self.hook.lock() = h;
    }

    fn set(&self, s: IndexUpkeep) {
        *self.state.lock() = s;
    }

    /// One trimming batch, or (once trimming is done) one compaction attempt.
    pub(crate) fn step(&self) -> Step {
        let n = {
            let mut b = self.batches.lock();
            *b += 1;
            *b - 1
        };
        let hook = self.hook.lock().clone();
        // The hook runs without the cache connection's lock, as anything between two
        // batches does.
        let r = match self.db.try_with(trimmed) {
            Ok(true) => Ok(Batch::Done),
            Ok(false) => match hook.and_then(|h| h(n)) {
                Some(e) => Err(e),
                None => self.db.try_with(|c| {
                    let b = trim_batch(c, TRIM_BATCH)?;
                    // Lets the next batch reuse the WAL's pages.
                    c.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
                    Ok(b)
                }),
            },
            Err(e) => Err(e),
        };
        match r {
            Ok(Batch::More) => {
                self.set(IndexUpkeep::Trimming);
                return Step::More;
            }
            Ok(Batch::Done) => {}
            Err(e) => {
                tracing::warn!(
                    "index upkeep: trimming archive directories: {e}; tried again later"
                );
                self.set(IndexUpkeep::Retrying);
                return Step::Later;
            }
        }
        let dir = self.path.parent().unwrap_or(&self.path);
        let available = match self.disk.space(dir) {
            Ok(s) => s.available,
            Err(e) => {
                tracing::warn!("index upkeep: free space of {}: {e}", dir.display());
                0
            }
        };
        match self.db.try_with(|c| compact(c, available)) {
            Ok(Compaction::NotNeeded) => {
                self.set(IndexUpkeep::Done);
                Step::Done
            }
            Ok(Compaction::Done(before, after)) => {
                tracing::info!(
                    "index upkeep: index.sqlite compacted from {before} to {after} bytes"
                );
                self.set(IndexUpkeep::Done);
                Step::Done
            }
            Ok(Compaction::NoRoom { need }) => {
                tracing::warn!(
                    "index upkeep: index.sqlite holds unused space; it is given back once {need} bytes are free (now {available})"
                );
                self.set(IndexUpkeep::WaitingForRoom { need });
                Step::Later
            }
            Err(e) => {
                tracing::warn!("index upkeep: compacting index.sqlite: {e}; tried again later");
                self.set(IndexUpkeep::Retrying);
                Step::Later
            }
        }
    }

    /// Steps until done or told to wait: `true` when nothing is left to do.
    pub(crate) fn run(&self) -> bool {
        loop {
            match self.step() {
                Step::More => {}
                Step::Done => return true,
                Step::Later => return false,
            }
        }
    }

    pub(crate) fn stats(&self) -> IndexStats {
        let file_bytes = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        let reclaimable_bytes = self
            .db
            .try_with(Pages::read)
            .map_or(0, |p| p.free_bytes());
        IndexStats {
            file_bytes,
            reclaimable_bytes,
            upkeep: *self.state.lock(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{directory_start, zip_of};

    const TAIL: usize = 256 << 10;

    /// A fresh `index.sqlite` (the index's schema) at `dir`.
    fn db(dir: &std::path::Path) -> Connection {
        let p = dir.join("index.sqlite");
        drop(crate::index::Index::open(&p).unwrap());
        let c = Connection::open(&p).unwrap();
        c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        c
    }

    /// A zip whose last `TAIL` bytes hold its directory, padded in front.
    fn archive(seed: u8) -> Vec<u8> {
        let pad = vec![seed; TAIL];
        let names: Vec<String> = (0..20).map(|i| format!("p{seed:03}-{i:03}.jpg")).collect();
        let members: Vec<(&str, &[u8])> = names
            .iter()
            .map(|n| (n.as_str(), &pad[..TAIL / 20]))
            .collect();
        zip_of(&members)
    }

    /// Old rows: the whole 256 KiB tail of `n` archives.
    fn fill_old(c: &Connection, n: usize) -> Vec<Vec<u8>> {
        let mut tails = Vec::new();
        for i in 0..n {
            let z = archive(i as u8);
            let tail = z[z.len() - TAIL..].to_vec();
            c.execute(
                "INSERT INTO zipdir(pid, cver, eocd_off, cd) VALUES(?1, 'c', ?2, ?3)",
                params![format!("p{i}"), (z.len() - 22) as i64, tail],
            )
            .unwrap();
            tails.push(tail);
        }
        tails
    }

    fn rows(c: &Connection) -> Vec<(String, Vec<u8>)> {
        c.prepare("SELECT pid, cd FROM zipdir ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn wal_len(dir: &std::path::Path) -> u64 {
        std::fs::metadata(dir.join("index.sqlite-wal")).map_or(0, |m| m.len())
    }

    #[test]
    fn old_rows_shrink_to_their_directory_and_keep_their_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        let c = db(tmp.path());
        let tails = fill_old(&c, 40);
        while trim_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        assert!(trimmed(&c).unwrap());
        for ((_, cd), tail) in rows(&c).iter().zip(&tails) {
            let keep = directory_start(tail, 0) as usize;
            assert_eq!(cd.as_slice(), &tail[keep..], "the directory, to the end");
            assert!(cd.len() < 4 << 10, "{} bytes", cd.len());
        }
    }

    #[test]
    fn trimming_resumes_at_its_cursor_after_a_stop_between_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let c = db(tmp.path());
        fill_old(&c, 50);
        assert_eq!(trim_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        assert_eq!(trim_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        // The process stops here: nothing but the committed batches remains.
        drop(c);
        let c = db(tmp.path());
        assert!(!trimmed(&c).unwrap(), "the marker waits for the last row");
        let r = rows(&c);
        assert!(r[..2 * TRIM_BATCH].iter().all(|(_, cd)| cd.len() < TAIL));
        assert!(r[2 * TRIM_BATCH..].iter().all(|(_, cd)| cd.len() == TAIL));
        let at: i64 = meta_get(&c, CURSOR_KEY).unwrap().unwrap().parse().unwrap();
        assert_eq!(at, 2 * TRIM_BATCH as i64);
        // The rest, from the cursor: one more full batch, then the last.
        assert_eq!(trim_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        assert_eq!(trim_batch(&c, TRIM_BATCH).unwrap(), Batch::Done);
        assert!(trimmed(&c).unwrap());
        assert!(rows(&c).iter().all(|(_, cd)| cd.len() < TAIL));
        assert_eq!(meta_get(&c, CURSOR_KEY).unwrap(), None);
    }

    #[test]
    fn a_full_disk_half_way_rolls_the_batch_back_and_a_later_run_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 40);
        drop(c);
        let up = Upkeep::new(
            Arc::new(CacheDb::open(&path).unwrap()),
            path.clone(),
            DiskProbe::new(Fixed(u64::MAX)),
        );
        up.set_hook(Some(Arc::new(|n| {
            (n == 1).then(|| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                    Some("database or disk is full".into()),
                )
            })
        })));
        assert!(!up.run(), "stopped at the full disk");
        assert_eq!(up.stats().upkeep, IndexUpkeep::Retrying);
        let c = Connection::open(&path).unwrap();
        let r = rows(&c);
        assert!(r[..TRIM_BATCH].iter().all(|(_, cd)| cd.len() < TAIL));
        assert!(r[TRIM_BATCH..].iter().all(|(_, cd)| cd.len() == TAIL));
        assert!(!trimmed(&c).unwrap());
        // Room again: the next run picks up where the last stopped.
        up.set_hook(None);
        assert!(up.run());
        assert!(trimmed(&c).unwrap());
        assert!(rows(&c).iter().all(|(_, cd)| cd.len() < TAIL));
        assert_eq!(up.stats().upkeep, IndexUpkeep::Done);
    }

    #[test]
    fn trimming_keeps_the_wal_small_and_the_lock_free_between_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 200);
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let file_before = std::fs::metadata(&path).unwrap().len();
        let cache = Arc::new(CacheDb::open(&path).unwrap());
        let up = Upkeep::new(cache.clone(), path.clone(), DiskProbe::new(Fixed(0)));
        let max_wal = Arc::new(Mutex::new(0u64));
        let (m, d, c2) = (max_wal.clone(), tmp.path().to_path_buf(), cache.clone());
        up.set_hook(Some(Arc::new(move |_| {
            let mut m = m.lock();
            *m = (*m).max(wal_len(&d));
            // The cache connection is free between batches: this would deadlock.
            c2.try_with(|c| c.query_row("SELECT COUNT(*) FROM zipdir", [], |_| Ok(())))
                .unwrap();
            None
        })));
        assert!(!up.run(), "no room to compact");
        let max_wal = (*max_wal.lock()).max(wal_len(tmp.path()));
        // About one batch: without a checkpoint between batches it grows by a few KiB
        // a row (680 KiB here, 20 MiB for six thousand rows).
        assert!(max_wal <= 256 << 10, "the WAL reached {max_wal} bytes");
        let file_after = std::fs::metadata(&path).unwrap().len();
        assert!(file_after <= file_before, "{file_before} -> {file_after}");
        assert!(matches!(
            up.stats().upkeep,
            IndexUpkeep::WaitingForRoom { .. }
        ));
        assert!(up.stats().reclaimable_bytes > 40 << 20);
    }

    #[test]
    fn compaction_runs_only_with_room_and_gives_the_space_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 100);
        while trim_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        let live = Pages::read(&c).unwrap().live_bytes();
        let need = 3 * live + COMPACT_SLACK;
        assert_eq!(compact(&c, need - 1).unwrap(), Compaction::NoRoom { need });
        let before = std::fs::metadata(&path).unwrap().len();
        assert!(before > 20 << 20, "{before}");
        let Compaction::Done(_, _) = compact(&c, need).unwrap() else {
            panic!("not compacted")
        };
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < 2 << 20, "{before} -> {after}");
        let mode: i64 = c.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, 2, "incremental");
        assert_eq!(rows(&c).len(), 100);
        assert_eq!(compact(&c, u64::MAX).unwrap(), Compaction::NotNeeded);
    }

    struct Fixed(u64);

    impl crate::disk::DiskSpace for Fixed {
        fn space(&self, _: &std::path::Path) -> std::io::Result<crate::disk::Space> {
            Ok(crate::disk::Space {
                total: u64::MAX,
                available: self.0,
            })
        }
    }
}
