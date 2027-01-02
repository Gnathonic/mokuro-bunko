//! The change-feed engine (spec §5.3, §5.4; D19, D20, D21).
//!
//! [`Feed`] keeps the [`Index`] in step with the provider: INIT → LOCATE_ROOTS →
//! resume the persisted cursor or FULL_SYNC → `Rescan` → STEADY. It translates what
//! the index reports into [`WatchEvent`]s (absolute paths under the synthetic store
//! root) for the registered sinks, and replays cloud-side moves, deletes and sidecar
//! overwrites to the server through [`CloudHooks`].
//!
//! **FULL_SYNC** (mark and sweep): the cursor is taken before enumerating; every
//! listed node is upserted with a new generation, in chunks of
//! [`FeedConfig::chunk`] nodes that commit (and emit their events) as the listing
//! streams in, so a large first sync never holds the tree in memory; older-generation
//! nodes are swept only after a complete enumeration, skipping what
//! [`FeedState::keep_on_sweep`] keeps. On a path-id provider (WebDAV) a pid names a
//! place, and a server can answer a listing it gave up on part-way as if it were
//! whole: before a sweep applies, the top of each subtree it would remove is asked
//! for ([`Backend::stat`]), and one that is still there fails the sync as transient
//! with nothing swept (the driver confirms the removals of its change pages the same
//! way).
//!
//! **STEADY**: each change page and its new cursor apply in one transaction
//! (delivery is at least once, idempotent by pid). Within a page only the last item
//! per pid counts, and deletes run at the end of the page, so a delete and re-create
//! of one pid folds into a move. A folder that appears inside the tree with an
//! unknown pid (moved in from outside) is listed (`list_all` of that folder) and its
//! subtree joins the page; path-id providers (WebDAV) report the subtree themselves.
//!
//! **Moves and deletes (D20)**: a move (same pid at a new path) runs
//! [`CloudHooks::moved`] at once. A delete writes a tombstone; [`CloudHooks::removed`]
//! runs when it expires, after `max(2 × poll interval, quiet)`. The same pid
//! reappearing before that is a move. [`FeedHandle::recently_removed`] answers for
//! tombstones younger than `quiet`. On path-id providers a move arrives as removals
//! of the old pids plus upserts of new ones: when, within one page, a removed
//! subtree's content (relative names, kinds, sizes, cvers) matches exactly one subtree
//! that appeared, it is reported as one `moved` hook; otherwise (cvers changed by the
//! move, or the two halves landed in different pages) it stays a delete plus an add.
//!
//! **Safety valve (D19)**: removals above [`FeedConfig::suspect_ratio`] of the
//! indexed nodes, in a FULL_SYNC sweep or within [`FeedConfig::suspect_window`] in
//! STEADY, or a root removed, renamed or moved, put the engine in
//! [`EngineState::Suspect`]. The removals are stashed, not applied, until
//! [`FeedHandle::confirm_suspect`] or two consecutive full re-lists agree on them. The
//! index shows their folders until then, and what Bunko has to write there waits
//! ([`FeedHandle::holds_back`]).
//! A duplicate merge, by the reader or anyone, is never a catastrophe: only removals
//! that make a library path disappear count (a trashed shadowed copy, an emptied
//! duplicate folder count 0), and a root member that is vacated (every node in it
//! moved out or superseded by a copy elsewhere, [`Index::root_vacated`]) is dropped
//! silently while another root stays. At LOCATE_ROOTS a root that vanished while
//! Bunko was stopped is dropped the same way when a direct listing of the remaining
//! roots shows every child it held, by pid or by name.
//!
//! **Hook delivery**: hooks and foreign-JSON notifications are queued in
//! `index.sqlite` in the same transaction as the change that causes them and are
//! delivered after it commits, outside the index lock (at least once: a crash before
//! delivery replays them at the next start). Events are delivered after commit too;
//! a lost one is covered by the `Rescan` every start emits.
//!
//! **Own writes in flight**: a STEADY page applies under the exclusive side of the
//! commit window ([`Feed::with_commit_gate`]), which Bunko's own moves and trashes
//! hold shared from their provider call through COMMITTED; a page that already shows
//! such a write waits for its ledger row, so its echo runs no hooks however the poll
//! was timed (MEGA's push wakes the feed the moment the provider changes).
//!
//! **Own writes after a page was cut**: the window does nothing for a page the
//! provider cut *before* an own write and that applies after its commit (a slow
//! answer, a folder walk that read the file first, a page waiting for the window):
//! its items show the node as it was, and applied as they are they would put back a
//! deleted file, an old name or an old version until the next poll (and, by id, run a
//! move hook back to the old name that the echo never undoes). The rule: *a page
//! item about a node that one of Bunko's own writes committed after the item was read
//! applies only if it shows what the index holds; otherwise the node is read again
//! and the answer applies in its place, checked the same way.* A page is stamped when
//! its fetch begins; every COMMITTED rewrite (put, folder, move, trash, the case
//! merge's) notes its pids first (`FeedHandle::own_write`), the old and the new one
//! of a path-id move, a moved or removed folder for what was below it (its children
//! by parent; with path ids, every pid under it). The check runs under the index lock
//! and the window's exclusive side, as the rewrites do theirs, so a write it misses
//! lands after the page. A re-read ([`Backend::stat`], one call per item) is stamped
//! when it begins and is newer than the write, so whatever changed after the write
//! (a foreign edit, a file put back) is in its answer or in a later page: nothing is
//! dropped. Another round is needed only if yet another own write of that node
//! commits during the re-read; after `RESTAT_ROUNDS` (3) the answers in hand apply.
//! The common case costs nothing: a page with no node written meanwhile, or one that
//! shows the write's own echo, applies as it is. Only the page on its way is
//! remembered (a fetch that begins forgets the last one's), at most
//! `OWN_WRITES_MAX` pids, past which every node counts as written. Not covered: a
//! FULL_SYNC listing (the first steady page, from the cursor taken before it,
//! corrects it), and on a provider that replays states in order across the pages of
//! one run (the fake), an earlier page of the run, which the next page of the same
//! run, fetched at once, corrects.
//!
//! **What a driver that compares listings cannot miss**: it reports as removed what its
//! last snapshot holds and a listing no longer shows, and a file Bunko wrote is in no
//! snapshot before a listing showed it. So on a path-id provider the driver is told what
//! the index holds before it is asked for changes ([`Backend::held`]): everything after
//! the start and after a FULL_SYNC (whose cursor is older than its listing), then each
//! node Bunko wrote since. What it then misses it confirms with the server like any other
//! removal. Removals held back (D19) are not told: they are missing already.
//!
//! Lock order: the commit window, then the index. [`FeedState`] methods run with the
//! index locked and must not lock it themselves; [`CloudHooks`], the foreign-JSON
//! callback and the sinks run unlocked (the commit window released too).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bunko_store::{Activity, WatchEvent, WatchSink};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tokio::runtime::Handle;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::backend::{
    BErr, Backend, BackendCaps, ChangeItem, ChangePage, Cursor, Held, Pid, RNode,
};
use crate::index::{Index, IndexChange, KIND_DIR, ROOT_EID, RelPath};
use crate::names::{CONTROL_FILES, answers_for, is_series_queue_path, mark, nfc};

/// Consecutive failures before the engine reports [`EngineState::Offline`].
const OFFLINE_AFTER: u32 = 3;
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// The least rest between a look and the next one that [`FeedHandle::look_again`] asks for.
/// It is at least as long as that look took: one at a WebDAV server lists the whole library.
const LOOK_GAP: Duration = Duration::from_secs(5);
/// The pause for a `Throttled` without `Retry-After`.
const THROTTLE_DEFAULT: Duration = Duration::from_secs(30);
/// How long the active poll cadence outlives the last [`Activity`] (§5.3).
pub const ACTIVE_FOR: Duration = Duration::from_secs(300);
/// The shortest wait between steady cycles.
const MIN_WAIT: Duration = Duration::from_secs(1);
/// Subtrees larger than this are never compared for a path-id move.
const SIG_CAP: usize = 20_000;
/// Direct listings a restart may spend proving a vanished root was merged away.
const VACATED_MAX_LISTINGS: usize = 200;

/// How many deletes the server is told of together at most: other events wait meanwhile.
const REMOVED_AT_ONCE: usize = 500;

const HOOK_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS feed_hook(id INTEGER PRIMARY KEY, \
    kind TEXT NOT NULL, a TEXT NOT NULL, b TEXT NOT NULL DEFAULT '', c TEXT NOT NULL DEFAULT '', \
    is_dir INTEGER NOT NULL DEFAULT 0);";

const TOMB_LIVE: i64 = 0;
const TOMB_APPLIED: i64 = 1;
/// Another node took the path inside the grace period: no `removed` hook.
const TOMB_REPLACED: i64 = 2;

// ---- the server's side ----------------------------------------------------------

/// The answer to a foreign `series.json` submission (task 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionResult {
    /// The facts were merged.
    Applied,
    /// Not applied, with the reason (kept as a conflict row).
    Refused(String),
    /// Not answered now (the server is busy or stopping, or its own store failed),
    /// with the reason: the submission stays unanswered and is offered again. A
    /// refusal is final, so a server fault is never answered `Refused`.
    Later(String),
}

/// The DB hooks the server runs for changes made directly in the cloud (D20). Paths
/// are absolute, under the synthetic store root.
pub trait CloudHooks: Send + Sync {
    /// Same pid, new parent or name: runs immediately.
    fn moved(&self, from: &Path, to: &Path, is_dir: bool);
    /// A delete, after its tombstone expired.
    fn removed(&self, path: &Path, is_dir: bool);
    /// Several of them, in this order: [`CloudHooks::removed`] for each.
    fn all_removed(&self, gone: &[(PathBuf, bool)]) {
        for (path, is_dir) in gone {
            self.removed(path, *is_dir);
        }
    }
    /// The same where the ids are paths: a folder or a server that lists `path` no more. It
    /// was deleted, or its disk is away: the server decides.
    fn unlisted(&self, path: &Path, is_dir: bool) {
        self.removed(path, is_dir);
    }
    /// A foreign new version of a `.mokuro`, `.mokuro.gz` or `.<layer>.mokuro`.
    fn sidecar_overwritten(&self, path: &Path);
    /// Apply a foreign `series.json` (`apply_series_update`; `crate::submissions`).
    /// Runs on the store-events thread while the store waits for the answer: it may
    /// recompile (Deferred Compiler publishes, based on the version the index now
    /// shows), but must not make Sync writes to the store.
    fn series_submission(&self, series_dir: &Path, bytes: &[u8]) -> SubmissionResult;
    /// A foreign sidecar found at install time (task 8).
    fn ocr_discarded(&self, path: &Path);
    /// The series at `series_dir` has a facts row (D18). A `series.json` that lands
    /// in a folder without one is reported as foreign even when its bytes are
    /// Bunko's own (a reader's folder rename carries its facts).
    fn has_series_facts(&self, _series_dir: &Path) -> bool {
        true
    }
    /// A case merge (spec §5.9) moved one file (or a folder only the loser had) at
    /// COMMITTED: the per-volume DB renames, never the folder-prefix forms (blocked
    /// volumes may stay in the losing folder). Runs once per moved item; the feed's
    /// echo of the move runs nothing. The default is [`CloudHooks::moved`].
    fn merged(&self, from: &Path, to: &Path, is_dir: bool) {
        self.moved(from, to, is_dir);
    }
}

/// What the durable state (task 5) tells the engine. The default answers "nothing is
/// ours, nothing is pending".
pub trait FeedState: Send + Sync {
    /// Keep `pid` in a FULL_SYNC sweep although the listing did not show it (it has a
    /// pending op, or a ledger entry newer than the sync start).
    fn keep_on_sweep(&self, _pid: &str) -> bool {
        false
    }
    /// The upsert matches a ledger row on `(pid, parent_pid, name, cver)`, exactly but for
    /// the mark of a weak tag the row has: Bunko's own write, already announced at publish
    /// (D21). `name` is NFC.
    fn is_own_echo(&self, _pid: &str, _parent_pid: Option<&str>, _name: &str, _cver: &str) -> bool {
        false
    }

    /// `(pid, cver)` is a version Bunko wrote, and another one of that file was seen or
    /// written since: met as new, it is a reader that went back to it.
    fn is_own_of_before(&self, _pid: &str, _cver: &str) -> bool {
        false
    }
    /// The removal of `pid` (last indexed at `cver`) is Bunko's own trash.
    fn is_own_delete(&self, _pid: &str, _cver: &str) -> bool {
        false
    }
}

