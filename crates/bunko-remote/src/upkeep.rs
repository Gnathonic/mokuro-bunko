//! Upkeep of `index.sqlite`: the rows of an older version's `zipdir` table (whole
//! 256 KiB tails from a published build, or directories from an earlier build of the
//! directory-only rule) are moved to `archive_dir`, trimmed to their directory
//! ([`crate::cache::directory_start`]) and deflated; then `zipdir` is dropped and the
//! space that frees is given back to the filesystem. The table is not changed in
//! place: the published 0.8.0-beta.2 reads a `zipdir` row as the file's last bytes,
//! so compressed bytes there would be read as archive bytes after a downgrade.
//!
//! **Moving** runs in small batches ([`TRIM_BATCH`] rows, the old table's first by
//! rowid), each one transaction that inserts the batch's rows into `archive_dir` and
//! deletes them from `zipdir`; the batch that finds fewer rows than that also drops
//! `zipdir` and writes the rule marker (`zipdir_rule`, [`ZIPDIR_RULE`]). So a stop
//! or a crash between batches loses nothing (the next run starts at the first row
//! left), a failed batch (a full disk) rolls back whole, and the cache connection's
//! lock is held for one batch at a time. A deleted row frees its overflow pages to
//! SQLite's free list without writing them, so a batch adds a few pages per row to
//! the WAL, which a passive checkpoint after every batch lets SQLite reuse. A
//! `zipdir` table that appears again (a downgraded build made it) is moved the same
//! way.
//!
//! While the log's backlog (frames a checkpoint could not copy back yet, because a
//! reader still uses them) is over [`WAL_BACKLOG_MAX`], no new batch is written: the
//! upkeep waits for the readers ([`Step::Wait`]).
//!
//! Once the move is done the archive-directory bound applies
//! ([`crate::cache::ZipDirCache::settle`], called by every step until it is done,
//! its eviction batches behind the same WAL guard): never before, so rows that are
//! about to shrink are not deleted (and read again from the provider) to meet it. A
//! step that fails there (a count, a delete) is tried again later, like a batch.
//!
//! **Compaction** (`VACUUM`) is the migration's last step and runs once: it makes
//! the file smaller by rewriting the live data (into the WAL, and possibly a
//! temporary file), so it waits until the filesystem has three times the live data
//! free plus [`COMPACT_SLACK`] ([`IndexUpkeep::WaitingForRoom`], in the store's
//! status). Its marker (`zipdir_compacted`, [`ZIPDIR_RULE`]: an index rewritten after
//! the earlier rule is rewritten once more) is written as soon as the rewrite
//! succeeded, so it never runs twice. The file shrinks at the truncating checkpoint
//! that follows; while a reader holds the log that waits
//! ([`IndexUpkeep::CheckpointPending`]), each attempt waiting at most
//! [`CHECKPOINT_WAIT`] with the cache connection's lock held. After it every table
//! that can shed rows has a bound, so the pages freed later are reused and the file
//! does not grow again.

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::cache::{BUSY_TIMEOUT, BatchGuard, CacheDb, encode_dir, row_trim};
use crate::disk::DiskProbe;
use crate::index::has_table;

/// The directory rule in force: 3, directories live deflated in `archive_dir` and
/// `zipdir` is gone (2, of an earlier build: `zipdir` rows hold the directory only).
pub(crate) const ZIPDIR_RULE: &str = "3";
const RULE_KEY: &str = "zipdir_rule";
/// The earlier rule's trimming cursor: no longer used, deleted when the move is done.
const CURSOR_KEY: &str = "zipdir_trim_at";
const COMPACTED_KEY: &str = "zipdir_compacted";
/// No new batch while the WAL holds more than this many bytes a checkpoint could not
/// copy back yet.
pub(crate) const WAL_BACKLOG_MAX: u64 = 1 << 20;
/// Rows per moving transaction.
pub(crate) const TRIM_BATCH: usize = 16;
/// Compaction needs this much free room beyond three times the live data.
pub(crate) const COMPACT_SLACK: u64 = 64 << 20;
/// Free pages below this many bytes are not worth a compaction.
pub(crate) const COMPACT_MIN: u64 = 8 << 20;
/// How long one attempt at the checkpoint after the rewrite waits for the log's
/// readers (the cache connection's lock is held meanwhile).
pub(crate) const CHECKPOINT_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// What one moving batch left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Batch {
    /// Rows may remain in the old table.
    More,
    /// Every row is moved, the old table dropped and the marker written.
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

/// Whether the move is done: the marker is written and no `zipdir` table is left.
pub(crate) fn migrated(c: &Connection) -> rusqlite::Result<bool> {
    Ok(meta_get(c, RULE_KEY)?.as_deref() == Some(ZIPDIR_RULE) && !has_table(c, "zipdir")?)
}

/// [`move_rows`], without its counts.
#[cfg(test)]
pub(crate) fn move_batch(c: &Connection, rows: usize) -> rusqlite::Result<Batch> {
    move_rows(c, rows).map(|(b, _, _)| b)
}

