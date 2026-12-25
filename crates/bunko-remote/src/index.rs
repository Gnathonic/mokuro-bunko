//! `index.sqlite` (spec §5.1): the disposable map from provider nodes to library
//! paths, fed by the change feed.
//!
//! A `node` row is one provider object; an `entry` row is one library path (NFC
//! segments under the merged root, [`ROOT_EID`]). Several nodes can share an entry
//! (§5.9): NFC-equal folders merge (the oldest-created member is the winner, the
//! others are role 1, children are the union); NFC-equal files shadow each other (the
//! newest write wins, then the copy in the canonical parent, then the smallest pid —
//! the copy a duplicate merge keeps; the rest are role 2 and reported as `dup-file`); a
//! folder beats a file of the same name (`file-vs-dir`). Case variants are distinct
//! entries that PathCase never addresses (every spelling resolves to the oldest, the
//! one the case merge keeps). Every root candidate named exactly like the root is a member of the root
//! entry, in the canonical order the backend found them (the first is the winner and
//! the write root); one found inside the tree is an ordinary folder and a
//! `nested-root` conflict.
//!
//! Writes run inside the caller's transaction ([`Index::begin`]) so a feed batch and
//! its cursor commit together; they report what became visible as [`IndexChange`]s.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::backend::{HashKind, Pid, RNode};
use crate::names::{CONTROL_FILES, effective_mtime_ns, fold, fold_path_pid, is_safe_segment, nfc};

/// The merged root's entry id.
pub const ROOT_EID: i64 = 1;

const KIND_FILE: i64 = 0;
pub(crate) const KIND_DIR: i64 = 1;
const ROLE_WINNER: i64 = 0;
const ROLE_MEMBER: i64 = 1;
const ROLE_SHADOWED: i64 = 2;
const DEFAULT_GRANULARITY_NS: i64 = 1_000_000_000;
/// A folder's mtime moves at least this much on a child change (1 µs).
const DIR_BUMP_NS: i64 = 1_000;
/// The winner rules the stored roles follow (meta `winner_rule`). 2: files by newest
/// known write (the copy a duplicate merge keeps), roots in canonical order. An index
/// from an older rule is recomputed at open.
const WINNER_RULE: &str = "2";
/// The filename fold the stored `entry.fold` column holds (meta `fold_rule`). 2: full
/// Unicode case folding; 3: and the default-ignorable code points dropped; 4: fold v2,
/// the one generated table on UCD 17.0.0 ([`bunko_core::names::fold_name`]). An index
/// from an older rule is refolded at open; names it newly joins become fold groups.
const FOLD_RULE: &str = "4";
/// Which provider names are shown, and how (meta `name_rule`). 1: every one, by its mark
/// ([`crate::names::mark`]). An index without the current one asks for one full listing at
/// open (`full_sync_pending`): the refold above needs none, so it is listed again once for
/// both, and serves what it holds until then.
const NAME_RULE: &str = "1";
/// Subtrees larger than this are not walked for [`Index::subtree_loss`].
const LOSS_CAP: i64 = 20_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS entry(eid INTEGER PRIMARY KEY, parent_eid INTEGER REFERENCES entry(eid),
  name TEXT NOT NULL, fold TEXT NOT NULL,
  kind INTEGER NOT NULL, size INTEGER NOT NULL DEFAULT 0, mtime_ns INTEGER NOT NULL,
  cver TEXT, own INTEGER NOT NULL DEFAULT 0,
  winner_pid TEXT, pending_op TEXT,
  members INTEGER NOT NULL DEFAULT 1, UNIQUE(parent_eid, name));
CREATE INDEX IF NOT EXISTS entry_fold ON entry(parent_eid, fold);
CREATE TABLE IF NOT EXISTS node(pid TEXT PRIMARY KEY, parent_pid TEXT, eid INTEGER REFERENCES entry(eid),
  name_raw BLOB NOT NULL, kind INTEGER, size INTEGER,
  base_mtime_ms INTEGER, created_ms INTEGER,
  version TEXT NOT NULL, cver TEXT NOT NULL,
  pin TEXT, hash_kind TEXT, hash TEXT,
  role INTEGER NOT NULL DEFAULT 0,
  seen_gen INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS node_parent ON node(parent_pid);
CREATE INDEX IF NOT EXISTS node_eid ON node(eid);
CREATE TABLE IF NOT EXISTS tombstone(pid TEXT PRIMARY KEY, path TEXT, is_dir INTEGER, removed_at INTEGER, applied INTEGER);
CREATE TABLE IF NOT EXISTS blob(sha256 TEXT PRIMARY KEY, size INTEGER, last_access INTEGER);
CREATE TABLE IF NOT EXISTS cached(pid TEXT, cver TEXT, sha256 TEXT, PRIMARY KEY(pid, cver));
CREATE TABLE IF NOT EXISTS spool(pid TEXT, cver TEXT, file TEXT, size INTEGER, filled INTEGER, verified INTEGER,
  pins INTEGER, last_access INTEGER, PRIMARY KEY(pid, cver));
CREATE TABLE IF NOT EXISTS api_log(at INTEGER, class TEXT, status INTEGER, ms INTEGER, units INTEGER, bytes INTEGER);
INSERT OR IGNORE INTO entry(eid, parent_eid, name, fold, kind, mtime_ns, members) VALUES(1, NULL, '', '', 1, 0, 0);
";

/// A library path under the merged root: NFC segments, `[]` for the root itself.
///
/// Every segment passes [`is_safe_segment`] (a clean name: no `..`, `.`, separators or
/// control characters): the constructors refuse anything else, so a `RelPath` can always
/// be joined under the store root without aliasing or escaping it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RelPath(Vec<String>);

impl RelPath {
    /// The merged root.
    pub fn root() -> RelPath {
        RelPath(Vec::new())
    }

    /// Split a `/`-separated path; empty segments (doubled or edge slashes) are
    /// dropped. `None` when any segment is unsafe (`..`, `.`, `\`, control chars).
    pub fn parse(s: &str) -> Option<RelPath> {
        let mut p = RelPath::root();
        for seg in s.split('/').filter(|x| !x.is_empty()) {
            p.push_checked(seg).ok()?;
        }
        Some(p)
    }

    /// A path from segments; `None` when any segment is unsafe.
    pub fn from_segments<I, S>(segs: I) -> Option<RelPath>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut p = RelPath::root();
        for seg in segs {
            p.push_checked(seg).ok()?;
        }
        Some(p)
    }

    /// Append one segment if it is safe; otherwise hand it back unchanged.
    pub fn push_checked(&mut self, seg: impl Into<String>) -> Result<(), String> {
        let seg = seg.into();
        if is_safe_segment(&seg) {
            self.0.push(seg);
            Ok(())
        } else {
            Err(seg)
        }
    }

    /// This path with one more segment, if it is safe.
    pub fn join(&self, seg: impl Into<String>) -> Option<RelPath> {
        let mut p = self.clone();
        p.push_checked(seg).ok()?;
        Some(p)
    }

    pub fn segments(&self) -> &[String] {
        &self.0
    }

    pub fn into_segments(self) -> Vec<String> {
        self.0
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("/"))
    }
}

/// One library path as the index answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub eid: i64,
    pub parent: Option<i64>,
    /// The NFC display spelling.
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// The effective mtime (§5.2); folders also move on child changes.
    pub mtime_ns: i128,
    pub cver: Option<String>,
    /// The bytes are a version Bunko wrote (filled from the ledger, task 5).
    pub own: bool,
    /// `None`: local-only (a pending Deferred create).
    pub winner_pid: Option<String>,
    pub pending_op: Option<String>,
    /// Provider nodes behind this entry (merged folders, shadowed duplicates).
    pub members: u32,
    /// The oldest member's creation time (the case-winner age, §5.9).
    pub created_ms: i64,
    /// The winner version's SHA-256 (lowercase hex) when the provider lists one.
    pub sha256: Option<String>,
}

/// What became visible at a library path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexChange {
    Added {
        rel: RelPath,
        is_dir: bool,
    },
    Removed {
        rel: RelPath,
        is_dir: bool,
    },
    /// A rename or move; a folder's subtree moves with it.
    Moved {
        from: RelPath,
        to: RelPath,
        is_dir: bool,
    },
    ContentChanged {
        rel: RelPath,
    },
}

/// A conflict the index sees (the state db's `conflict.kind` vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictKind {
    DupFile,
    FileVsDir,
    NestedRoot,
    /// A node whose name is not a clean one ([`is_safe_segment`]), which no driver gives:
    /// the node and its subtree are not indexed.
    InvalidName,
}

impl ConflictKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ConflictKind::DupFile => "dup-file",
            ConflictKind::FileVsDir => "file-vs-dir",
            ConflictKind::NestedRoot => "nested-root",
            ConflictKind::InvalidName => "invalid-name",
        }
    }
}

/// A node the index hides or demotes, and the path it would have had (for
/// `InvalidName`: its parent's path, the name being unusable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexConflict {
    pub kind: ConflictKind,
    pub pid: Pid,
    pub rel: Option<RelPath>,
    /// `InvalidName`: the name, debug-escaped.
    pub detail: Option<String>,
}

