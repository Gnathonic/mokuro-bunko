//! The read-side caches of a RemoteStore (spec §5.5, §5.6, D24).
//!
//! - [`BlobCache`]: files of at most [`SMALL_MAX`] bytes as content-addressed blobs
//!   under `<dir>/blobs`, indexed by the `blob` and `cached` tables of
//!   `index.sqlite`. A blob is fresh for a node iff a `cached(pid, cver)` row names it,
//!   so the feed (which changes `cver`) is the invalidator. LRU by `last_access`
//!   within the byte budget.
//! - [`Spool`]: whole archives in `<dir>/spool/`, filled progressively by one shared
//!   download per `(pid, cver)`; readers wait for their bytes; size and provider hash
//!   are verified on completion; pins keep a file alive; admission against a byte
//!   budget (§5.6 "Budget").
//! - [`ZipDirCache`]: the end of an archive a zip reader needs (central directory,
//!   zip64 records, end record, comment: [`directory_start`]) per `(pid, cver)` in the
//!   `archive_dir` table, deflated, so listing an archive again costs no network.
//! - [`BlockCache`]: 256 KiB blocks of large files keyed `(pid, cver, block)`, in
//!   memory, LRU within a byte budget.
//!
//! Every cache is filled only from version-pinned reads (D24); the callers in
//! `store.rs` and `file.rs` check the pin before anything is inserted here.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};

use crate::backend::{BErr, HashKind};
use crate::room::Room;

/// Files up to this size are served from the blob cache (§5.5).
pub const SMALL_MAX: u64 = 4 << 20;
/// The block-cache granularity (§3.7).
pub const BLOCK: u64 = 256 << 10;
/// How much of an archive's end the first tail read fetches (§5.6 step 1).
pub const TAIL: u64 = 256 << 10;
/// A reader this far ahead of a progressive spool's fill uses ranged reads instead
/// of waiting (§5.6).
pub const SPOOL_AHEAD: u64 = 4 << 20;
/// A central directory larger than this is not cached beyond the tail read.
pub const MAX_CD: u64 = 16 << 20;
/// How far from the end a zip reader looks for the end record when it is not the
/// file's last 22 bytes: the record, a comment of up to 64 KiB, the zip64 locator.
pub const EOCD_SEARCH: u64 = 22 + 0xFFFF + 20;

/// `(pid, cver)`.
pub(crate) type Key = (String, String);

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn db_io(e: rusqlite::Error) -> io::Error {
    crate::disk::sql_io(e)
}

/// Write `data` to `path` through a temporary sibling and a rename.
fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(data))
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// The WAL size SQLite cuts `index.sqlite-wal` back to after a checkpoint.
pub(crate) const JOURNAL_LIMIT: i64 = 4 << 20;

/// How long the cache connection waits for a lock SQLite reports busy.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A second connection to `index.sqlite` for the cache tables, so cache traffic does
/// not wait on the feed's lock of the [`crate::index::Index`].
pub(crate) struct CacheDb(Mutex<Connection>);

impl CacheDb {
    /// Open `path` (already created by `Index::open`, which owns the schema).
    pub(crate) fn open(path: &Path) -> io::Result<CacheDb> {
        let conn = Connection::open(path).map_err(db_io)?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(db_io)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(db_io)?;
        // A WAL that grew (a big write) is cut back once it is reset.
        conn.pragma_update(None, "journal_size_limit", JOURNAL_LIMIT)
            .map_err(db_io)?;
        Ok(CacheDb(Mutex::new(conn)))
    }

    fn with<T>(&self, what: &str, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Option<T> {
        f(&self.0.lock())
            .map_err(|e| tracing::warn!("cache db {what}: {e}"))
            .ok()
    }

    /// `f` on the connection, its error kept.
    pub(crate) fn try_with<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        f(&self.0.lock())
    }
}

// ---- hashing ----------------------------------------------------------------------

/// sha256 of the bytes, plus the provider's own hash where Bunko can compute it.
pub(crate) struct Hasher {
    sha: Sha256,
    md5: Option<md5::Md5>,
}

impl Hasher {
    pub(crate) fn new(provider: Option<HashKind>) -> Hasher {
        Hasher {
            sha: Sha256::new(),
            md5: (provider == Some(HashKind::Md5)).then(md5::Md5::new),
        }
    }

    pub(crate) fn update(&mut self, b: &[u8]) {
        self.sha.update(b);
        if let Some(m) = &mut self.md5 {
            md5::Digest::update(m, b);
        }
    }

    /// The sha256, after checking the provider hash `expect` (when Bunko can compute
    /// that kind: sha256 and md5; the others are not verified locally yet).
    pub(crate) fn finish(self, expect: Option<&(HashKind, String)>) -> Result<[u8; 32], BErr> {
        let sha: [u8; 32] = self.sha.finalize().into();
        let ok = match expect {
            None => true,
            Some((HashKind::Sha256, want)) => hex::encode(sha).eq_ignore_ascii_case(want),
            Some((HashKind::Md5, want)) => self
                .md5
                .map(|m| hex::encode(md5::Digest::finalize(m)).eq_ignore_ascii_case(want))
                .unwrap_or(true),
            Some((kind, _)) => {
                tracing::debug!("provider hash {} not verified locally", kind.as_str());
                true
            }
        };
        if ok {
            Ok(sha)
        } else {
            Err(BErr::Transient(
                "content does not match the provider's hash".into(),
            ))
        }
    }
}

// ---- small files ------------------------------------------------------------------

/// Content-addressed small-file blobs (§5.5).
pub struct BlobCache {
    dir: PathBuf,
    db: Arc<CacheDb>,
    budget: u64,
    room: Arc<Room>,
}

impl BlobCache {
    /// Open the blob cache at `dir`, evicting down to `budget` (which may have
    /// shrunk since the last run).
    pub(crate) fn open(
        dir: PathBuf,
        db: Arc<CacheDb>,
        budget: u64,
        room: Arc<Room>,
    ) -> io::Result<BlobCache> {
        std::fs::create_dir_all(&dir)?;
        let c = BlobCache {
            dir,
            db,
            budget,
            room,
        };
        c.evict(&[0; 32]);
        Ok(c)
    }

    fn path(&self, sha: &[u8; 32]) -> PathBuf {
        let h = hex::encode(sha);
        self.dir.join(&h[..2]).join(h)
    }

    /// The blob that holds `(pid, cver)`, if cached; refreshes its LRU stamp.
    pub(crate) fn lookup(&self, pid: &str, cver: &str) -> Option<[u8; 32]> {
        let sha: String = self
            .db
            .with("lookup", |c| {
                c.query_row(
                    "SELECT sha256 FROM cached WHERE pid = ?1 AND cver = ?2",
                    params![pid, cver],
                    |r| r.get(0),
                )
                .optional()
            })
            .flatten()?;
        let sha: [u8; 32] = hex::decode(&sha).ok()?.try_into().ok()?;
        self.db.with("touch", |c| {
            c.execute(
                "UPDATE blob SET last_access = ?1 WHERE sha256 = ?2",
                params![now_ms(), hex::encode(sha)],
            )
        });
        Some(sha)
    }

    /// The bytes of a blob, re-hashed (a damaged blob is dropped: `None`).
    pub(crate) fn read(&self, sha: &[u8; 32]) -> Option<Vec<u8>> {
        let data = std::fs::read(self.path(sha)).ok();
        match data {
            Some(d) if <[u8; 32]>::from(Sha256::digest(&d)) == *sha => Some(d),
            _ => {
                self.forget(sha);
                None
            }
        }
    }

    /// Drop the blob `sha`: its file and its rows.
    fn forget(&self, sha: &[u8; 32]) -> Forgot {
        let h = hex::encode(sha);
        let _ = std::fs::remove_file(self.path(sha));
        self.room.pause_point("blob delete");
        match self.db.with("forget", |c| {
            c.execute("DELETE FROM cached WHERE sha256 = ?1", [&h])?;
            c.execute("DELETE FROM blob WHERE sha256 = ?1", [&h])
        }) {
            Some(0) => Forgot::Absent,
            Some(_) => Forgot::Gone,
            None => Forgot::Failed,
        }
    }