/// Move up to `rows` rows of the old table to `archive_dir`, in one transaction; the
/// batch that finds fewer drops the old table and writes the marker. A row a put
/// already stored in `archive_dir` meanwhile is kept, the old one dropped. A batch
/// that moves or drops rows clears the rewrite marker: the space they leave inside
/// the file is given back by the next rewrite (when it is worth one and there is
/// room), also after a downgraded build filled the old table again. With the batch:
/// the rows inserted and their stored bytes.
pub(crate) fn move_rows(c: &Connection, rows: usize) -> rusqlite::Result<(Batch, u64, u64)> {
    if migrated(c)? {
        return Ok((Batch::Done, 0, 0));
    }
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    // The published build's columns allow NULL: such a row is dropped, not moved, so
    // it cannot stop the move.
    type Old = (
        i64,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<Vec<u8>>,
        i64,
    );
    let mut batch: Vec<Old> = Vec::new();
    if has_table(&tx, "zipdir")? {
        // A published build's table has no stamp column: its rows are the oldest.
        let stamped = tx
            .prepare("SELECT 1 FROM pragma_table_info('zipdir') WHERE name = 'last_access'")?
            .exists([])?;
        let stamp = if stamped { "last_access" } else { "0" };
        batch = tx
            .prepare(&format!(
                "SELECT rowid, pid, cver, eocd_off, cd, {stamp} FROM zipdir ORDER BY rowid LIMIT ?1"
            ))?
            .query_map([rows as i64], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    let (mut added, mut added_bytes) = (0u64, 0u64);
    for (rowid, pid, cver, eocd, cd, stamp) in &batch {
        if let (Some(pid), Some(cver), Some(eocd), Some(cd)) = (pid, cver, eocd, cd) {
            let dir = &cd[row_trim(cd)..];
            let (codec, stored) = encode_dir(dir);
            // 0: a row of that (pid, cver) is there already, and it stays.
            if tx.execute(
                "INSERT OR IGNORE INTO archive_dir(pid, cver, eocd_off, codec, len, dir, last_access) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![pid, cver, eocd, codec, dir.len() as i64, stored, stamp],
            )? == 1
            {
                added += 1;
                added_bytes += stored.len() as u64;
            }
        }
        tx.execute("DELETE FROM zipdir WHERE rowid = ?1", [rowid])?;
    }
    if !batch.is_empty() {
        tx.execute("DELETE FROM meta WHERE k = ?1", [COMPACTED_KEY])?;
    }
    let out = if batch.len() == rows {
        Batch::More
    } else {
        tx.execute_batch("DROP TABLE IF EXISTS zipdir")?;
        tx.execute("DELETE FROM meta WHERE k = ?1", [CURSOR_KEY])?;
        meta_set(&tx, RULE_KEY, ZIPDIR_RULE)?;
        Batch::Done
    };
    tx.commit()?;
    Ok((out, added, added_bytes))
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
    /// Done (now, or by an earlier run): `(bytes before, bytes after)` of the file's
    /// pages, equal when nothing needed rewriting.
    Done(u64, u64),
    /// Not run: it needs `need` bytes free.
    NoRoom { need: u64 },
    /// The file is rewritten, but the truncating checkpoint that shrinks it could not
    /// finish (a reader holds the WAL): tried again.
    CheckpointPending,
}

/// `PRAGMA wal_checkpoint(mode)`: `(busy, frames in the log, frames checkpointed)`.
pub(crate) fn checkpoint(c: &Connection, mode: &str) -> rusqlite::Result<(i64, i64, i64)> {
    c.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
}

/// Whether the migration's rewrite has run.
pub(crate) fn compacted(c: &Connection) -> rusqlite::Result<bool> {
    Ok(meta_get(c, COMPACTED_KEY)?.as_deref() == Some(ZIPDIR_RULE))
}

/// The migration's compaction (see the module docs): the file is rewritten, once,
/// when it holds [`COMPACT_MIN`] or more of free pages and `available` bytes are free
/// on its filesystem; done when a truncating checkpoint then gave the file its size.
pub(crate) fn compact(c: &Connection, available: u64) -> rusqlite::Result<Compaction> {
    let p = Pages::read(c)?;
    if compacted(c)? {
        // Rewritten: what is left is the checkpoint, while the file is larger than
        // its pages.
        let file = c
            .path()
            .and_then(|f| std::fs::metadata(f).ok())
            .map_or(0, |m| m.len());
        if file <= p.count * p.size {
            return Ok(Compaction::Done(p.count * p.size, p.count * p.size));
        }
        return cut_back(c, p);
    }
    if p.free_bytes() >= COMPACT_MIN {
        let need = p
            .live_bytes()
            .saturating_mul(3)
            .saturating_add(COMPACT_SLACK);
        if available < need {
            return Ok(Compaction::NoRoom { need });
        }
        tracing::info!(
            "index upkeep: rewriting index.sqlite once ({} bytes, {} of them unused)",
            p.count * p.size,
            p.free_bytes()
        );
        let t0 = std::time::Instant::now();
        c.execute_batch("VACUUM")?;
        tracing::info!("index upkeep: index.sqlite rewritten in {:?}", t0.elapsed());
    }
    meta_set(c, COMPACTED_KEY, ZIPDIR_RULE)?;
    cut_back(c, p)
}

/// The truncating checkpoint after the rewrite, waiting at most [`CHECKPOINT_WAIT`]
/// for the log's readers; `before`: the pages before the rewrite.
fn cut_back(c: &Connection, before: Pages) -> rusqlite::Result<Compaction> {
    c.busy_timeout(CHECKPOINT_WAIT)?;
    let r = checkpoint(c, "TRUNCATE");
    c.busy_timeout(BUSY_TIMEOUT)?;
    if r?.0 != 0 {
        return Ok(Compaction::CheckpointPending);
    }
    let after = Pages::read(c)?;
    Ok(Compaction::Done(
        before.count * before.size,
        after.count * after.size,
    ))
}

/// The state of the index's upkeep, for the store's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexUpkeep {
    /// Nothing to do.
    Done,
    /// Archive directories from an older version are being moved (trimmed and
    /// deflated).
    Trimming,
    /// The index file is larger than its contents; it shrinks once `need` bytes are
    /// free on its filesystem.
    WaitingForRoom { need: u64 },
    /// The last attempt failed (a full disk, a busy database): tried again later.
    Retrying,
    /// The index is rewritten; its file shrinks when a reader lets go of the log.
    CheckpointPending,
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
    /// The WAL's backlog is over [`WAL_BACKLOG_MAX`]: try again shortly, once its
    /// readers are done.
    Wait,
}

/// The archive-directory cache's step ([`crate::cache::ZipDirCache::settle`]): is
/// the rule done, and the guard for its eviction batches.
pub(crate) type Settle = Box<dyn Fn(bool, BatchGuard) -> rusqlite::Result<bool> + Send + Sync>;

/// Rows and stored bytes a committed batch inserted, for the cache's totals
/// ([`crate::cache::ZipDirCache::moved`]); called with the cache connection's lock held.
pub(crate) type Moved = Box<dyn Fn(u64, u64) + Send + Sync>;

/// The index upkeep of one store.
pub(crate) struct Upkeep {
    db: Arc<CacheDb>,
    path: PathBuf,
    disk: DiskProbe,
    /// Called by every step: the archive-directory bound applies once trimming is
    /// done.
    settle: Settle,
    /// Told what each committed batch inserted.
    moved: Moved,
    /// [`WAL_BACKLOG_MAX`] (a test sets less).
    backlog_max: std::sync::atomic::AtomicU64,
    state: Mutex<IndexUpkeep>,
    batches: Mutex<u32>,
    hook: Mutex<Option<UpkeepHook>>,
}

impl Upkeep {
    pub(crate) fn new(db: Arc<CacheDb>, path: PathBuf, disk: DiskProbe, settle: Settle) -> Upkeep {
        Upkeep {
            db,
            path,
            disk,
            settle,
            moved: Box::new(|_, _| {}),
            backlog_max: std::sync::atomic::AtomicU64::new(WAL_BACKLOG_MAX),
            state: Mutex::new(IndexUpkeep::Trimming),
            batches: Mutex::new(0),
            hook: Mutex::new(None),
        }
    }

    /// Tell `moved` what each committed batch inserted.
    pub(crate) fn with_moved(mut self, moved: Moved) -> Upkeep {
        self.moved = moved;
        self
    }

    pub(crate) fn set_hook(&self, h: Option<UpkeepHook>) {
        *self.hook.lock() = h;
    }

    fn set(&self, s: IndexUpkeep) {
        *self.state.lock() = s;
    }

    /// One trimming batch, or (once trimming is done) one compaction attempt.
    pub(crate) fn step(&self) -> Step {
        let guard = |c: &Connection| self.log_has_room(c);
        let r = match self.db.try_with(migrated) {
            Ok(true) => Ok(Some(Batch::Done)),
            Ok(false) => (self.settle)(false, &guard).and_then(|_| self.trim_step()),
            Err(e) => Err(e),
        };
        // The rule is done (by this step or an earlier one): the bound applies.
        let r = match r {
            Ok(Some(Batch::Done)) => {
                (self.settle)(true, &guard).map(|settled| settled.then_some(Batch::Done))
            }
            r => r,
        };
        match r {
            Ok(Some(Batch::More)) => {
                self.set(IndexUpkeep::Trimming);
                return Step::More;
            }
            Ok(Some(Batch::Done)) => {}
            Ok(None) => {
                self.set(IndexUpkeep::Trimming);
                return Step::Wait;
            }
            Err(e) => {
                tracing::warn!(
                    "index upkeep: trimming archive directories or applying their bound: {e}; tried again later"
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
            Ok(Compaction::Done(before, after)) => {
                if before != after {
                    tracing::info!(
                        "index upkeep: index.sqlite compacted from {before} to {after} bytes"
                    );
                }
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
            Ok(Compaction::CheckpointPending) => {
                tracing::debug!(
                    "index upkeep: index.sqlite rewritten, its log not yet cut back (a reader holds it)"
                );
                self.set(IndexUpkeep::CheckpointPending);
                Step::Wait
            }
            Err(e) => {
                tracing::warn!("index upkeep: compacting index.sqlite: {e}; tried again later");
                self.set(IndexUpkeep::Retrying);
                Step::Later
            }
        }
    }

    /// One trimming batch; `None`: none, the WAL's backlog is over its bound.
    fn trim_step(&self) -> rusqlite::Result<Option<Batch>> {
        let n = {
            let mut b = self.batches.lock();
            *b += 1;
            *b - 1
        };
        if !self.db.try_with(|c| self.log_has_room(c))? {
            return Ok(None);
        }
        // The hook runs without the cache connection's lock, as anything between two
        // batches does.
        if let Some(e) = self.hook.lock().clone().and_then(|h| h(n)) {
            return Err(e);
        }
        Ok(Some(self.db.try_with(|c| {
            let (b, rows, bytes) = move_rows(c, TRIM_BATCH)?;
            (self.moved)(rows, bytes);
            Ok(b)
        })?))
    }

    /// The guard before a batch: a passive checkpoint copies back what the readers
    /// allow; `false` (write nothing now) while what is left is over the bound, or
    /// unknown (the checkpoint was busy, or gave no counts).
    fn log_has_room(&self, c: &Connection) -> rusqlite::Result<bool> {
        let (busy, log, done) = checkpoint(c, "PASSIVE")?;
        if busy != 0 || log < 0 || done < 0 {
            tracing::debug!("index upkeep: the log's backlog is unknown ({busy}, {log}, {done})");
            return Ok(false);
        }
        let page: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let backlog = (log - done) as u64 * page as u64;
        if backlog > self.backlog_max.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::debug!("index upkeep: {backlog} bytes of log wait for readers");
            return Ok(false);
        }
        Ok(true)
    }

    /// Steps until done or told to wait: `true` when nothing is left to do.
    pub(crate) fn run(&self) -> bool {
        loop {
            match self.step() {
                Step::More => {}
                Step::Done => return true,
                Step::Later | Step::Wait => return false,
            }
        }
    }

    pub(crate) fn stats(&self) -> IndexStats {
        let file_bytes = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        let reclaimable_bytes = self.db.try_with(Pages::read).map_or(0, |p| p.free_bytes());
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

    /// A published build's `zipdir` table (four columns), when there is none.
    fn old_table(c: &Connection) {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS zipdir(pid TEXT, cver TEXT, eocd_off INTEGER, cd BLOB, \
             PRIMARY KEY(pid, cver));",
        )
        .unwrap();
    }

    /// Old rows, as a published build wrote them: the whole 256 KiB tail of `n`
    /// archives.
    fn fill_old(c: &Connection, n: usize) -> Vec<Vec<u8>> {
        old_table(c);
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

    /// The rows still in the old table, in order (none once it is dropped).
    fn old_rows(c: &Connection) -> Vec<(String, Vec<u8>)> {
        if !has_table(c, "zipdir").unwrap() {
            return Vec::new();
        }
        c.prepare("SELECT pid, cd FROM zipdir ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// The moved rows' directories, in the order they were moved.
    fn rows(c: &Connection) -> Vec<(String, Vec<u8>)> {
        c.prepare("SELECT pid, codec, len, dir FROM archive_dir ORDER BY rowid")
            .unwrap()
            .query_map([], |r| {
                let dir = crate::cache::decode_dir(r.get(1)?, r.get(2)?, r.get(3)?);
                Ok((r.get(0)?, dir.expect("a moved row decodes")))
            })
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
        // A row with a NULL (the published table allows them) is dropped, not moved.
        c.execute(
            "INSERT INTO zipdir(pid, cver, eocd_off, cd) VALUES('null', 'c', 0, NULL)",
            [],
        )
        .unwrap();
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        assert!(migrated(&c).unwrap());
        assert!(
            !has_table(&c, "zipdir").unwrap(),
            "the old table is dropped"
        );
        let moved = rows(&c);
        assert_eq!(moved.len(), tails.len());
        for ((_, cd), tail) in moved.iter().zip(&tails) {
            let keep = directory_start(tail, 0) as usize;
            assert_eq!(cd.as_slice(), &tail[keep..], "the directory, to the end");
            assert!(cd.len() < 4 << 10, "{} bytes", cd.len());
        }
        let (deflated, stored): (i64, i64) = c
            .query_row(
                "SELECT SUM(codec = 1), SUM(length(dir)) FROM archive_dir",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let plain: usize = moved.iter().map(|(_, d)| d.len()).sum();
        assert_eq!(deflated, 40, "kept deflated");
        assert!((stored as usize) < plain, "{stored} of {plain} bytes");
        // A downgraded build makes the old table again and fills it: it is moved the
        // same way, and the rows already moved stay.
        fill_old(&c, 3);
        assert!(!migrated(&c).unwrap());
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::Done);
        assert!(migrated(&c).unwrap() && !has_table(&c, "zipdir").unwrap());
        assert_eq!(rows(&c).len(), 40, "the same (pid, cver), kept once");
    }

    /// Rows an earlier build of the directory-only rule wrote (trimmed already, with
    /// their stamp, its rule marker and possibly its rewrite marker): moved as they
    /// are, their stamps kept; the rewrite runs once more for the space it frees.
    #[test]
    fn rows_of_the_earlier_rule_move_with_their_stamps() {
        let tmp = tempfile::tempdir().unwrap();
        let c = db(tmp.path());
        c.execute_batch(
            "CREATE TABLE zipdir(pid TEXT, cver TEXT, eocd_off INTEGER, cd BLOB, \
             last_access INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(pid, cver));
             CREATE INDEX zipdir_lru ON zipdir(last_access);",
        )
        .unwrap();
        let mut dirs = Vec::new();
        for i in 0..40 {
            let z = archive(i as u8);
            let dir = z[directory_start(&z, 0) as usize..].to_vec();
            c.execute(
                "INSERT INTO zipdir(pid, cver, eocd_off, cd, last_access) VALUES(?1, 'c', ?2, ?3, ?4)",
                params![format!("p{i}"), (z.len() - 22) as i64, dir, 1000 + i as i64],
            )
            .unwrap();
            dirs.push(dir);
        }
        meta_set(&c, RULE_KEY, "2").unwrap();
        meta_set(&c, COMPACTED_KEY, "1").unwrap();
        assert!(!migrated(&c).unwrap() && !compacted(&c).unwrap());
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        // The process stops here; the next run goes on with the rows left.
        drop(c);
        let c = db(tmp.path());
        assert_eq!(rows(&c).len(), TRIM_BATCH);
        assert_eq!(old_rows(&c).len(), 40 - TRIM_BATCH);
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        assert!(migrated(&c).unwrap() && !has_table(&c, "zipdir").unwrap());
        let moved = rows(&c);
        assert_eq!(moved.len(), 40);
        for (i, ((pid, dir), want)) in moved.iter().zip(&dirs).enumerate() {
            assert_eq!((pid.as_str(), dir), (format!("p{i}").as_str(), want));
        }
        let stamps: Vec<i64> = c
            .prepare("SELECT last_access FROM archive_dir ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(stamps, (1000..1040).collect::<Vec<i64>>());
        assert!(!compacted(&c).unwrap(), "rewritten once more");
    }

    #[test]
    fn moving_resumes_after_a_stop_between_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let c = db(tmp.path());
        fill_old(&c, 50);
        // An earlier build's trimming stopped half way: its cursor is left.
        meta_set(&c, CURSOR_KEY, "7").unwrap();
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        // The process stops here: nothing but the committed batches remains.
        drop(c);
        let c = db(tmp.path());
        assert!(!migrated(&c).unwrap(), "the marker waits for the last row");
        assert_eq!(rows(&c).len(), 2 * TRIM_BATCH);
        let left = old_rows(&c);
        assert_eq!(left.len(), 50 - 2 * TRIM_BATCH);
        assert!(left.iter().all(|(_, cd)| cd.len() == TAIL));
        assert_eq!(left[0].0, format!("p{}", 2 * TRIM_BATCH), "the first left");
        // The rest: one more full batch, then the last.
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::Done);
        assert!(migrated(&c).unwrap());
        let r = rows(&c);
        assert_eq!(r.len(), 50);
        assert!(r.iter().all(|(_, cd)| cd.len() < TAIL));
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
            Box::new(|_, _| Ok(true)),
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
        assert_eq!(rows(&c).len(), TRIM_BATCH);
        assert_eq!(old_rows(&c).len(), 40 - TRIM_BATCH);
        assert!(!migrated(&c).unwrap());
        // Room again: the next run picks up where the last stopped.
        up.set_hook(None);
        assert!(up.run());
        assert!(migrated(&c).unwrap());
        let r = rows(&c);
        assert_eq!(r.len(), 40);
        assert!(r.iter().all(|(_, cd)| cd.len() < TAIL));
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
        let up = Upkeep::new(
            cache.clone(),
            path.clone(),
            DiskProbe::new(Fixed(0)),
            Box::new(|_, _| Ok(true)),
        );
        let max_wal = Arc::new(Mutex::new(0u64));
        let (m, d, c2) = (max_wal.clone(), tmp.path().to_path_buf(), cache.clone());
        up.set_hook(Some(Arc::new(move |_| {
            let mut m = m.lock();
            *m = (*m).max(wal_len(&d));
            // The cache connection is free between batches: this would deadlock.
            c2.try_with(|c| c.query_row("SELECT COUNT(*) FROM archive_dir", [], |_| Ok(())))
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
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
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
        assert_eq!(rows(&c).len(), 100);
        assert!(compacted(&c).unwrap());
        // Once: freed pages later are reused in place, the file is not rewritten
        // again, and no auto-vacuum mode is switched on.
        c.execute("DELETE FROM archive_dir", []).unwrap();
        fill_old(&c, 60);
        c.execute("DROP TABLE zipdir", []).unwrap();
        checkpoint(&c, "TRUNCATE").unwrap();
        let grown = std::fs::metadata(&path).unwrap().len();
        assert!(Pages::read(&c).unwrap().free_bytes() >= COMPACT_MIN);
        let Compaction::Done(b, a) = compact(&c, u64::MAX).unwrap() else {
            panic!("not done")
        };
        assert_eq!(b, a, "not rewritten again");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), grown);
        let mode: i64 = c.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, 0, "no auto-vacuum mode");
    }

    /// A reader on another connection holds the WAL: moving stops adding batches
    /// once the backlog passes its bound, and goes on when the reader lets go;
    /// compaction is not done until its truncating checkpoint ran.
    #[test]
    fn a_reader_holding_the_wal_pauses_trimming_and_delays_compaction() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 160);
        checkpoint(&c, "TRUNCATE").unwrap();
        let trimmed_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = trimmed_calls.clone();
        let up = Upkeep::new(
            Arc::new(CacheDb::open(&path).unwrap()),
            path.clone(),
            DiskProbe::new(Fixed(u64::MAX)),
            Box::new(move |rule_done, _| {
                if rule_done {
                    t.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(true)
            }),
        );
        let max = 256 << 10;
        up.backlog_max
            .store(max, std::sync::atomic::Ordering::Relaxed);
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        let mut batches = 0;
        let step = loop {
            match up.step() {
                Step::More => batches += 1,
                s => break s,
            }
        };
        assert_eq!(step, Step::Wait, "after {batches} batches");
        assert!((1..160 / TRIM_BATCH).contains(&batches), "{batches}");
        let wal = wal_len(tmp.path());
        // The bound, plus the batch that crossed it.
        let bound = max + (512 << 10);
        assert!(wal <= bound, "the WAL reached {wal} bytes");
        // Still waiting while the reader holds on: no batch is written.
        assert_eq!(up.step(), Step::Wait);
        assert!(wal_len(tmp.path()) <= bound);
        reader.execute_batch("COMMIT").unwrap();
        // Let go: trimming finishes; then hold the WAL again across compaction.
        let step = loop {
            match up.step() {
                Step::More => {}
                s => break s,
            }
        };
        assert_eq!(step, Step::Done);
        assert_eq!(trimmed_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(compacted(&c).unwrap());

        // Compaction with a reader holding the log: not done, tried again.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 100);
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            compact(&c, u64::MAX).unwrap(),
            Compaction::CheckpointPending
        );
        assert!(compacted(&c).unwrap(), "the rewrite is done and marked");
        reader.execute_batch("COMMIT").unwrap();
        // The rewrite ran on the first try; this one cuts the log back.
        assert!(matches!(
            compact(&c, u64::MAX).unwrap(),
            Compaction::Done(_, _)
        ));
        assert!(compacted(&c).unwrap());
        assert!(std::fs::metadata(&path).unwrap().len() < 4 << 20);
    }

    /// A batch that fails inside its transaction (after one row of it was moved)
    /// leaves no row changed, as another connection sees them.
    #[test]
    fn a_batch_failing_half_way_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 40);
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::More);
        // The second insert of the next batch fails.
        c.execute_batch(
            "CREATE TEMP TABLE n(x);
             CREATE TEMP TRIGGER fail_second BEFORE INSERT ON main.archive_dir BEGIN
               INSERT INTO n VALUES(1);
               SELECT RAISE(ABORT, 'database or disk is full') WHERE (SELECT COUNT(*) FROM n) >= 2;
             END;",
        )
        .unwrap();
        assert!(move_batch(&c, TRIM_BATCH).is_err());
        let other = Connection::open(&path).unwrap();
        assert_eq!(rows(&other).len(), TRIM_BATCH);
        let left = old_rows(&other);
        assert_eq!(
            left.len(),
            40 - TRIM_BATCH,
            "the failed batch's first row is not moved either"
        );
        assert!(left.iter().all(|(_, cd)| cd.len() == TAIL));
        c.execute_batch("DROP TRIGGER temp.fail_second").unwrap();
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        assert_eq!(rows(&other).len(), 40);
        assert!(old_rows(&other).is_empty());
    }

    /// A reader holds the log and another connection's truncating checkpoint waits
    /// for it (holding the checkpoint lock): a passive checkpoint answers busy, with
    /// no counts, and no batch is written.
    #[test]
    fn a_busy_checkpoint_writes_no_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 40);
        let up = Upkeep::new(
            Arc::new(CacheDb::open(&path).unwrap()),
            path.clone(),
            DiskProbe::new(Fixed(u64::MAX)),
            Box::new(|_, _| Ok(true)),
        );
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        let (p, (started, waiting)) = (path.clone(), std::sync::mpsc::channel());
        let other = std::thread::spawn(move || {
            let o = Connection::open(&p).unwrap();
            o.busy_timeout(std::time::Duration::from_secs(3)).unwrap();
            started.send(()).unwrap();
            checkpoint(&o, "TRUNCATE").unwrap()
        });
        waiting.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(up.step(), Step::Wait, "the backlog is unknown");
        assert!(rows(&c).is_empty(), "no batch");
        assert_eq!(old_rows(&c).len(), 40);
        reader.execute_batch("COMMIT").unwrap();
        other.join().unwrap();
        while up.step() == Step::More {}
        assert!(migrated(&c).unwrap());
    }

    /// A store whose cache, and its upkeep driving the cache's bound.
    fn with_cache(
        path: &std::path::Path,
        budget: u64,
        available: u64,
    ) -> (Arc<crate::cache::ZipDirCache>, Upkeep) {
        let cache = Arc::new(CacheDb::open(path).unwrap());
        let room = Arc::new(crate::room::Room::new(
            DiskProbe::new(Fixed(u64::MAX)),
            path.parent().unwrap().to_path_buf(),
            0,
            true,
        ));
        let z = Arc::new(crate::cache::ZipDirCache::new(cache.clone(), budget, room));
        let (zz, zm) = (z.clone(), z.clone());
        let up = Upkeep::new(
            cache,
            path.to_path_buf(),
            DiskProbe::new(Fixed(available)),
            Box::new(move |rule_done, guard| zz.settle(rule_done, guard)),
        )
        .with_moved(Box::new(move |rows, bytes| zm.moved(rows, bytes)));
        (z, up)
    }

    /// While the move is under way (stopped after its first batch), the live totals
    /// are what SQL counts: after the stop, a put, a replace of a moved row and the
    /// delete of a moved row that does not decode, with no reopen. A row the batch
    /// finds already there (a put stored it) is not counted twice.
    #[test]
    fn the_totals_follow_the_move_batch_by_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        let tails = fill_old(&c, 40);
        let (z, up) = with_cache(&path, 1 << 30, 0);
        let tail = |seed: u8| {
            let t = archive(seed);
            crate::cache::ZipTail {
                start: 0,
                eocd_off: Some(t.len() as u64 - 22),
                bytes: t,
            }
        };
        // p20 is listed before the move reaches it: its row is in the new table.
        z.put("p20", "c", &tail(20));
        assert_eq!(z.stats(), sql_totals(&c));
        let fail = |n| {
            (n == 1).then(|| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                    Some("database or disk is full".into()),
                )
            })
        };
        up.set_hook(Some(Arc::new(fail)));
        assert!(!up.run());
        assert_eq!(sql_totals(&c).0, 1 + TRIM_BATCH as u64);
        assert_eq!(z.stats(), sql_totals(&c), "after the stop");
        z.put("new", "c", &tail(200));
        assert_eq!(z.stats(), sql_totals(&c), "after a put");
        // p0 was moved by the first batch: a new version replaces it.
        z.put("p0", "c2", &tail(201));
        assert_eq!(z.stats(), sql_totals(&c), "after a replace");
        c.execute(
            "UPDATE archive_dir SET dir = zeroblob(length(dir)), codec = 1 WHERE pid = 'p1'",
            [],
        )
        .unwrap();
        assert!(z.get("p1", "c", tails[1].len() as u64 * 4).is_none());
        assert_eq!(z.stats(), sql_totals(&c), "after a bad row's delete");
        up.set_hook(None);
        while up.step() == Step::More {}
        assert!(migrated(&c).unwrap());
        // 40 old rows, p20 not twice, p1 gone, `new` added.
        assert_eq!(sql_totals(&c).0, 40);
        assert_eq!(z.stats(), sql_totals(&c), "after the move");
    }

    /// A downgraded build fills the old table again, with keys already moved and a
    /// new one: moving them clears the rewrite marker, so the space they leave in the
    /// file is given back by one more rewrite; the moved rows keep their stamps and a
    /// store with no old table is not rewritten again.
    #[test]
    fn rows_a_downgraded_build_left_are_moved_and_the_file_rewritten_once_more() {
        let tmp = tempfile::tempdir().unwrap();
        let c = db(tmp.path());
        fill_old(&c, 64);
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        assert!(matches!(
            compact(&c, u64::MAX).unwrap(),
            Compaction::Done(..)
        ));
        assert!(compacted(&c).unwrap());
        c.execute("UPDATE archive_dir SET last_access = 5000 + rowid", [])
            .unwrap();
        let stamps = |c: &Connection| -> Vec<i64> {
            c.prepare("SELECT last_access FROM archive_dir WHERE pid != 'p64' ORDER BY rowid")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let before = stamps(&c);
        // The downgraded build: the same 64 keys again as whole tails, and one more.
        fill_old(&c, 65);
        assert!(!migrated(&c).unwrap());
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        assert!(migrated(&c).unwrap());
        assert_eq!(
            rows(&c).len(),
            65,
            "the new key moved, the others kept once"
        );
        assert_eq!(stamps(&c), before, "the moved rows keep their stamps");
        assert!(!compacted(&c).unwrap(), "rewritten once more");
        assert!(Pages::read(&c).unwrap().free_bytes() >= COMPACT_MIN);
        let Compaction::Done(b, a) = compact(&c, u64::MAX).unwrap() else {
            panic!("not done")
        };
        assert!(a < b / 4, "{b} -> {a}");
        assert!(compacted(&c).unwrap());
        // No old table: nothing moved, the marker stays, no rewrite.
        assert_eq!(move_batch(&c, TRIM_BATCH).unwrap(), Batch::Done);
        assert!(compacted(&c).unwrap());
    }

    /// An index whose open stopped after it made `archive_dir` but before its
    /// eviction-order index gets the index at the next open.
    #[test]
    fn the_eviction_index_is_made_at_open_when_it_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        c.execute_batch("DROP INDEX archive_dir_lru").unwrap();
        drop(c);
        drop(crate::index::Index::open(&path).unwrap());
        // A new connection: one opened before reads its plans from the old schema.
        let c = Connection::open(&path).unwrap();
        let plan: Vec<String> = c
            .prepare(
                "EXPLAIN QUERY PLAN SELECT rowid, length(dir) FROM archive_dir \
                 WHERE NOT (pid = 'a' AND cver = 'b') ORDER BY last_access, rowid LIMIT 64",
            )
            .unwrap()
            .query_map([], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|p| p.contains("INDEX archive_dir_lru")),
            "{plan:?}"
        );
    }

    /// `(rows, stored bytes)` of the table, as SQL counts them.
    fn sql_totals(c: &Connection) -> (u64, u64) {
        c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(dir)), 0) FROM archive_dir",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )
        .unwrap()
    }

    /// The bound's eviction at the switch writes no batch while a reader holds more
    /// log than the bound allows; it goes on when the reader lets go.
    #[test]
    fn the_bounds_eviction_at_the_switch_waits_for_the_logs_readers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 40);
        checkpoint(&c, "TRUNCATE").unwrap();
        // One byte: every row goes once the rule is done.
        let (z, up) = with_cache(&path, 1, 0);
        up.backlog_max
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // A reader starts just before the last trimming batch.
        let reader = Arc::new(Mutex::new(Connection::open(&path).unwrap()));
        let r = reader.clone();
        let last = (40 / TRIM_BATCH) as u32;
        up.set_hook(Some(Arc::new(move |n| {
            if n == last {
                let r = r.lock();
                r.execute_batch("BEGIN").unwrap();
                r.query_row("SELECT COUNT(*) FROM sqlite_master", [], |_| Ok(()))
                    .unwrap();
            }
            None
        })));
        let step = loop {
            match up.step() {
                Step::More => {}
                s => break s,
            }
        };
        assert_eq!(step, Step::Wait);
        assert!(migrated(&c).unwrap());
        assert_eq!(rows(&c).len(), 40, "no eviction batch past the log's bound");
        assert_eq!(up.step(), Step::Wait, "still held");
        reader.lock().execute_batch("COMMIT").unwrap();
        // No room to compact: the step ends there, the bound applied.
        assert_eq!(up.step(), Step::Later);
        assert_eq!(sql_totals(&c), (0, 0));
        assert_eq!(z.stats(), (0, 0));
    }

    /// After the rewrite a reader holds the log: each attempt at the checkpoint waits
    /// briefly (a lookup alongside is never held up for long), pages freed meanwhile
    /// do not start a second rewrite, and the file shrinks when the reader lets go.
    #[test]
    fn a_pending_checkpoint_waits_briefly_and_never_rewrites_again() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 100);
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        let cache = Arc::new(CacheDb::open(&path).unwrap());
        let up = Upkeep::new(
            cache.clone(),
            path.clone(),
            DiskProbe::new(Fixed(u64::MAX)),
            Box::new(|_, _| Ok(true)),
        );
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s, l) = (stop.clone(), cache.clone());
        let lookups = std::thread::spawn(move || {
            let mut worst = std::time::Duration::ZERO;
            while !s.load(std::sync::atomic::Ordering::SeqCst) {
                let t0 = std::time::Instant::now();
                l.try_with(|c| {
                    c.query_row("SELECT dir FROM archive_dir WHERE pid = 'p1'", [], |_| {
                        Ok(())
                    })
                })
                .unwrap();
                worst = worst.max(t0.elapsed());
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            worst
        });
        let mut slowest = std::time::Duration::ZERO;
        let mut timed = |up: &Upkeep| {
            let t0 = std::time::Instant::now();
            let s = up.step();
            slowest = slowest.max(t0.elapsed());
            s
        };
        assert_eq!(timed(&up), Step::Wait);
        assert_eq!(up.stats().upkeep, IndexUpkeep::CheckpointPending);
        assert!(compacted(&c).unwrap());
        // More than a rewrite's worth of pages freed while the checkpoint waits.
        for i in 0..60 {
            c.execute(
                "INSERT INTO archive_dir(pid, cver, eocd_off, codec, len, dir) \
                 VALUES(?1, 'c', 0, 0, ?2, zeroblob(?2))",
                params![format!("x{i}"), TAIL as i64],
            )
            .unwrap();
        }
        c.execute("DELETE FROM archive_dir WHERE pid LIKE 'x%'", [])
            .unwrap();
        assert!(Pages::read(&c).unwrap().free_bytes() >= COMPACT_MIN);
        for _ in 0..3 {
            assert_eq!(timed(&up), Step::Wait);
            assert_eq!(up.stats().upkeep, IndexUpkeep::CheckpointPending);
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let worst = lookups.join().unwrap();
        assert!(slowest < std::time::Duration::from_secs(2), "{slowest:?}");
        assert!(worst < std::time::Duration::from_secs(2), "{worst:?}");
        assert!(
            Pages::read(&c).unwrap().free_bytes() >= COMPACT_MIN,
            "not rewritten again"
        );
        reader.execute_batch("COMMIT").unwrap();
        assert!(up.run());
        assert_eq!(up.stats().upkeep, IndexUpkeep::Done);
        let p = Pages::read(&c).unwrap();
        assert!(p.free_bytes() >= COMPACT_MIN, "not rewritten again");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), p.count * p.size);
    }

    /// The rule is done, but the marker cannot be read at open: the totals are
    /// unknown and nothing new is stored, until an upkeep step reads the marker and
    /// counts; the bound then holds as puts go past it.
    #[test]
    fn a_failed_read_at_open_stores_nothing_until_a_step_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 20);
        while move_batch(&c, TRIM_BATCH).unwrap() == Batch::More {}
        let (_, bytes) = sql_totals(&c);
        c.execute_batch("ALTER TABLE meta RENAME TO meta_away")
            .unwrap();
        let (z, up) = with_cache(&path, bytes / 2, u64::MAX);
        let tail = |seed: u8| {
            let t = archive(seed);
            crate::cache::ZipTail {
                start: 0,
                eocd_off: Some(t.len() as u64 - 22),
                bytes: t,
            }
        };
        z.put("new", "c", &tail(200));
        assert_eq!(
            sql_totals(&c).0,
            20,
            "not stored while the totals are unknown"
        );
        assert!(
            z.get("new", "c", archive(200).len() as u64).is_some(),
            "from memory"
        );
        c.execute_batch("ALTER TABLE meta_away RENAME TO meta")
            .unwrap();
        while up.step() == Step::More {}
        let sql = sql_totals(&c);
        assert!(sql.1 <= bytes / 2, "{sql:?}");
        assert_eq!(z.stats(), sql);
        for i in 0..20 {
            z.put(&format!("n{i}"), "c", &tail(100 + i));
        }
        let sql = sql_totals(&c);
        assert!(sql.1 <= bytes / 2, "{sql:?}");
        assert_eq!(z.stats(), sql);

        // The next start cannot count the rows: unknown, not zero, until a step counts.
        c.execute_batch("ALTER TABLE archive_dir RENAME TO archive_dir_away")
            .unwrap();
        let (z, up) = with_cache(&path, bytes / 2, u64::MAX);
        c.execute_batch("ALTER TABLE archive_dir_away RENAME TO archive_dir")
            .unwrap();
        let before = sql_totals(&c);
        z.put("later", "c", &tail(201));
        assert_eq!(
            sql_totals(&c),
            before,
            "not stored while the totals are unknown"
        );
        while up.step() == Step::More {}
        assert_eq!(z.stats(), sql_totals(&c));
    }

    /// A delete refused at the bound's switch: the step fails (not done) and is tried
    /// again; once deletes work the bound holds, without reopening.
    #[test]
    fn a_refused_delete_at_the_switch_is_tried_again_without_reopening() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let c = db(tmp.path());
        fill_old(&c, 40);
        let (z, up) = with_cache(&path, 4 << 10, 0);
        c.execute_batch(
            "CREATE TRIGGER refuse BEFORE DELETE ON archive_dir BEGIN
               SELECT RAISE(ABORT, 'disk I/O error');
             END;",
        )
        .unwrap();
        assert!(!up.run());
        assert!(migrated(&c).unwrap());
        assert_eq!(up.stats().upkeep, IndexUpkeep::Retrying);
        assert_eq!(sql_totals(&c).0, 40);
        assert_eq!(z.stats(), sql_totals(&c));
        // Still refused: still not done.
        assert_eq!(up.step(), Step::Later);
        c.execute_batch("DROP TRIGGER refuse").unwrap();
        // No room to compact: the step ends there, the bound applied.
        assert_eq!(up.step(), Step::Later);
        let sql = sql_totals(&c);
        assert!(sql.1 <= 4 << 10, "{sql:?}");
        assert_eq!(z.stats(), sql);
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