/// The [`FeedState`] that knows of no own writes.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoFeedState;

impl FeedState for NoFeedState {}

/// Called with `(rel, pid, cver)` for a foreign `series.json` or `catalog.json`
/// version, or a `series.json` in a series folder without facts (task 8 persists it
/// as a submission).
pub type ForeignJsonFn = Arc<dyn Fn(&RelPath, &str, &str) + Send + Sync>;
/// Called when another writer changed the lease marker at the library root (another
/// Bunko's claim, heartbeat, take over or release).
pub type ForeignMarkerFn = Arc<dyn Fn() + Send + Sync>;

/// Test-only: called on the engine task with every STEADY page's items as the
/// provider answered them, before the page waits for the commit window (feature
/// `testing`). It may block, to hold the page there.
#[cfg(feature = "testing")]
pub type PageHook = Arc<dyn Fn(&[ChangeItem]) + Send + Sync>;

/// Engine settings.
#[derive(Debug, Clone)]
pub struct FeedConfig {
    /// The synthetic store root that event and hook paths are joined under.
    pub root: PathBuf,
    /// The root folder name (`mokuro-reader`).
    pub folder: String,
    /// Create the root folder when none exists (otherwise wait for one).
    pub create_if_missing: bool,
    /// Poll interval while active (a bridge request, OCR running, reader activity).
    pub poll_active: Duration,
    /// Poll interval otherwise (push providers wait this long per long-poll).
    pub poll_idle: Duration,
    /// How long after the last [`Activity`] the active interval holds (§5.3: 5 min).
    pub active_for: Duration,
    /// `quiet_s` (§5.4): the recently-removed window and the tombstone grace floor.
    pub quiet: Duration,
    /// D19: the share of indexed nodes whose removal makes the engine suspect. Only
    /// removals that make a library path disappear count: a duplicate's other copy
    /// keeps its path.
    pub suspect_ratio: f64,
    /// D19: the STEADY window removals are summed over.
    pub suspect_window: Duration,
    /// Fewer removed provider files than this never trip D19: deleting a whole series
    /// from a small library is routine, and the valve is for catastrophes (a wiped
    /// listing, a moved root or one removed with what it held — which trip it
    /// regardless).
    pub suspect_min_removals: u64,
    /// While suspect, how often the tree is listed again.
    pub suspect_relist: Duration,
    /// FULL_SYNC nodes per transaction.
    pub chunk: usize,
}

impl FeedConfig {
    /// The defaults: WebDAV cadence (60 s active, 300 s idle), `quiet` 120 s, D19 at
    /// 20 % over 10 min (at least 10 removals), re-list every 10 min while suspect.
    pub fn new(root: impl Into<PathBuf>, folder: impl Into<String>) -> FeedConfig {
        FeedConfig {
            root: root.into(),
            folder: folder.into(),
            create_if_missing: false,
            poll_active: Duration::from_secs(60),
            poll_idle: Duration::from_secs(300),
            active_for: ACTIVE_FOR,
            quiet: Duration::from_secs(120),
            suspect_ratio: 0.20,
            suspect_window: Duration::from_secs(600),
            suspect_min_removals: 200,
            suspect_relist: Duration::from_secs(600),
            chunk: 512,
        }
    }
}

/// What the engine is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineState {
    /// Not started yet.
    Init,
    /// Looking for the root folder (or waiting for one to exist).
    LocateRoots,
    /// Enumerating the tree; `done` nodes so far.
    FullSync {
        done: u64,
        /// Unknown while listing (providers do not announce a count).
        total: Option<u64>,
    },
    /// Following the change feed.
    Steady,
    /// D19 tripped: `pending_removals` stashed removals, or a root changed.
    Suspect {
        pending_removals: u64,
        root_changed: bool,
    },
    /// Repeated transient failures; retrying with backoff.
    Offline,
    /// The provider refused the credentials; nothing is called until
    /// [`FeedHandle::resume`].
    NeedsReauth,
}

// ---- sinks and clock ------------------------------------------------------------

#[derive(Default)]
struct Sinks {
    next: AtomicU64,
    list: Mutex<Vec<(u64, WatchSink)>>,
}

impl Sinks {
    fn add(&self, s: WatchSink) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.list.lock().push((id, s));
        id
    }

    fn remove(&self, id: u64) {
        self.list.lock().retain(|(i, _)| *i != id);
    }

    fn emit(&self, evs: &[WatchEvent]) {
        if evs.is_empty() {
            return;
        }
        let list = self.list.lock().clone();
        for e in evs {
            for (_, s) in &list {
                s(e.clone());
            }
        }
    }
}

/// Unix ms that follows tokio's clock (so paused-time tests see tombstones age).
#[derive(Debug, Clone, Copy)]
struct Clock {
    sys0_ms: i64,
    inst0: Instant,
}

impl Clock {
    fn now() -> Clock {
        Clock {
            sys0_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64),
            inst0: Instant::now(),
        }
    }

    fn now_ms(&self) -> i64 {
        self.sys0_ms + self.inst0.elapsed().as_millis() as i64
    }
}

fn ms(d: Duration) -> i64 {
    d.as_millis().min(i64::MAX as u128) as i64
}

// ---- the poll cadence (§5.3) ----------------------------------------------------

/// The cadence signals the handle and the engine share: per [`Activity`], when it was
/// last noted. Lock-free, as the bridge notes one on every request.
struct Signals {
    /// The [`Clock`] ms of each activity's last note; `i64::MIN`: never.
    last: [AtomicI64; 3],
    /// [`FeedHandle::set_active`]: active whatever the signals say.
    pinned: AtomicBool,
    /// How long a note keeps the feed active.
    active_for: i64,
}

fn slot(why: Activity) -> usize {
    match why {
        Activity::Bridge => 0,
        Activity::Ocr => 1,
        Activity::Reader => 2,
    }
}

impl Signals {
    fn new(active_for: Duration) -> Signals {
        Signals {
            last: std::array::from_fn(|_| AtomicI64::new(i64::MIN)),
            pinned: AtomicBool::new(false),
            active_for: ms(active_for),
        }
    }

    /// The activities noted within `active_for` of `now`.
    fn current(&self, now: i64) -> Vec<Activity> {
        Activity::ALL
            .into_iter()
            .filter(|a| self.recent(*a, now))
            .collect()
    }

    /// Whether `why` was noted within `active_for` of `now`.
    fn recent(&self, why: Activity, now: i64) -> bool {
        let t = self.last[slot(why)].load(Ordering::Relaxed);
        t != i64::MIN && now.saturating_sub(t) < self.active_for
    }

    /// No allocation: the bridge asks on every request.
    fn active(&self, now: i64) -> bool {
        self.pinned.load(Ordering::Relaxed)
            || Activity::ALL.into_iter().any(|a| self.recent(a, now))
    }

    /// Note `why` at `now`; true when the feed was idle until now.
    fn note(&self, why: Activity, now: i64) -> bool {
        let idle = !self.active(now);
        self.last[slot(why)].fetch_max(now, Ordering::Relaxed);
        idle
    }
}

/// The feed's poll cadence as status reports show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollCadence {
    /// The provider pushes its changes (MEGA): there is no poll interval.
    pub push: bool,
    /// The interval between polls now (push: the long-poll's length).
    pub every: Duration,
    /// The active interval is in force.
    pub active: bool,
    /// What made it active (empty while idle, or when only set active by hand).
    pub because: Vec<Activity>,
}

// ---- name rules -----------------------------------------------------------------

fn last_seg(rel: &RelPath) -> &str {
    rel.segments().last().map_or("", String::as_str)
}

/// One of Bunko's control files: the lease marker and the leftover queue file at the
/// library root, or a series' queue file (queue file v2): another install's heartbeat
/// or queue update is not a reader's activity.
fn is_control_file(rel: &RelPath) -> bool {
    (rel.segments().len() == 1 && CONTROL_FILES.contains(&last_seg(rel)))
        || is_series_queue_path(rel)
}

/// A change a reader made (§5.3 poll cadence): anything but a control file.
fn reader_change(c: &IndexChange) -> bool {
    match c {
        IndexChange::Added { rel, .. }
        | IndexChange::Removed { rel, .. }
        | IndexChange::ContentChanged { rel } => !is_control_file(rel),
        IndexChange::Moved { from, to, .. } => !is_control_file(from) || !is_control_file(to),
    }
}

/// A main or layer sidecar: `.mokuro`, `.mokuro.gz`, `.<layer>.mokuro`.
fn is_sidecar(rel: &RelPath) -> bool {
    use bunko_core::sidecar_names::{Suffix, suffix_of};
    matches!(
        suffix_of(last_seg(rel)),
        Some(Suffix::Mokuro | Suffix::MokuroGz)
    )
}

/// `series.json` in any spelling the filename fold joins (`ſeries.json`).
fn is_series_json(rel: &RelPath) -> bool {
    bunko_core::names::is_fixed_name(last_seg(rel), "series.json")
}

fn is_metadata_json(rel: &RelPath) -> bool {
    is_series_json(rel) || bunko_core::names::is_fixed_name(last_seg(rel), "catalog.json")
}

fn parent_of(rel: &RelPath) -> RelPath {
    let s = rel.segments();
    RelPath::from_segments(s[..s.len().saturating_sub(1)].iter().cloned()).unwrap_or_default()
}

fn has_proper_ancestor(rel: &RelPath, set: &HashSet<String>) -> bool {
    let s = rel.segments();
    (1..s.len()).any(|k| set.contains(&s[..k].join("/")))
}

// ---- index helpers --------------------------------------------------------------

/// The library path a node sits at (not the merged root).
fn placed_path(idx: &Index, pid: &str) -> Option<RelPath> {
    let e = idx.entry_by_pid(pid)?;
    if e.eid == ROOT_EID {
        return None;
    }
    idx.path_of(e.eid)
}

/// A subtree's content, independent of its own name: (relative path, is_dir, size,
/// cver), sorted. `None` past [`SIG_CAP`].
type Sig = Vec<(String, bool, u64, Option<String>)>;

fn signature(idx: &Index, rel: &RelPath) -> Option<Sig> {
    let e = idx.lookup(rel)?;
    if !e.is_dir {
        return Some(vec![(String::new(), false, e.size, e.cver)]);
    }
    let mut out = Vec::new();
    let mut stack = vec![(e.eid, String::new())];
    while let Some((eid, prefix)) = stack.pop() {
        for c in idx.children(eid) {
            let p = if prefix.is_empty() {
                c.name.clone()
            } else {
                format!("{prefix}/{}", c.name)
            };
            if c.is_dir {
                stack.push((c.eid, p.clone()));
            }
            out.push((p, c.is_dir, c.size, c.cver));
            if out.len() > SIG_CAP {
                return None;
            }
        }
    }
    out.sort();
    Some(out)
}

fn enqueue(
    c: &Connection,
    kind: &str,
    a: &str,
    b: &str,
    cv: &str,
    is_dir: bool,
) -> rusqlite::Result<()> {
    c.prepare_cached("INSERT INTO feed_hook(kind, a, b, c, is_dir) VALUES(?1, ?2, ?3, ?4, ?5)")?
        .execute(params![kind, a, b, cv, is_dir as i64])?;
    Ok(())
}