    /// Store `data` (whose sha256 is `sha`) as the bytes of `(pid, cver)`; older
    /// versions of `pid` lose their `cached` row. Evicts down to the budget. Refused
    /// (`StorageFull`) when the bytes do not fit above the store's free-space floor;
    /// skipped (`Ok`, nothing cached) when they are more than the whole budget.
    pub(crate) fn insert(
        &self,
        pid: &str,
        cver: &str,
        data: &[u8],
        sha: [u8; 32],
    ) -> io::Result<()> {
        let path = self.path(&sha);
        let len = data.len() as u64;
        // Larger than the whole budget: not cached (it would push out everything
        // else and still be over); the caller serves the bytes it has.
        if len > self.budget {
            tracing::debug!(
                "blob cache: {len} bytes is more than its {} budget",
                self.budget
            );
            return Ok(());
        }
        let wrote = std::fs::metadata(&path).ok().map(|m| m.len()) != Some(len);
        if wrote && !self.room.make(len, None) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "not cached: the disk is at the store's free-space floor",
            ));
        }
        let h = hex::encode(sha);
        self.room.attempt("blob cache insert", len, || {
            if wrote {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                write_atomic(&path, data)?;
            }
            self.db
                .try_with(|c| {
                    c.execute(
                        "INSERT INTO blob(sha256, size, last_access) VALUES(?1, ?2, ?3) \
                         ON CONFLICT(sha256) DO UPDATE SET last_access = excluded.last_access",
                        params![h, len as i64, now_ms()],
                    )?;
                    c.execute(
                        "DELETE FROM cached WHERE pid = ?1 AND cver != ?2",
                        params![pid, cver],
                    )?;
                    c.execute(
                        "INSERT OR REPLACE INTO cached(pid, cver, sha256) VALUES(?1, ?2, ?3)",
                        params![pid, cver, h],
                    )
                })
                .map_err(|e| {
                    // A file without its row would never be counted or evicted.
                    if wrote {
                        let _ = std::fs::remove_file(&path);
                    }
                    db_io(e)
                })
        })?;
        self.evict(&sha);
        Ok(())
    }

    /// Look through the `n`th of the cache's 256 folders for the files no row names: what a
    /// stop left between a blob and its row, or between a temporary name
    /// ([`write_atomic`]) and the blob's. Not the young ones, which may be on their way
    /// in, and nothing that is not a blob by its name and its bytes.
    pub(crate) fn sweep_strays(&self, n: u8) {
        let shard = format!("{n:02x}");
        let dir = self.dir.join(&shard);
        // Not through a link.
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            return;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            return;
        };
        for f in files.flatten() {
            let (name, path) = (f.file_name(), f.path());
            let Some(name) = name.to_str() else { continue };
            let (sha, temp) = match name.split_once(".tmp") {
                Some((sha, pid)) if crate::prune::number(pid).is_some() => (sha, true),
                Some(_) => continue,
                None => (name, false),
            };
            let is_sha = sha.len() == 64
                && sha.starts_with(&shard)
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !is_sha || !crate::prune::old_file(&path) {
                continue;
            }
            let ours = temp
                || std::fs::read(&path)
                    .is_ok_and(|d| d.is_empty() || hex::encode(Sha256::digest(&d)) == sha);
            let row = || {
                self.db.with("blob row", |c| {
                    c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM blob WHERE sha256 = ?1)",
                        [sha],
                        |r| r.get::<_, bool>(0),
                    )
                })
            };
            if ours && (temp || row() == Some(false)) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Drop the least recently used blob (free-space floor). `false`: there is none,
    /// or its row could not be deleted (the next call would pick it again: the caller
    /// stops instead of looping).
    pub(crate) fn evict_lru(&self) -> bool {
        let victim: Option<String> = self
            .db
            .with("evict lru", |c| {
                c.query_row(
                    "SELECT sha256 FROM blob ORDER BY last_access, sha256 LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()
            })
            .flatten();
        match victim
            .and_then(|v| hex::decode(v).ok())
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
        {
            // Gone, or gone already (another pass took it): the next pick differs.
            Some(sha) => self.forget(&sha) != Forgot::Failed,
            None => false,
        }
    }

    /// Drop least-recently used blobs (never `keep`) until the total fits.
    fn evict(&self, keep: &[u8; 32]) {
        let keep = hex::encode(keep);
        let victims: Vec<String> = self
            .db
            .with("evict", |c| {
                let total: i64 =
                    c.query_row("SELECT COALESCE(SUM(size), 0) FROM blob", [], |r| r.get(0))?;
                let mut over = total.saturating_sub(i64::try_from(self.budget).unwrap_or(i64::MAX));
                let mut out = Vec::new();
                if over <= 0 {
                    return Ok(out);
                }
                let mut s = c.prepare(
                    "SELECT sha256, size FROM blob WHERE sha256 != ?1 ORDER BY last_access, sha256",
                )?;
                let rows = s.query_map([&keep], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for row in rows {
                    let (sha, size) = row?;
                    out.push(sha);
                    over -= size;
                    if over <= 0 {
                        break;
                    }
                }
                Ok(out)
            })
            .unwrap_or_default();
        for v in victims {
            if let Some(sha) = hex::decode(&v)
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                && self.forget(&sha) == Forgot::Failed
            {
                // A refused delete: the next ones would most likely be refused too. A
                // victim another pass took already is skipped.
                break;
            }
        }
    }

    /// `(blobs, bytes)`.
    pub(crate) fn stats(&self) -> (u64, u64) {
        self.db
            .with("stats", |c| {
                c.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM blob",
                    [],
                    |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
                )
            })
            .unwrap_or((0, 0))
    }
}

/// What [`BlobCache::forget`] did to the blob's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forgot {
    /// It went.
    Gone,
    /// It was gone already (another pass deleted it): nothing to do.
    Absent,
    /// The delete failed (a full disk can refuse it): the blob is still counted.
    Failed,
}

// ---- archive tails ----------------------------------------------------------------

/// The cached end of one archive version: `bytes` are the file's bytes from `start`
/// to its end.
#[derive(Debug)]
pub struct ZipTail {
    pub start: u64,
    /// Where the end-of-central-directory record starts; `None`: not a zip.
    pub eocd_off: Option<u64>,
    pub bytes: Vec<u8>,
}

fn u16_at(b: &[u8], i: usize) -> u64 {
    u64::from(u16::from_le_bytes([b[i], b[i + 1]]))
}

fn u32_at(b: &[u8], i: usize) -> u64 {
    u64::from(u32::from_le_bytes(b[i..i + 4].try_into().expect("4 bytes")))
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"))
}

/// Find the end record in `tail` (the file's bytes from `tail_start`): its offset
/// and where the central directory starts (zip64 aware, located from the end record
/// so prepended data does not matter). `(None, None)` when `tail` holds no end record.
pub fn locate_central_directory(tail: &[u8], tail_start: u64) -> (Option<u64>, Option<u64>) {
    const EOCD: &[u8; 4] = b"PK\x05\x06";
    const LOC64: &[u8; 4] = b"PK\x06\x07";
    const EOCD64: &[u8; 4] = b"PK\x06\x06";
    let Some(at) = tail
        .windows(4)
        .enumerate()
        .rev()
        .find(|(i, w)| *w == EOCD && tail.len() - i >= 22)
        .map(|(i, _)| i)
    else {
        return (None, None);
    };
    let eocd_off = tail_start + at as u64;
    let rec = &tail[at..];
    let mut size_cd = u32_at(rec, 12);
    let mut cd_start = eocd_off.checked_sub(size_cd);
    let zip64 =
        size_cd == 0xFFFF_FFFF || u32_at(rec, 16) == 0xFFFF_FFFF || u16_at(rec, 10) == 0xFFFF;
    if at >= 20 && &tail[at - 20..at - 16] == LOC64 {
        // The zip64 end record sits right before its locator.
        let rec64_at = (at - 20).checked_sub(56);
        match rec64_at {
            Some(r) if &tail[r..r + 4] == EOCD64 => {
                size_cd = u64_at(tail, r + 40);
                cd_start = (tail_start + r as u64).checked_sub(size_cd);
            }
            _ if zip64 => cd_start = None,
            _ => {}
        }
    } else if zip64 {
        cd_start = None;
    }
    (Some(eocd_off), cd_start)
}

/// Where the bytes a zip reader needs from the end of a file start, given `tail`, the
/// file's bytes from `tail_start` to its end: the start of the central directory when
/// the end record is the file's last 22 bytes (no comment, nothing after it); else
/// (a comment, trailing bytes, not a zip at all) also the whole window an end-record
/// search reads ([`EOCD_SEARCH`]). Never before `tail_start`: a directory that starts
/// before the tail keeps the whole tail.
pub fn directory_start(tail: &[u8], tail_start: u64) -> u64 {
    let size = tail_start + tail.len() as u64;
    // ZIP64 (a saturated end-record field, or a ZIP64 locator before it): the whole
    // tail, as before the directory-only rule; the listing reader's ZIP64 handling
    // reads before the directory.
    if says_zip64(tail) {
        return tail_start;
    }
    let (eocd, cd) = locate_central_directory(tail, tail_start);
    let at_end = size >= 22
        && eocd == Some(size - 22)
        && tail.len() >= 2
        && tail[tail.len() - 2..] == [0, 0];
    let search = size.saturating_sub(EOCD_SEARCH);
    let want = match (at_end, cd) {
        (true, Some(cd)) => cd,
        (_, Some(cd)) => cd.min(search),
        (_, None) => search,
    };
    want.max(tail_start)
}

/// Whether the last end record in `tail` is a ZIP64 one: a saturated field, or a
/// ZIP64 locator right before it.
fn says_zip64(tail: &[u8]) -> bool {
    let Some(at) = tail
        .windows(4)
        .enumerate()
        .rev()
        .find(|(i, w)| *w == b"PK\x05\x06" && tail.len() - i >= 22)
        .map(|(i, _)| i)
    else {
        return false;
    };
    let rec = &tail[at..];
    u32_at(rec, 12) == 0xFFFF_FFFF
        || u32_at(rec, 16) == 0xFFFF_FFFF
        || u16_at(rec, 10) == 0xFFFF
        || u16_at(rec, 8) == 0xFFFF
        || u16_at(rec, 6) == 0xFFFF
        || u16_at(rec, 4) == 0xFFFF
        || (at >= 20 && &tail[at - 20..at - 16] == b"PK\x06\x07")
}