/// Same-named folders under one parent: what a duplicate merge folds together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DupGroup {
    pub eid: i64,
    pub parent_pid: Option<Pid>,
    /// Segments in the entry's path (0 for the root members).
    pub depth: usize,
    /// Canonical first: [`Index::roots`] order for the roots, else oldest created,
    /// then smallest pid.
    pub members: Vec<RNode>,
}

/// What an entry looked like, for change reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snap {
    is_dir: bool,
    winner: Option<String>,
    cver: Option<String>,
}

struct NodeRow {
    parent_pid: Option<String>,
    eid: Option<i64>,
    name_raw: Vec<u8>,
    is_dir: bool,
}

/// The index database.
pub struct Index {
    conn: Connection,
    generation: Cell<u64>,
    granularity_ns: Cell<i64>,
    /// Between `bump_generation` and `sweep_older_than` (a full sync).
    full_sync: Cell<bool>,
    /// Folders created during this full sync: their children's arrival is not a
    /// change, so their listed mtime stands.
    fresh: RefCell<HashSet<i64>>,
    /// The provider's ids are paths ([`Index::set_path_ids`]).
    path_ids: Cell<bool>,
    /// A test's injected "no space" ([`IndexFault`]).
    fault: Option<IndexFault>,
}

const ENTRY_COLS: &str = "e.eid, e.parent_eid, e.name, e.kind, e.size, e.mtime_ns, e.cver, e.own, \
     e.winner_pid, e.pending_op, e.members, \
     COALESCE((SELECT MIN(n.created_ms) FROM node n WHERE n.eid = e.eid AND n.role IN (0, 1)), 0), \
     (SELECT n.hash FROM node n WHERE n.pid = e.winner_pid AND n.cver = e.cver \
      AND n.hash_kind = 'sha256')";

fn entry_from_row(r: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        eid: r.get(0)?,
        parent: r.get(1)?,
        name: r.get(2)?,
        is_dir: r.get::<_, i64>(3)? == KIND_DIR,
        size: r.get::<_, i64>(4)? as u64,
        mtime_ns: i128::from(r.get::<_, i64>(5)?),
        cver: r.get(6)?,
        own: r.get::<_, i64>(7)? != 0,
        winner_pid: r.get(8)?,
        pending_op: r.get(9)?,
        members: r.get::<_, i64>(10)? as u32,
        created_ms: r.get(11)?,
        sha256: r.get(12)?,
    })
}

fn node_from_row(r: &Row<'_>) -> rusqlite::Result<RNode> {
    let hash_kind: Option<String> = r.get(10)?;
    let hash: Option<String> = r.get(11)?;
    Ok(RNode {
        pid: r.get(0)?,
        parent: r.get(1)?,
        name_raw: r.get(2)?,
        is_dir: r.get::<_, i64>(3)? == KIND_DIR,
        size: r.get::<_, i64>(4)? as u64,
        base_mtime_ms: r.get(5)?,
        created_ms: r.get(6)?,
        version: r.get(7)?,
        cver: r.get(8)?,
        pin: r.get(9)?,
        hash: hash_kind.as_deref().and_then(HashKind::parse).zip(hash),
        trashed: false,
    })
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// Log a read failure and answer "nothing" (reads have no error channel).
fn soft<T>(r: rusqlite::Result<T>, what: &str) -> Option<T> {
    r.map_err(|e| tracing::warn!("index {what}: {e}")).ok()
}

/// The archive directories ([`crate::cache::ZipDirCache`]): `dir` holds `len` bytes
/// stored as `codec` says (0: as they are, 1: deflate), `last_access` their LRU
/// stamp. It replaces the `zipdir` table of older versions, which the published
/// 0.8.0-beta.2 reads as the file's last bytes: compressed bytes never go there.
/// Its rows are moved here by the index upkeep ([`crate::upkeep`]).
const ARCHIVE_DIR_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS archive_dir(pid TEXT NOT NULL, cver TEXT NOT NULL, eocd_off INTEGER NOT NULL,
  codec INTEGER NOT NULL, len INTEGER NOT NULL, dir BLOB NOT NULL,
  last_access INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(pid, cver));
";

/// Whether the database holds a table named `name`.
pub(crate) fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
        .exists([name])
}

/// A test's injected "no space" in the index: called with `"store folders"` (before
/// the store's folders are made), `"index open"` (before the file is opened),
/// `"index schema"` (the schema change at open) and `"clear pending"`; `true` fails
/// it for lack of room.
#[derive(Clone)]
pub struct IndexFault(pub std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>);

impl std::fmt::Debug for IndexFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IndexFault")
    }
}

impl Index {
    /// Open (or create) the index at `path`, in WAL mode.
    pub fn open(path: &Path) -> rusqlite::Result<Index> {
        Self::open_with(path, None)
    }