fn tomb_put(
    c: &Connection,
    pid: &str,
    rel: &RelPath,
    is_dir: bool,
    at: i64,
) -> rusqlite::Result<()> {
    c.prepare_cached(
        "INSERT OR REPLACE INTO tombstone(pid, path, is_dir, removed_at, applied) VALUES(?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![pid, rel.to_string(), is_dir as i64, at, TOMB_LIVE])?;
    Ok(())
}

/// Drop `pid`'s tombstone; its path if it had not expired.
fn tomb_take(c: &Connection, pid: &str) -> rusqlite::Result<Option<String>> {
    let path: Option<String> = c
        .prepare_cached("SELECT path FROM tombstone WHERE pid = ?1 AND applied = ?2")?
        .query_row(params![pid, TOMB_LIVE], |r| r.get(0))
        .optional()?;
    c.prepare_cached("DELETE FROM tombstone WHERE pid = ?1")?
        .execute([pid])?;
    Ok(path)
}

/// Another node (`pid`) took `rel` while a tombstone for it was live.
fn tomb_replaced(c: &Connection, pid: &str, rel: &RelPath) -> rusqlite::Result<bool> {
    let n = c
        .prepare_cached(
            "UPDATE tombstone SET applied = ?1 WHERE path = ?2 AND applied = ?3 AND pid != ?4",
        )?
        .execute(params![TOMB_REPLACED, rel.to_string(), TOMB_LIVE, pid])?;
    Ok(n > 0)
}

fn stash_save(idx: &Index, stash: &BTreeSet<Pid>) -> rusqlite::Result<()> {
    let v = serde_json::to_string(stash).expect("a string set serialises");
    idx.meta_set("suspect_stash", &v)
}

// ---- own writes while a page is on its way --------------------------------------

/// Own writes one page remembers; past this every node counts as written.
const OWN_WRITES_MAX: usize = 65_536;
/// Rounds of re-reads for one page: each further round needs yet another own write of
/// a node the page holds, committed while the round's re-reads ran.
const RESTAT_ROUNDS: u32 = 3;
/// How many looks for a node Bunko wrote the driver is to be told of: it is noted just
/// before the index has it, and one that Bunko moved away or deleted is never there.
const UNTOLD_LOOKS: u32 = 8;

/// The own writes (COMMITTED ledger and index rewrites) that landed while a STEADY page
/// was being fetched and applied, so the page is not trusted over them (module docs,
/// "Own writes after a page was cut"). Only the page on its way is remembered: a fetch
/// that begins forgets the last one's. Beside it, the own writes the driver is still to be
/// told of ([`Core::tell_held`]).
struct OwnWrites {
    inner: Mutex<OwnInner>,
    /// The provider's ids are paths: only such a driver is told.
    path_ids: bool,
}

struct OwnInner {
    /// Counts every own write; a fetch or a re-read is stamped with it as it begins.
    seq: u64,
    /// A page is on its way: writes are remembered.
    open: bool,
    /// pid → (the `seq` of its last own write, the write moved or removed a folder).
    by_pid: HashMap<Pid, (u64, bool)>,
    /// The map was full at this `seq`: every node counts as written since.
    all_since: Option<u64>,
    /// The driver is to be told everything the index holds.
    tell_all: bool,
    /// Own writes the driver was not told of: pid → (the write moved or removed a folder,
    /// how often the index did not have the node when it was to be told).
    untold: HashMap<Pid, (bool, u32)>,
}

impl OwnWrites {
    fn new(path_ids: bool) -> OwnWrites {
        OwnWrites {
            inner: Mutex::new(OwnInner {
                seq: 0,
                open: false,
                by_pid: HashMap::new(),
                all_since: None,
                tell_all: true,
                untold: HashMap::new(),
            }),
            path_ids,
        }
    }

    /// Tell the driver everything the index holds, at the next look.
    fn tell_all(&self) {
        self.inner.lock().tell_all = true;
    }

    /// A page's fetch begins: forget what came before, remember from now on. Returns
    /// the stamp of what the page will say.
    fn open(&self) -> u64 {
        let mut g = self.inner.lock();
        g.by_pid.clear();
        g.all_since = None;
        g.open = true;
        g.seq
    }

    /// The page is applied (or given up).
    fn close(&self) {
        let mut g = self.inner.lock();
        g.by_pid.clear();
        g.all_since = None;
        g.open = false;
    }

    /// The stamp of a read that begins now.
    fn stamp(&self) -> u64 {
        self.inner.lock().seq
    }

    /// Bunko's own write of `pid` commits now (called before its index rewrite);
    /// `subtree`: a folder moved or removed, so what was below it counts too.
    fn note(&self, pid: &str, subtree: bool) {
        let mut g = self.inner.lock();
        g.seq += 1;
        if self.path_ids {
            if g.untold.len() >= OWN_WRITES_MAX {
                g.untold.clear();
                g.tell_all = true;
            }
            let e = g.untold.entry(pid.to_string()).or_default();
            *e = (e.0 | subtree, 0);
        }
        if !g.open {
            return;
        }
        let s = g.seq;
        if g.by_pid.len() >= OWN_WRITES_MAX && !g.by_pid.contains_key(pid) {
            g.all_since.get_or_insert(s);
            return;
        }
        let e = g.by_pid.entry(pid.to_string()).or_insert((s, subtree));
        e.0 = s;
        e.1 |= subtree;
    }

    /// An own write committed after `stamp` to `pid`, to the folder `parent` (moved
    /// or removed), or, with path ids, to a moved or removed folder above `pid`.
    fn written_after(&self, stamp: u64, pid: &str, parent: Option<&str>, path_ids: bool) -> bool {
        let g = self.inner.lock();
        if g.all_since.is_some_and(|s| s > stamp) {
            return true;
        }
        let after = |p: &str, folder: bool| {
            g.by_pid
                .get(p)
                .is_some_and(|&(s, sub)| s > stamp && (sub || !folder))
        };
        after(pid, false)
            || parent.is_some_and(|p| after(p, true))
            || (path_ids && pid.match_indices('/').any(|(i, _)| after(&pid[..i], true)))
    }
}

fn pid_of(i: &ChangeItem) -> Pid {
    match i {
        ChangeItem::Upsert(n) => n.pid.clone(),
        ChangeItem::Removed { pid } => pid.clone(),
    }
}

/// One removal planned for the end of a batch.
struct Del {
    pid: Pid,
    parent: Option<Pid>,
    cver: String,
    path: Option<RelPath>,
    is_dir: bool,
    echo: bool,
    /// The index (in the plan) of the removed subtree's top.
    top: usize,
    /// Nodes this top takes with it (tops only).
    size: u64,
    sig: Option<Sig>,
    /// A path-id move: where the subtree reappeared.
    moved_to: Option<RelPath>,
}

// ---- the engine core ------------------------------------------------------------

struct Core<B: Backend> {
    backend: Arc<B>,
    caps: BackendCaps,
    index: Arc<Mutex<Index>>,
    cfg: FeedConfig,
    sinks: Arc<Sinks>,
    hooks: Option<Arc<dyn CloudHooks>>,
    fstate: Arc<dyn FeedState>,
    on_json: Option<ForeignJsonFn>,
    on_marker: Option<ForeignMarkerFn>,
    clock: Clock,
    state_tx: watch::Sender<EngineState>,
    signals: Arc<Signals>,
    /// The commit window ([`Feed::with_commit_gate`]): a STEADY page applies under
    /// its exclusive side.
    commit_gate: Arc<RwLock<()>>,
    /// Own writes since the page on its way began.
    own: Arc<OwnWrites>,
    /// Called when an index write found the disk full ([`Feed::on_disk_full`]).
    on_full: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The error the provider answers with now ([`FeedHandle::failing`]).
    failing: Arc<Mutex<Option<String>>>,
    /// The folders among the stashed removals ([`FeedHandle::holds_back`]).
    held_back: Arc<Mutex<HashSet<RelPath>>>,
    /// The first sync of this run is over ([`FeedHandle::wait_synced`]).
    synced: watch::Sender<bool>,
    /// A look was asked for and has not begun ([`FeedHandle::look_again`]).
    asked: Arc<AtomicBool>,
    /// The queued move that the hooks are told of now, or were last ([`FeedHandle::moving`]).
    told: Arc<AtomicI64>,
    #[cfg(feature = "testing")]
    page_hook: Arc<Mutex<Option<PageHook>>>,
}

impl<B: Backend> Core<B> {
    /// `it` (read at `stamp`) may predate one of Bunko's own writes: such a write of
    /// its node committed after `stamp`, and it does not show what the index holds
    /// now (the write's own echo does).
    fn untrusted(&self, idx: &Index, it: &ChangeItem, stamp: u64) -> bool {
        let (pid, parent) = match it {
            ChangeItem::Upsert(n) => (&n.pid, n.parent.as_deref()),
            ChangeItem::Removed { pid } => (pid, None),
        };
        if !self
            .own
            .written_after(stamp, pid, parent, self.caps.path_ids)
        {
            return false;
        }
        let held = idx.node(pid);
        match it {
            ChangeItem::Upsert(n) if !n.trashed => !held.is_some_and(|h| {
                h.is_dir == n.is_dir
                    && h.parent == n.parent
                    && h.cver == n.cver
                    && nfc(&h.name_raw) == nfc(&n.name_raw)
            }),
            _ => held.is_some(),
        }
    }

    /// Tell the driver what the index holds and no listing may have shown it (module docs,
    /// "What a driver that compares listings cannot miss"), but for the roots and the
    /// removals in `stash`.
    fn tell_held(&self, stash: &BTreeSet<Pid>) -> rusqlite::Result<()> {
        if !self.caps.path_ids {
            return Ok(());
        }
        let mut held: Vec<Held> = Vec::new();
        {
            let of = |n: RNode| Held {
                pid: n.pid,
                version: n.version,
                is_dir: n.is_dir,
            };
            let idx = self.index.lock();
            let mut own = self.own.inner.lock();
            if own.tell_all {
                held = idx
                    .conn()
                    .prepare("SELECT pid, version, kind FROM node")?
                    .query_map([], |r| {
                        Ok(Held {
                            pid: r.get(0)?,
                            version: r.get(1)?,
                            is_dir: r.get::<_, i64>(2)? == KIND_DIR,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                own.tell_all = false;
            }
            own.untold.retain(|pid, (subtree, misses)| {
                let Some(n) = idx.node(pid) else {
                    *misses += 1;
                    return *misses < UNTOLD_LOOKS;
                };
                let mut dirs: Vec<Pid> = (*subtree && n.is_dir)
                    .then(|| pid.clone())
                    .into_iter()
                    .collect();
                held.push(of(n));
                while let Some(d) = dirs.pop() {
                    let below = idx.nodes_under(&d);
                    dirs.extend(below.iter().filter(|n| n.is_dir).map(|n| n.pid.clone()));
                    held.extend(below.into_iter().map(of));
                }
                false
            });
            let roots = idx.roots();
            held.retain(|n| !stash.contains(&n.pid) && !roots.contains(&n.pid));
        }
        if !held.is_empty() {
            self.backend.held(held);
        }
        Ok(())
    }

    fn abs(&self, rel: &RelPath) -> PathBuf {
        let mut p = self.cfg.root.clone();
        for s in rel.segments() {
            p.push(s);
        }
        p
    }

    fn emit(&self, changes: &[IndexChange]) {
        let mut evs = Vec::with_capacity(changes.len());
        for c in changes {
            match c {
                IndexChange::Added { rel, is_dir } => evs.push(WatchEvent::Added {
                    path: self.abs(rel),
                    is_dir: *is_dir,
                }),
                IndexChange::Removed { rel, is_dir } => evs.push(WatchEvent::Removed {
                    path: self.abs(rel),
                    is_dir: *is_dir,
                }),
                IndexChange::Moved { from, to, is_dir } => {
                    evs.push(WatchEvent::Removed {
                        path: self.abs(from),
                        is_dir: *is_dir,
                    });
                    evs.push(WatchEvent::Added {
                        path: self.abs(to),
                        is_dir: *is_dir,
                    });
                }
                // What a local tmp+rename produces.
                IndexChange::ContentChanged { rel } => evs.push(WatchEvent::Added {
                    path: self.abs(rel),
                    is_dir: false,
                }),
            }
        }
        self.sinks.emit(&evs);
    }

    fn trips(&self, removals: u64, total: u64) -> bool {
        removals >= self.cfg.suspect_min_removals
            && removals as f64 > self.cfg.suspect_ratio * total as f64
    }

    /// A move hook, plus the facts check for any `series.json` it carried.
    #[allow(clippy::too_many_arguments)]
    fn queue_move(
        &self,
        idx: &Index,
        c: &Connection,
        from: &RelPath,
        to: &RelPath,
        is_dir: bool,
        pid: &str,
        cver: &str,
    ) -> rusqlite::Result<()> {
        enqueue(c, "moved", &from.to_string(), &to.to_string(), "", is_dir)?;
        if is_dir {
            self.series_checks_under(idx, c, to)
        } else if is_series_json(to) {
            enqueue(c, "series_check", &to.to_string(), pid, cver, false)
        } else {
            Ok(())
        }
    }

    fn series_checks_under(
        &self,
        idx: &Index,
        c: &Connection,
        dir: &RelPath,
    ) -> rusqlite::Result<()> {
        let Some(e) = idx.lookup(dir) else {
            return Ok(());
        };
        let mut stack = vec![(e.eid, dir.clone())];
        let mut seen = 0usize;
        while let Some((eid, rel)) = stack.pop() {
            for ch in idx.children(eid) {
                seen += 1;
                if seen > SIG_CAP {
                    return Ok(());
                }
                let Some(r) = rel.join(ch.name.clone()) else {
                    continue;
                };
                if ch.is_dir {
                    stack.push((ch.eid, r));
                } else if is_series_json(&r) {
                    let pid = ch.winner_pid.clone().unwrap_or_default();
                    let cver = ch.cver.clone().unwrap_or_default();
                    enqueue(c, "series_check", &r.to_string(), &pid, &cver, false)?;
                }
            }
        }
        Ok(())
    }

    /// Ingest one upserted node: index it, queue its hooks, collect its visible
    /// changes into `out` (own echoes of known nodes show nothing). True when it
    /// changed the library and was not Bunko's own write (a foreign change).
    fn apply_upsert(
        &self,
        idx: &Index,
        tx: &Transaction<'_>,
        n: &RNode,
        generation: u64,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<bool> {
        let pre_node = idx.node(&n.pid);
        let pre = placed_path(idx, &n.pid);
        let echo = self
            .fstate
            .is_own_echo(&n.pid, n.parent.as_deref(), &nfc(&n.name_raw), &n.cver);
        let changes = idx.upsert(tx, n, generation, self.caps.mtime_granularity_ns)?;
        let c: &Connection = tx;
        let post = placed_path(idx, &n.pid);
        // A reader that went back to what Bunko once wrote there is no echo.
        let echo = echo
            && !(changes.iter().any(
                |ch| matches!(ch, IndexChange::ContentChanged { rel } if is_series_json(rel)),
            ) && self.fstate.is_own_of_before(&n.pid, &n.cver));
        if echo && pre_node.is_some() {
            return Ok(false);
        }
        if echo {
            // A ledger echo the index did not know: it shows, but runs no hooks.
            if let Some(p) = &post
                && !n.is_dir
                && is_series_json(p)
            {
                enqueue(c, "series_check", &p.to_string(), &n.pid, &n.cver, false)?;
            }
            out.extend(changes);
            return Ok(false);
        }
        let foreign = changes.iter().any(reader_change);
        match (&pre, &post) {
            (Some(a), Some(b)) if a != b && idx.lookup(a).is_none() => {
                self.queue_move(idx, c, a, b, n.is_dir, &n.pid, &n.cver)?;
            }
            (Some(a), None) if idx.lookup(a).is_none() => {
                // Moved out of the library: a delete as far as the library can tell.
                let was_dir = pre_node.as_ref().is_some_and(|p| p.is_dir);
                tomb_put(c, &n.pid, a, was_dir, self.clock.now_ms())?;
            }
            (None, Some(b)) => {
                if let Some(t) = tomb_take(c, &n.pid)? {
                    if t != b.to_string() {
                        if let Some(from) = RelPath::parse(&t) {
                            self.queue_move(idx, c, &from, b, n.is_dir, &n.pid, &n.cver)?;
                        }
                    } else if !n.is_dir && is_sidecar(b) {
                        enqueue(c, "sidecar", &b.to_string(), "", "", false)?;
                    }
                }
                if tomb_replaced(c, &n.pid, b)? && !n.is_dir && is_sidecar(b) {
                    enqueue(c, "sidecar", &b.to_string(), "", "", false)?;
                }
            }
            _ => {}
        }
        for ch in &changes {
            if let IndexChange::ContentChanged { rel } = ch
                && is_sidecar(rel)
            {
                enqueue(c, "sidecar", &rel.to_string(), "", "", false)?;
            }
        }
        if !n.is_dir
            && let Some(b) = &post
            && is_metadata_json(b)
            && changes.iter().any(|ch| match ch {
                IndexChange::Added { rel, .. } | IndexChange::ContentChanged { rel } => rel == b,
                IndexChange::Moved { to, .. } => to == b,
                IndexChange::Removed { .. } => false,
            })
        {
            enqueue(c, "json", &b.to_string(), &n.pid, &n.cver, false)?;
        }
        if !n.is_dir
            && !changes.is_empty()
            && let Some(b) = &post
            && b.segments().len() == 1
            && last_seg(b) == crate::status::MARKER_NAME
        {
            enqueue(c, "marker", &b.to_string(), &n.pid, &n.cver, false)?;
        }
        out.extend(changes);
        Ok(foreign)
    }

    /// Plan the removal of `pids` (known ones only): group them by removed subtree,
    /// size each group, and on path-id providers match groups against subtrees that
    /// appeared in `batch` (moves).
    fn plan_deletes(
        &self,
        idx: &Index,
        pids: &[Pid],
        batch: &[IndexChange],
        match_moves: bool,
    ) -> Vec<Del> {
        let removing: HashSet<Pid> = pids.iter().cloned().collect();
        let mut dels: Vec<Del> = Vec::new();
        let mut at: HashMap<Pid, usize> = HashMap::new();
        for pid in pids {
            if at.contains_key(pid) {
                continue;
            }
            let Some(node) = idx.node(pid) else { continue };
            at.insert(pid.clone(), dels.len());
            dels.push(Del {
                pid: pid.clone(),
                parent: node.parent.clone(),
                echo: self.fstate.is_own_delete(pid, &node.cver),
                cver: node.cver,
                path: placed_path(idx, pid),
                is_dir: node.is_dir,
                top: 0,
                size: 0,
                sig: None,
                moved_to: None,
            });
        }
        for i in 0..dels.len() {
            let mut j = i;
            for _ in 0..dels.len() {
                match dels[j].parent.as_ref().and_then(|p| at.get(p)) {
                    Some(&k) if k != j => j = k,
                    _ => break,
                }
            }
            dels[i].top = j;
        }
        for (i, d) in dels.iter_mut().enumerate() {
            if d.top != i {
                continue;
            }
            // What disappears from the library: a superseded copy or an emptied
            // duplicate folder costs nothing.
            d.size = idx.subtree_loss(&d.pid, &removing);
            if match_moves
                && !d.echo
                && let Some(p) = &d.path
            {
                d.sig = signature(idx, p);
            }
        }
        if match_moves {
            self.match_moves(idx, &mut dels, batch);
        }
        dels
    }

    fn match_moves(&self, idx: &Index, dels: &mut [Del], batch: &[IndexChange]) {
        let added_dirs: HashSet<String> = batch
            .iter()
            .filter_map(|c| match c {
                IndexChange::Added { rel, is_dir: true } => Some(rel.to_string()),
                _ => None,
            })
            .collect();
        let mut tops: Vec<(RelPath, bool, Option<Option<Sig>>, bool)> = batch
            .iter()
            .filter_map(|c| match c {
                IndexChange::Added { rel, is_dir } if !has_proper_ancestor(rel, &added_dirs) => {
                    Some((rel.clone(), *is_dir, None, false))
                }
                _ => None,
            })
            .collect();
        if tops.is_empty() {
            return;
        }
        for (i, d) in dels.iter_mut().enumerate() {
            if d.top != i {
                continue;
            }
            let Some(sig) = d.sig.as_ref() else { continue };
            let mut hit = None;
            let mut hits = 0;
            for (k, (rel, is_dir, cached, used)) in tops.iter_mut().enumerate() {
                if *used || *is_dir != d.is_dir {
                    continue;
                }
                let s = cached.get_or_insert_with(|| signature(idx, rel));
                if s.as_ref() == Some(sig) {
                    hits += 1;
                    hit = Some(k);
                }
            }
            if hits == 1
                && let Some(k) = hit
            {
                tops[k].3 = true;
                d.moved_to = Some(tops[k].0.clone());
            }
        }
    }

    /// Removals that count toward D19: the subtrees of foreign, unmatched groups.
    fn removal_count(dels: &[Del]) -> u64 {
        dels.iter()
            .enumerate()
            .filter(|(i, d)| d.top == *i && !d.echo && d.moved_to.is_none())
            .map(|(_, d)| d.size)
            .sum()
    }

    /// Apply a plan. With `stash`, foreign unmatched groups are left in the index and
    /// returned instead. Moves queue their hook; true deletes write tombstones (one
    /// per removed subtree).
    fn apply_deletes(
        &self,
        idx: &Index,
        tx: &Transaction<'_>,
        dels: &[Del],
        stash: bool,
        out: &mut Vec<IndexChange>,
    ) -> rusqlite::Result<Vec<Pid>> {
        let c: &Connection = tx;
        let mut stashed = Vec::new();
        let mut removed = vec![false; dels.len()];
        for (i, d) in dels.iter().enumerate() {
            let top = &dels[d.top];
            let echo = d.echo || top.echo;
            if stash && !echo && top.moved_to.is_none() {
                stashed.push(d.pid.clone());
                continue;
            }
            let ch = idx.remove(tx, &d.pid)?;
            removed[i] = true;
            if !echo {
                out.extend(ch);
            }
        }
        for (i, d) in dels.iter().enumerate() {
            if d.top == i
                && removed[i]
                && let (Some(from), Some(to)) = (&d.path, &d.moved_to)
            {
                self.queue_move(idx, c, from, to, d.is_dir, &d.pid, &d.cver)?;
            }
        }
        let mut cands: Vec<&Del> = dels
            .iter()
            .enumerate()
            .filter(|(i, d)| {
                let top = &dels[d.top];
                removed[*i]
                    && !(d.echo || top.echo)
                    && top.moved_to.is_none()
                    && d.path.as_ref().is_some_and(|p| idx.lookup(p).is_none())
            })
            .map(|(_, d)| d)
            .collect();
        cands.sort_by(|a, b| a.path.cmp(&b.path));
        let dirs: HashSet<String> = cands
            .iter()
            .filter(|d| d.is_dir)
            .filter_map(|d| d.path.as_ref().map(ToString::to_string))
            .collect();
        let now = self.clock.now_ms();
        for d in cands {
            let Some(p) = &d.path else { continue };
            if !has_proper_ancestor(p, &dirs) {
                tomb_put(c, &d.pid, p, d.is_dir, now)?;
            }
        }
        Ok(stashed)
    }

    /// A path-id provider only: `stale` is what a full listing no longer shows and a
    /// sweep is about to remove. Ask the provider for the top of each such subtree
    /// ([`Index::removal_tops`]), one call at a time; one that is still there (an answer
    /// about another entry does not say so, [`answers_for`]) means the listing was not the
    /// whole tree (a server that cut it short), and nothing may be swept on its word.
    async fn confirm_sweep(&self, stale: &HashSet<Pid>) -> Result<(), BErr> {
        if stale.is_empty() {
            return Ok(());
        }
        let tops = self.index.lock().removal_tops(stale);
        for pid in tops {
            // Nothing is below a file: the listing showed one where the folder was, and some
            // servers have another answer than "not there" for a path that goes on after it.
            if self.caps.path_ids && self.below_a_file(&pid, stale) {
                continue;
            }
            let node = self.backend.stat(&pid).await?;
            if node.is_some_and(|n| !n.trashed && answers_for(&n.pid, &pid)) {
                return Err(BErr::Transient(format!(
                    "the full listing left out {pid:?}, which is still there; nothing is swept"
                )));
            }
        }
        Ok(())
    }

    /// The folder `pid` was in is a file now, as the listing just taken shows.
    fn below_a_file(&self, pid: &str, stale: &HashSet<Pid>) -> bool {
        let idx = self.index.lock();
        let parent = idx.node(pid).and_then(|n| n.parent);
        parent
            .filter(|p| !stale.contains(p))
            .and_then(|p| idx.node(&p))
            .is_some_and(|p| !p.is_dir)
    }

    /// Commit one FULL_SYNC chunk and deliver what it produced.
    fn ingest(&self, buf: &mut Vec<RNode>, generation: u64) -> rusqlite::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let mut out = Vec::new();
        {
            let idx = self.index.lock();
            let tx = idx.begin()?;
            for n in buf.drain(..) {
                if !n.trashed {
                    self.apply_upsert(&idx, &tx, &n, generation, &mut out)?;
                }
            }
            tx.commit()?;
        }
        self.emit(&out);
        self.drain_hooks();
        Ok(())
    }

    /// Run expired tombstones' `removed` hooks; purge old rows.
    fn expire_tombstones(&self, grace: Duration) -> rusqlite::Result<()> {
        let now = self.clock.now_ms();
        let cutoff = now - ms(grace);
        let quiet_cut = now - ms(self.cfg.quiet);
        {
            let idx = self.index.lock();
            let tx = idx.begin()?;
            let c: &Connection = &tx;
            let rows: Vec<(String, String, bool, i64)> = c
                .prepare_cached(
                    "SELECT pid, path, is_dir, removed_at FROM tombstone WHERE applied = ?1 ORDER BY path",
                )?
                .query_map([TOMB_LIVE], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut gone: Vec<String> = Vec::new();
            for (pid, path, is_dir, at) in &rows {
                let under = gone.iter().any(|d| path.starts_with(&format!("{d}/")));
                if !under && *at > cutoff {
                    continue;
                }
                c.prepare_cached("UPDATE tombstone SET applied = ?1 WHERE pid = ?2")?
                    .execute(params![TOMB_APPLIED, pid])?;
                if under {
                    continue;
                }
                let back = RelPath::parse(path)
                    .and_then(|r| idx.lookup(&r))
                    .is_some_and(|e| e.is_dir == *is_dir);
                if !back {
                    enqueue(c, "removed", path, "", "", *is_dir)?;
                    if *is_dir {
                        gone.push(path.clone());
                    }
                }
            }
            c.prepare_cached("DELETE FROM tombstone WHERE applied != ?1 AND removed_at < ?2")?
                .execute(params![TOMB_LIVE, quiet_cut])?;
            tx.commit()?;
        }
        self.drain_hooks();
        Ok(())
    }

    /// The oldest live tombstone's removal time (unix ms).
    fn oldest_tombstone(&self) -> Option<i64> {
        let idx = self.index.lock();
        idx.conn()
            .query_row(
                "SELECT MIN(removed_at) FROM tombstone WHERE applied = ?1",
                [TOMB_LIVE],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
    }

    /// Deliver queued hooks (outside the index lock), then drop them.
    fn drain_hooks(&self) {
        type Row = (i64, String, String, String, String, bool);
        let rows: Vec<Row> = {
            let idx = self.index.lock();
            let r = idx
                .conn()
                .prepare_cached("SELECT id, kind, a, b, c, is_dir FROM feed_hook ORDER BY id")
                .and_then(|mut s| {
                    s.query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get::<_, i64>(5)? != 0,
                        ))
                    })?
                    .collect()
                });
            match r {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("feed hook queue: {e}");
                    return;
                }
            }
        };
        let Some(last) = rows.last().map(|r| r.0) else {
            return;
        };
        // The server is told of deletes together that follow one another.
        let removed = |row: &Row| row.1 == "removed" && !self.caps.path_ids;
        let mut rows = rows.as_slice();
        while let Some((row, rest)) = rows.split_first() {
            let run = rows.iter().take(REMOVED_AT_ONCE).take_while(|r| removed(r));
            let run = run.count();
            if run > 0 {
                let gone = rows[..run].iter().filter_map(|(_, _, a, _, _, is_dir)| {
                    Some((self.abs(&RelPath::parse(a)?), *is_dir))
                });
                let gone: Vec<(PathBuf, bool)> = gone.collect();
                if let Some(h) = &self.hooks {
                    h.all_removed(&gone);
                }
                rows = &rows[run..];
                continue;
            }
            rows = rest;
            let (id, kind, a, b, cv, is_dir) = row;
            let Some(rel) = RelPath::parse(a) else {
                continue;
            };
            match kind.as_str() {
                "moved" => {
                    if let (Some(h), Some(to)) = (&self.hooks, RelPath::parse(b)) {
                        self.told.store(*id, Ordering::Relaxed);
                        h.moved(&self.abs(&rel), &self.abs(&to), *is_dir);
                    }
                }
                "removed" => {
                    if let Some(h) = &self.hooks {
                        h.unlisted(&self.abs(&rel), *is_dir);
                    }
                }
                "sidecar" => {
                    if let Some(h) = &self.hooks {
                        h.sidecar_overwritten(&self.abs(&rel));
                    }
                }
                "json" => {
                    if let Some(f) = &self.on_json {
                        f(&rel, b, cv);
                    }
                }
                "marker" => {
                    if let Some(f) = &self.on_marker {
                        f();
                    }
                }
                "series_check" => {
                    let facts = self
                        .hooks
                        .as_ref()
                        .is_none_or(|h| h.has_series_facts(&self.abs(&parent_of(&rel))));
                    if !facts && let Some(f) = &self.on_json {
                        f(&rel, b, cv);
                    }
                }
                other => tracing::warn!("feed hook queue: unknown kind {other}"),
            }
        }
        let idx = self.index.lock();
        if let Err(e) = idx
            .conn()
            .execute("DELETE FROM feed_hook WHERE id <= ?1", [last])
        {
            tracing::warn!("feed hook queue: {e}");
        }
        self.told.store(0, Ordering::Relaxed);
    }
}

// ---- the public face ------------------------------------------------------------

/// The change-feed engine for one store; configure it, then [`Feed::spawn`] it.
pub struct Feed<B: Backend> {
    core: Core<B>,
}

impl<B: Backend> Feed<B> {
    /// An engine over `backend` that keeps `index` current. The index is shared with
    /// the store (`Index` is `Send`, not `Sync`).
    pub fn new(backend: Arc<B>, index: Arc<Mutex<Index>>, cfg: FeedConfig) -> Feed<B> {
        let caps = backend.caps();
        index.lock().set_path_ids(caps.path_ids);
        let (state_tx, _) = watch::channel(EngineState::Init);
        Feed {
            core: Core {
                backend,
                own: Arc::new(OwnWrites::new(caps.path_ids)),
                caps,
                index,
                sinks: Arc::new(Sinks::default()),
                hooks: None,
                fstate: Arc::new(NoFeedState),
                on_json: None,
                on_marker: None,
                clock: Clock::now(),
                state_tx,
                signals: Arc::new(Signals::new(cfg.active_for)),
                cfg,
                commit_gate: Arc::new(RwLock::new(())),
                on_full: None,
                failing: Arc::default(),
                held_back: Arc::default(),
                synced: watch::channel(false).0,
                asked: Arc::default(),
                told: Arc::default(),
                #[cfg(feature = "testing")]
                page_hook: Arc::default(),
            },
        }
    }

    /// The server's cloud hooks (D20).
    pub fn with_hooks(mut self, hooks: Arc<dyn CloudHooks>) -> Self {
        self.core.hooks = Some(hooks);
        self
    }

    /// The durable state's answers (echoes, sweep keeps).
    pub fn with_state(mut self, state: Arc<dyn FeedState>) -> Self {
        self.core.fstate = state;
        self
    }

    /// The writer's commit window. Bunko's own writes hold it shared from just
    /// before the provider call that changes a node until their COMMITTED rewrite
    /// of the ledger and the index; a STEADY change page applies (its echo checks,
    /// its hooks queued) only under the exclusive side. A page fetched while such a
    /// write was in flight may already show the change, and so waits for the
    /// commit: the echo is recognized whenever the poll ran.
    pub fn with_commit_gate(mut self, gate: Arc<RwLock<()>>) -> Self {
        self.core.commit_gate = gate;
        self
    }

    /// Called when an index write fails for lack of room (`sqlite_full`), before the
    /// engine backs off and tries again: the store evicts its caches there.
    pub fn on_disk_full(mut self, f: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.core.on_full = Some(f);
        self
    }

    /// Where foreign `series.json` / `catalog.json` versions are reported.
    pub fn on_foreign_json(mut self, f: ForeignJsonFn) -> Self {
        self.core.on_json = Some(f);
        self
    }

    /// Where a foreign write of the lease marker at the library root is reported (the
    /// lease then looks at the marker set at once, not at its next heartbeat).
    pub fn on_foreign_marker(mut self, f: ForeignMarkerFn) -> Self {
        self.core.on_marker = Some(f);
        self
    }

    /// Register an event sink; the id removes it again.
    pub fn add_sink(&self, sink: WatchSink) -> u64 {
        self.core.sinks.add(sink)
    }

    /// Start the engine on `handle`.
    pub fn spawn(mut self, handle: &Handle) -> FeedHandle {
        self.core.clock = {
            let _g = handle.enter();
            Clock::now()
        };
        let (ctl, rx) = mpsc::unbounded_channel();
        let h = FeedHandle {
            state_rx: self.core.state_tx.subscribe(),
            ctl,
            index: self.core.index.clone(),
            sinks: self.core.sinks.clone(),
            root: self.core.cfg.root.clone(),
            quiet: self.core.cfg.quiet,
            clock: self.core.clock,
            signals: self.core.signals.clone(),
            push: self.core.caps.push,
            poll: (self.core.cfg.poll_active, self.core.cfg.poll_idle),
            own: self.core.own.clone(),
            failing: self.core.failing.clone(),
            held_back: self.core.held_back.clone(),
            synced: self.core.synced.subscribe(),
            asked: self.core.asked.clone(),
            told: self.core.told.clone(),
            path_ids: self.core.caps.path_ids,
            #[cfg(feature = "testing")]
            page_hook: self.core.page_hook.clone(),
            join: None,
        };
        let engine = Engine {
            core: self.core,
            rx,
            phase: Phase::Locate,
            cursor: None,
            stash: BTreeSet::new(),
            suspect: false,
            root_suspect: false,
            prev_relist: None,
            next_relist: None,
            window: VecDeque::new(),
            failures: 0,
            confirmed: false,
            bypass: false,
            rescan_due: false,
            reauth: false,
            stop: false,
            sync_done: 0,
            began: Instant::now(),
            deferred: Vec::new(),
        };
        FeedHandle {
            join: Some(handle.spawn(engine.run())),
            ..h
        }
    }
}

enum Ctl {
    Wake,
    /// Somebody set [`Core::asked`].
    Look,
    Confirm,
    Resume,
    Shutdown,
}

/// Control and observation of a running [`Feed`].
pub struct FeedHandle {
    state_rx: watch::Receiver<EngineState>,
    ctl: mpsc::UnboundedSender<Ctl>,
    index: Arc<Mutex<Index>>,
    sinks: Arc<Sinks>,
    root: PathBuf,
    quiet: Duration,
    clock: Clock,
    signals: Arc<Signals>,
    /// The provider pushes (MEGA): activity changes no cadence.
    push: bool,
    /// `(active, idle)` poll intervals.
    poll: (Duration, Duration),
    own: Arc<OwnWrites>,
    failing: Arc<Mutex<Option<String>>>,
    held_back: Arc<Mutex<HashSet<RelPath>>>,
    synced: watch::Receiver<bool>,
    /// See [`Core::asked`].
    asked: Arc<AtomicBool>,
    /// See [`Core::told`].
    told: Arc<AtomicI64>,
    path_ids: bool,
    #[cfg(feature = "testing")]
    page_hook: Arc<Mutex<Option<PageHook>>>,
    join: Option<JoinHandle<()>>,
}

impl FeedHandle {
    /// The engine's current state.
    pub fn state(&self) -> EngineState {
        self.state_rx.borrow().clone()
    }

    /// The provider's last error to the feed, until it answers again.
    pub fn failing(&self) -> Option<String> {
        self.failing.lock().clone()
    }

    /// Is `rel` in a folder whose removal is stashed ([`EngineState::Suspect`])? The index
    /// shows the folder, and the storage has it no more: a write there could only fail.
    pub(crate) fn holds_back(&self, rel: &RelPath) -> bool {
        let held = self.held_back.lock();
        !held.is_empty()
            && (1..rel.segments().len()).any(|k| {
                RelPath::from_segments(rel.segments()[..k].iter().cloned())
                    .is_some_and(|dir| held.contains(&dir))
            })
    }

    /// What was moved in the storage, while the hooks are still to be told, by its former name.
    /// Also what is gone but can turn out to be moved: its name is still that one. `running`:
    /// with the move that they are told of at this moment.
    pub(crate) fn moving(&self, running: bool) -> rusqlite::Result<HashMap<PathBuf, PathBuf>> {
        let idx = self.index.lock();
        let first = self.told.load(Ordering::Relaxed) + i64::from(!running);
        // Where an id is a path, what is gone never comes back as a move.
        let sql = "SELECT a, b FROM feed_hook WHERE kind = 'moved' AND id >= ?1 \
                   UNION ALL SELECT path, path FROM tombstone WHERE applied = ?2 AND NOT ?3";
        let mut names = idx.conn().prepare_cached(sql)?;
        names
            .query_map(params![first, TOMB_LIVE, self.path_ids], |r| {
                let path = |at: usize| r.get(at).map(|rel: String| self.root.join(rel));
                Ok((path(0)?, path(1)?))
            })?
            .collect()
    }

    /// Bunko itself deleted the folder `dir`, and the index has it no more: one made there
    /// afterwards is another.
    pub(crate) fn folder_removed(&self, dir: &RelPath) {
        let mut held = self.held_back.lock();
        held.retain(|d| !d.segments().starts_with(dir.segments()));
    }

    /// The first sync of this run is over: the index is whole. It is so too while removals
    /// are held back from before, but not while the library's folder itself is in doubt.
    pub(crate) async fn wait_synced(&self) -> Result<(), watch::error::RecvError> {
        let mut synced = self.synced.clone();
        synced.wait_for(|s| *s).await?;
        Ok(())
    }

    /// A receiver that sees every state change.
    pub fn subscribe(&self) -> watch::Receiver<EngineState> {
        self.state_rx.clone()
    }

    /// Wait until the state satisfies `pred`; on timeout, the state then.
    pub async fn wait_for(
        &self,
        pred: impl FnMut(&EngineState) -> bool,
        timeout: Duration,
    ) -> Result<EngineState, EngineState> {
        let mut rx = self.state_rx.clone();
        match tokio::time::timeout(timeout, rx.wait_for(pred)).await {
            Ok(Ok(s)) => Ok(s.clone()),
            _ => Err(self.state()),
        }
    }

    /// Wait for [`EngineState::Steady`].
    pub async fn wait_steady(&self, timeout: Duration) -> Result<(), EngineState> {
        self.wait_for(|s| *s == EngineState::Steady, timeout)
            .await
            .map(|_| ())
    }

    /// Hold the active cadence regardless of [`Activity`] (`false` hands it back to
    /// the signals); turning active polls at once.
    pub fn set_active(&self, on: bool) {
        let was = self.signals.active(self.clock.now_ms());
        self.signals.pinned.store(on, Ordering::Relaxed);
        if on && !was && !self.push {
            let _ = self.ctl.send(Ctl::Wake);
        }
    }

    /// `why` keeps the library busy (§5.3): a polled feed polls at the active interval
    /// until [`FeedConfig::active_for`] after the last note, and the note that turns it
    /// active polls at once. Lock-free (the bridge notes every request). A push feed
    /// (MEGA) is told of changes anyway and ignores it.
    pub fn note_activity(&self, why: Activity) {
        if self.push {
            return;
        }
        if self.signals.note(why, self.clock.now_ms()) {
            let _ = self.ctl.send(Ctl::Wake);
        }
    }

    /// The poll cadence now.
    pub fn cadence(&self) -> PollCadence {
        let now = self.clock.now_ms();
        let (active, idle) = self.poll;
        if self.push {
            return PollCadence {
                push: true,
                every: idle,
                active: false,
                because: Vec::new(),
            };
        }
        let on = self.signals.active(now);
        PollCadence {
            push: false,
            every: if on { active } else { idle },
            active: on,
            because: self.signals.current(now),
        }
    }

    /// Bunko's own write of `pid` commits now: call it before the COMMITTED rewrite of
    /// the index (`subtree`: a folder is moved or removed). A page on its way that
    /// was cut before it is then not trusted over it (module docs).
    pub(crate) fn own_write(&self, pid: &str, subtree: bool) {
        self.own.note(pid, subtree);
    }

    /// Test-only: see [`PageHook`]; `None` removes it.
    #[cfg(feature = "testing")]
    pub fn set_page_hook(&self, hook: Option<PageHook>) {
        *self.page_hook.lock() = hook;
    }

    /// Poll now instead of at the next interval.
    pub fn poll_now(&self) {
        let _ = self.ctl.send(Ctl::Wake);
    }

    /// Poll soon, for somebody who asked for what the index does not show: at once, or when
    /// the feed has rested for [`LOOK_GAP`] and for as long as its last look took. A look
    /// always follows, however many ask.
    pub fn look_again(&self) {
        if !self.asked.swap(true, Ordering::AcqRel) {
            let _ = self.ctl.send(Ctl::Look);
        }
    }

    /// Apply the stashed removals (or follow a root change) after D19 tripped.
    pub fn confirm_suspect(&self) {
        let _ = self.ctl.send(Ctl::Confirm);
    }

    /// Call the provider again after [`EngineState::NeedsReauth`].
    pub fn resume(&self) {
        let _ = self.ctl.send(Ctl::Resume);
    }

    /// When `p` (or a folder above it) was removed in the cloud, if within `quiet`.
    pub fn recently_removed(&self, p: &Path) -> Option<SystemTime> {
        let rel = p.strip_prefix(&self.root).ok()?;
        let segs: Vec<&str> = rel
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let since = self.clock.now_ms() - ms(self.quiet);
        let idx = self.index.lock();
        let mut best: Option<i64> = None;
        for k in 1..=segs.len() {
            let path = segs[..k].join("/");
            let at: Option<i64> = idx
                .conn()
                .query_row(
                    "SELECT MAX(removed_at) FROM tombstone WHERE path = ?1 AND removed_at >= ?2",
                    params![path, since],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            best = best.max(at);
        }
        best.map(|t| UNIX_EPOCH + Duration::from_millis(t.max(0) as u64))
    }

    /// Register an event sink; the id removes it again.
    pub fn add_sink(&self, sink: WatchSink) -> u64 {
        self.sinks.add(sink)
    }

    /// Unregister a sink.
    pub fn remove_sink(&self, id: u64) {
        self.sinks.remove(id);
    }

    /// Stop the engine and wait for it.
    pub async fn shutdown(mut self) {
        let _ = self.ctl.send(Ctl::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.await;
        }
    }
}

// ---- the loop -------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Locate,
    FullSync,
    Steady,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncMode {
    /// Sweep unless D19 trips.
    Normal,
    /// Suspect: sweep only if this listing agrees with the previous one.
    Relist,
    /// Confirmed: sweep regardless.
    Apply,
}

enum Fail {
    B(BErr),
    Db(rusqlite::Error),
}

impl From<BErr> for Fail {
    fn from(e: BErr) -> Fail {
        Fail::B(e)
    }
}

impl From<rusqlite::Error> for Fail {
    fn from(e: rusqlite::Error) -> Fail {
        Fail::Db(e)
    }
}

struct Engine<B: Backend> {
    core: Core<B>,
    rx: mpsc::UnboundedReceiver<Ctl>,
    phase: Phase,
    cursor: Option<Cursor>,
    /// D19: removals held back (pids still in the index).
    stash: BTreeSet<Pid>,
    suspect: bool,
    root_suspect: bool,
    /// The stale set of the last full listing while suspect.
    prev_relist: Option<BTreeSet<Pid>>,
    next_relist: Option<Instant>,
    /// STEADY removals applied within the D19 window.
    window: VecDeque<(Instant, u64)>,
    failures: u32,
    confirmed: bool,
    /// The next FULL_SYNC sweeps without the D19 check.
    bypass: bool,
    rescan_due: bool,
    reauth: bool,
    stop: bool,
    sync_done: u64,
    /// When the look began that is running, or the last one.
    began: Instant,
    /// What dropping a vacated root reported, announced after the FULL_SYNC that
    /// re-places its moved children (only what is then still gone).
    deferred: Vec<IndexChange>,
}

/// The next control message; or, from `due` on, that a look was asked for.
async fn woken(
    rx: &mut mpsc::UnboundedReceiver<Ctl>,
    asked: &AtomicBool,
    due: Instant,
) -> Option<Ctl> {
    loop {
        let look = asked.load(Ordering::Acquire);
        tokio::select! {
            _ = tokio::time::sleep_until(due), if look => return Some(Ctl::Look),
            c = rx.recv() => match c {
                Some(Ctl::Look) => {}
                c => return c,
            },
        }
    }
}

impl<B: Backend> Engine<B> {
    async fn run(mut self) {
        if let Err(e) = self.init() {
            tracing::error!("feed init: {e}");
        }
        self.publish_state();
        while !self.stop {
            self.began = Instant::now();
            // Whoever asks from here on can have missed something newer.
            self.core.asked.swap(false, Ordering::AcqRel);
            let r = match self.phase {
                Phase::Locate => self.locate().await,
                Phase::FullSync => self.full_sync().await,
                Phase::Steady => self.steady().await,
            };
            if let Err(f) = r {
                self.on_error(f).await;
            }
            loop {
                match self.rx.try_recv() {
                    Ok(c) => self.on_ctl(Some(c)),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        self.stop = true;
                        break;
                    }
                }
            }
        }
    }

    fn init(&mut self) -> rusqlite::Result<()> {
        {
            let idx = self.core.index.lock();
            idx.conn().execute_batch(HOOK_SCHEMA)?;
            self.cursor = idx.meta_get("cursor").map(Cursor);
            self.stash = idx
                .meta_get("suspect_stash")
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default();
        }
        if !self.stash.is_empty() {
            self.suspect = true;
            self.next_relist = Some(Instant::now() + self.core.cfg.suspect_relist);
            self.publish_stash();
        }
        // Hooks queued before a crash.
        self.core.drain_hooks();
        Ok(())
    }

    /// The stash has changed: tell which folders are in it. One of a name that another
    /// folder has too (Drive) counts while it is the one a write would go into.
    fn publish_stash(&self) {
        let idx = self.core.index.lock();
        let shown = |pid: &Pid| {
            let e = idx.entry_by_pid(pid)?;
            (e.is_dir && e.winner_pid.as_ref() == Some(pid)).then(|| idx.path_of(e.eid))?
        };
        let dirs = self.stash.iter().filter_map(shown).collect();
        // Under the index lock: an own delete after this takes its folder out again.
        *self.core.held_back.lock() = dirs;
    }

    fn publish_state(&self) {
        let s = if self.reauth {
            EngineState::NeedsReauth
        } else if self.failures >= OFFLINE_AFTER {
            EngineState::Offline
        } else if self.suspect {
            EngineState::Suspect {
                pending_removals: self.stash.len() as u64,
                root_changed: self.root_suspect,
            }
        } else {
            match self.phase {
                Phase::Locate => EngineState::LocateRoots,
                Phase::FullSync => EngineState::FullSync {
                    done: self.sync_done,
                    total: None,
                },
                Phase::Steady => EngineState::Steady,
            }
        };
        self.core.state_tx.send_if_modified(|cur| {
            if *cur == s {
                false
            } else {
                *cur = s;
                true
            }
        });
        let whole = self.phase == Phase::Steady && !self.root_suspect;
        if whole && !self.reauth && self.failures < OFFLINE_AFTER {
            self.core
                .synced
                .send_if_modified(|s| !std::mem::replace(s, true));
        }
    }

    fn ok(&mut self) {
        if self.failures != 0 {
            self.failures = 0;
            *self.core.failing.lock() = None;
            self.publish_state();
        }
    }

    fn on_ctl(&mut self, c: Option<Ctl>) {
        match c {
            None | Some(Ctl::Shutdown) => self.stop = true,
            Some(Ctl::Confirm) => {
                if self.suspect {
                    self.confirmed = true;
                }
            }
            Some(Ctl::Wake | Ctl::Look | Ctl::Resume) => {}
        }
    }

    /// The look is over: when the next one may come that somebody asked for.
    fn rested(&self) -> Instant {
        Instant::now() + self.began.elapsed().max(LOOK_GAP)
    }

    /// Sleep `d`, or less if a control message arrives or a look that was asked for is due.
    async fn idle(&mut self, d: Duration) {
        if self.stop {
            return;
        }
        let due = self.rested();
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            c = woken(&mut self.rx, &self.core.asked, due) => self.on_ctl(c),
        }
    }

    fn poll_interval(&self) -> Duration {
        if !self.core.caps.push && self.core.signals.active(self.core.clock.now_ms()) {
            self.core.cfg.poll_active
        } else {
            self.core.cfg.poll_idle
        }
    }

    /// The tombstone grace: `max(2 × feed interval, quiet)`.
    fn grace(&self) -> Duration {
        let interval = if self.core.caps.push {
            Duration::ZERO
        } else {
            self.poll_interval()
        };
        (interval * 2).max(self.core.cfg.quiet)
    }

    fn next_wait(&self) -> Duration {
        let mut wait = self.poll_interval();
        if let Some(t) = self.core.oldest_tombstone() {
            let due = t + ms(self.grace()) - self.core.clock.now_ms();
            wait = wait.min(Duration::from_millis(due.max(0) as u64));
        }
        if self.suspect
            && let Some(t) = self.next_relist
        {
            wait = wait.min(t.saturating_duration_since(Instant::now()));
        }
        wait.max(MIN_WAIT)
    }

    async fn on_error(&mut self, f: Fail) {
        match f {
            Fail::Db(e) if crate::disk::sqlite_full(&e) => {
                tracing::warn!(
                    "feed: {}, the index stays as it is: {e}",
                    bunko_core::no_room::TEXT
                );
                if let Some(f) = &self.core.on_full {
                    f();
                }
                self.backoff().await;
            }
            Fail::Db(e) => {
                tracing::error!("feed: index error: {e}");
                self.backoff().await;
            }
            Fail::B(BErr::Throttled(d))
            | Fail::B(BErr::TransferQuota(d))
            | Fail::B(BErr::DailyLimit(d)) => {
                let d = d.unwrap_or(THROTTLE_DEFAULT);
                tracing::info!("feed: throttled, pausing {d:?}");
                self.idle(d).await;
            }
            Fail::B(BErr::AuthExpired) | Fail::B(BErr::AuthRevoked) => {
                tracing::warn!("feed: authorization lost; waiting for reauthorization");
                self.reauth = true;
                self.publish_state();
                while !self.stop {
                    match self.rx.recv().await {
                        Some(Ctl::Resume) => break,
                        c @ (None | Some(Ctl::Shutdown) | Some(Ctl::Confirm)) => self.on_ctl(c),
                        Some(Ctl::Wake | Ctl::Look) => {}
                    }
                }
                self.reauth = false;
                self.failures = 0;
                self.publish_state();
            }
            Fail::B(BErr::CursorLost) => self.phase = Phase::FullSync,
            Fail::B(e) => {
                tracing::warn!("feed: {e}");
                *self.core.failing.lock() = Some(e.to_string());
                self.backoff().await;
            }
        }
    }

    async fn backoff(&mut self) {
        self.failures = self.failures.saturating_add(1);
        let d = BACKOFF_MIN
            .saturating_mul(1u32 << (self.failures - 1).min(6))
            .min(BACKOFF_MAX);
        self.publish_state();
        self.idle(d).await;
    }

    // ---- LOCATE_ROOTS ---------------------------------------------------------

    async fn locate(&mut self) -> Result<(), Fail> {
        self.publish_state();
        let folder = self.core.cfg.folder.clone();
        let mut found = self.core.backend.locate_roots(&folder).await?;
        self.ok();
        let (known, nested, moved, missing, survivors) = {
            let idx = self.core.index.lock();
            let known = idx.roots();
            let (mut moved, mut missing, mut survivors) = (Vec::new(), Vec::new(), Vec::new());
            for k in &known {
                let was = idx.node(k).and_then(|n| n.parent);
                match found.iter().find(|f| &f.pid == k) {
                    None => missing.push(k.clone()),
                    Some(f) if f.parent != was => moved.push(k.clone()),
                    Some(_) => survivors.push(k.clone()),
                }
            }
            (known, idx.nested_roots(), moved, missing, survivors)
        };
        // A root gone while Bunko was stopped may be a duplicate the reader merged
        // away: then the others hold everything it did, and it is not a root change.
        // The others are every root there is now, a new one included: the reader
        // merges into the oldest, which may be another device's root Bunko never saw.
        let holders: Vec<Pid> = survivors
            .iter()
            .cloned()
            .chain(
                found
                    .iter()
                    .map(|f| f.pid.clone())
                    .filter(|p| !known.contains(p)),
            )
            .collect();
        let vacated = moved.is_empty()
            && !missing.is_empty()
            && !holders.is_empty()
            && !self.confirmed
            && match self.vacated_by_listing(&missing, &holders).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::info!("feed: checking the remaining roots: {e}");
                    false
                }
            };
        let changed = !moved.is_empty() || !missing.is_empty();
        if changed && !vacated && !self.confirmed {
            // A root removed, renamed or moved (D19): wait for the root to be back
            // where it was (or for [`FeedHandle::confirm_suspect`]).
            if !self.root_suspect {
                tracing::warn!(
                    "feed: the library folder was removed, renamed or moved; nothing is removed until it is back"
                );
            }
            self.suspect = true;
            self.root_suspect = true;
            self.publish_state();
            // A look at the folder alone: it can be back soon.
            let d = self.core.cfg.suspect_relist.min(self.core.cfg.poll_active);
            self.idle(d).await;
            return Ok(());
        }
        let confirmed = std::mem::take(&mut self.confirmed);
        if self.root_suspect {
            self.root_suspect = false;
            self.suspect = !self.stash.is_empty() && !confirmed;
        }
        if confirmed {
            self.bypass = true;
            self.suspect = false;
        }
        if found.is_empty() && self.core.cfg.create_if_missing {
            found.push(self.core.backend.create_root(&folder).await?);
        }
        if found.is_empty() {
            if !known.is_empty() {
                let changes = self.core.index.lock().set_roots(&[])?;
                self.core.emit(&changes);
            }
            self.publish_state();
            let d = self.core.cfg.poll_idle;
            self.idle(d).await;
            return Ok(());
        }
        // A candidate never seen before (nested ones are already known).
        let extra = found
            .iter()
            .any(|f| !known.contains(&f.pid) && !nested.contains(&f.pid));
        // The same roots in another order (an index from before the canonical
        // order): the write root moves, nothing else does.
        let reordered = !changed
            && !extra
            && found
                .iter()
                .map(|f| &f.pid)
                .filter(|p| known.contains(p))
                .ne(known.iter());
        if reordered {
            let changes = self.core.index.lock().set_roots(&found)?;
            self.core.emit(&changes);
        }
        if changed || extra {
            let changes = self.core.index.lock().set_roots(&found)?;
            if vacated {
                // Its moved children come back under the others in the FULL_SYNC.
                tracing::info!(
                    roots = missing.len(),
                    "feed: a duplicate library root was merged away"
                );
                self.deferred.extend(changes);
            } else {
                self.core.emit(&changes);
            }
        }
        let pending = self
            .core
            .index
            .lock()
            .meta_get("full_sync_pending")
            .as_deref()
            == Some("1");
        if self.cursor.is_some() && !pending && !extra && !changed && !self.bypass {
            self.phase = Phase::Steady;
            self.rescan_due = true;
        } else {
            self.phase = Phase::FullSync;
        }
        Ok(())
    }

    /// Every indexed direct child of each `missing` root is in a `survivors` listing,
    /// by pid (moved there) or by NFC name (a superseded copy; a folder of that name
    /// is checked the same way one level down, so a same-named folder never hides
    /// what only the vanished one held). Bunko's status files do not count: it
    /// rewrites them into `roots()[0]`. Past [`VACATED_MAX_LISTINGS`] it answers no.
    async fn vacated_by_listing(&self, missing: &[Pid], survivors: &[Pid]) -> Result<bool, BErr> {
        let kids = |pids: &[Pid]| -> Vec<RNode> {
            let idx = self.core.index.lock();
            pids.iter().flat_map(|m| idx.nodes_under(m)).collect()
        };
        let mut work: Vec<(Vec<RNode>, Vec<Pid>)> = vec![(kids(missing), survivors.to_vec())];
        let mut listings = 0usize;
        while let Some((gone, holders)) = work.pop() {
            let mut pids: HashSet<Pid> = HashSet::new();
            let mut dirs: HashMap<String, Vec<Pid>> = HashMap::new();
            let mut files: HashSet<String> = HashSet::new();
            for h in &holders {
                listings += 1;
                if listings > VACATED_MAX_LISTINGS {
                    return Ok(false);
                }
                self.core
                    .backend
                    .list_dir(h, &mut |n| {
                        if n.trashed {
                            return;
                        }
                        if n.is_dir {
                            dirs.entry(nfc(&n.name_raw))
                                .or_default()
                                .push(n.pid.clone());
                        } else {
                            files.insert(nfc(&n.name_raw));
                        }
                        pids.insert(n.pid);
                    })
                    .await?;
            }
            for k in gone {
                let name = nfc(&k.name_raw);
                if pids.contains(&k.pid) || (!k.is_dir && CONTROL_FILES.contains(&name.as_str())) {
                    continue;
                }
                if !k.is_dir && files.contains(&name) {
                    continue;
                }
                match dirs.get(&name) {
                    Some(same) if k.is_dir => {
                        work.push((kids(std::slice::from_ref(&k.pid)), same.clone()))
                    }
                    _ => return Ok(false),
                }
            }
        }
        Ok(true)
    }

    // ---- FULL_SYNC --------------------------------------------------------------

    async fn full_sync(&mut self) -> Result<(), Fail> {
        let mode = if self.bypass {
            SyncMode::Apply
        } else if self.suspect {
            SyncMode::Relist
        } else {
            SyncMode::Normal
        };
        self.sync_done = 0;
        self.publish_state();
        let start = self.core.backend.start_cursor().await?;
        let (generation, roots) = {
            let idx = self.core.index.lock();
            let g = idx.bump_generation()?;
            idx.meta_set("full_sync_pending", "1")?;
            (g, idx.roots())
        };
        if roots.is_empty() {
            self.phase = Phase::Locate;
            return Ok(());
        }
        let show = mode != SyncMode::Relist && self.failures < OFFLINE_AFTER;
        let chunk = self.core.cfg.chunk.max(1);
        let mut buf: Vec<RNode> = Vec::with_capacity(chunk);
        let mut err: Option<rusqlite::Error> = None;
        let mut done = 0u64;
        let listed = {
            let core = &self.core;
            let mut sink = |n: RNode| {
                if err.is_some() {
                    return;
                }
                buf.push(n);
                done += 1;
                if buf.len() >= chunk
                    && let Err(e) = core.ingest(&mut buf, generation)
                {
                    err = Some(e);
                }
                // Listing can take minutes per index transaction. Publish the
                // counts independently of the database batch size.
                if show && (done == 1 || done.is_multiple_of(32) || buf.is_empty()) {
                    core.state_tx
                        .send_replace(EngineState::FullSync { done, total: None });
                }
            };
            core.backend.list_all(&roots, &mut sink).await
        };
        match listed {
            Ok(()) => {}
            Err(BErr::NotFound) => {
                // A root vanished under the listing.
                self.phase = Phase::Locate;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
        if let Some(e) = err {
            return Err(e.into());
        }
        self.core.ingest(&mut buf, generation)?;
        self.sync_done = done;
        if show {
            self.publish_state();
        }

        let fstate = self.core.fstate.clone();
        let (stale, kept, visible, total) = {
            let idx = self.core.index.lock();
            let (kept, stale): (Vec<Pid>, Vec<Pid>) = idx
                .stale_pids(generation)
                .into_iter()
                .partition(|p| fstate.keep_on_sweep(p));
            // Unplaced leftovers (children of a removed folder) leave silently, and so
            // does a stale copy whose path another node keeps.
            // What the sweep keeps for now is missing too, and the next look for changes
            // removes it: the two together are one loss.
            let counted = if stale.is_empty() { &[][..] } else { &kept[..] };
            let missing = stale.iter().chain(counted).cloned().collect();
            let visible = idx.visible_loss(&missing);
            (stale, kept, visible, idx.node_count())
        };
        let mut set: BTreeSet<Pid> = stale.iter().cloned().collect();
        let apply = match mode {
            SyncMode::Apply => true,
            SyncMode::Normal => !self.core.trips(visible, total),
            SyncMode::Relist if set.is_empty() => {
                // What is held back can be missing here too and still not be swept, as Bunko
                // wrote it a while ago only. That is no agreement on nothing: let go, it
                // would be held back again by the next poll.
                set.extend(kept.into_iter().filter(|p| self.stash.contains(p)));
                set.is_empty() && self.prev_relist.as_ref() == Some(&set)
            }
            SyncMode::Relist => self.prev_relist.as_ref() == Some(&set),
        };
        if apply && self.core.caps.path_ids {
            self.core
                .confirm_sweep(&stale.iter().cloned().collect())
                .await?;
        }
        self.ok();
        let mut out = Vec::new();
        {
            let idx = self.core.index.lock();
            let tx = idx.begin()?;
            if apply && !stale.is_empty() {
                let dels = self.core.plan_deletes(&idx, &stale, &[], false);
                self.core.apply_deletes(&idx, &tx, &dels, false, &mut out)?;
            }
            // Ends the generation; with nothing applied, everything stale stays.
            idx.sweep_older_than(&tx, generation, &|p| !apply || fstate.keep_on_sweep(p))?;
            let stash = if apply { BTreeSet::new() } else { set.clone() };
            stash_save(&idx, &stash)?;
            idx.meta_set("cursor", &start.0)?;
            idx.meta_set("full_sync_pending", "0")?;
            tx.commit()?;
        }
        self.core.emit(&out);
        let deferred = std::mem::take(&mut self.deferred);
        if !deferred.is_empty() {
            let gone: Vec<IndexChange> = {
                let idx = self.core.index.lock();
                deferred
                    .into_iter()
                    .filter(|c| match c {
                        IndexChange::Removed { rel, .. } => idx.lookup(rel).is_none(),
                        _ => true,
                    })
                    .collect()
            };
            self.core.emit(&gone);
        }
        self.core.drain_hooks();
        if apply {
            self.stash.clear();
            self.suspect = false;
            self.prev_relist = None;
            self.next_relist = None;
            self.window.clear();
        } else {
            if !self.suspect {
                tracing::warn!(
                    removals = set.len(),
                    total,
                    "feed: a full listing would remove too much; holding (D19)"
                );
            }
            self.stash = set.clone();
            self.suspect = true;
            self.prev_relist = Some(set);
            self.next_relist = Some(Instant::now() + self.core.cfg.suspect_relist);
        }
        self.publish_stash();
        self.bypass = false;
        self.core.own.tell_all();
        self.cursor = Some(start);
        self.phase = Phase::Steady;
        self.rescan_due = true;
        Ok(())
    }

    // ---- STEADY -----------------------------------------------------------------

    async fn steady(&mut self) -> Result<(), Fail> {
        if self.rescan_due {
            self.rescan_due = false;
            self.core.sinks.emit(&[WatchEvent::Rescan]);
        }
        if std::mem::take(&mut self.confirmed) && self.suspect && !self.root_suspect {
            let gate = self.core.commit_gate.clone().write_owned().await;
            self.apply_confirm(gate)?;
        }
        self.publish_state();
        loop {
            let Some(cur) = self.cursor.clone() else {
                self.phase = Phase::FullSync;
                return Ok(());
            };
            self.core.tell_held(&self.stash)?;
            let stamp = self.core.own.open();
            let page = self.core.backend.changes(&cur).await?;
            #[cfg(feature = "testing")]
            if let ChangePage::Page { items, .. } = &page {
                let hook = self.core.page_hook.lock().clone();
                if let Some(h) = hook {
                    h(items);
                }
            }
            match page {
                ChangePage::CursorLost => {
                    self.core.own.close();
                    tracing::info!("feed: change cursor lost; full resync");
                    self.phase = Phase::FullSync;
                    return Ok(());
                }
                ChangePage::Page { items, next, more } => {
                    let items = self.expand_new_dirs(items).await?;
                    // An own write in flight may already be in this page: its
                    // commit first (the commit window), so its echo is exact.
                    let mut gate = Some(self.core.commit_gate.clone().write_owned().await);
                    let mut items: Vec<(ChangeItem, u64)> =
                        items.into_iter().map(|i| (i, stamp)).collect();
                    let mut rounds = 0;
                    loop {
                        let check = rounds < RESTAT_ROUNDS;
                        let stale = self.apply_batch(&items, &next, &mut gate, check)?;
                        if stale.is_empty() {
                            break;
                        }
                        rounds += 1;
                        self.restat(&mut items, &stale).await?;
                    }
                    self.core.own.close();
                    self.ok();
                    self.publish_state();
                    if self.phase != Phase::Steady {
                        return Ok(());
                    }
                    if !more {
                        break;
                    }
                }
            }
        }
        self.core.expire_tombstones(self.grace())?;
        if self.suspect && self.next_relist.is_some_and(|t| Instant::now() >= t) {
            self.phase = Phase::FullSync;
            return Ok(());
        }
        let wait = self.next_wait();
        if self.core.caps.push {
            let Some(cur) = self.cursor.clone() else {
                return Ok(());
            };
            let due = self.rested();
            let r = {
                let core = &self.core;
                tokio::select! {
                    r = core.backend.wait_change(&cur, wait) => Ok(r),
                    c = woken(&mut self.rx, &core.asked, due) => Err(c),
                }
            };
            match r {
                Ok(r) => r?,
                Err(c) => self.on_ctl(c),
            }
        } else {
            self.idle(wait).await;
        }
        Ok(())
    }

    /// Folders that appeared inside the tree with an unknown pid may have been moved
    /// in with their contents (which the feed does not repeat): list them and add
    /// their subtrees to the page.
    async fn expand_new_dirs(
        &mut self,
        mut items: Vec<ChangeItem>,
    ) -> Result<Vec<ChangeItem>, Fail> {
        if self.core.caps.path_ids {
            return Ok(items);
        }
        let new_dirs: Vec<Pid> = {
            let idx = self.core.index.lock();
            let fresh: HashSet<&str> = items
                .iter()
                .filter_map(|i| match i {
                    ChangeItem::Upsert(n)
                        if n.is_dir && !n.trashed && idx.node(&n.pid).is_none() =>
                    {
                        Some(n.pid.as_str())
                    }
                    _ => None,
                })
                .collect();
            let mut out: Vec<Pid> = Vec::new();
            for i in &items {
                if let ChangeItem::Upsert(n) = i
                    && fresh.contains(n.pid.as_str())
                    && let Some(p) = n.parent.as_deref()
                    && !fresh.contains(p)
                    && idx.node(p).is_some()
                    && !out.contains(&n.pid)
                {
                    out.push(n.pid.clone());
                }
            }
            out
        };
        for d in new_dirs {
            let mut found = Vec::new();
            match self
                .core
                .backend
                .list_all(std::slice::from_ref(&d), &mut |n| found.push(n))
                .await
            {
                Ok(()) => items.extend(found.into_iter().map(ChangeItem::Upsert)),
                Err(BErr::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(items)
    }

    /// Read the nodes at `which` again, each answer in place of its page item and
    /// stamped with when its read began (module docs, "Own writes after a page was
    /// cut").
    async fn restat(&self, items: &mut [(ChangeItem, u64)], which: &[usize]) -> Result<(), Fail> {
        for &i in which {
            let pid = pid_of(&items[i].0);
            let stamp = self.core.own.stamp();
            let now = match self.core.backend.stat(&pid).await {
                Ok(Some(n)) => ChangeItem::Upsert(n),
                Ok(None) | Err(BErr::NotFound) => ChangeItem::Removed { pid },
                Err(e) => return Err(e.into()),
            };
            items[i] = (now, stamp);
        }
        Ok(())
    }

    /// Apply one change page and its cursor in one transaction, under the commit
    /// window's exclusive side (`gate`, released before events and hooks go out).
    /// Each item comes with the stamp of when it was read. With `check`, a page that
    /// holds items it cannot trust over an own write ([`Core::untrusted`]) applies
    /// nothing and returns their positions, to be read again.
    fn apply_batch(
        &mut self,
        items: &[(ChangeItem, u64)],
        next: &Cursor,
        gate: &mut Option<OwnedRwLockWriteGuard<()>>,
        check: bool,
    ) -> Result<Vec<usize>, Fail> {
        let mut last: HashMap<Pid, usize> = HashMap::new();
        for (i, (it, _)) in items.iter().enumerate() {
            last.insert(pid_of(it), i);
        }
        let now = Instant::now();
        let window = self.core.cfg.suspect_window;
        while self
            .window
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > window)
        {
            self.window.pop_front();
        }
        let in_window: u64 = self.window.iter().map(|(_, n)| n).sum();
        let mut out = Vec::new();
        let mut root_changed = false;
        // A folder named like the root outside the tree: another device's own root
        // (a duplicate to merge), or one the user moved there. LOCATE_ROOTS takes it
        // in, as it would have at startup.
        let mut root_found = false;
        // A change that was not Bunko's own write: a reader writing to the provider
        // directly, which keeps the poll cadence active (§5.3).
        let mut foreign = false;
        let mut restashed = false;
        let (stashed, counted) = {
            let core = &self.core;
            let idx = core.index.lock();
            let roots: HashSet<Pid> = idx.roots().into_iter().collect();
            let nested: HashSet<Pid> = idx.nested_roots().into_iter().collect();
            let generation = idx.generation();
            // The root's name as its node shows it.
            let folder = nfc(mark(core.cfg.folder.as_bytes()).as_bytes());
            if check {
                // Under the index lock, as an own write's index rewrite is: one that
                // is not noted yet lands after this page.
                let stale: Vec<usize> = items
                    .iter()
                    .enumerate()
                    .filter(|(i, (it, stamp))| {
                        last.get(&pid_of(it)) == Some(i) && core.untrusted(&idx, it, *stamp)
                    })
                    .map(|(i, _)| i)
                    .collect();
                if !stale.is_empty() {
                    return Ok(stale);
                }
            }
            let tx = idx.begin()?;
            let mut deletes: Vec<Pid> = Vec::new();
            // Root members removed (or trashed) in this page, judged once the page's
            // moves are in.
            let mut root_removed: Vec<Pid> = Vec::new();
            for (i, (it, _)) in items.iter().enumerate() {
                let pid = pid_of(it);
                if last.get(&pid) != Some(&i) {
                    continue; // a later item for this pid wins
                }
                if roots.contains(&pid) {
                    match it {
                        ChangeItem::Upsert(n)
                            if !n.trashed
                                && nfc(&n.name_raw) == folder
                                && idx.node(&pid).and_then(|o| o.parent) == n.parent =>
                        {
                            idx.upsert(&tx, n, generation, core.caps.mtime_granularity_ns)?;
                        }
                        ChangeItem::Removed { .. } => root_removed.push(pid),
                        ChangeItem::Upsert(n) if n.trashed => root_removed.push(pid),
                        _ => root_changed = true,
                    }
                    continue;
                }
                match it {
                    ChangeItem::Removed { pid } => deletes.push(pid.clone()),
                    ChangeItem::Upsert(n) if n.trashed => deletes.push(n.pid.clone()),
                    ChangeItem::Upsert(n) => {
                        if n.is_dir
                            && !nested.contains(&n.pid)
                            && nfc(&n.name_raw) == folder
                            && n.parent
                                .as_deref()
                                .and_then(|p| idx.entry_by_pid(p))
                                .is_none()
                        {
                            root_found = true;
                        }
                        restashed |= self.stash.remove(&n.pid);
                        foreign |= core.apply_upsert(&idx, &tx, n, generation, &mut out)?;
                    }
                }
            }
            if !root_removed.is_empty() {
                // A merge empties a duplicate root, then removes it: our own trash,
                // or a member left holding nothing of its own, goes quietly while
                // another root stays. Anything else is a root change (D19).
                let removing: HashSet<Pid> = deletes.iter().chain(&root_removed).cloned().collect();
                for r in root_removed {
                    let own = idx
                        .node(&r)
                        .is_some_and(|n| core.fstate.is_own_delete(&r, &n.cver));
                    if own || idx.root_vacated(&r, &removing) {
                        deletes.push(r);
                    } else {
                        root_changed = true;
                    }
                }
            }
            let dels = core.plan_deletes(&idx, &deletes, &out, core.caps.path_ids);
            foreign |= dels.iter().any(|d| {
                !d.echo && !dels[d.top].echo && d.path.as_ref().is_some_and(|p| !is_control_file(p))
            });
            let count = Core::<B>::removal_count(&dels);
            let total = idx.node_count();
            // A root change holds everything that came with it (on path-id providers
            // a root rename also removes every old descendant pid).
            let hold = self.suspect
                || root_changed
                || (!self.bypass && core.trips(in_window + count, total));
            let stashed = core.apply_deletes(&idx, &tx, &dels, hold, &mut out)?;
            if !stashed.is_empty() {
                let mut all = self.stash.clone();
                all.extend(stashed.iter().cloned());
                stash_save(&idx, &all)?;
            } else if self.suspect {
                stash_save(&idx, &self.stash)?;
            }
            idx.meta_set("cursor", &next.0)?;
            tx.commit()?;
            (stashed, if hold { 0 } else { count })
        };
        drop(gate.take());
        self.cursor = Some(next.clone());
        if foreign {
            let now = self.core.clock.now_ms();
            self.core.signals.note(Activity::Reader, now);
        }
        if counted > 0 {
            self.window.push_back((now, counted));
        }
        if !stashed.is_empty() {
            if !self.suspect {
                tracing::warn!(
                    removals = stashed.len(),
                    "feed: too many cloud removals at once; holding (D19)"
                );
                self.prev_relist = None;
                self.next_relist = Some(now + self.core.cfg.suspect_relist);
            }
            self.suspect = true;
            self.stash.extend(stashed);
            restashed = true;
        }
        if restashed {
            self.publish_stash();
        }
        self.core.emit(&out);
        self.core.drain_hooks();
        if root_changed || root_found {
            self.phase = Phase::Locate;
        }
        Ok(Vec::new())
    }

    /// The admin confirmed: apply the stashed removals (under the commit window's
    /// exclusive side, as a page is).
    fn apply_confirm(&mut self, gate: OwnedRwLockWriteGuard<()>) -> Result<(), Fail> {
        let pids: Vec<Pid> = self.stash.iter().cloned().collect();
        let mut out = Vec::new();
        {
            let idx = self.core.index.lock();
            let tx = idx.begin()?;
            let dels = self.core.plan_deletes(&idx, &pids, &[], false);
            self.core.apply_deletes(&idx, &tx, &dels, false, &mut out)?;
            stash_save(&idx, &BTreeSet::new())?;
            tx.commit()?;
        }
        drop(gate);
        self.stash.clear();
        self.publish_stash();
        self.suspect = false;
        self.prev_relist = None;
        self.next_relist = None;
        self.window.clear();
        self.core.emit(&out);
        self.core.drain_hooks();
        Ok(())
    }
}