/// How a directory row is stored: its bytes as they are.
pub(crate) const CODEC_RAW: i64 = 0;
/// How a directory row is stored: deflated (level 6).
pub(crate) const CODEC_DEFLATE: i64 = 1;

/// `dir` as a row stores it: `(codec, bytes)`, deflated unless that is not smaller.
pub(crate) fn encode_dir(dir: &[u8]) -> (i64, Vec<u8>) {
    use flate2::{Compression, write::DeflateEncoder};
    let mut e = DeflateEncoder::new(Vec::new(), Compression::new(6));
    match e.write_all(dir).and_then(|_| e.finish()) {
        Ok(z) if z.len() < dir.len() => (CODEC_DEFLATE, z),
        _ => (CODEC_RAW, dir.to_vec()),
    }
}

/// The most a directory row can hold: the tail read and a directory prefix before it.
pub(crate) const DIR_MAX: u64 = TAIL + MAX_CD;

/// A row's directory: `len` bytes stored as `codec` says. `None` (a miss) for an
/// unknown codec, a length over [`DIR_MAX`] (before inflating anything), bytes that
/// do not inflate, or another length than `len`.
pub(crate) fn decode_dir(codec: i64, len: i64, stored: Vec<u8>) -> Option<Vec<u8>> {
    use std::io::Read;
    let len = u64::try_from(len).ok().filter(|&l| l <= DIR_MAX)?;
    let dir = match codec {
        CODEC_RAW => stored,
        CODEC_DEFLATE => {
            let mut out = Vec::new();
            flate2::read::DeflateDecoder::new(stored.as_slice())
                .take(len.saturating_add(1))
                .read_to_end(&mut out)
                .ok()?;
            out
        }
        _ => return None,
    };
    (dir.len() as u64 == len).then_some(dir)
}

/// Whether `e` says a table is missing (the old `zipdir`, once it is dropped).
fn no_table(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(_, Some(m)) if m.starts_with("no such table"))
}

/// The part of `t` the `archive_dir` table keeps ([`directory_start`]).
fn trimmed(t: &ZipTail) -> ZipTail {
    let keep = directory_start(&t.bytes, t.start);
    ZipTail {
        start: keep,
        eocd_off: t.eocd_off,
        bytes: t.bytes[(keep - t.start) as usize..].to_vec(),
    }
}

/// How many leading bytes of an older version's `zipdir` row (the file's last
/// `cd.len()` bytes) the directory-only rule drops: the row read as a tail at an
/// offset far enough in that any directory it describes starts inside the file.
pub(crate) fn row_trim(cd: &[u8]) -> usize {
    const BASE: u64 = 1 << 48;
    (directory_start(cd, BASE) - BASE) as usize
}

/// Archive directories per `(pid, cver)` in the `archive_dir` table, deflated
/// ([`encode_dir`]), with a small in-memory front of plain directories.
///
/// **The bound.** The rows' stored bytes stay within `budget`, least recently used
/// rows out first, but only once the rows of an older version's `zipdir` table are
/// all moved here (the upkeep's migration, [`crate::upkeep::migrated`]): they are
/// mostly bytes the move drops, and deleting rows first would cost a provider read
/// each to list their archives again for nothing. Until then a directory not here is
/// looked up in the old table. Each upkeep step calls [`ZipDirCache::settle`], which
/// applies the bound once the move is done.
///
/// **The totals** (rows, bytes) are kept in memory: counted at open and when the
/// rule is done, adjusted by every put and eviction; no write sums the table. They
/// and the switch that applies the bound change only while the cache connection's
/// lock is held, so a count and a put's change cannot pass each other. A count that
/// failed leaves them unknown: nothing new is stored in the table (directories are
/// kept in memory) until an upkeep step counts again.
pub struct ZipDirCache {
    db: Arc<CacheDb>,
    mem: Mutex<HashMap<Key, Arc<ZipTail>>>,
    /// The rows' bytes at most; least recently used rows go first.
    budget: u64,
    room: Arc<Room>,
    /// Taken only with the cache connection's lock held (that one first).
    acc: Mutex<Accounts>,
    /// Times the totals were counted from the table (tests).
    counted: AtomicUsize,
}

/// See [`ZipDirCache`]'s docs.
#[derive(Default)]
struct Accounts {
    /// `(rows, stored bytes)` of the table; `None`: unknown (a count failed).
    totals: Option<(u64, u64)>,
    /// The bound is in force (the old table's rows are all moved).
    enforce: bool,
}

/// A check before each eviction batch at the bound's switch, on the cache
/// connection: `false` to write nothing now (the upkeep's WAL guard).
pub(crate) type BatchGuard<'a> = &'a dyn Fn(&Connection) -> rusqlite::Result<bool>;

const ZIPDIR_MEM: usize = 256;
/// A row read from disk has its access stamp rewritten only when it is older than
/// this: a walk over the library does not write one row per archive.
const TOUCH_STEP_MS: i64 = 3_600_000;
/// Rows deleted per transaction when the bound is applied.
const EVICT_BATCH: usize = 64;

impl ZipDirCache {
    /// The table's cache; the bound applies at once when the rows follow the rule.
    /// A failed read leaves the totals unknown, for the upkeep's next step.
    pub(crate) fn new(db: Arc<CacheDb>, budget: u64, room: Arc<Room>) -> ZipDirCache {
        let z = ZipDirCache {
            db,
            mem: Mutex::new(HashMap::new()),
            budget,
            room,
            acc: Mutex::new(Accounts::default()),
            counted: AtomicUsize::new(0),
        };
        let opened = z.db.try_with(|c| {
            let rule_done = crate::upkeep::migrated(c)?;
            z.recount(c, rule_done)
        });
        match opened {
            Ok(()) => {
                if let Err(e) = z.evict(None, None) {
                    tracing::warn!("zipdir: applying the bound at open: {e}");
                }
            }
            Err(e) => tracing::warn!("zipdir: counting the rows at open: {e}; counted again later"),
        }
        z
    }