    /// [`Index::open`] with a test's injected fault for its schema change.
    pub fn open_with(path: &Path, fault: Option<&IndexFault>) -> rusqlite::Result<Index> {
        if fault.is_some_and(|f| (f.0)("index open")) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                Some("database or disk is full (injected)".into()),
            ));
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_size_limit", crate::cache::JOURNAL_LIMIT)?;
        conn.execute_batch(SCHEMA)?;
        // The archive directories' table, on an index from before it.
        if !has_table(&conn, "archive_dir")? {
            if fault.is_some_and(|f| (f.0)("index schema")) {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                    Some("database or disk is full (injected)".into()),
                ));
            }
            conn.execute_batch(ARCHIVE_DIR_SCHEMA)?;
        }
        // Its eviction order, also when an open stopped between the two.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS archive_dir_lru ON archive_dir(last_access)",
        )?;
        let idx = Index {
            conn,
            generation: Cell::new(0),
            granularity_ns: Cell::new(DEFAULT_GRANULARITY_NS),
            full_sync: Cell::new(false),
            fresh: RefCell::new(HashSet::new()),
            path_ids: Cell::new(false),
            fault: fault.cloned(),
        };
        if let Some(g) = idx.meta_get("generation").and_then(|v| v.parse().ok()) {
            idx.generation.set(g);
        }
        if let Some(g) = idx
            .meta_get("mtime_granularity_ns")
            .and_then(|v| v.parse().ok())
        {
            idx.granularity_ns.set(g);
        }
        if idx.meta_get("fold_rule").as_deref() != Some(FOLD_RULE) {
            idx.savepoint(|c| {
                let rows: Vec<(i64, String, String)> = c
                    .prepare("SELECT eid, name, fold FROM entry WHERE parent_eid IS NOT NULL")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                for (eid, name, stored) in rows {
                    let now = fold(&name);
                    if now != stored {
                        c.execute(
                            "UPDATE entry SET fold = ?1 WHERE eid = ?2",
                            params![now, eid],
                        )?;
                    }
                }
                c.execute(
                    "INSERT INTO meta(k, v) VALUES('fold_rule', ?1) \
                     ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                    [FOLD_RULE],
                )?;
                Ok(())
            })?;
        }
        if idx.meta_get("name_rule").as_deref() != Some(NAME_RULE) {
            idx.savepoint(|c| {
                for (k, v) in [("full_sync_pending", "1"), ("name_rule", NAME_RULE)] {
                    c.execute(
                        "INSERT INTO meta(k, v) VALUES(?1, ?2) \
                         ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                        [k, v],
                    )?;
                }
                Ok(())
            })?;
        }
        if idx.meta_get("winner_rule").as_deref() != Some(WINNER_RULE) {
            // The index is disposable: re-derive every shared entry under the rules
            // in force, once.
            idx.savepoint(|c| {
                let eids: Vec<i64> = c
                    .prepare(
                        "SELECT eid FROM node WHERE eid IS NOT NULL GROUP BY eid HAVING COUNT(*) > 1",
                    )?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for eid in eids {
                    idx.recompute(c, eid)?;
                }
                c.execute(
                    "INSERT INTO meta(k, v) VALUES('winner_rule', ?1) \
                     ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                    [WINNER_RULE],
                )?;
                Ok(())
            })?;
        }
        Ok(idx)
    }

    /// Start the transaction that [`upsert`](Self::upsert), [`remove`](Self::remove)
    /// and [`sweep_older_than`](Self::sweep_older_than) run in. Other writes made
    /// while it is open ([`meta_set`](Self::meta_set), the cursor) join it.
    ///
    /// IMMEDIATE: the store's other connections to this file (the API log, the
    /// read caches) write between this one's statements, and a transaction that
    /// read first could not then take the write lock (SQLITE_BUSY at once, without
    /// the busy timeout).
    pub fn begin(&self) -> rusqlite::Result<Transaction<'_>> {
        Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
    }

    /// The current full-sync generation (`node.seen_gen` of everything seen in it).
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Start a new generation (a full sync): returns it.
    pub fn bump_generation(&self) -> rusqlite::Result<u64> {
        let g = self.generation.get() + 1;
        self.meta_set("generation", &g.to_string())?;
        self.generation.set(g);
        self.full_sync.set(true);
        self.fresh.borrow_mut().clear();
        Ok(g)
    }

    pub fn meta_get(&self, k: &str) -> Option<String> {
        soft(
            self.conn
                .query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0))
                .optional(),
            "meta_get",
        )
        .flatten()
    }

    pub fn meta_set(&self, k: &str, v: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO meta(k, v) VALUES(?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![k, v],
        )?;
        Ok(())
    }

    /// The merged root's member pids, canonical first (top-level, then oldest, then
    /// smallest pid; the first is the target for new top-level folders and control
    /// files).
    pub fn roots(&self) -> Vec<Pid> {
        self.pid_list("roots_json")
    }

    /// Root candidates found inside another root.
    pub fn nested_roots(&self) -> Vec<Pid> {
        self.pid_list("nested_roots_json")
    }

    fn pid_list(&self, key: &str) -> Vec<Pid> {
        self.meta_get(key)
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    fn set_pid_list(&self, c: &Connection, key: &str, pids: &[Pid]) -> rusqlite::Result<()> {
        let v = serde_json::to_string(pids).expect("a string list serialises");
        c.execute(
            "INSERT INTO meta(k, v) VALUES(?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![key, v],
        )?;
        Ok(())
    }

    /// Make `roots` (every folder `locate_roots` found, canonical first) the merged
    /// root (D5): the first is the winner; a candidate inside another root, or already
    /// in the tree, is a `nested-root` instead. Former roots not listed are dropped
    /// with their subtrees.
    pub fn set_roots(&self, roots: &[RNode]) -> rusqlite::Result<Vec<IndexChange>> {
        self.savepoint(|c| {
            let mut out = Vec::new();
            // The order is the backend's canonical one (`sort_roots_canonical`).
            let mut seen = HashSet::new();
            let mut cands: Vec<&RNode> = roots.iter().filter(|r| seen.insert(&r.pid)).collect();
            // A candidate whose name could not be a path segment is no root at all.
            cands.retain(|r| is_safe_segment(&nfc(&r.name_raw)));
            let pids: HashSet<&str> = cands.iter().map(|r| r.pid.as_str()).collect();
            let mut keep = Vec::new();
            let mut nested = self.nested_roots();
            for r in cands {
                let in_cand = r.parent.as_deref().is_some_and(|p| pids.contains(p));
                let in_tree = self.parent_eid_of(c, r.parent.as_deref())?.is_some();
                let indexed = self
                    .node_row(c, &r.pid)?
                    .and_then(|n| n.eid)
                    .is_some_and(|e| e != ROOT_EID);
                if in_cand || in_tree || indexed {
                    if !nested.contains(&r.pid) {
                        nested.push(r.pid.clone());
                    }
                } else {
                    keep.push(r);
                }
            }
            let keep_pids: Vec<Pid> = keep.iter().map(|r| r.pid.clone()).collect();
            for old in self.roots() {
                if !keep_pids.contains(&old) {
                    self.detach(c, &old, &mut out)?;
                    c.execute("DELETE FROM node WHERE pid = ?1", [&old])?;
                }
            }
            let generation = self.generation.get();
            for r in &keep {
                self.write_node(c, r, generation)?;
                c.execute(
                    "UPDATE node SET eid = ?1 WHERE pid = ?2",
                    params![ROOT_EID, r.pid],
                )?;
            }
            // The root winner is ranked by this list.
            self.set_pid_list(c, "roots_json", &keep_pids)?;
            self.recompute(c, ROOT_EID)?;
            for r in &keep {
                self.place_children(c, &r.pid, &mut out)?;
            }
            self.set_pid_list(c, "nested_roots_json", &nested)?;
            Ok(out)
        })
    }

    /// Ingest one node as seen in generation `generation`. A trashed node is removed.
    pub fn upsert(
        &self,
        tx: &Transaction<'_>,
        n: &RNode,
        generation: u64,
        granularity_ns: i64,
    ) -> rusqlite::Result<Vec<IndexChange>> {
        self.set_granularity(tx, granularity_ns)?;
        if n.trashed {
            return self.remove(tx, &n.pid);
        }
        let c: &Connection = tx;
        let mut out = Vec::new();
        let Some(old) = self.node_row(c, &n.pid)? else {
            self.write_node(c, n, generation)?;
            self.place(c, &n.pid, &mut out)?;
            return Ok(out);
        };
        match old.eid {
            None => {
                self.write_node(c, n, generation)?;
                self.place(c, &n.pid, &mut out)?;
            }
            Some(ROOT_EID) => {
                if self.parent_eid_of(c, n.parent.as_deref())?.is_some() {
                    // A root that turns out to be inside the tree.
                    self.demote_root(c, &n.pid, &mut out)?;
                    self.write_node(c, n, generation)?;
                    self.place(c, &n.pid, &mut out)?;
                } else {
                    self.write_node(c, n, generation)?;
                    self.recompute(c, ROOT_EID)?;
                }
            }
            Some(eid) => {
                let same_place = old.is_dir == n.is_dir
                    && nfc(&old.name_raw) == nfc(&n.name_raw)
                    && (old.parent_pid == n.parent || {
                        // Moved between members of one merged folder (a duplicate
                        // merge): its path does not change.
                        let np = self.parent_eid_of(c, n.parent.as_deref())?;
                        np.is_some() && np == self.entry_parent(c, eid)?
                    });
                if same_place {
                    let before = self.snap(c, eid)?;
                    self.write_node(c, n, generation)?;
                    let after = self.recompute(c, eid)?;
                    self.report(c, eid, before, after, &mut out)?;
                } else {
                    self.relocate(c, n, eid, generation, &mut out)?;
                }
            }
        }
        Ok(out)
    }

    /// Whether the provider's ids are paths ([`BackendCaps::path_ids`]), which says what
    /// becomes of the nodes below a removed one ([`remove`](Self::remove)).
    ///
    /// [`BackendCaps::path_ids`]: crate::backend::BackendCaps::path_ids
    pub fn set_path_ids(&self, on: bool) {
        self.path_ids.set(on);
    }

    /// Forget a node (gone from the provider). Its children stay known but unplaced
    /// until it comes back (an untrash) or a sweep drops them. Not where ids are paths:
    /// a folder that comes to have this id is another one, and the feed names what is in
    /// it, so everything below goes too. The root's children stay in any case: a full
    /// listing follows its removal.
    pub fn remove(&self, tx: &Transaction<'_>, pid: &str) -> rusqlite::Result<Vec<IndexChange>> {
        let c: &Connection = tx;
        let mut out = Vec::new();
        let Some(row) = self.node_row(c, pid)? else {
            return Ok(out);
        };
        if row.eid.is_some() {
            self.detach(c, pid, &mut out)?;
        }
        c.execute("DELETE FROM node WHERE pid = ?1", [pid])?;
        if self.path_ids.get() && row.eid != Some(ROOT_EID) {
            self.forget_below(tx, pid)?;
        }
        if row.eid == Some(ROOT_EID) {
            let roots: Vec<Pid> = self.roots().into_iter().filter(|p| p != pid).collect();
            self.set_pid_list(c, "roots_json", &roots)?;
            self.recompute(c, ROOT_EID)?;
        }
        let nested = self.nested_roots();
        if nested.iter().any(|p| p == pid) {
            let nested: Vec<Pid> = nested.into_iter().filter(|p| p != pid).collect();
            self.set_pid_list(c, "nested_roots_json", &nested)?;
        }
        Ok(out)
    }

    /// Path-id providers: forget the unplaced nodes below the path `pid`, where nothing of
    /// an earlier folder is any more.
    pub fn forget_below(&self, tx: &Transaction<'_>, pid: &str) -> rusqlite::Result<()> {
        // Every id that begins with `<pid>/`: `0` is the character after `/`.
        tx.prepare_cached(
            "DELETE FROM node WHERE pid >= ?1 || '/' AND pid < ?1 || '0' AND eid IS NULL",
        )?
        .execute([pid])?;
        Ok(())
    }

    /// End of a full sync: remove every node not seen since `generation`, except the
    /// roots and those `keep` answers true for (ledger-newer, pending ops).
    pub fn sweep_older_than(
        &self,
        tx: &Transaction<'_>,
        generation: u64,
        keep: &dyn Fn(&str) -> bool,
    ) -> rusqlite::Result<Vec<IndexChange>> {
        let c: &Connection = tx;
        let stale: Vec<String> = {
            let mut st = c.prepare(
                "SELECT pid FROM node WHERE seen_gen < ?1 AND (eid IS NULL OR eid != ?2) ORDER BY pid",
            )?;
            st.query_map(params![generation as i64, ROOT_EID], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut out = Vec::new();
        for pid in stale.iter().filter(|p| !keep(p)) {
            out.extend(self.remove(tx, pid)?);
        }
        self.full_sync.set(false);
        self.fresh.borrow_mut().clear();
        Ok(out)
    }

    /// The entry at `rel`, matching each segment byte-exactly.
    pub fn lookup(&self, rel: &RelPath) -> Option<Entry> {
        let mut eid = ROOT_EID;
        for seg in &rel.0 {
            // RelPath constructors refuse unsafe segments; stay strict regardless.
            if !is_safe_segment(seg) {
                return None;
            }
            eid = soft(
                self.conn
                    .prepare_cached("SELECT eid FROM entry WHERE parent_eid = ?1 AND name = ?2")
                    .and_then(|mut s| s.query_row(params![eid, seg], |r| r.get(0)).optional()),
                "lookup",
            )??;
        }
        self.entry(eid)
    }

    /// One entry by id.
    pub fn entry(&self, eid: i64) -> Option<Entry> {
        let sql = format!("SELECT {ENTRY_COLS} FROM entry e WHERE e.eid = ?1");
        soft(
            self.conn.query_row(&sql, [eid], entry_from_row).optional(),
            "entry",
        )
        .flatten()
    }

    /// The entries directly under `eid`, by name.
    pub fn children(&self, eid: i64) -> Vec<Entry> {
        let sql =
            format!("SELECT {ENTRY_COLS} FROM entry e WHERE e.parent_eid = ?1 ORDER BY e.name");
        self.entries(&sql, params![eid], "children")
    }

    /// The case variants under `parent_eid` whose fold is `fold`, oldest created
    /// first (then smallest winner pid): the first is the case winner (§5.9).
    pub fn variants(&self, parent_eid: i64, fold: &str) -> Vec<Entry> {
        let sql =
            format!("SELECT {ENTRY_COLS} FROM entry e WHERE e.parent_eid = ?1 AND e.fold = ?2");
        let mut v = self.entries(&sql, params![parent_eid, fold], "variants");
        v.sort_by(|a, b| (a.created_ms, &a.winner_pid).cmp(&(b.created_ms, &b.winner_pid)));
        v
    }

    /// The `eid` of the directory at `rel`, or `None` when missing, not a directory, or
    /// on a query error. Avoids `ENTRY_COLS` subqueries when only the folder id is needed.
    pub fn dir_eid(&self, rel: &RelPath) -> Option<i64> {
        let mut eid = ROOT_EID;
        let mut kind = KIND_DIR;
        for seg in &rel.0 {
            if !is_safe_segment(seg) {
                return None;
            }
            let row: (i64, i64) = self
                .conn
                .prepare_cached("SELECT eid, kind FROM entry WHERE parent_eid = ?1 AND name = ?2")
                .ok()?
                .query_row(params![eid, seg], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
                .ok()??;
            eid = row.0;
            kind = row.1;
        }
        (kind == KIND_DIR).then_some(eid)
    }

    /// Up to `limit` direct children of `parent_eid` whose stored `fold` equals `fold`,
    /// returned as `(name, is_dir, has_pending)` using the `entry_fold` index. `None` on
    /// SQLite error. Rows with `pending_op IS NOT NULL` are included (never filtered out in
    /// SQL) so callers cannot mistake a pending entry for absent or non-colliding.
    pub fn folded_children_limited(
        &self,
        parent_eid: i64,
        fold: &str,
        limit: usize,
    ) -> Option<Vec<(String, bool, bool)>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT name, kind, pending_op IS NOT NULL FROM entry WHERE parent_eid = ?1 AND fold = ?2 LIMIT ?3",
            )
            .ok()?;
        let rows = stmt
            .query_map(params![parent_eid, fold, limit as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? == KIND_DIR,
                    r.get::<_, bool>(2)?,
                ))
            })
            .ok()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().ok()
    }

    /// Every file one folder below the root whose name folds to `fold` (every spelling),
    /// with its path: the series' queue files (queue file v2), by path.
    pub fn series_level_files(&self, fold: &str) -> Vec<(RelPath, Entry)> {
        let sql = format!(
            "SELECT {ENTRY_COLS}, p.name FROM entry e JOIN entry p ON e.parent_eid = p.eid \
             WHERE p.parent_eid = ?1 AND p.kind = ?2 AND e.fold = ?3 AND e.kind = ?4 \
             ORDER BY p.name, e.name"
        );
        soft(
            self.conn.prepare_cached(&sql).and_then(|mut s| {
                s.query_map(params![ROOT_EID, KIND_DIR, fold, KIND_FILE], |r| {
                    let e = entry_from_row(r)?;
                    let folder: String = r.get(13)?;
                    Ok((folder, e))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            }),
            "series_level_files",
        )
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(folder, e)| {
            let rel = RelPath::from_segments([folder, e.name.clone()])?;
            Some((rel, e))
        })
        .collect()
    }

    /// Does a folder one below the root, in any spelling folding to `fold`, hold a
    /// volume archive (a file named `*.cbz` in any case, a pending create included)?
    /// A series folder without one has no volume left (queue file v2: its series file
    /// goes, as its `series.json` does).
    pub fn folder_holds_archive(&self, fold: &str) -> bool {
        let sql = "SELECT 1 FROM entry e JOIN entry p ON e.parent_eid = p.eid \
                   WHERE p.parent_eid = ?1 AND p.kind = ?2 AND p.fold = ?3 \
                   AND e.kind = ?4 AND e.fold LIKE '%.cbz' LIMIT 1";
        soft(
            self.conn
                .prepare_cached(sql)
                .and_then(|mut s| s.exists(params![ROOT_EID, KIND_DIR, fold, KIND_FILE])),
            "folder_holds_archive",
        )
        // An index that cannot answer is not an empty folder.
        .unwrap_or(true)
    }

    /// Every `(parent_eid, fold)` that more than one entry shares: the case-variant
    /// sets a case merge looks at (§5.9), by parent then fold.
    pub fn fold_collisions(&self) -> Vec<(i64, String)> {
        soft(
            self.conn
                .prepare_cached(
                    "SELECT parent_eid, fold FROM entry WHERE parent_eid IS NOT NULL \
                     GROUP BY parent_eid, fold HAVING COUNT(*) > 1 ORDER BY parent_eid, fold",
                )
                .and_then(|mut s| {
                    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "fold_collisions",
        )
        .unwrap_or_default()
    }

    /// The provider nodes an entry is (its winner and the members of a merged
    /// folder; shadowed duplicates are left out), oldest created first. The merged
    /// root's are its roots, in [`Index::roots`] order.
    pub fn members(&self, eid: i64) -> Vec<RNode> {
        let mut v = soft(
            self.conn
                .prepare_cached(
                    "SELECT pid, parent_pid, name_raw, kind, size, base_mtime_ms, created_ms, version, \
                     cver, pin, hash_kind, hash FROM node WHERE eid = ?1 AND role IN (0, 1) \
                     ORDER BY created_ms, pid",
                )
                .and_then(|mut s| {
                    s.query_map([eid], node_from_row)?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "members",
        )
        .unwrap_or_default();
        if eid == ROOT_EID {
            let roots = self.roots();
            v.sort_by_key(|n| roots.iter().position(|r| *r == n.pid).unwrap_or(usize::MAX));
        }
        v
    }

    /// Same-named folders that share a parent node, shallowest first: the groups a
    /// duplicate merge folds, level by level. Roots with different parents never
    /// form a group (a `Backup/mokuro-reader` stays where it is). Same-named is the
    /// exact spelling, as the reader groups them: NFC-equal spellings stay one entry
    /// (the union) but split into one group each, and a lone spelling is no group.
    pub fn dup_member_groups(&self) -> Vec<DupGroup> {
        let keys: Vec<(i64, Option<Pid>)> = soft(
            self.conn
                .prepare_cached(
                    "SELECT n.eid, n.parent_pid FROM node n JOIN entry e ON e.eid = n.eid \
                     WHERE e.kind = 1 AND n.role IN (0, 1) GROUP BY n.eid, n.parent_pid \
                     HAVING COUNT(*) > 1",
                )
                .and_then(|mut s| {
                    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "dup_member_groups",
        )
        .unwrap_or_default();
        let mut out: Vec<DupGroup> = Vec::new();
        for (eid, parent_pid) in keys {
            let depth = self.path_of(eid).map_or(0, |p| p.segments().len());
            // By spelling, in the order each first appears (canonical first).
            let mut by_name: Vec<(Vec<u8>, Vec<RNode>)> = Vec::new();
            for n in self.members(eid) {
                if n.parent != parent_pid {
                    continue;
                }
                match by_name.iter_mut().find(|(k, _)| *k == n.name_raw) {
                    Some((_, v)) => v.push(n),
                    None => by_name.push((n.name_raw.clone(), vec![n])),
                }
            }
            out.extend(
                by_name
                    .into_iter()
                    .filter(|(_, v)| v.len() > 1)
                    .map(|(_, members)| DupGroup {
                        eid,
                        parent_pid: parent_pid.clone(),
                        depth,
                        members,
                    }),
            );
        }
        out.sort_by(|a, b| (a.depth, a.eid, &a.parent_pid).cmp(&(b.depth, b.eid, &b.parent_pid)));
        out
    }

    /// What removing `pid` (with everything in `removing`) would take out of sight:
    /// the nodes of its subtree whose entry keeps no node outside `removing` and the
    /// subtree. A shadowed copy or an emptied duplicate folder counts 0.
    pub fn subtree_loss(&self, pid: &str, removing: &HashSet<Pid>) -> u64 {
        let rows: Vec<(Pid, i64)> = soft(
            self.conn
                .prepare_cached(
                    "WITH RECURSIVE t(pid) AS (SELECT pid FROM node WHERE pid = ?1 \
                     UNION SELECT n.pid FROM node n JOIN t ON n.parent_pid = t.pid LIMIT ?2) \
                     SELECT n.pid, n.eid FROM node n JOIN t ON t.pid = n.pid WHERE n.eid IS NOT NULL",
                )
                .and_then(|mut s| {
                    s.query_map(params![pid, LOSS_CAP], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "subtree_loss",
        )
        .unwrap_or_default();
        let gone: HashSet<&str> = removing
            .iter()
            .map(String::as_str)
            .chain(rows.iter().map(|(p, _)| p.as_str()))
            .collect();
        let mut kept: std::collections::HashMap<i64, bool> = std::collections::HashMap::new();
        rows.iter()
            .filter(|(_, eid)| {
                !*kept.entry(*eid).or_insert_with(|| {
                    self.entry_pids(*eid)
                        .iter()
                        .any(|p| !gone.contains(p.as_str()))
                })
            })
            .count() as u64
    }

    /// Root member `pid` holds nothing of its own once `removing` goes: at least one
    /// other root stays, and every node still parented there is being removed with
    /// nothing lost (an emptied duplicate, a copy another node supersedes). Bunko's
    /// own status files do not count: it rewrites them into `roots()[0]`.
    pub fn root_vacated(&self, pid: &str, removing: &HashSet<Pid>) -> bool {
        let roots = self.roots();
        if !roots.iter().any(|r| r == pid)
            || !roots.iter().any(|r| r != pid && !removing.contains(r))
        {
            return false;
        }
        let kids: Vec<(Pid, Vec<u8>, i64)> = soft(
            self.conn
                .prepare_cached("SELECT pid, name_raw, kind FROM node WHERE parent_pid = ?1")
                .and_then(|mut s| {
                    s.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "root_vacated",
        )
        .unwrap_or_default();
        kids.iter().all(|(kid, name, kind)| {
            (*kind == KIND_FILE && CONTROL_FILES.contains(&nfc(name).as_str()))
                || (removing.contains(kid)
                    && self
                        .node_row(&self.conn, kid)
                        .ok()
                        .flatten()
                        .is_some_and(|n| n.eid.is_some())
                    && self.subtree_loss(kid, removing) == 0)
        })
    }

    /// How many of `removing` are placed nodes whose entry keeps no node outside
    /// `removing`: the library paths that removal would make disappear.
    pub fn visible_loss(&self, removing: &HashSet<Pid>) -> u64 {
        let mut kept: std::collections::HashMap<i64, bool> = std::collections::HashMap::new();
        removing
            .iter()
            .filter_map(|p| self.node_row(&self.conn, p).ok().flatten()?.eid)
            .filter(|eid| {
                !*kept
                    .entry(*eid)
                    .or_insert_with(|| self.entry_pids(*eid).iter().any(|p| !removing.contains(p)))
            })
            .count() as u64
    }

    /// For a path-id provider (a pid is the node's path): the top of each subtree that
    /// would leave with `removing`, by pid, i.e. the nodes of `removing` whose provider
    /// parent is not one of them. A node whose path another node outside `removing`
    /// has in another spelling ([`fold_path_pid`]; the old pid of a case-only rename,
    /// which a server that folds case still answers for) is neither a top nor a
    /// parent here, so what was really lost below a renamed folder is a top of its
    /// own.
    pub fn removal_tops(&self, removing: &HashSet<Pid>) -> Vec<Pid> {
        if removing.is_empty() {
            return Vec::new();
        }
        let kept: HashSet<String> = soft(
            self.conn
                .prepare_cached("SELECT pid FROM node")
                .and_then(|mut s| {
                    s.query_map([], |r| r.get::<_, Pid>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "removal_tops",
        )
        .unwrap_or_default()
        .iter()
        .filter(|p| !removing.contains(*p))
        .map(|p| fold_path_pid(p))
        .collect();
        let lost: std::collections::HashMap<&str, Option<Pid>> = removing
            .iter()
            .filter(|p| !kept.contains(&fold_path_pid(p)))
            .filter_map(|p| {
                let row = self.node_row(&self.conn, p).ok().flatten()?;
                Some((p.as_str(), row.parent_pid))
            })
            .collect();
        let mut tops: Vec<Pid> = lost
            .iter()
            .filter(|(_, parent)| parent.as_deref().is_none_or(|q| !lost.contains_key(q)))
            .map(|(p, _)| p.to_string())
            .collect();
        tops.sort();
        tops
    }

    /// The nodes whose provider parent is `pid`, placed or not.
    pub fn nodes_under(&self, pid: &str) -> Vec<RNode> {
        soft(
            self.conn
                .prepare_cached(
                    "SELECT pid, parent_pid, name_raw, kind, size, base_mtime_ms, created_ms, version, \
                     cver, pin, hash_kind, hash FROM node WHERE parent_pid = ?1 ORDER BY pid",
                )
                .and_then(|mut s| {
                    s.query_map([pid], node_from_row)?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "nodes_under",
        )
        .unwrap_or_default()
    }

    fn entry_pids(&self, eid: i64) -> Vec<Pid> {
        soft(
            self.conn
                .prepare_cached("SELECT pid FROM node WHERE eid = ?1")
                .and_then(|mut s| {
                    s.query_map([eid], |r| r.get(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                }),
            "entry_pids",
        )
        .unwrap_or_default()
    }

    fn entries(&self, sql: &str, p: impl rusqlite::Params, what: &str) -> Vec<Entry> {
        soft(
            self.conn.prepare_cached(sql).and_then(|mut s| {
                s.query_map(p, entry_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()
            }),
            what,
        )
        .unwrap_or_default()
    }

    /// The entry a node is part of (as winner, member or shadowed duplicate).
    pub fn entry_by_pid(&self, pid: &str) -> Option<Entry> {
        let eid: i64 = soft(
            self.conn
                .query_row("SELECT eid FROM node WHERE pid = ?1", [pid], |r| {
                    r.get::<_, Option<i64>>(0)
                })
                .optional(),
            "entry_by_pid",
        )???;
        self.entry(eid)
    }

    /// The path of an entry.
    pub fn path_of(&self, eid: i64) -> Option<RelPath> {
        soft(self.path_c(&self.conn, eid), "path_of").flatten()
    }

    /// The node an entry shows (the merged root: the oldest root).
    pub fn winner_node(&self, eid: i64) -> Option<RNode> {
        soft(
            self.conn
                .query_row(
                    "SELECT pid, parent_pid, name_raw, kind, size, base_mtime_ms, created_ms, version, \
                     cver, pin, hash_kind, hash FROM node WHERE eid = ?1 AND role = 0 \
                     ORDER BY created_ms, pid LIMIT 1",
                    [eid],
                    node_from_row,
                )
                .optional(),
            "winner_node",
        )
        .flatten()
    }

    /// One node by pid, whatever its role or placement.
    pub fn node(&self, pid: &str) -> Option<RNode> {
        soft(
            self.conn
                .query_row(
                    "SELECT pid, parent_pid, name_raw, kind, size, base_mtime_ms, created_ms, version, \
                     cver, pin, hash_kind, hash FROM node WHERE pid = ?1",
                    [pid],
                    node_from_row,
                )
                .optional(),
            "node",
        )
        .flatten()
    }

    /// How many provider nodes are placed in the library, roots excluded (the
    /// unplaced children of a removed folder, kept for an untrash, do not count).
    pub fn node_count(&self) -> u64 {
        soft(
            self.conn.query_row(
                "SELECT COUNT(*) FROM node WHERE eid IS NOT NULL AND eid != ?1",
                [ROOT_EID],
                |r| r.get::<_, i64>(0),
            ),
            "node_count",
        )
        .unwrap_or(0) as u64
    }

    /// Nodes not seen since `generation` (what a sweep would remove before its
    /// `keep` filter), roots excluded, by pid.
    pub fn stale_pids(&self, generation: u64) -> Vec<Pid> {
        soft(
            self.conn
                .prepare(
                    "SELECT pid FROM node WHERE seen_gen < ?1 AND (eid IS NULL OR eid != ?2) ORDER BY pid",
                )
                .and_then(|mut s| {
                    s.query_map(params![generation as i64, ROOT_EID], |r| r.get(0))?
                        .collect()
                }),
            "stale_pids",
        )
        .unwrap_or_default()
    }

    /// The node `pid` plus every known descendant (by provider parent), 0 when unknown.
    pub fn subtree_size(&self, pid: &str) -> u64 {
        soft(
            self.conn.query_row(
                "WITH RECURSIVE t(pid) AS (SELECT pid FROM node WHERE pid = ?1 \
                 UNION SELECT n.pid FROM node n JOIN t ON n.parent_pid = t.pid) \
                 SELECT COUNT(*) FROM t",
                [pid],
                |r| r.get::<_, i64>(0),
            ),
            "subtree_size",
        )
        .unwrap_or(0) as u64
    }

    /// The connection, for the feed's own tables (tombstones, its hook queue).
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    // ---- pending Deferred writes (§5.7 STAGED) ------------------------------------

    /// Show `rel` with the staged bytes of the Deferred op `op` (read-after-write):
    /// an existing file entry gets the marker; a missing one becomes a local-only
    /// entry (no node) and is reported `Added`. `Ok(None)` and nothing changes when
    /// the parent folder is not indexed or `rel` is a folder.
    pub fn set_pending(&self, rel: &RelPath, op: &str) -> rusqlite::Result<Option<IndexChange>> {
        let Some((name, parent)) = rel.0.split_last() else {
            return Ok(None);
        };
        let parent = RelPath(parent.to_vec());
        let Some(pe) = self.lookup(&parent).filter(|e| e.is_dir) else {
            return Ok(None);
        };
        self.savepoint(|c| {
            let existing: Option<(i64, i64)> = c
                .prepare_cached("SELECT eid, kind FROM entry WHERE parent_eid = ?1 AND name = ?2")?
                .query_row(params![pe.eid, name], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            match existing {
                Some((_, KIND_DIR)) => Ok(None),
                Some((eid, _)) => {
                    c.execute(
                        "UPDATE entry SET pending_op = ?1 WHERE eid = ?2",
                        params![op, eid],
                    )?;
                    Ok(Some(IndexChange::ContentChanged { rel: rel.clone() }))
                }
                None => {
                    c.execute(
                        "INSERT INTO entry(parent_eid, name, fold, kind, mtime_ns, members, pending_op) \
                         VALUES(?1, ?2, ?3, ?4, 0, 0, ?5)",
                        params![pe.eid, name, fold(name), KIND_FILE, op],
                    )?;
                    self.bump(c, pe.eid)?;
                    Ok(Some(IndexChange::Added {
                        rel: rel.clone(),
                        is_dir: false,
                    }))
                }
            }
        })
    }

    /// Drop the marker of op `op`; a local-only entry it held goes (`Removed`).
    pub fn clear_pending(&self, op: &str) -> rusqlite::Result<Vec<IndexChange>> {
        if self.fault.as_ref().is_some_and(|f| (f.0)("clear pending")) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                Some("database or disk is full (injected)".into()),
            ));
        }
        self.savepoint(|c| {
            let eids: Vec<i64> = c
                .prepare_cached("SELECT eid FROM entry WHERE pending_op = ?1")?
                .query_map([op], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut out = Vec::new();
            for eid in eids {
                let rel = self.path_c(c, eid)?;
                let parent = self.entry_parent(c, eid)?;
                c.execute("UPDATE entry SET pending_op = NULL WHERE eid = ?1", [eid])?;
                let members: i64 =
                    c.query_row("SELECT COUNT(*) FROM node WHERE eid = ?1", [eid], |r| {
                        r.get(0)
                    })?;
                if members == 0 && eid != ROOT_EID {
                    c.execute("DELETE FROM entry WHERE eid = ?1", [eid])?;
                    if let Some(rel) = rel {
                        out.push(IndexChange::Removed { rel, is_dir: false });
                    }
                    if let Some(p) = parent {
                        self.bump(c, p)?;
                    }
                }
            }
            Ok(out)
        })
    }

    /// Every op some entry is marked with.
    pub(crate) fn pending_ops(&self) -> Vec<String> {
        let ops = self
            .conn
            .prepare("SELECT DISTINCT pending_op FROM entry WHERE pending_op IS NOT NULL")
            .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect());
        soft(ops, "pending_ops").unwrap_or_default()
    }

    /// Where the entry marked with op `op` is now (it moves with its folder).
    pub fn pending_path(&self, op: &str) -> Option<RelPath> {
        let eid: i64 = soft(
            self.conn
                .query_row("SELECT eid FROM entry WHERE pending_op = ?1", [op], |r| {
                    r.get(0)
                })
                .optional(),
            "pending_path",
        )??;
        self.path_of(eid)
    }

    /// Path-id providers (WebDAV): a move of `old` to `new` renamed every pid in its
    /// subtree. Rewrite the subtree's pids so the entries (and pending markers under
    /// them) stay put; the moved node's own upsert then relocates it. Nodes still known
    /// below `new` are an earlier folder's: they go. Nothing is done when `new` is already
    /// indexed (the feed got there first).
    pub fn rebase_pids(&self, tx: &Transaction<'_>, old: &str, new: &str) -> rusqlite::Result<()> {
        let c: &Connection = tx;
        if old == new || self.node_row(c, new)?.is_some() {
            return Ok(());
        }
        self.forget_below(tx, new)?;
        let n = old.chars().count() as i64;
        let under = "(pid = ?1 OR substr(pid, 1, ?3 + 1) = ?1 || '/')";
        c.execute(
            &format!("UPDATE node SET pid = ?2 || substr(pid, ?3 + 1) WHERE {under}"),
            params![old, new, n],
        )?;
        c.execute(
            &format!(
                "UPDATE node SET parent_pid = ?2 || substr(parent_pid, ?3 + 1) WHERE {}",
                under.replace("pid", "parent_pid")
            ),
            params![old, new, n],
        )?;
        c.execute(
            &format!(
                "UPDATE entry SET winner_pid = ?2 || substr(winner_pid, ?3 + 1) WHERE {}",
                under.replace("pid", "winner_pid")
            ),
            params![old, new, n],
        )?;
        Ok(())
    }

    /// Shadowed duplicates, files hidden by a folder, and nested roots.
    pub fn conflicts(&self) -> Vec<IndexConflict> {
        let rows: Vec<(String, i64, i64, i64)> = soft(
            self.conn
                .prepare(
                    "SELECT n.pid, n.eid, n.kind, e.kind FROM node n JOIN entry e ON e.eid = n.eid \
                     WHERE n.role = ?1 ORDER BY n.pid",
                )
                .and_then(|mut s| {
                    s.query_map([ROLE_SHADOWED], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?
                    .collect()
                }),
            "conflicts",
        )
        .unwrap_or_default();
        let mut out: Vec<IndexConflict> = rows
            .into_iter()
            .map(|(pid, eid, node_kind, entry_kind)| IndexConflict {
                kind: if node_kind == KIND_FILE && entry_kind == KIND_DIR {
                    ConflictKind::FileVsDir
                } else {
                    ConflictKind::DupFile
                },
                pid,
                rel: self.path_of(eid),
                detail: None,
            })
            .collect();
        for pid in self.nested_roots() {
            let rel = self.entry_by_pid(&pid).and_then(|e| self.path_of(e.eid));
            out.push(IndexConflict {
                kind: ConflictKind::NestedRoot,
                pid,
                rel,
                detail: None,
            });
        }
        out.extend(self.invalid_names());
        out
    }

    /// Nodes in a visible folder whose names cannot be a path segment (their
    /// subtrees are unreachable, so only the top of each is reported).
    fn invalid_names(&self) -> Vec<IndexConflict> {
        let rows: Vec<(String, Vec<u8>, i64)> = soft(
            self.conn
                .prepare(
                    "SELECT n.pid, n.name_raw, p.eid FROM node n JOIN node p ON p.pid = n.parent_pid \
                     WHERE n.eid IS NULL AND p.eid IS NOT NULL ORDER BY n.pid",
                )
                .and_then(|mut s| {
                    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect()
                }),
            "invalid_names",
        )
        .unwrap_or_default();
        rows.into_iter()
            .filter_map(|(pid, raw, parent_eid)| {
                let name = nfc(&raw);
                (!is_safe_segment(&name)).then(|| IndexConflict {
                    kind: ConflictKind::InvalidName,
                    pid,
                    rel: self.path_of(parent_eid),
                    detail: Some(format!("{name:?}")),
                })
            })
            .collect()
    }

    // ---- internals ----------------------------------------------------------------

    fn savepoint<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        // Outside a transaction, one of its own, IMMEDIATE (see `begin`).
        let (open, commit, rollback) = if self.conn.is_autocommit() {
            ("BEGIN IMMEDIATE", "COMMIT", "ROLLBACK")
        } else {
            (
                "SAVEPOINT bunko_index",
                "RELEASE bunko_index",
                "ROLLBACK TO bunko_index; RELEASE bunko_index",
            )
        };
        self.conn.execute_batch(open)?;
        match f(&self.conn) {
            Ok(v) => {
                if let Err(e) = self.conn.execute_batch(commit) {
                    let _ = self.conn.execute_batch(rollback);
                    return Err(e);
                }
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch(rollback);
                Err(e)
            }
        }
    }

    fn set_granularity(&self, c: &Connection, g: i64) -> rusqlite::Result<()> {
        if g > 0 && g != self.granularity_ns.get() {
            c.execute(
                "INSERT INTO meta(k, v) VALUES('mtime_granularity_ns', ?1) \
                 ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                [g.to_string()],
            )?;
            self.granularity_ns.set(g);
        }
        Ok(())
    }

    fn node_row(&self, c: &Connection, pid: &str) -> rusqlite::Result<Option<NodeRow>> {
        c.prepare_cached("SELECT parent_pid, eid, name_raw, kind FROM node WHERE pid = ?1")?
            .query_row([pid], |r| {
                Ok(NodeRow {
                    parent_pid: r.get(0)?,
                    eid: r.get(1)?,
                    name_raw: r.get(2)?,
                    is_dir: r.get::<_, i64>(3)? == KIND_DIR,
                })
            })
            .optional()
    }

    /// Insert or update a node's provider fields (its placement is left alone).
    fn write_node(&self, c: &Connection, n: &RNode, generation: u64) -> rusqlite::Result<()> {
        let (hash_kind, hash) = match &n.hash {
            Some((k, h)) => (Some(k.as_str()), Some(h.as_str())),
            None => (None, None),
        };
        c.prepare_cached(
            "INSERT INTO node(pid, parent_pid, eid, name_raw, kind, size, base_mtime_ms, created_ms, \
             version, cver, pin, hash_kind, hash, role, seen_gen) \
             VALUES(?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, ?13) \
             ON CONFLICT(pid) DO UPDATE SET parent_pid = excluded.parent_pid, name_raw = excluded.name_raw, \
             kind = excluded.kind, size = excluded.size, base_mtime_ms = excluded.base_mtime_ms, \
             created_ms = excluded.created_ms, version = excluded.version, cver = excluded.cver, \
             pin = excluded.pin, hash_kind = excluded.hash_kind, hash = excluded.hash, \
             seen_gen = excluded.seen_gen",
        )?
        .execute(params![
            n.pid,
            n.parent,
            n.name_raw,
            if n.is_dir { KIND_DIR } else { KIND_FILE },
            n.size as i64,
            n.base_mtime_ms,
            n.created_ms,
            n.version,
            n.cver,
            n.pin,
            hash_kind,
            hash,
            generation as i64,
        ])?;
        Ok(())
    }

    fn parent_eid_of(&self, c: &Connection, parent: Option<&str>) -> rusqlite::Result<Option<i64>> {
        let Some(p) = parent else { return Ok(None) };
        Ok(self.node_row(c, p)?.and_then(|n| n.eid))
    }

    fn entry_parent(&self, c: &Connection, eid: i64) -> rusqlite::Result<Option<i64>> {
        c.prepare_cached("SELECT parent_eid FROM entry WHERE eid = ?1")?
            .query_row([eid], |r| r.get(0))
            .optional()
            .map(Option::flatten)
    }

    fn path_c(&self, c: &Connection, mut eid: i64) -> rusqlite::Result<Option<RelPath>> {
        let mut segs = Vec::new();
        while eid != ROOT_EID {
            let row: Option<(Option<i64>, String)> = c
                .prepare_cached("SELECT parent_eid, name FROM entry WHERE eid = ?1")?
                .query_row([eid], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            match row {
                Some((Some(p), name)) => {
                    segs.push(name);
                    eid = p;
                }
                _ => return Ok(None),
            }
        }
        segs.reverse();
        // Entry names are checked at ingest; re-check so no row can yield an unsafe path.
        Ok(RelPath::from_segments(segs))
    }

    fn snap(&self, c: &Connection, eid: i64) -> rusqlite::Result<Option<Snap>> {
        c.prepare_cached("SELECT kind, winner_pid, cver FROM entry WHERE eid = ?1")?
            .query_row([eid], |r| {
                Ok(Snap {
                    is_dir: r.get::<_, i64>(0)? == KIND_DIR,
                    winner: r.get(1)?,
                    cver: r.get(2)?,
                })
            })
            .optional()
    }

    /// Re-derive an entry from its nodes (§5.9 winner rules); delete it when none
    /// are left. Returns what it now looks like.
    fn recompute(&self, c: &Connection, eid: i64) -> rusqlite::Result<Option<Snap>> {
        struct M {
            pid: String,
            parent: Option<String>,
            is_dir: bool,
            created: i64,
            size: i64,
            base: i64,
            cver: String,
        }
        let mut nodes: Vec<M> = c
            .prepare_cached(
                "SELECT pid, kind, created_ms, size, base_mtime_ms, cver, parent_pid FROM node WHERE eid = ?1",
            )?
            .query_map([eid], |r| {
                Ok(M {
                    pid: r.get(0)?,
                    parent: r.get(6)?,
                    is_dir: r.get::<_, i64>(1)? == KIND_DIR,
                    created: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    size: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    base: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    cver: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        if nodes.is_empty() {
            let pending: Option<Option<String>> = c
                .query_row("SELECT pending_op FROM entry WHERE eid = ?1", [eid], |r| {
                    r.get(0)
                })
                .optional()?;
            if eid == ROOT_EID || matches!(pending, Some(Some(_))) {
                c.execute("UPDATE entry SET members = 0 WHERE eid = ?1", [eid])?;
                return self.snap(c, eid);
            }
            // Node-less children are pending local writes (their nodes, if any, were
            // detached first): they go with the folder, and their ops find the parent
            // gone at PREFLIGHT (never recreating it).
            c.execute(
                "DELETE FROM entry WHERE parent_eid = ?1 \
                 AND NOT EXISTS (SELECT 1 FROM node n WHERE n.eid = entry.eid)",
                [eid],
            )?;
            c.execute("DELETE FROM entry WHERE eid = ?1", [eid])?;
            self.fresh.borrow_mut().remove(&eid);
            return Ok(None);
        }
        let has_dir = nodes.iter().any(|m| m.is_dir);
        let roots = self.roots();
        let root_rank = |pid: &str| roots.iter().position(|r| r == pid).unwrap_or(usize::MAX);
        if eid == ROOT_EID {
            // The canonical order `set_roots` stored: the first is the write root.
            nodes.sort_by(|a, b| {
                (root_rank(&a.pid), a.created, &a.pid).cmp(&(root_rank(&b.pid), b.created, &b.pid))
            });
        } else if has_dir {
            // Folders first, oldest (then smallest pid) first; files after.
            nodes.sort_by(|a, b| {
                (!a.is_dir, a.created, &a.pid).cmp(&(!b.is_dir, b.created, &b.pid))
            });
        } else {
            // The copy a duplicate merge keeps: it walks the parents canonical first
            // (the roots' order, else the oldest member), then the smallest pid, and
            // takes a copy only when its write is strictly newer and both times are
            // known. Not a sort key: an unknown time (0) ties with every other.
            let mut parent_rank: std::collections::HashMap<Option<String>, (usize, i64, String)> =
                std::collections::HashMap::new();
            for m in &nodes {
                if parent_rank.contains_key(&m.parent) {
                    continue;
                }
                let rank = match m.parent.as_deref() {
                    Some(p) if root_rank(p) != usize::MAX => {
                        (0, root_rank(p) as i64, String::new())
                    }
                    Some(p) => c
                        .prepare_cached("SELECT created_ms FROM node WHERE pid = ?1")?
                        .query_row([p], |r| r.get::<_, Option<i64>>(0))
                        .optional()?
                        .map_or((2, 0, p.to_string()), |cr| {
                            (1, cr.unwrap_or(0), p.to_string())
                        }),
                    None => (2, 0, String::new()),
                };
                parent_rank.insert(m.parent.clone(), rank);
            }
            nodes.sort_by(|a, b| {
                (&parent_rank[&a.parent], &a.pid).cmp(&(&parent_rank[&b.parent], &b.pid))
            });
            let mut keep = 0;
            for (i, m) in nodes.iter().enumerate().skip(1) {
                let k = &nodes[keep];
                if m.base > 0 && k.base > 0 && m.base > k.base {
                    keep = i;
                }
            }
            let w = nodes.remove(keep);
            nodes.insert(0, w);
        }
        for (i, m) in nodes.iter().enumerate() {
            let role = match (i, m.is_dir) {
                (0, _) => ROLE_WINNER,
                (_, true) => ROLE_MEMBER,
                (_, false) => ROLE_SHADOWED,
            };
            c.prepare_cached("UPDATE node SET role = ?1 WHERE pid = ?2")?
                .execute(params![role, m.pid])?;
        }
        let w = &nodes[0];
        let eff = effective_mtime_ns(w.base, self.granularity_ns.get(), &w.pid, &w.cver) as i64;
        let (prev_kind, prev_mtime): (i64, i64) = c.query_row(
            "SELECT kind, mtime_ns FROM entry WHERE eid = ?1",
            [eid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (kind, size, cver, mtime) = if has_dir {
            let mtime = if prev_kind == KIND_DIR {
                prev_mtime.max(eff)
            } else {
                eff
            };
            (KIND_DIR, 0, None, mtime)
        } else {
            (KIND_FILE, w.size, Some(w.cver.as_str()), eff)
        };
        c.prepare_cached(
            "UPDATE entry SET kind = ?1, size = ?2, mtime_ns = ?3, cver = ?4, winner_pid = ?5, members = ?6 \
             WHERE eid = ?7",
        )?
        .execute(params![kind, size, mtime, cver, w.pid, nodes.len() as i64, eid])?;
        Ok(Some(Snap {
            is_dir: has_dir,
            winner: Some(w.pid.clone()),
            cver: cver.map(str::to_string),
        }))
    }

    /// Report the visible difference of entry `eid` between `before` and `after`.
    fn report(
        &self,
        c: &Connection,
        eid: i64,
        before: Option<Snap>,
        after: Option<Snap>,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<()> {
        if eid == ROOT_EID || before == after {
            return Ok(());
        }
        debug_assert!(after.is_some(), "report() on a deleted entry");
        let Some(rel) = self.path_c(c, eid)? else {
            return Ok(());
        };
        let parent = self.entry_parent(c, eid)?;
        self.report_at(c, rel, parent, before, after, out)
    }

    fn report_at(
        &self,
        c: &Connection,
        rel: RelPath,
        parent: Option<i64>,
        before: Option<Snap>,
        after: Option<Snap>,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<()> {
        let structural = match (&before, &after) {
            (None, Some(a)) => {
                out.push(IndexChange::Added {
                    rel,
                    is_dir: a.is_dir,
                });
                true
            }
            (Some(b), None) => {
                out.push(IndexChange::Removed {
                    rel,
                    is_dir: b.is_dir,
                });
                true
            }
            (Some(b), Some(a)) if b.is_dir != a.is_dir => {
                out.push(IndexChange::Removed {
                    rel: rel.clone(),
                    is_dir: b.is_dir,
                });
                out.push(IndexChange::Added {
                    rel,
                    is_dir: a.is_dir,
                });
                true
            }
            (Some(b), Some(a)) => {
                if !a.is_dir && (b.cver != a.cver || b.winner != a.winner) {
                    out.push(IndexChange::ContentChanged { rel });
                }
                false
            }
            (None, None) => false,
        };
        if structural && let Some(p) = parent {
            self.bump(c, p)?;
        }
        Ok(())
    }

    /// A child of folder `eid` changed: move its mtime like a local directory's.
    fn bump(&self, c: &Connection, eid: i64) -> rusqlite::Result<()> {
        if self.fresh.borrow().contains(&eid) {
            return Ok(());
        }
        c.prepare_cached("UPDATE entry SET mtime_ns = MAX(mtime_ns + ?1, ?2) WHERE eid = ?3")?
            .execute(params![DIR_BUMP_NS, now_ns(), eid])?;
        Ok(())
    }

    /// Give an unplaced node its entry (creating it), then place its unplaced children.
    fn place(&self, c: &Connection, pid: &str, out: &mut Vec<IndexChange>) -> rusqlite::Result<()> {
        let Some(row) = self.node_row(c, pid)? else {
            return Ok(());
        };
        let Some(peid) = self.parent_eid_of(c, row.parent_pid.as_deref())? else {
            return Ok(()); // the parent is not known (yet)
        };
        let name = nfc(&row.name_raw);
        if !is_safe_segment(&name) {
            // Never a path segment: the node (and so its subtree) stays unplaced and
            // `conflicts()` reports it as `invalid-name`.
            tracing::warn!(pid, name = ?name, "cloud name cannot be a library path segment");
            return Ok(());
        }
        let existing: Option<i64> = c
            .prepare_cached("SELECT eid FROM entry WHERE parent_eid = ?1 AND name = ?2")?
            .query_row(params![peid, name], |r| r.get(0))
            .optional()?;
        let (eid, before) = match existing {
            Some(e) => (e, self.snap(c, e)?),
            None => {
                c.prepare_cached(
                    "INSERT INTO entry(parent_eid, name, fold, kind, mtime_ns) VALUES(?1, ?2, ?3, ?4, 0)",
                )?
                .execute(params![peid, name, fold(&name), if row.is_dir { KIND_DIR } else { KIND_FILE }])?;
                let e = c.last_insert_rowid();
                if self.full_sync.get() {
                    self.fresh.borrow_mut().insert(e);
                }
                (e, None)
            }
        };
        c.prepare_cached("UPDATE node SET eid = ?1 WHERE pid = ?2")?
            .execute(params![eid, pid])?;
        let after = self.recompute(c, eid)?;
        self.report(c, eid, before, after, out)?;
        if row.is_dir {
            self.place_children(c, pid, out)?;
        }
        Ok(())
    }

    fn place_children(
        &self,
        c: &Connection,
        pid: &str,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<()> {
        let kids: Vec<String> = c
            .prepare_cached("SELECT pid FROM node WHERE parent_pid = ?1 AND eid IS NULL ORDER BY created_ms, pid")?
            .query_map([pid], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for k in kids {
            self.place(c, &k, out)?;
        }
        Ok(())
    }

    /// Take a placed node (and, first, its placed descendants) out of its entry.
    fn detach(
        &self,
        c: &Connection,
        pid: &str,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<()> {
        let Some(eid) = self.node_row(c, pid)?.and_then(|r| r.eid) else {
            return Ok(());
        };
        let kids: Vec<String> = c
            .prepare_cached("SELECT pid FROM node WHERE parent_pid = ?1 AND eid IS NOT NULL ORDER BY created_ms, pid")?
            .query_map([pid], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for k in kids {
            self.detach(c, &k, out)?;
        }
        let rel = self.path_c(c, eid)?;
        let parent = self.entry_parent(c, eid)?;
        let before = self.snap(c, eid)?;
        c.prepare_cached("UPDATE node SET eid = NULL, role = 0 WHERE pid = ?1")?
            .execute([pid])?;
        let after = self.recompute(c, eid)?;
        if eid != ROOT_EID
            && before != after
            && let Some(rel) = rel
        {
            self.report_at(c, rel, parent, before, after, out)?;
        }
        Ok(())
    }

    /// A placed node whose parent or name changed.
    fn relocate(
        &self,
        c: &Connection,
        n: &RNode,
        eid: i64,
        generation: u64,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<()> {
        let new_parent = self.parent_eid_of(c, n.parent.as_deref())?;
        let name = nfc(&n.name_raw);
        let alone: i64 = c.query_row("SELECT COUNT(*) FROM node WHERE eid = ?1", [eid], |r| {
            r.get(0)
        })?;
        let was_dir = self.snap(c, eid)?.is_some_and(|s| s.is_dir);
        if let Some(np) = new_parent
            && is_safe_segment(&name)
            && alone == 1
            && was_dir == n.is_dir
            && !self.name_used(c, np, &name)?
            && !self.is_within(c, np, eid)?
        {
            // One node, a free destination: rename the entry in place (its subtree follows).
            let from = self.path_c(c, eid)?;
            let old_parent = self.entry_parent(c, eid)?;
            let before = self.snap(c, eid)?;
            self.write_node(c, n, generation)?;
            c.execute(
                "UPDATE entry SET parent_eid = ?1, name = ?2, fold = ?3 WHERE eid = ?4",
                params![np, name, fold(&name), eid],
            )?;
            let after = self.recompute(c, eid)?;
            let to = self.path_c(c, eid)?;
            if let (Some(from), Some(to)) = (from, to) {
                out.push(IndexChange::Moved {
                    from,
                    to: to.clone(),
                    is_dir: n.is_dir,
                });
                if !n.is_dir && before.map(|b| b.cver) != after.map(|a| a.cver) {
                    out.push(IndexChange::ContentChanged { rel: to });
                }
            }
            if let Some(op) = old_parent {
                self.bump(c, op)?;
            }
            if old_parent != Some(np) {
                self.bump(c, np)?;
            }
            return Ok(());
        }
        self.detach(c, &n.pid, out)?;
        self.write_node(c, n, generation)?;
        self.place(c, &n.pid, out)
    }

    fn name_used(&self, c: &Connection, parent: i64, name: &str) -> rusqlite::Result<bool> {
        c.prepare_cached("SELECT 1 FROM entry WHERE parent_eid = ?1 AND name = ?2")?
            .query_row(params![parent, name], |_| Ok(()))
            .optional()
            .map(|r| r.is_some())
    }

    /// `eid` is `anc` or lies under it.
    fn is_within(&self, c: &Connection, mut eid: i64, anc: i64) -> rusqlite::Result<bool> {
        loop {
            if eid == anc {
                return Ok(true);
            }
            match self.entry_parent(c, eid)? {
                Some(p) => eid = p,
                None => return Ok(false),
            }
        }
    }

    /// A root candidate turned out to live inside the tree: make it a nested root.
    fn demote_root(
        &self,
        c: &Connection,
        pid: &str,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<()> {
        self.detach(c, pid, out)?;
        let roots: Vec<Pid> = self.roots().into_iter().filter(|p| p != pid).collect();
        self.set_pid_list(c, "roots_json", &roots)?;
        let mut nested = self.nested_roots();
        if !nested.iter().any(|p| p == pid) {
            nested.push(pid.to_string());
        }
        self.set_pid_list(c, "nested_roots_json", &nested)?;
        self.recompute(c, ROOT_EID)?;
        Ok(())
    }
}