    /// Count the table's rows and bytes and publish them, with the bound in force
    /// when `rule_done`. Call with the cache connection's lock held.
    fn recount(&self, c: &Connection, rule_done: bool) -> rusqlite::Result<()> {
        self.counted.fetch_add(1, Ordering::Relaxed);
        let t = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(dir)), 0) FROM archive_dir",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        );
        let mut a = self.acc.lock();
        a.totals = t.as_ref().ok().copied();
        a.enforce = rule_done;
        t.map(drop)
    }

    /// The upkeep's step: count again if the totals are unknown (or the rule was
    /// just found done), and apply the bound once `rule_done`, `guard` checked before
    /// each batch. `Ok(true)`: nothing left to do; `Ok(false)`: the guard said wait.
    /// Idempotent: a settled cache only checks it is within its bound.
    pub(crate) fn settle(&self, rule_done: bool, guard: BatchGuard) -> rusqlite::Result<bool> {
        self.db.try_with(|c| {
            let a = self.acc.lock();
            if a.totals.is_some() && a.enforce == rule_done {
                return Ok(());
            }
            drop(a);
            self.recount(c, rule_done)
        })?;
        self.evict(None, Some(guard))
    }

    /// The upkeep's batch inserted `rows` rows of `bytes` stored bytes (see
    /// [`crate::upkeep::Moved`]). Call with the cache connection's lock held.
    pub(crate) fn moved(&self, rows: u64, bytes: u64) {
        if let Some(t) = &mut self.acc.lock().totals {
            *t = (t.0 + rows, t.1 + bytes);
        }
    }

    /// Times the totals were counted from the table (tests).
    #[doc(hidden)]
    pub fn counted(&self) -> usize {
        self.counted.load(Ordering::Relaxed)
    }

    /// Drop least recently used rows (never `keep`) until the table fits its budget,
    /// [`EVICT_BATCH`] rows per transaction, the excess computed again before each
    /// one. Nothing while the rule is not done or the totals are unknown. `Ok(true)`:
    /// within the budget, or nothing left to drop; `Ok(false)`: `guard` said wait.
    fn evict(
        &self,
        keep: Option<(&str, &str)>,
        guard: Option<BatchGuard>,
    ) -> rusqlite::Result<bool> {
        let (kp, kc) = keep.unwrap_or(("", ""));
        let mut dropped = 0usize;
        let out = loop {
            // `Some(0)`: done; `None`: wait.
            let r = self.db.try_with(|c| {
                let over = match &*self.acc.lock() {
                    Accounts {
                        totals: Some((_, bytes)),
                        enforce: true,
                    } => bytes.saturating_sub(self.budget),
                    _ => 0,
                };
                if over == 0 {
                    return Ok(Some(0));
                }
                if let Some(g) = guard
                    && !g(c)?
                {
                    return Ok(None);
                }
                let tx = Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
                let victims: Vec<(i64, i64)> = tx
                    .prepare(
                        "SELECT rowid, length(dir) FROM archive_dir WHERE NOT (pid = ?1 AND cver = ?2) \
                         ORDER BY last_access, rowid LIMIT ?3",
                    )?
                    .query_map(params![kp, kc, EVICT_BATCH as i64], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                let (mut n, mut freed) = (0u64, 0u64);
                for (rowid, len) in victims {
                    if freed >= over {
                        break;
                    }
                    tx.execute("DELETE FROM archive_dir WHERE rowid = ?1", [rowid])?;
                    n += 1;
                    freed += len as u64;
                }
                tx.commit()?;
                if let Some(t) = &mut self.acc.lock().totals {
                    *t = (t.0.saturating_sub(n), t.1.saturating_sub(freed));
                }
                Ok(Some(n))
            });
            match r {
                // Within the budget, or nothing left to drop.
                Ok(Some(0)) => break Ok(true),
                Ok(Some(n)) => dropped += n as usize,
                Ok(None) => break Ok(false),
                Err(e) => break Err(e),
            }
        };
        if dropped > 0 {
            self.mem.lock().clear();
            tracing::debug!("zipdir: {dropped} least recently used rows dropped (budget)");
        }
        out
    }

    /// The tail of `(pid, cver)`, whose file is `size` bytes long. A row that does not
    /// decode ([`decode_dir`]) is deleted: a miss, and the directory is read again.
    pub(crate) fn get(&self, pid: &str, cver: &str, size: u64) -> Option<Arc<ZipTail>> {
        let key = (pid.to_string(), cver.to_string());
        if let Some(t) = self.mem.lock().get(&key) {
            return Some(t.clone());
        }
        let (eocd, dir, stamp) = self
            .db
            .with("zipdir get", |c| {
                let row = c
                    .query_row(
                        "SELECT eocd_off, codec, len, dir, last_access FROM archive_dir \
                         WHERE pid = ?1 AND cver = ?2",
                        params![pid, cver],
                        |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, Vec<u8>>(3)?,
                                r.get::<_, i64>(4)?,
                            ))
                        },
                    )
                    .optional()?;
                if let Some((eocd, codec, len, stored, stamp)) = row {
                    let stored_len = stored.len() as u64;
                    if let Some(dir) = decode_dir(codec, len, stored) {
                        return Ok(Some((eocd, dir, Some(stamp))));
                    }
                    tracing::warn!("zipdir: the row of {pid} does not decode; read again");
                    if c.execute(
                        "DELETE FROM archive_dir WHERE pid = ?1 AND cver = ?2",
                        params![pid, cver],
                    )? == 1
                        && let Some(t) = &mut self.acc.lock().totals
                    {
                        *t = (t.0.saturating_sub(1), t.1.saturating_sub(stored_len));
                    }
                    return Ok(None);
                }
                // Not moved yet: an older version's row, the file's last bytes.
                if self.acc.lock().enforce {
                    return Ok(None);
                }
                match c
                    .query_row(
                        "SELECT eocd_off, cd FROM zipdir WHERE pid = ?1 AND cver = ?2",
                        params![pid, cver],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
                    )
                    .optional()
                {
                    Ok(old) => Ok(old.map(|(eocd, cd)| (eocd, cd, None))),
                    Err(e) if no_table(&e) => Ok(None),
                    Err(e) => Err(e),
                }
            })
            .flatten()?;
        let start = size.checked_sub(dir.len() as u64)?;
        let now = now_ms();
        if stamp.is_some_and(|s| now.saturating_sub(s) >= TOUCH_STEP_MS) {
            // The cutoff in the statement too: of two reads of one old stamp only one
            // writes it, and an older write never replaces a newer stamp.
            self.db.with("zipdir touch", |c| {
                c.execute(
                    "UPDATE archive_dir SET last_access = ?3 \
                     WHERE pid = ?1 AND cver = ?2 AND last_access <= ?4",
                    params![pid, cver, now, now - TOUCH_STEP_MS],
                )
            });
        }
        let t = Arc::new(ZipTail {
            start,
            eocd_off: u64::try_from(eocd).ok(),
            bytes: dir,
        });
        self.remember(key, t.clone());
        Some(t)
    }

    fn remember(&self, key: Key, t: Arc<ZipTail>) {
        let mut m = self.mem.lock();
        if m.len() >= ZIPDIR_MEM {
            m.clear();
        }
        m.insert(key, t);
    }

    /// Store the directory part of a verified tail ([`directory_start`]), deflated;
    /// older versions of `pid` are dropped (an older version's row of `pid` too).
    /// Kept in memory only when it does not fit (under the store's free-space floor,
    /// or stored larger than the whole bound) or the totals are unknown.
    pub(crate) fn put(&self, pid: &str, cver: &str, t: &ZipTail) {
        let t = Arc::new(trimmed(t));
        let eocd = t.eocd_off.map_or(-1, |o| o as i64);
        let (codec, stored) = encode_dir(&t.bytes);
        // What the bound and the totals count: the bytes on disk.
        let len = stored.len() as u64;
        if len > self.budget {
            tracing::debug!("zipdir: a {len}-byte directory is larger than the table's bound");
        } else if self.room.make(len, None) {
            let put = self.room.attempt("zipdir put", len, || {
                self.db
                    .try_with(|c| {
                        let moving = match &*self.acc.lock() {
                            Accounts { totals: None, .. } => return Ok(false),
                            a => !a.enforce,
                        };
                        let tx = Transaction::new_unchecked(
                            c,
                            rusqlite::TransactionBehavior::Immediate,
                        )?;
                        let (n, bytes): (i64, i64) = tx.query_row(
                            "SELECT COUNT(*), COALESCE(SUM(length(dir)), 0) FROM archive_dir WHERE pid = ?1",
                            [pid],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )?;
                        tx.execute(
                            "DELETE FROM archive_dir WHERE pid = ?1 AND cver != ?2",
                            params![pid, cver],
                        )?;
                        // While the migration runs, `pid`'s old row (any version) is not
                        // moved after this one.
                        if moving {
                            match tx.execute("DELETE FROM zipdir WHERE pid = ?1", [pid]) {
                                Err(e) if !no_table(&e) => return Err(e),
                                _ => {}
                            }
                        }
                        tx.execute(
                            "INSERT OR REPLACE INTO archive_dir(pid, cver, eocd_off, codec, len, dir, last_access) \
                             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                            params![pid, cver, eocd, codec, t.bytes.len() as i64, stored, now_ms()],
                        )?;
                        tx.commit()?;
                        self.room.pause_point("zipdir put committed");
                        if let Some(tot) = &mut self.acc.lock().totals {
                            *tot = (
                                tot.0.saturating_sub(n as u64) + 1,
                                tot.1.saturating_sub(bytes as u64) + len,
                            );
                        }
                        Ok(true)
                    })
                    .map_err(db_io)
            });
            match put {
                Ok(true) => {
                    if let Err(e) = self.evict(Some((pid, cver)), None) {
                        tracing::warn!("zipdir: applying the bound: {e}");
                    }
                }
                Ok(false) => tracing::debug!("zipdir: rows not counted yet, kept in memory"),
                Err(e) => tracing::warn!("zipdir put: {e}"),
            }
        }
        self.mem.lock().retain(|k, _| k.0 != pid);
        self.remember((pid.to_string(), cver.to_string()), t);
    }

    /// `(rows, stored bytes)`, from memory (see the type's docs); zero while unknown.
    pub(crate) fn stats(&self) -> (u64, u64) {
        self.acc.lock().totals.unwrap_or((0, 0))
    }
}

// ---- blocks -----------------------------------------------------------------------

type BlockKey = (String, String, u64);

#[derive(Default)]
struct BlockLru {
    map: HashMap<BlockKey, (Bytes, u64)>,
    order: BTreeMap<u64, BlockKey>,
    tick: u64,
    bytes: u64,
}

/// 256 KiB blocks of large files, in memory (§5.6).
pub struct BlockCache {
    cap: u64,
    lru: Mutex<BlockLru>,
}

impl BlockCache {
    pub(crate) fn new(cap: u64) -> BlockCache {
        BlockCache {
            cap,
            lru: Mutex::new(BlockLru::default()),
        }
    }

    pub(crate) fn get(&self, pid: &str, cver: &str, block: u64) -> Option<Bytes> {
        let mut l = self.lru.lock();
        let key = (pid.to_string(), cver.to_string(), block);
        l.tick += 1;
        let tick = l.tick;
        let (data, old) = {
            let e = l.map.get_mut(&key)?;
            let old = std::mem::replace(&mut e.1, tick);
            (e.0.clone(), old)
        };
        l.order.remove(&old);
        l.order.insert(tick, key);
        Some(data)
    }

    pub(crate) fn contains(&self, pid: &str, cver: &str, block: u64) -> bool {
        self.lru
            .lock()
            .map
            .contains_key(&(pid.to_string(), cver.to_string(), block))
    }

    /// Insert a block read under a verified pin.
    pub(crate) fn put(&self, pid: &str, cver: &str, block: u64, data: Bytes) {
        if data.len() as u64 > self.cap {
            return;
        }
        let mut l = self.lru.lock();
        let key = (pid.to_string(), cver.to_string(), block);
        l.tick += 1;
        let tick = l.tick;
        l.bytes += data.len() as u64;
        if let Some((old, t)) = l.map.insert(key.clone(), (data, tick)) {
            l.bytes -= old.len() as u64;
            l.order.remove(&t);
        }
        l.order.insert(tick, key);
        while l.bytes > self.cap {
            let Some((_, k)) = l.order.pop_first() else {
                break;
            };
            if let Some((d, _)) = l.map.remove(&k) {
                l.bytes -= d.len() as u64;
            }
        }
    }

    /// `(blocks, bytes)`.
    pub(crate) fn stats(&self) -> (u64, u64) {
        let l = self.lru.lock();
        (l.map.len() as u64, l.bytes)
    }
}

// ---- the spool --------------------------------------------------------------------

/// A spool file's fill state.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fill {
    /// Bytes readers may use (published only under a pinned read; see
    /// `RemoteStore`'s download task).
    pub filled: u64,
    /// `Some(Ok)`: complete and verified.
    pub done: Option<Result<(), BErr>>,
}

/// One spooled archive version.
pub(crate) struct SpoolEntry {
    pub key: Key,
    pub path: PathBuf,
    pub size: u64,
    fill: watch::Sender<Fill>,
    pins: AtomicUsize,
    last_access: AtomicI64,
    pub sha256: OnceLock<[u8; 32]>,
}

impl SpoolEntry {
    pub(crate) fn fill(&self) -> Fill {
        self.fill.borrow().clone()
    }

    pub(crate) fn set_filled(&self, n: u64) {
        self.fill.send_modify(|f| f.filled = n);
    }

    /// Wait until `upto` bytes are filled or the download ended.
    pub(crate) async fn wait(&self, upto: u64) -> Fill {
        let mut rx = self.fill.subscribe();
        let r = rx
            .wait_for(|f| f.filled >= upto || f.done.is_some())
            .await
            .map(|f| f.clone());
        r.unwrap_or_else(|_| self.fill())
    }

    fn done_ok(&self) -> bool {
        matches!(self.fill.borrow().done, Some(Ok(())))
    }
}

impl std::fmt::Debug for SpoolEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpoolEntry")
            .field("key", &self.key)
            .field("path", &self.path)
            .field("size", &self.size)
            .field("fill", &self.fill())
            .finish()
    }
}

/// Keeps a spool file from eviction while held (`LocalPath::Spooled`, an open
/// archive reader).
pub struct SpoolPinGuard {
    pub(crate) entry: Arc<SpoolEntry>,
    spool: Arc<Spool>,
}

impl SpoolPinGuard {
    fn new(entry: Arc<SpoolEntry>, spool: Arc<Spool>) -> SpoolPinGuard {
        entry.pins.fetch_add(1, Ordering::AcqRel);
        SpoolPinGuard { entry, spool }
    }

    /// Another pin on the same file.
    pub(crate) fn clone_pin(&self) -> SpoolPinGuard {
        SpoolPinGuard::new(self.entry.clone(), self.spool.clone())
    }
}

impl std::fmt::Debug for SpoolPinGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SpoolPinGuard")
            .field(&self.entry.path)
            .finish()
    }
}

impl bunko_store::SpoolPin for SpoolPinGuard {
    fn path(&self) -> &Path {
        &self.entry.path
    }
}

impl Drop for SpoolPinGuard {
    fn drop(&mut self) {
        self.entry.last_access.store(now_ms(), Ordering::Relaxed);
        self.entry.pins.fetch_sub(1, Ordering::AcqRel);
        self.spool.freed.notify_waiters();
    }
}

/// Archive spool files under a byte budget (§5.6).
pub struct Spool {
    dir: PathBuf,
    db: Arc<CacheDb>,
    budget: u64,
    wait: Duration,
    /// A waiting admission looks at the free space again this often, even when
    /// nothing in the store freed any (another program may have).
    recheck: Duration,
    entries: Mutex<HashMap<Key, Arc<SpoolEntry>>>,
    freed: Notify,
    room: Arc<Room>,
}

fn spool_name(key: &Key) -> String {
    let mut h = Sha256::new();
    h.update(key.0.as_bytes());
    h.update([0u8]);
    h.update(key.1.as_bytes());
    format!("{}.part", hex::encode(&h.finalize()[..16]))
}

impl Spool {
    /// Open the spool at `dir`: verified files from an earlier run are kept (down to
    /// `budget`, least recently used out first), anything else there is deleted.
    pub(crate) fn open(
        dir: PathBuf,
        db: Arc<CacheDb>,
        budget: u64,
        wait: Duration,
        recheck: Duration,
        room: Arc<Room>,
    ) -> io::Result<Spool> {
        std::fs::create_dir_all(&dir)?;
        let rows: Vec<(String, String, String, i64)> = db
            .with("spool load", |c| {
                c.prepare("SELECT pid, cver, file, size FROM spool WHERE verified = 1")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect()
            })
            .unwrap_or_default();
        let mut entries = HashMap::new();
        for (pid, cver, file, size) in rows {
            let key = (pid, cver);
            let path = dir.join(&file);
            if file != spool_name(&key)
                || std::fs::metadata(&path).ok().map(|m| m.len()) != Some(size as u64)
            {
                continue;
            }
            let (fill, _) = watch::channel(Fill {
                filled: size as u64,
                done: Some(Ok(())),
            });
            entries.insert(
                key.clone(),
                Arc::new(SpoolEntry {
                    key,
                    path,
                    size: size as u64,
                    fill,
                    pins: AtomicUsize::new(0),
                    last_access: AtomicI64::new(now_ms()),
                    sha256: OnceLock::new(),
                }),
            );
        }
        db.with("spool prune", |c| {
            c.execute("DELETE FROM spool WHERE verified != 1", [])
        });
        for f in std::fs::read_dir(&dir)?.flatten() {
            let keep = entries.values().any(|e| e.path == f.path());
            if !keep {
                let _ = std::fs::remove_file(f.path());
            }
        }
        let spool = Spool {
            dir,
            db,
            budget,
            wait,
            recheck,
            entries: Mutex::new(entries),
            freed: Notify::new(),
            room,
        };
        // A budget smaller than last run's: the oldest files go now.
        spool.make_room(&mut spool.entries.lock(), 0);
        // Rows for files that were not kept.
        let kept: Vec<Key> = spool.entries.lock().keys().cloned().collect();
        spool.db.with("spool prune rows", |c| {
            let all: Vec<Key> = c
                .prepare("SELECT pid, cver FROM spool")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for k in all.iter().filter(|k| !kept.contains(k)) {
                c.execute(
                    "DELETE FROM spool WHERE pid = ?1 AND cver = ?2",
                    params![k.0, k.1],
                )?;
            }
            Ok(())
        });
        Ok(spool)
    }

    /// The entry for `key` (filling or complete), pinned.
    pub(crate) fn attach(self: &Arc<Self>, key: &Key) -> Option<SpoolPinGuard> {
        let m = self.entries.lock();
        m.get(key)
            .map(|e| SpoolPinGuard::new(e.clone(), self.clone()))
    }

    /// The entry for `key`, pinned, creating it (and reserving `size` bytes of the
    /// budget) when there is none; the flag says it is new and its download must be
    /// started. Without room: waits up to the configured admission wait when `wait`,
    /// else `None`. A size above the whole budget never fits.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        key: &Key,
        size: u64,
        wait: bool,
    ) -> io::Result<Option<(SpoolPinGuard, bool)>> {
        let deadline = tokio::time::Instant::now() + self.wait;
        loop {
            let notified = self.freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut m = self.entries.lock();
                if let Some(e) = m.get(key) {
                    return Ok(Some((SpoolPinGuard::new(e.clone(), self.clone()), false)));
                }
                if size > self.budget {
                    return if wait {
                        Err(io::Error::new(
                            io::ErrorKind::StorageFull,
                            format!(
                                "the archive ({size} bytes) is larger than the whole spool budget ({} bytes)",
                                self.budget
                            ),
                        ))
                    } else {
                        Ok(None)
                    };
                }
                // Room in the budget, then on the disk: the bytes still to come of
                // the downloads under way count as taken.
                let pending = m.values().fold(0u64, |a, e| {
                    a.saturating_add(e.size.saturating_sub(e.fill().filled))
                });
                if self.make_room(&mut m, size)
                    && self.room.make(size.saturating_add(pending), Some(&mut *m))
                {
                    let name = spool_name(key);
                    let (fill, _) = watch::channel(Fill::default());
                    let e = Arc::new(SpoolEntry {
                        key: key.clone(),
                        path: self.dir.join(&name),
                        size,
                        fill,
                        pins: AtomicUsize::new(0),
                        last_access: AtomicI64::new(now_ms()),
                        sha256: OnceLock::new(),
                    });
                    m.insert(key.clone(), e.clone());
                    self.db.with("spool insert", |c| {
                        c.execute(
                            "INSERT OR REPLACE INTO spool(pid, cver, file, size, filled, verified, pins, last_access) \
                             VALUES(?1, ?2, ?3, ?4, 0, 0, 0, ?5)",
                            params![key.0, key.1, name, size as i64, now_ms()],
                        )
                    });
                    return Ok(Some((SpoolPinGuard::new(e, self.clone()), true)));
                }
            }
            if !wait {
                return Ok(None);
            }
            // A test's sign that this admission was refused and waits.
            self.room.pause_point("spool wait");
            let next = deadline.min(tokio::time::Instant::now() + self.recheck);
            if tokio::time::timeout_at(next, notified).await.is_err()
                && tokio::time::Instant::now() >= deadline
            {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    if self.room.low() {
                        format!(
                            "no room for the archive ({size} bytes): the disk is at the store's free-space floor ({} bytes)",
                            self.room.floor
                        )
                    } else {
                        format!(
                            "the spool budget ({} bytes) is full of pinned or filling archives",
                            self.budget
                        )
                    },
                ));
            }
        }
    }

    /// Evict unpinned complete entries, least recently used first, until `size` more
    /// bytes fit. `false` when they cannot.
    fn make_room(&self, m: &mut HashMap<Key, Arc<SpoolEntry>>, size: u64) -> bool {
        loop {
            let reserved = m.values().fold(0u64, |a, e| a.saturating_add(e.size));
            if reserved.saturating_add(size) <= self.budget {
                return true;
            }
            if !self.evict_lru_in(m) {
                return false;
            }
        }
    }

    /// Evict the least recently used unpinned complete entry of `m` (the entries,
    /// locked by the caller). `false`: there is none.
    pub(crate) fn evict_lru_in(&self, m: &mut HashMap<Key, Arc<SpoolEntry>>) -> bool {
        let victim = m
            .values()
            .filter(|e| e.pins.load(Ordering::Acquire) == 0 && e.done_ok())
            .min_by_key(|e| e.last_access.load(Ordering::Relaxed))
            .map(|e| e.key.clone());
        let Some(k) = victim else {
            return false;
        };
        if let Some(e) = m.remove(&k) {
            let _ = std::fs::remove_file(&e.path);
            self.db.with("spool evict", |c| {
                c.execute(
                    "DELETE FROM spool WHERE pid = ?1 AND cver = ?2",
                    params![k.0, k.1],
                )
            });
        }
        true
    }

    /// Remove every complete entry whose version `gone` says is not in the library any
    /// more, unless something has it open. `true`: one such is left (open, or its file
    /// could not be deleted), to be looked at again.
    pub(crate) fn evict_gone(&self, gone: impl Fn(&str, &str) -> bool) -> bool {
        // Looked at outside the lock: `gone` reads the index.
        let keys: Vec<Key> = self.entries.lock().keys().cloned().collect();
        let dead: Vec<Key> = keys.into_iter().filter(|k| gone(&k.0, &k.1)).collect();
        let mut left = false;
        for k in dead {
            let mut m = self.entries.lock();
            let Some(e) = m.get(&k) else { continue };
            // Pins are taken under this lock: an unpinned entry stays unpinned here. One
            // still filling is pinned by its download.
            if e.pins.load(Ordering::Acquire) > 0 || !e.done_ok() {
                left = true;
                continue;
            }
            if let Err(err) = std::fs::remove_file(&e.path)
                && err.kind() != io::ErrorKind::NotFound
            {
                tracing::debug!(path = %e.path.display(), "spool: not removed yet: {err}");
                left = true;
                continue;
            }
            m.remove(&k);
            drop(m);
            self.db.with("spool gone", |c| {
                c.execute(
                    "DELETE FROM spool WHERE pid = ?1 AND cver = ?2",
                    params![k.0, k.1],
                )
            });
            self.freed.notify_waiters();
        }
        left
    }

    /// Bytes of the unpinned complete entries (what eviction could free).
    pub(crate) fn evictable_bytes(&self) -> u64 {
        self.entries
            .lock()
            .values()
            .filter(|e| e.pins.load(Ordering::Acquire) == 0 && e.done_ok())
            .fold(0u64, |a, e| a.saturating_add(e.size))
    }

    /// [`Spool::evict_lru_in`] on the entries.
    pub(crate) fn evict_lru(&self) -> bool {
        self.evict_lru_in(&mut self.entries.lock())
    }

    /// The download of `e` finished and verified.
    pub(crate) fn complete(&self, e: &SpoolEntry) {
        self.db.with("spool complete", |c| {
            c.execute(
                "UPDATE spool SET filled = ?3, verified = 1, last_access = ?4 WHERE pid = ?1 AND cver = ?2",
                params![e.key.0, e.key.1, e.size as i64, now_ms()],
            )
        });
        e.fill.send_modify(|f| {
            f.filled = e.size;
            f.done = Some(Ok(()));
        });
        // Complete and unpinned, it can be evicted now: wake those waiting for room.
        self.freed.notify_waiters();
    }

    /// The download of `e` failed: forget it (a later reader starts over).
    pub(crate) fn fail(&self, e: &SpoolEntry, err: BErr) {
        {
            let mut m = self.entries.lock();
            if m.get(&e.key).is_some_and(|x| std::ptr::eq(x.as_ref(), e)) {
                m.remove(&e.key);
            }
        }
        let _ = std::fs::remove_file(&e.path);
        self.db.with("spool fail", |c| {
            c.execute(
                "DELETE FROM spool WHERE pid = ?1 AND cver = ?2",
                params![e.key.0, e.key.1],
            )
        });
        e.fill.send_modify(|f| f.done = Some(Err(err)));
        self.freed.notify_waiters();
    }

    /// `(entries, reserved bytes)`.
    pub(crate) fn stats(&self) -> (u64, u64) {
        let m = self.entries.lock();
        (
            m.len() as u64,
            m.values().fold(0u64, |a, e| a.saturating_add(e.size)),
        )
    }
}

/// What the caches hold (doctor, admin, tests).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub blobs: u64,
    pub blob_bytes: u64,
    pub zipdirs: u64,
    /// The archive directories' bytes as stored (deflated).
    pub zipdir_bytes: u64,
    pub blocks: u64,
    pub block_bytes: u64,
    pub spools: u64,
    pub spool_bytes: u64,
}

/// A minimal stored zip of `members` (tests).
#[cfg(test)]
pub(crate) fn zip_of(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data) in members {
        let off = out.len() as u32;
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        cd.extend_from_slice(&[0; 4]);
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0; 12]);
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn central_directory_is_located_from_the_end_record() {
        let z = zip_of(&[("a.jpg", b"aaaa"), ("b.jpg", b"bbbbbb")]);
        let cd_off = u32_at(&z, z.len() - 6);
        // the whole file as the tail
        assert_eq!(
            locate_central_directory(&z, 0),
            (Some(z.len() as u64 - 22), Some(cd_off))
        );
        // a tail that starts inside the central directory still finds its start
        let cut = (cd_off + 10) as usize;
        assert_eq!(
            locate_central_directory(&z[cut..], cut as u64),
            (Some(z.len() as u64 - 22), Some(cd_off))
        );
        assert_eq!(
            locate_central_directory(b"not a zip at all", 0),
            (None, None)
        );
    }

    struct Free(Arc<std::sync::atomic::AtomicU64>);

    impl crate::disk::DiskSpace for Free {
        fn space(&self, _: &Path) -> io::Result<crate::disk::Space> {
            Ok(crate::disk::Space {
                total: 1 << 40,
                available: self.0.load(Ordering::SeqCst),
            })
        }
    }

    /// The table keeps its rows within its budget, least recently used out first;
    /// under the free-space floor a row is kept in memory only.
    #[test]
    fn zipdir_rows_stay_within_their_budget_and_the_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        drop(crate::index::Index::open(&path).unwrap());
        let db = Arc::new(CacheDb::open(&path).unwrap());
        let free = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX / 4));
        let room = Arc::new(Room::new(
            crate::disk::DiskProbe::new(Free(free.clone())),
            tmp.path().to_path_buf(),
            1 << 20,
            true,
        ));
        let tail = |i: u8| {
            let z = zip_of(&[(&format!("{i:03}.jpg"), &[i; 100][..])]);
            ZipTail {
                start: 0,
                eocd_off: Some(z.len() as u64 - 22),
                bytes: z,
            }
        };
        // What the table keeps of one (its directory, as stored); all the same size.
        let stored = |t: &ZipTail| encode_dir(&trimmed(t).bytes).1.len() as u64;
        let row = stored(&tail(0));
        assert!((1..5).all(|i| stored(&tail(i)) == row));
        // A file that is its directory: the size a read names.
        let plain = trimmed(&tail(0)).bytes.len() as u64;
        // The old table is moved (the upkeep's marker): the bound applies.
        db.with("rule", |c| {
            c.execute("INSERT INTO meta(k, v) VALUES('zipdir_rule', '3')", [])
        });
        let z = ZipDirCache::new(db.clone(), 3 * row, room.clone());
        // Every statement the cache runs from here on, for their plans below.
        trace(&db.0.lock(), true);
        for i in 0..3 {
            z.put(&format!("p{i}"), "c", &tail(i));
        }
        // Puts under the bound adjust the totals in memory: the table was counted
        // once, at open, and the eviction order reads an index.
        assert_eq!(z.counted(), 1);
        assert_eq!(z.stats(), (3, 3 * row));
        let plan: Vec<String> = db
            .with("plan", |c| {
                c.prepare(
                    "EXPLAIN QUERY PLAN SELECT rowid, length(dir) FROM archive_dir \
                     WHERE NOT (pid = 'a' AND cver = 'b') ORDER BY last_access, rowid LIMIT 64",
                )?
                .query_map([], |r| r.get(3))?
                .collect()
            })
            .unwrap();
        assert!(
            plan.iter().any(|p| p.contains("INDEX archive_dir_lru"))
                && !plan.iter().any(|p| p.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        // p0 is read (from the table), so p1 is the least recently used.
        z.mem.lock().clear();
        untraced(&db, |c| {
            c.execute("UPDATE archive_dir SET last_access = 1", [])
        });
        assert!(z.get("p0", "c", plain).is_some());
        // A stamp less than an hour old is not written again by a read from disk.
        let recent = now_ms() - 600_000;
        untraced(&db, |c| {
            c.execute(
                "UPDATE archive_dir SET last_access = ?1 WHERE pid = 'p2'",
                [recent],
            )
        });
        z.mem.lock().clear();
        assert!(z.get("p2", "c", plain).is_some());
        let stamp: i64 = untraced(&db, |c| {
            c.query_row(
                "SELECT last_access FROM archive_dir WHERE pid = 'p2'",
                [],
                |r| r.get(0),
            )
        });
        assert_eq!(stamp, recent, "not rewritten within the hour");
        z.put("p3", "c", &tail(3));
        trace(&db.0.lock(), false);
        let pids: Vec<String> = db
            .with("pids", |c| {
                c.prepare("SELECT pid FROM archive_dir ORDER BY pid")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .unwrap();
        assert_eq!(pids, ["p0", "p2", "p3"]);
        assert_eq!(z.stats(), (3, 3 * row));
        // No statement the cache ran (puts, a replace's cleanup, reads, stamps, an
        // eviction) reads the whole table.
        let traced = std::mem::take(&mut *TRACED.lock());
        assert!(
            traced
                .iter()
                .any(|s| s.contains("DELETE FROM archive_dir WHERE rowid"))
        );
        for sql in traced.iter().filter(|s| s.contains("archive_dir")) {
            // Its parameters stay unbound: the plan does not depend on them.
            let plan: Vec<String> = db
                .try_with(|c| {
                    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let mut rows = st.raw_query();
                    let mut plan = Vec::new();
                    while let Some(r) = rows.next()? {
                        plan.push(r.get(3)?);
                    }
                    Ok(plan)
                })
                .unwrap();
            assert!(
                !plan
                    .iter()
                    .any(|p| p == "SCAN archive_dir" || p.contains("TEMP B-TREE")),
                "{sql}: {plan:?}"
            );
        }
        // Under the floor: served from memory, not written.
        free.store(0, Ordering::SeqCst);
        z.put("p4", "c", &tail(4));
        assert_eq!(z.stats().0, 3);
        assert!(z.get("p4", "c", plain).is_some());
        // A directory larger than the whole bound: kept in memory only, and the rows
        // already there stay.
        free.store(u64::MAX / 4, Ordering::SeqCst);
        let names: Vec<String> = (0..40)
            .map(|i| {
                format!(
                    "{:016x}.jpg",
                    (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                )
            })
            .collect();
        let members: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        let big = zip_of(&members);
        assert!(
            stored(&ZipTail {
                start: 0,
                eocd_off: None,
                bytes: big.clone()
            }) > 3 * row,
            "stored larger than the bound"
        );
        z.put(
            "big",
            "c",
            &ZipTail {
                start: 0,
                eocd_off: Some(big.len() as u64 - 22),
                bytes: big.clone(),
            },
        );
        assert_eq!(z.stats(), (3, 3 * row), "not stored, nothing evicted");
        assert!(z.get("big", "c", big.len() as u64).is_some(), "from memory");
        // A smaller budget at the next start.
        let z = ZipDirCache::new(db, row, room);
        assert_eq!(z.stats().0, 1);
    }

    /// A refused delete stops the budget pass (the blobs after it are not unlinked
    /// behind their rows) and the eviction after a refused write (the same blob is
    /// not tried again); the next pass tries again.
    #[test]
    fn a_refused_delete_stops_the_budget_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        drop(crate::index::Index::open(&path).unwrap());
        let db = Arc::new(CacheDb::open(&path).unwrap());
        let free = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX / 4));
        let room = Arc::new(Room::new(
            crate::disk::DiskProbe::new(Free(free.clone())),
            tmp.path().to_path_buf(),
            1 << 20,
            true,
        ));
        let blobs = Arc::new(
            BlobCache::open(tmp.path().join("blobs"), db.clone(), 300, room.clone()).unwrap(),
        );
        let spool = Arc::new(
            Spool::open(
                tmp.path().join("spool"),
                db.clone(),
                1 << 20,
                Duration::from_secs(1),
                Duration::from_secs(1),
                room.clone(),
            )
            .unwrap(),
        );
        room.attach(&spool, &blobs);
        let put = |pid: &str, data: &[u8]| {
            let sha: [u8; 32] = Sha256::digest(data).into();
            blobs.insert(pid, "c", data, sha).unwrap();
            sha
        };
        let old: Vec<[u8; 32]> = (0..3u8).map(|i| put(&format!("p{i}"), &[i; 100])).collect();
        let tries = Arc::new(AtomicUsize::new(0));
        let t = tries.clone();
        room.set_fault(Some(Arc::new(move |what| {
            if what == "blob delete" {
                t.fetch_add(1, Ordering::SeqCst);
            }
            false
        })));
        db.with("refuse", |c| {
            c.execute_batch(
                "CREATE TRIGGER refuse BEFORE DELETE ON blob BEGIN
                   SELECT RAISE(ABORT, 'database or disk is full');
                 END;",
            )
        })
        .unwrap();
        // Over by all three old blobs: the pass stops at the first.
        put("p3", &[3; 250]);
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        let kept = old.iter().filter(|s| blobs.path(s).exists()).count();
        assert_eq!(kept, 2, "only the first victim's file is unlinked");
        // A write refused for lack of room, under the floor: one eviction, refused,
        // and no second try of the same blob.
        tries.store(0, Ordering::SeqCst);
        free.store(0, Ordering::SeqCst);
        room.hit_full("a test write");
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        free.store(u64::MAX / 4, Ordering::SeqCst);
        db.with("allow", |c| c.execute_batch("DROP TRIGGER refuse"))
            .unwrap();
        put("p4", &[4; 10]);
        assert!(blobs.stats().1 <= 300, "{:?}", blobs.stats());
    }

    /// A victim another pass deleted between this pass's choice and its delete is
    /// skipped, not taken for a refused delete: the pass goes on and the cache ends
    /// within its budget.
    #[test]
    fn a_victim_already_gone_is_skipped_and_the_pass_goes_on() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        drop(crate::index::Index::open(&path).unwrap());
        let db = Arc::new(CacheDb::open(&path).unwrap());
        let room = Arc::new(Room::new(
            crate::disk::DiskProbe::new(Free(Arc::new(std::sync::atomic::AtomicU64::new(
                u64::MAX / 4,
            )))),
            tmp.path().to_path_buf(),
            0,
            true,
        ));
        let blobs =
            BlobCache::open(tmp.path().join("blobs"), db.clone(), 300, room.clone()).unwrap();
        let put = |pid: &str, data: &[u8]| {
            let sha: [u8; 32] = Sha256::digest(data).into();
            blobs.insert(pid, "c", data, sha).unwrap();
            hex::encode(sha)
        };
        let shas: Vec<String> = (0..3u8).map(|i| put(&format!("p{i}"), &[i; 100])).collect();
        // A, then B, then C, least recently used first.
        for (i, sha) in shas.iter().enumerate() {
            db.with("age", |c| {
                c.execute(
                    "UPDATE blob SET last_access = ?1 WHERE sha256 = ?2",
                    params![i as i64 + 1, sha],
                )
            })
            .unwrap();
        }
        // Another pass deletes A right after this one chose A and B.
        let other = std::sync::Mutex::new(Connection::open(&path).unwrap());
        let a = shas[0].clone();
        let first = AtomicUsize::new(0);
        room.set_fault(Some(Arc::new(move |what| {
            if what == "blob delete" && first.fetch_add(1, Ordering::SeqCst) == 0 {
                let c = other.lock().unwrap();
                c.execute("DELETE FROM cached WHERE sha256 = ?1", [&a])
                    .unwrap();
                c.execute("DELETE FROM blob WHERE sha256 = ?1", [&a])
                    .unwrap();
            }
            false
        })));
        // Over by 200: A and B go.
        put("p3", &[3; 200]);
        assert_eq!(blobs.stats(), (2, 300), "C and the new blob");
    }

    /// The statements [`trace`] saw.
    static TRACED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// Record every statement `c` starts (its text as written, parameters unbound).
    fn trace(c: &Connection, on: bool) {
        fn record(e: rusqlite::trace::TraceEvent<'_>) {
            if let rusqlite::trace::TraceEvent::Stmt(s, _) = e {
                TRACED.lock().push(s.sql().into_owned());
            }
        }
        c.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            on.then_some(record as fn(rusqlite::trace::TraceEvent<'_>)),
        );
    }

    /// A test's own statement, kept out of the trace.
    fn untraced<T>(db: &CacheDb, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> T {
        let c = db.0.lock();
        trace(&c, false);
        let out = f(&c).unwrap();
        trace(&c, true);
        out
    }

    /// The final recount (the rule just done) and a replace that committed but has not
    /// applied its change yet: the totals count the new row once, as SQL does.
    #[test]
    fn a_replace_during_the_final_recount_is_counted_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        drop(crate::index::Index::open(&path).unwrap());
        let db = Arc::new(CacheDb::open(&path).unwrap());
        let room = Arc::new(Room::new(
            crate::disk::DiskProbe::new(Free(Arc::new(std::sync::atomic::AtomicU64::new(
                u64::MAX / 4,
            )))),
            tmp.path().to_path_buf(),
            0,
            true,
        ));
        let tail = |n: usize| {
            let names: Vec<String> = (0..n).map(|i| format!("{i:03}.jpg")).collect();
            let members: Vec<(&str, &[u8])> =
                names.iter().map(|m| (m.as_str(), &b"x"[..])).collect();
            let z = zip_of(&members);
            ZipTail {
                start: 0,
                eocd_off: Some(z.len() as u64 - 22),
                bytes: z,
            }
        };
        let z = Arc::new(ZipDirCache::new(db.clone(), 1 << 30, room.clone()));
        z.put("p", "old", &tail(1));
        z.put("q", "c", &tail(2));
        // The replace stops right after its commit until released.
        let (paused_tx, paused) = std::sync::mpsc::channel::<()>();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        room.set_fault(Some(Arc::new(move |what| {
            if what == "zipdir put committed" {
                let _ = paused_tx.send(());
                let _ = release_rx.lock().recv();
            }
            false
        })));
        let zr = z.clone();
        let replace = std::thread::spawn(move || zr.put("p", "new", &tail(5)));
        paused.recv().unwrap();
        let zc = z.clone();
        let (done_tx, done) = std::sync::mpsc::channel();
        let recount = std::thread::spawn(move || {
            zc.settle(true, &|_| Ok(true)).unwrap();
            let _ = done_tx.send(());
        });
        // The recount runs now if it can; then the replace goes on.
        let _ = done.recv_timeout(Duration::from_millis(300));
        release.send(()).unwrap();
        replace.join().unwrap();
        recount.join().unwrap();
        room.set_fault(None);
        let sql: (u64, u64) = db
            .with("sql", |c| {
                c.query_row(
                    "SELECT COUNT(*), SUM(length(dir)) FROM archive_dir",
                    [],
                    |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
                )
            })
            .unwrap();
        assert_eq!(sql.0, 2);
        assert_eq!(z.stats(), sql, "rows and bytes, as SQL counts them");
    }

    /// A cache on a fresh index whose old table is moved (the bound in force).
    fn dir_cache(tmp: &Path) -> (Arc<CacheDb>, ZipDirCache) {
        let path = tmp.join("index.sqlite");
        drop(crate::index::Index::open(&path).unwrap());
        let db = Arc::new(CacheDb::open(&path).unwrap());
        db.with("rule", |c| {
            c.execute("INSERT INTO meta(k, v) VALUES('zipdir_rule', '3')", [])
        });
        let room = Arc::new(Room::new(
            crate::disk::DiskProbe::new(Free(Arc::new(std::sync::atomic::AtomicU64::new(
                u64::MAX / 4,
            )))),
            tmp.to_path_buf(),
            0,
            true,
        ));
        let z = ZipDirCache::new(db.clone(), 1 << 30, room);
        (db, z)
    }

    /// `(codec, len, stored bytes)` of `pid`'s row.
    fn dir_row(db: &CacheDb, pid: &str) -> Option<(i64, i64, i64)> {
        db.with("row", |c| {
            c.query_row(
                "SELECT codec, len, length(dir) FROM archive_dir WHERE pid = ?1",
                [pid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
        })
        .unwrap()
    }

    fn sql_dirs(db: &CacheDb) -> (u64, u64) {
        db.with("sql", |c| {
            c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(dir)), 0) FROM archive_dir",
                [],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
        })
        .unwrap()
    }

    /// An ordinary archive's directory (a few hundred page names).
    fn ordinary_dir() -> ZipTail {
        let names: Vec<String> = (0..300)
            .map(|i| format!("A Series/Volume 01/page-{i:04}.jpg"))
            .collect();
        let members: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        let z = zip_of(&members);
        ZipTail {
            start: 0,
            eocd_off: Some(z.len() as u64 - 22),
            bytes: z,
        }
    }

    /// A directory is stored deflated when that is smaller (an ordinary archive's, by
    /// far), as it is otherwise (bytes that do not deflate); either way it reads back
    /// whole, and the totals count the stored bytes, as SQL does.
    #[test]
    fn directories_round_trip_deflated_or_as_they_are() {
        let tmp = tempfile::tempdir().unwrap();
        let (db, z) = dir_cache(tmp.path());
        let ordinary = ordinary_dir();
        // Not a zip: the end-record search window is kept, and noise does not deflate.
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let noise: Vec<u8> = (0..100_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let other = ZipTail {
            start: 0,
            eocd_off: None,
            bytes: noise,
        };
        z.put("a", "c", &ordinary);
        z.put("b", "c", &other);
        let (codec, len, stored) = dir_row(&db, "a").unwrap();
        let dir = trimmed(&ordinary).bytes;
        assert_eq!((codec, len), (CODEC_DEFLATE, dir.len() as i64));
        assert!(stored * 3 < len, "{stored} of {len} bytes");
        let (codec, len, stored) = dir_row(&db, "b").unwrap();
        assert_eq!(codec, CODEC_RAW);
        assert_eq!((len, stored), (EOCD_SEARCH as i64, EOCD_SEARCH as i64));
        assert_eq!(z.stats(), sql_dirs(&db), "the stored bytes");
        // From the table, not from memory.
        z.mem.lock().clear();
        let a = z.get("a", "c", ordinary.bytes.len() as u64).unwrap();
        assert_eq!(
            (a.start, &a.bytes),
            (ordinary.bytes.len() as u64 - dir.len() as u64, &dir)
        );
        let b = z.get("b", "c", other.bytes.len() as u64).unwrap();
        assert_eq!(b.bytes, trimmed(&other).bytes);
        assert_eq!(b.start, other.bytes.len() as u64 - EOCD_SEARCH);
    }

    /// A row that does not inflate, inflates to another length than it states, or
    /// names an unknown codec is a miss: deleted and counted out, never returned; the
    /// next put stores the directory again.
    #[test]
    fn a_row_that_does_not_decode_is_a_miss_that_heals() {
        let ordinary = ordinary_dir();
        let size = ordinary.bytes.len() as u64;
        for (what, sql) in [
            (
                "does not inflate",
                "UPDATE archive_dir SET dir = zeroblob(length(dir))",
            ),
            ("another length", "UPDATE archive_dir SET len = len + 1"),
            ("a shorter length", "UPDATE archive_dir SET len = len - 1"),
            ("an unknown codec", "UPDATE archive_dir SET codec = 7"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (db, z) = dir_cache(tmp.path());
            z.put("a", "c", &ordinary);
            z.put("b", "c", &ordinary);
            db.with("corrupt", |c| {
                c.execute(&format!("{sql} WHERE pid = 'a'"), [])
            })
            .unwrap();
            z.mem.lock().clear();
            assert!(z.get("a", "c", size).is_none(), "{what}");
            assert_eq!(dir_row(&db, "a"), None, "{what}: the row is gone");
            assert_eq!(z.stats(), sql_dirs(&db), "{what}");
            assert_eq!(z.stats().0, 1, "{what}");
            z.put("a", "c", &ordinary);
            z.mem.lock().clear();
            let a = z.get("a", "c", size).unwrap();
            assert_eq!(a.bytes, trimmed(&ordinary).bytes, "{what}");
            assert_eq!(z.stats(), sql_dirs(&db), "{what}");
        }
        // A length over what a row can hold, its bytes consistent with it (zeros,
        // deflated): a miss before anything is inflated, even for a file that long.
        let tmp = tempfile::tempdir().unwrap();
        let (db, z) = dir_cache(tmp.path());
        z.put("a", "c", &ordinary);
        let over = vec![0u8; DIR_MAX as usize + 1];
        let (codec, stored) = encode_dir(&over);
        assert_eq!(
            decode_dir(codec, over.len() as i64 - 1, stored.clone()),
            None
        );
        db.with("oversize", |c| {
            c.execute(
                "UPDATE archive_dir SET codec = ?1, len = ?2, dir = ?3 WHERE pid = 'a'",
                params![codec, over.len() as i64, stored],
            )
        })
        .unwrap();
        z.mem.lock().clear();
        assert!(z.get("a", "c", 1 << 40).is_none(), "over the cap");
        assert_eq!(dir_row(&db, "a"), None, "over the cap: the row is gone");
        assert_eq!(z.stats(), sql_dirs(&db));
    }

    #[test]
    fn block_cache_evicts_least_recently_used() {
        let c = BlockCache::new(3 * 4);
        for b in 0..3 {
            c.put("p", "c", b, Bytes::from_static(b"abcd"));
        }
        assert!(c.get("p", "c", 0).is_some()); // 0 is now the newest
        c.put("p", "c", 3, Bytes::from_static(b"abcd"));
        assert!(c.contains("p", "c", 0));
        assert!(!c.contains("p", "c", 1));
        assert_eq!(c.stats(), (3, 12));
    }

    #[test]
    fn hasher_checks_sha256_and_md5() {
        let mut h = Hasher::new(Some(HashKind::Sha256));
        h.update(b"abc");
        let want = hex::encode(Sha256::digest(b"abc"));
        assert!(h.finish(Some(&(HashKind::Sha256, want))).is_ok());
        let mut h = Hasher::new(Some(HashKind::Md5));
        h.update(b"abc");
        assert!(
            h.finish(Some(&(
                HashKind::Md5,
                "900150983cd24fb0d6963f7d28e17f72".into()
            )))
            .is_ok()
        );
        let mut h = Hasher::new(Some(HashKind::Md5));
        h.update(b"abd");
        assert!(
            h.finish(Some(&(
                HashKind::Md5,
                "900150983cd24fb0d6963f7d28e17f72".into()
            )))
            .is_err()
        );
    }
}
