//! The automatic case merge (spec §5.9 "The merge (owner decision)", §13).
//!
//! A library is case-insensitive and case-preserving on every host (owner rule), but
//! Drive, MEGA and case-sensitive WebDAV hosts can hold `Kingdom/` beside `kingdom/`.
//! Bunko merges such variants by itself, into the oldest spelling:
//!
//! - **Winner:** the oldest `created_ms`, then the smallest pid
//!   ([`Index::variants`](crate::index::Index::variants)); an entry with several
//!   members (NFC-equal folders) has its oldest member's age, and the move target is
//!   that member node. PathCase resolves a folded request to the same winner through
//!   `case_winner`.
//! - **When:** a [`CaseMergePolicy`] is installed (the server's), the lease is held
//!   (the Deferred gate is open), health is `Online` (STEADY, not `Suspect`, not in
//!   standby), first adoption is done, neither variant changed (an event, a pending op)
//!   for `quiet_s`, and the policy reports no OCR claim, spool or upgrade under either.
//!   While a merge journal group is open, [`RemoteStore::merge_busy`] answers true for
//!   its paths: the scheduler claims nothing there and the census skips them.
//! - **Plan:** from a direct `list_dir` of every member node of both entries, never the
//!   index alone. Children merge as volume groups (`<stem>.cbz` with its sidecars,
//!   layers and cover), paired by folded stem; folders merge recursively. Identical
//!   archives keep the winner's; a loser-only sidecar, layer or cover moves in under
//!   the winner's stem; an unstamped layer whose id is taken moves in as `-2`, `-3`;
//!   differing main sidecars keep the one [`CaseMergePolicy::prefer_main`] picks and
//!   the other goes to the provider's trash, with no copy kept (owner decision,
//!   2026-11-01; the loser's picked main replaces the winner's in place, and where the
//!   provider's replace makes a new node the old one is trashed); differing
//!   archives, a stamped layer that differs, or a file against a folder leave the
//!   whole group in the loser as a `case-merge-blocked` conflict. A loser
//!   `series.json` is ingested as a submission into the winner's series key, as its
//!   facts only ([`crate::submissions`]), then trashed. Of two OCR queue files of a series
//!   one stays, in the winner: the one readers go by ([`RemoteStore::pair_queue_files`]). A
//!   loser recreated too often stops being merged ([`RECREATE_LIMIT`]).
//! - **Durability:** each merge is one journal group: a `merge_group` row in
//!   `state.sqlite` and its steps as outbox ops (origin `Admin`, `Deferred`,
//!   `group_id`), which the outbox worker never runs. A group resumes after a crash,
//!   only once the gate (the lease fence) is open again, and pauses while the store is
//!   not `Online` (a `Suspect` mid-merge included).
//! - **Commits:** a move or trash rewrites its ledger row and the index at COMMITTED
//!   (the outbox's own `commit_move`/`commit_trash`), so the feed's echo is exact: no
//!   hooks run twice and nothing counts toward D19. Each step holds the commit window
//!   from its provider call through COMMITTED, so a feed poll that lands in between
//!   (MEGA's push wakes the feed at once) waits for the ledger row. The DB hooks run once per file
//!   ([`CloudHooks::merged`](crate::CloudHooks::merged) for a move,
//!   [`CloudHooks::removed`](crate::CloudHooks::removed) for a trashed loser file).
//! - **The copy that stays:** a file is trashed because another one stays (`Stay`), and
//!   right before each trash the merge looks at that one. Gone, elsewhere, another
//!   version, or no answer that settles it: the file is kept, the rest of the group is
//!   dropped, and a later pass plans from what is there. The same when what is to go is
//!   another kind than planned (where the id is the path, a folder can take a file's
//!   place, or a file a folder's). A move looks at its target folder the same way: into a
//!   folder in the bin, a file would go to the bin too.
//! - **Finishing:** an emptied losing member node is trashed only once the storage says
//!   that nothing is in it ([`Backend::contents`]), asked again as the last call before the
//!   trash. Junk ([`crate::names::junk_after`]) goes with it, junk that is still young makes
//!   the folder wait for a later pass, and what Bunko lists is planned again. A folder that
//!   holds anything else (what no listing shows) is **set aside**: it is renamed in its place
//!   to `<name> (not merged)`, so it is no variant any more and keeps what is in it. That
//!   counts as a move ([`RECREATE_LIMIT`]). Where the storage refuses the rename the folder
//!   stays, and a conflict without copies to choose from says why.
//! - **Closing:** a group is audited ([`CaseMergePolicy::audit`]) before it closes;
//!   its row turns `done` and its paths stop being busy at once. Whoever sees a merge
//!   finished, by either, finds its audit record.
//!
//! ## Duplicates (D5 rev.)
//!
//! Drive and MEGA also hold two folders of one exact name in one parent (two
//! `mokuro-reader` roots, two copies of a series). Bunko runs Mokuro Reader's own merge
//! (#308) on the same journal, so whichever of the two gets there first, the cloud
//! ends the same ([`crate::index::Index::dup_member_groups`]):
//!
//! - **Groups:** folder nodes of one exact spelling (as the reader compares names, so
//!   NFC-equal spellings never merge) under one parent node; the canonical member
//!   is the oldest, then the smallest pid (the root's: [`Index::roots`] order, top-level
//!   first). Roots under different parents never merge. Groups merge pass by pass, the
//!   shallowest level first.
//! - **When:** the case merge's conditions (lease, `Online`, adoption, `quiet_s` on the
//!   folder's direct children, no OCR on what moves), with `storage.library.dedup` on
//!   and a provider that allows duplicate names. A folder merged
//!   [`DEDUP_RECREATE_LIMIT`] times in a day is left alone (`dup-recreated`). A group
//!   that moved and trashed nothing waits for a change in its scope (any origin), and
//!   a re-plan identical to its plan, in any listing order, journals nothing
//!   (`Plan::fingerprint`), unless a look ended it: what the look saw may pass.
//! - **Plan:** per other member, fresh listings of it and the canonical one. An item
//!   with no counterpart moves in; a folder, or a keep-both file
//!   ([`crate::names::dedup_keeps_both`]), moves in beside its name; of two files the
//!   strictly newer write stays and the other goes to the trash (a tie or an unknown
//!   time: the canonical copy), a losing `series.json` submitted first (D18; its facts
//!   only, [`crate::submissions`]; trashed even when refused, as the reader does). A
//!   member is trashed only once a listing shows it empty.
//! - **Paths never change:** every node stays at its library path, so no step runs a DB
//!   hook or announces a removal, and D19 never counts one.
//!
//! [`Index::roots`]: crate::index::Index::roots
//!
//! One std thread (`bunko-store-merge`) runs the passes: planning reads file bytes
//! through the store's blocking content methods, which never run on the store runtime.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bunko_core::sidecar_names::{self, LayerClass, SidecarClass, strip_suffix_folded};
use bunko_store::{Durability, Health, LibraryStore, Mode, Origin, WatchEvent};
use parking_lot::{Condvar, Mutex};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::OwnedRwLockReadGuard;

use crate::backend::{BErr, Backend, OpCtx, Pid, RNode, Unlisted, UploadSource, UploadTarget};
use crate::cache::{SMALL_MAX, now_ms};
use crate::governor::{self, ApiClass};
use crate::index::{Entry, Index, ROOT_EID, RelPath};
use crate::names::{
    CONTROL_FILES, dedup_keeps_both, fold, is_folder_litter, is_series_queue_path, mark, nfc,
    unmark,
};
use crate::outbox::{Crash, Op, OpKind, OpState, Proof, unseen_in};
use crate::state::{Conflict, ConflictRow, random_id};
use crate::store::{RemoteStore, Ver, berr_to_io};

/// After this many finished merges of one losing spelling within [`RECREATE_WINDOW`]
/// (the first and three recreations), a further recreation is not merged: the reader
/// keeps making the folder again, and a `case-merge-blocked` conflict says so.
pub const RECREATE_LIMIT: u64 = 4;
/// The recreate-loop guard's window (24 h).
pub const RECREATE_WINDOW: Duration = Duration::from_secs(24 * 3600);
/// How long store events are remembered for the quiet check and the re-plan memo.
const EVENT_RETAIN: Duration = Duration::from_secs(3600);
const EVENT_CAP: usize = 100_000;
/// How long a look at a folder above a step's file counts for the group's next steps
/// (well below the feed's shortest poll).
const LOOK_KEEP: Duration = Duration::from_secs(10);
/// How often in a row a storage may fail to rename a folder it answers for, before the
/// folder stays as it is ([`RemoteStore::set_aside`]).
const ASIDE_TRIES: u32 = 3;
/// `<name> (not merged)`, then `<name> (not merged 2)` up to this number.
const ASIDE_MAX: u32 = 9;
/// After this many merge intervals in which a set of folders could not be planned, for the
/// same reason every time, an entry says so ([`RemoteStore::deferred`]).
const DEFERRED_PASSES: u32 = 3;
/// How that entry begins.
const DEFERRED: &str = "Bunko could not look into this folder and the one it would be merged with";
/// The detail of the recreate-loop guard's conflict.
pub const RECREATING: &str = "Mokuro Reader keeps recreating this folder";
/// The detail of a file against a folder.
pub(crate) const FILE_VS_FOLDER: &str = "a file and a folder whose names differ only in case";
/// After this many finished duplicate merges of one folder within [`RECREATE_WINDOW`],
/// its duplicates are left alone (a `dup-recreated` conflict says so).
pub const DEDUP_RECREATE_LIMIT: u64 = 10;
/// The detail of the duplicate merge's recreate-loop conflict.
pub const DUP_RECREATING: &str = "duplicate folders keep reappearing";

// ---- the server's side ------------------------------------------------------------

/// Which of two differing main sidecars a merge keeps ([`CaseMergePolicy::prefer_main`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeChoice {
    /// The first (the winner's).
    A,
    /// The second (the loser's).
    B,
    /// Neither, or both, match the primary recipe, or upgrades are off: the volume
    /// group stays in the losing spelling (`case-merge-blocked`).
    Block,
}

/// The admin's answer to a `case-merge-blocked` conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveChoice {
    /// Keep the losing spelling's copy (`this`): the winner's goes to the trash, and
    /// the next merge pass moves this one in.
    KeepThis,
    /// Keep the winner's copy (`that`): the losing spelling's goes to the trash.
    KeepThat,
}

impl ResolveChoice {
    /// `this` / `that` (the admin API's words).
    pub fn parse(s: &str) -> Option<ResolveChoice> {
        match s {
            "this" => Some(ResolveChoice::KeepThis),
            "that" => Some(ResolveChoice::KeepThat),
            _ => None,
        }
    }
}

/// What a case merge needs from the server (installed with
/// [`RemoteStore::set_case_merge_policy`]; no merge runs before).
pub trait CaseMergePolicy: Send + Sync {
    /// Two differing main sidecars beside identical archives (`a` the winner's, `b`
    /// the loser's, both store paths): the one whose recipe matches the primary
    /// row's output-affecting recipe (`Recipe::matches`, not `Verdict::Current`).
    /// `Block` when `ocr.upgrade.enabled` is off, or neither or both match.
    fn prefer_main(&self, a: &Path, b: &Path) -> MergeChoice;
    /// A layer id Bunko never stamps (`edit*`, `curated*`): on a collision with
    /// different content it moves in under the next free id (`-2`, `-3`).
    fn is_unstamped_layer(&self, id: &str) -> bool {
        is_unstamped_layer_id(id)
    }
    /// A variant set the merge leaves alone: `dir` is its parent folder as spelled
    /// (store segments), `key` the folded name the variants share. The server keeps
    /// its per-user tree (a cloud root owner's `history/`) out of case merges.
    fn excluded(&self, _dir: &[String], _key: &str) -> bool {
        false
    }
    /// An OCR claim is running or spooling, or an upgrade is being judged or
    /// swapped, for the volume at `path` or any volume under it.
    fn busy(&self, _path: &Path) -> bool {
        false
    }
    /// A merge group finished (the audit record, as it reads once `done`). Called
    /// before the group shows `done`; a crash in between calls it again on resume.
    fn audit(&self, _merge: &MergeRecord) {}
}

/// `edit`, `curated` and their `-<n>` copies: layers whose content shows a human,
/// never Bunko's model output (D4, D27). Read on the folded id, like every layer id
/// (sidecar names rule 2).
pub fn is_unstamped_layer_id(id: &str) -> bool {
    matches!(
        sidecar_names::layer_class(strip_counter(id)),
        LayerClass::Personal | LayerClass::Curated
    )
}

/// `curated` of `curated-3`; `id` itself when it has no `-<n>` counter.
fn strip_counter(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((b, n)) if !b.is_empty() && !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => {
            b
        }
        _ => id,
    }
}

/// One merge group, as the admin panel's "Recent merges" lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeRecord {
    pub id: String,
    /// The folder the variants are in (library path; empty: the root).
    pub parent: String,
    /// The winning spelling (library path).
    pub winner: String,
    pub losers: Vec<String>,
    /// `auto`, or `admin` (Keep this / that copy).
    pub origin: String,
    /// `open` (running or paused) or `done`.
    pub state: String,
    /// Unix ms.
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub moved: u64,
    pub trashed: u64,
    pub blocked: u64,
}

// ---- scopes, events ---------------------------------------------------------------

/// The paths one variant set covers, folded: a folder's subtree, or (same-folder file
/// variants) the files of one folded stem, or (a duplicate set, `shallow`) the direct
/// children of one folder, whose nodes are all a duplicate merge moves.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Scope {
    dir: Vec<String>,
    key: String,
    stem: bool,
    #[serde(default)]
    shallow: bool,
}

impl Scope {
    /// A duplicate set's scope: the direct children of the folder at `path` (the
    /// root: `dir` and `key` empty).
    fn dup(path: &RelPath) -> Scope {
        Scope {
            dir: folded(&parent_of(path)),
            key: path.segments().last().map(|s| fold(s)).unwrap_or_default(),
            stem: false,
            shallow: true,
        }
    }

    fn covers(&self, segs: &[String]) -> bool {
        if self.shallow {
            if self.key.is_empty() {
                // Bunko's own status files are written into the canonical root, never
                // moved by a merge: their writes leave the root's set quiet.
                return segs.len() == 1 && !CONTROL_FILES.contains(&segs[0].as_str());
            }
            return segs.len() == self.dir.len() + 2
                && segs[..self.dir.len()] == self.dir[..]
                && segs[self.dir.len()] == self.key;
        }
        if segs.len() <= self.dir.len() || segs[..self.dir.len()] != self.dir[..] {
            return false;
        }
        let name = &segs[self.dir.len()];
        if self.stem {
            segs.len() == self.dir.len() + 1
                && (*name == self.key || name.starts_with(&format!("{}.", self.key)))
        } else {
            *name == self.key
        }
    }

    fn json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

fn folded(rel: &RelPath) -> Vec<String> {
    rel.segments().iter().map(|s| fold(s)).collect()
}

fn parent_of(rel: &RelPath) -> RelPath {
    let s = rel.segments();
    RelPath::from_segments(s[..s.len().saturating_sub(1)].iter().cloned()).unwrap_or_default()
}

fn last_name(rel: &RelPath) -> &str {
    rel.segments().last().map_or("", String::as_str)
}

/// The `n`th name for a set-aside folder that the storage calls `name` (as shown): the
/// ending goes on the storage's own name, and one it has already is not kept.
fn aside_name(name: &str, n: u32) -> String {
    let bare = name
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" (not merged"))
        .filter(|(bare, n)| {
            let n = n.strip_prefix(' ').unwrap_or(n).as_bytes();
            !bare.is_empty() && matches!(n, [] | [b'2'..=b'9'])
        })
        .map_or(name, |(bare, _)| bare);
    let mut raw = unmark(bare).unwrap_or_else(|| bare.as_bytes().to_vec());
    raw.extend_from_slice(
        match n {
            1 => " (not merged)".to_string(),
            n => format!(" (not merged {n})"),
        }
        .as_bytes(),
    );
    mark(&raw)
}

/// The library path of a node the index has placed.
fn path_in(idx: &Index, pid: &str) -> Option<RelPath> {
    idx.entry_by_pid(pid).and_then(|e| idx.path_of(e.eid))
}

/// Whether the provider has `now` where the index has `indexed`: folder, name, kind.
fn same_place(indexed: &RNode, now: &RNode) -> bool {
    !now.trashed
        && now.is_dir == indexed.is_dir
        && now.parent == indexed.parent
        && nfc(&now.name_raw) == nfc(&indexed.name_raw)
}

/// Why a scope is not planned again yet.
#[derive(Debug, Clone)]
struct Memo {
    /// As of when: a store event in the scope after this plans it again.
    at: Instant,
    /// Until when (`at` + [`EVENT_RETAIN`]: events are only remembered that long).
    until: Instant,
    /// The plan ([`Plan::fingerprint`]) of a group that made no progress. Planned the
    /// same again, it would make none again: it journals nothing, and is memoized anew.
    idle: Option<String>,
}

impl Memo {
    fn new(at: Instant, idle: Option<String>) -> Memo {
        Memo {
            at,
            until: at + EVENT_RETAIN,
            idle,
        }
    }
}

/// What a group was made from: its scope, when it was planned, and its plan
/// ([`Plan::fingerprint`]).
struct Made {
    scope: Scope,
    planned: Instant,
    print: String,
}

/// The merge's shared state: the policy, open scopes, recent events, the thread.
pub(crate) struct MergeState {
    policy: Mutex<Option<Arc<dyn CaseMergePolicy>>>,
    /// Scopes a merge works on (`Some(group)`), or is checking (`None`). A group's
    /// `merge_group` row changes state while this is held ([`MergeState::open_group`],
    /// [`MergeState::close_group`]): a caller that sees a group `open` finds its
    /// scope busy, one that sees it `done` (or its scope no longer busy) finds it
    /// closed. The order is this, then the state db, never the other way.
    busy: Mutex<Vec<(Option<String>, Scope)>>,
    events: Mutex<VecDeque<(Instant, Vec<String>)>>,
    /// Scopes planned with nothing to do (only blocks), or whose group made no
    /// progress, and when ([`Memo`]).
    memo: Mutex<HashMap<Scope, Memo>>,
    /// This run's groups that wait for a later pass, by id: they are memoized once they end.
    paused: Mutex<HashMap<String, Made>>,
    /// Folder sets that could not be planned, why, and since when for that reason.
    deferred: Mutex<HashMap<Scope, (Defer, Instant)>>,
    /// The folders above the running group's files as the provider answered for them, and
    /// when ([`LOOK_KEEP`]). Forgotten whenever a group starts or goes on.
    above: Mutex<HashMap<Pid, (Instant, RNode)>>,
    started: Instant,
    quiet: Duration,
    interval: Duration,
    woken: Mutex<bool>,
    cv: Condvar,
    stop: AtomicBool,
    root: PathBuf,
    /// Held while a group and its steps are journaled, and while a pass lists the
    /// open groups: a pass never runs (and closes) a group whose steps are still
    /// being written. An admin resolve journals on the caller's thread.
    journal: Mutex<()>,
}

impl MergeState {
    pub(crate) fn new(root: PathBuf, quiet: Duration, interval: Duration) -> MergeState {
        MergeState {
            policy: Mutex::new(None),
            busy: Mutex::new(Vec::new()),
            events: Mutex::new(VecDeque::new()),
            memo: Mutex::new(HashMap::new()),
            paused: Mutex::new(HashMap::new()),
            deferred: Mutex::new(HashMap::new()),
            above: Mutex::new(HashMap::new()),
            started: Instant::now(),
            quiet,
            interval,
            woken: Mutex::new(false),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            root,
            journal: Mutex::new(()),
        }
    }

    /// Record a store event (any change, the store's own included).
    pub(crate) fn note(&self, ev: &WatchEvent) {
        let Some(p) = ev.path() else { return };
        let Ok(rest) = p.strip_prefix(&self.root) else {
            return;
        };
        let segs: Vec<String> = rest
            .components()
            .filter_map(|c| c.as_os_str().to_str().map(fold))
            .collect();
        // A series' OCR queue file (queue file v2) is Bunko's own status file, rewritten
        // as jobs start and end and regenerated after any merge: its writes leave the
        // series quiet, as the root's status files leave the root.
        if segs.len() >= 2
            && segs
                .last()
                .is_some_and(|n| *n == fold(crate::names::SERIES_QUEUE_FILE))
        {
            return;
        }
        let now = Instant::now();
        let mut q = self.events.lock();
        q.push_back((now, segs));
        while q.len() > EVENT_CAP
            || q.front()
                .is_some_and(|(t, _)| now.saturating_duration_since(*t) > EVENT_RETAIN)
        {
            q.pop_front();
        }
    }

    fn last_event(&self, scope: &Scope) -> Option<Instant> {
        self.events
            .lock()
            .iter()
            .rev()
            .find(|(_, s)| scope.covers(s))
            .map(|(t, _)| *t)
    }

    fn quiet_now(&self, scope: &Scope) -> bool {
        self.started.elapsed() >= self.quiet
            && self
                .last_event(scope)
                .is_none_or(|t| t.elapsed() >= self.quiet)
    }

    pub(crate) fn busy_at(&self, segs: &[String]) -> bool {
        self.busy.lock().iter().any(|(_, s)| s.covers(segs))
    }

    fn mark(&self, group: Option<String>, scope: Scope) {
        self.busy.lock().push((group, scope));
    }

    fn unmark_probe(&self, scope: &Scope) {
        let mut b = self.busy.lock();
        if let Some(i) = b.iter().position(|(g, s)| g.is_none() && s == scope) {
            b.remove(i);
        }
    }

    /// Journal a group's row (`insert`) and swap the scope's check (if any) for the
    /// group's mark, all under the busy lock: the scope never looks free in between.
    fn open_group(
        &self,
        group: &str,
        scope: &Scope,
        insert: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut b = self.busy.lock();
        insert()?;
        if let Some(i) = b.iter().position(|(g, s)| g.is_none() && s == scope) {
            b.remove(i);
        }
        b.push((Some(group.to_string()), scope.clone()));
        Ok(())
    }

    /// Mark a group's row done (`finish`) and drop its marks under the busy lock:
    /// `done` is never visible while its scope is still busy, nor the other way.
    fn close_group(&self, group: &str, finish: impl FnOnce()) {
        let mut b = self.busy.lock();
        finish();
        b.retain(|(g, _)| g.as_deref() != Some(group));
    }

    pub(crate) fn wake(&self) {
        *self.woken.lock() = true;
        self.cv.notify_all();
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake();
    }

    fn wait(&self) {
        let mut w = self.woken.lock();
        if !*w {
            self.cv.wait_for(&mut w, self.interval);
        }
        *w = false;
    }

    fn policy(&self) -> Option<Arc<dyn CaseMergePolicy>> {
        self.policy.lock().clone()
    }

    pub(crate) fn set_policy(&self, p: Arc<dyn CaseMergePolicy>) {
        *self.policy.lock() = Some(p);
        self.wake();
    }
}

/// Run merge passes until the store goes.
pub(crate) fn spawn<B: Backend>(store: Weak<RemoteStore<B>>, state: Arc<MergeState>) {
    let r = std::thread::Builder::new()
        .name("bunko-store-merge".into())
        .spawn(move || {
            loop {
                state.wait();
                if state.stop.load(Ordering::Acquire) {
                    return;
                }
                let Some(s) = store.upgrade() else { return };
                s.merge_pass();
            }
        });
    if let Err(e) = r {
        tracing::error!("case merge: could not start its thread: {e}");
    }
}

// ---- journal steps ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StepKind {
    /// Move a loser node into the winner's target node.
    Move,
    /// Trash a file the merge superseded (identical, kept, ingested, a superseded
    /// main sidecar).
    Trash,
    /// Replace the winner's main sidecar in place with the loser's bytes (a new
    /// version based on the judged one); a provider whose replace makes a new node
    /// has the old one trashed after the commit.
    Replace,
    /// Ingest a loser `series.json` as a submission, then trash it once applied.
    Submit,
    /// Trash an emptied losing member folder (after a direct listing shows it empty).
    Finish,
}

/// The copy a trash relies on: the file (or folder) that stays when the other one goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stay {
    pid: Pid,
    /// Where it is when the trash runs: its folder, and its library path.
    parent: Option<Pid>,
    path: String,
    is_dir: bool,
    /// The version of a file that makes the other one superfluous. `None`: not known (a
    /// `Replace` before it has still to make it), and no version will do.
    cver: Option<String>,
}

/// A version without the mark of a weak entity tag: Apache lists `W/"x"` in a file's first
/// second and `"x"` afterwards.
fn unmarked(cver: &str) -> &str {
    cver.strip_prefix("W/").unwrap_or(cver)
}

impl Stay {
    fn of(n: &RNode, path: &RelPath) -> Stay {
        Stay {
            pid: n.pid.clone(),
            parent: n.parent.clone(),
            path: path.to_string(),
            is_dir: n.is_dir,
            cver: (!n.is_dir && !n.cver.is_empty()).then(|| n.cver.clone()),
        }
    }
}

/// A step's own fields, in the outbox row's `resume` column.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Extra {
    step: StepKind,
    /// The volume group (a block skips the rest of it).
    vg: String,
    #[serde(default)]
    is_dir: bool,
    /// The version the plan judged (a trash of another version is skipped).
    #[serde(default)]
    cver: Option<String>,
    /// Run the DB hooks for this step.
    #[serde(default)]
    hooks: bool,
    /// `Submit`: the winner's `series.json` path the submission is for.
    #[serde(default)]
    series: Option<String>,
    /// A duplicate merge's move beside a node of the same name (a folder, a keep-both
    /// file): the name is meant to be there twice afterwards.
    #[serde(default)]
    expect_dup: bool,
    /// `Trash`, `Submit`: the copy that stays. A row of 0.8.0-beta.3 or earlier has none,
    /// so its file is kept and the merge planned again.
    #[serde(default)]
    stay: Option<Stay>,
    /// `Finish`: the name a rename was sent for ([`RemoteStore::set_aside`]).
    #[serde(default)]
    aside: Option<String>,
}

/// What is in a folder that is to go because it is empty, now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    /// Nothing, or only junk: it may go.
    Nothing,
    /// Something Bunko lists.
    Listed,
    /// Only what may be junk later, or is still being written.
    Young,
    /// Something Bunko cannot list.
    Other,
}

/// Whether a trash step takes a folder because a file stays: only an empty one goes.
fn folder_for_a_file(is_dir: bool, stay: Option<&Stay>) -> bool {
    is_dir && stay.is_some_and(|s| !s.is_dir)
}

fn extra_of(op: &Op) -> Option<Extra> {
    op.extra
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
}

/// One planned step.
#[derive(Debug, Clone)]
struct Planned {
    kind: StepKind,
    vg: String,
    pid: Pid,
    cver: Option<String>,
    src: Option<RelPath>,
    dest: RelPath,
    parent_pid: Option<Pid>,
    is_dir: bool,
    hooks: bool,
    bytes: Option<Vec<u8>>,
    series: Option<RelPath>,
    expect_dup: bool,
    stay: Option<Stay>,
}

impl Planned {
    fn mv(vg: &str, n: &RNode, src: RelPath, dest: RelPath, target: &str) -> Planned {
        Planned {
            kind: StepKind::Move,
            vg: vg.to_string(),
            pid: n.pid.clone(),
            cver: Some(n.cver.clone()),
            src: Some(src),
            dest,
            parent_pid: Some(target.to_string()),
            is_dir: n.is_dir,
            hooks: true,
            bytes: None,
            series: None,
            expect_dup: false,
            stay: None,
        }
    }

    /// Trash `n`, because `stay` stays.
    fn trash(vg: &str, n: &RNode, path: RelPath, stay: Stay) -> Planned {
        Planned {
            kind: StepKind::Trash,
            vg: vg.to_string(),
            pid: n.pid.clone(),
            cver: Some(n.cver.clone()),
            src: None,
            dest: path,
            parent_pid: None,
            is_dir: n.is_dir,
            hooks: true,
            bytes: None,
            series: None,
            expect_dup: false,
            stay: Some(stay),
        }
    }
}

/// A group or folder the merge leaves in the losing spelling.
#[derive(Debug, Clone)]
struct Block {
    this: Vec<RelPath>,
    that: Vec<RelPath>,
    detail: String,
}

/// A merge's steps, in the order they run: the older copies a duplicate merge
/// replaces first; moves and in-place replaces next; loser files are trashed only
/// after every move (a duplicate a move meets stops all trashing); emptied folders
/// last, deepest first.
#[derive(Default)]
struct Plan {
    /// Duplicate merge: the canonical folder's copy a newer one replaces, trashed
    /// before that one moves in.
    pre_trash: Vec<Planned>,
    steps: Vec<Planned>,
    submits: Vec<Planned>,
    l_trash: Vec<Planned>,
    finishes: Vec<Planned>,
    blocks: Vec<Block>,
    /// Folded names planned into each target node (moves and layers).
    taken: HashMap<Pid, HashSet<String>>,
    /// The losing members listed empty, and what is in them all the same: their finish is
    /// work of its own.
    empty: Vec<(Pid, Left)>,
}

impl Plan {
    fn work(&self) -> bool {
        !(self.pre_trash.is_empty()
            && self.steps.is_empty()
            && self.submits.is_empty()
            && self.l_trash.is_empty()
            && self.empty.is_empty())
    }

    /// What the plan would do, as one string: the same steps on the same versions, and
    /// the same blocks, give the same fingerprint, in whatever order the listings that
    /// planned them came back (Drive's `files.list` order is unspecified). Each step
    /// counts with its phase, so a trash before the moves is not one after them.
    fn fingerprint(&self) -> String {
        let phases: [(&str, &[Planned]); 5] = [
            ("pre_trash", &self.pre_trash),
            ("step", &self.steps),
            ("submit", &self.submits),
            ("l_trash", &self.l_trash),
            ("finish", &self.finishes),
        ];
        let mut lines: Vec<String> = phases
            .iter()
            .flat_map(|(phase, steps)| {
                steps.iter().map(move |p| {
                    format!(
                        "{phase}\0{:?}\0{}\0{:?}\0{:?}\0{}\0{:?}",
                        p.kind,
                        p.pid,
                        p.cver,
                        p.src.as_ref().map(ToString::to_string),
                        p.dest,
                        p.parent_pid
                    )
                })
            })
            .chain(self.blocks.iter().map(|b| {
                let sorted = |v: &[RelPath]| {
                    let mut v: Vec<String> = v.iter().map(ToString::to_string).collect();
                    v.sort_unstable();
                    v
                };
                format!(
                    "block\0{:?}\0{:?}\0{}",
                    sorted(&b.this),
                    sorted(&b.that),
                    b.detail
                )
            }))
            .chain(
                self.empty
                    .iter()
                    .map(|(pid, left)| format!("empty\0{pid}\0{left:?}")),
            )
            .collect();
        lines.sort_unstable();
        let mut h = Sha256::new();
        for l in &lines {
            h.update(l.as_bytes());
            h.update(b"\n");
        }
        hex::encode(h.finalize())
    }

    fn ordered(&self) -> impl Iterator<Item = &Planned> {
        self.pre_trash
            .iter()
            .chain(&self.steps)
            .chain(&self.submits)
            .chain(&self.l_trash)
            .chain(&self.finishes)
    }
}

/// A plan cannot be made now (a read failed, a transfer quota): try again later.
type Defer = String;

fn defer(e: impl std::fmt::Display) -> Defer {
    e.to_string()
}

// ---- names ------------------------------------------------------------------------

/// What one file of a volume group is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Archive,
    Main,
    Layer(String),
    Cover,
    Other,
}

/// A listed file: its NFC name split into stem and suffix.
#[derive(Debug, Clone)]
struct Named {
    node: RNode,
    name: String,
    stem: String,
    suffix: String,
    part: Part,
    key: String,
}

/// The folded stems of the `.cbz` archives among `names`: only they anchor sidecars
/// (rule 2). A `.zip` is still an [`Part::Archive`] for grouping moves.
fn archive_stems<'a>(names: impl Iterator<Item = &'a str>) -> HashSet<String> {
    sidecar_names::volume_stems(names)
}

/// `(stem, suffix, part)` of a file name, given the folder's archive stems.
fn split_name(name: &str, stems: &HashSet<String>) -> (String, String, Part) {
    if let Some(s) = strip_suffix_folded(name, ".cbz").or_else(|| strip_suffix_folded(name, ".zip"))
    {
        return (s.to_string(), name[s.len()..].to_string(), Part::Archive);
    }
    if let Some((base, _)) = sidecar_names::split_mokuro(name) {
        // The listing is at hand, so rule 2 decides: all-digit ids are layers.
        if let SidecarClass::Layer { stem, id, .. } = sidecar_names::classify(name, stems) {
            return (
                stem.to_string(),
                name[stem.len()..].to_string(),
                Part::Layer(id.to_string()),
            );
        }
        return (base.to_string(), name[base.len()..].to_string(), Part::Main);
    }
    if let Some(s) = strip_suffix_folded(name, ".webp") {
        return (s.to_string(), name[s.len()..].to_string(), Part::Cover);
    }
    (name.to_string(), String::new(), Part::Other)
}

fn named(n: RNode, stems: &HashSet<String>) -> Named {
    let name = nfc(&n.name_raw);
    let (stem, suffix, part) = split_name(&name, stems);
    let key = match part {
        Part::Other => format!("\u{0}{}", fold(&name)),
        _ => fold(&stem),
    };
    Named {
        node: n,
        name,
        stem,
        suffix,
        part,
        key,
    }
}

/// `(scope key, group key)` of a file variant set: the folded stem (a file that is
/// no volume part: its folded name), and the [`Named::key`] its files share.
fn file_key(name: &str, stems: &HashSet<String>) -> (String, String) {
    let (stem, _, part) = split_name(name, stems);
    match part {
        Part::Other => (fold(name), format!("\u{0}{}", fold(name))),
        _ => (fold(&stem), fold(&stem)),
    }
}

// ---- the store's side -------------------------------------------------------------

/// How one step ended.
enum StepEnd {
    Done,
    /// Not now (the store left `Online`, a retryable error): the group pauses.
    Pause,
    /// What the step relies on is not there: the group's steps are dropped (a folder that
    /// cannot go yet: its own only). The same plan may run next time.
    Replan,
}

/// A DB hook a step owes, run once the step released the op lock.
enum HookCall {
    Merged(PathBuf, PathBuf, bool),
    Removed(PathBuf, bool),
}

/// How running a group ended.
enum GroupEnd {
    Done,
    Paused,
    /// Closed because a look said no ([`StepEnd::Replan`]).
    Replan,
}

fn ver(n: &RNode) -> Ver {
    Ver {
        pid: n.pid.clone(),
        cver: n.cver.clone(),
        pin: n.pin.clone(),
        size: n.size,
        hash: n.hash.clone(),
    }
}

fn retryable(e: &BErr) -> bool {
    matches!(
        e,
        BErr::Throttled(_)
            | BErr::Transient(_)
            | BErr::AuthExpired
            | BErr::AuthRevoked
            | BErr::StorageFull
            | BErr::TransferQuota(_)
            | BErr::DailyLimit(_)
            | BErr::CursorLost
    )
}

/// A variant set the index shows.
struct VariantSet {
    parent: RelPath,
    parent_eid: i64,
    scope: Scope,
    /// Same-folder file variants: the [`Named::key`] of their files.
    group: String,
}

/// A duplicate set the index shows: same-named folders under one parent node.
struct DupSet {
    /// The library path they all are.
    path: RelPath,
    scope: Scope,
    /// Canonical first ([`crate::index::DupGroup::members`]).
    members: Vec<RNode>,
}

/// `a` was written strictly later than `b`; an unknown time is never newer. The index
/// picks a duplicate file's winner by this same walk (`Index::recompute`).
fn newer(a: &RNode, b: &RNode) -> bool {
    a.base_mtime_ms > 0 && b.base_mtime_ms > 0 && a.base_mtime_ms > b.base_mtime_ms
}

/// A folder's path for the log: the library root by name.
fn shown(path: &RelPath) -> String {
    if path.is_root() {
        "the library root".into()
    } else {
        path.to_string()
    }
}

impl<B: Backend> RemoteStore<B> {
    /// Install the server's [`CaseMergePolicy`]: merges may run from now on.
    pub fn set_case_merge_policy(&self, p: Arc<dyn CaseMergePolicy>) {
        self.merge.set_policy(p);
    }

    /// Run a merge pass soon (instead of at the next interval).
    pub fn merge_now(&self) {
        self.merge.wake();
    }

    /// A merge journal group is open on `p` (or a folder above it), or a merge is
    /// checking it: the scheduler claims nothing there, the census skips it.
    pub fn merge_busy(&self, p: &Path) -> bool {
        match self.rel(p) {
            Ok(rel) => self.merge.busy_at(&folded(&rel)),
            Err(_) => false,
        }
    }

    /// The latest merge groups, newest first.
    pub fn recent_merges(&self) -> Vec<MergeRecord> {
        self.core
            .state
            .with("recent_merges", |c| {
                c.prepare(
                    "SELECT id, parent, winner, losers, origin, state, created_at, finished_at, \
                     moved, trashed, blocked FROM merge_group ORDER BY created_at DESC, rowid DESC \
                     LIMIT 50",
                )?
                .query_map([], |r| {
                    let losers: String = r.get(3)?;
                    Ok(MergeRecord {
                        id: r.get(0)?,
                        parent: r.get(1)?,
                        winner: r.get(2)?,
                        losers: serde_json::from_str(&losers).unwrap_or_default(),
                        origin: r.get(4)?,
                        state: r.get(5)?,
                        created_at: r.get(6)?,
                        finished_at: r.get(7)?,
                        moved: r.get::<_, i64>(8)? as u64,
                        trashed: r.get::<_, i64>(9)? as u64,
                        blocked: r.get::<_, i64>(10)? as u64,
                    })
                })?
                .collect()
            })
            .unwrap_or_default()
    }

    /// Every unresolved conflict, with its id and (for `case-merge-blocked`) both
    /// sides.
    pub fn conflict_rows(&self) -> Vec<crate::state::Conflict> {
        self.core.state.conflict_rows()
    }

    /// "Keep this copy" / "Keep that copy" on a `case-merge-blocked` conflict: the
    /// other side goes to the provider trash (where there is none it is deleted) through
    /// a merge journal group (the next pass then merges what is left). Returns the group
    /// id. A folder with something in it is refused where a file is to stay: nothing in it
    /// is a copy of that file. Of two folders the other one goes with what is in it, but
    /// where that is for good not with anything Bunko does not show ([`Core::holds_unseen`]).
    pub fn resolve_conflict(&self, id: i64, choice: ResolveChoice) -> io::Result<String> {
        let row = self
            .core
            .state
            .conflict_rows()
            .into_iter()
            .find(|c| c.id == id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such conflict"))?;
        if row.kind != ConflictRow::CaseMergeBlocked.as_str() || row.this.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only a case-merge-blocked conflict has copies to keep",
            ));
        }
        let (kept, gone) = match choice {
            ResolveChoice::KeepThis => (&row.this, &row.that),
            ResolveChoice::KeepThat => (&row.that, &row.this),
        };
        let mut steps = Vec::new();
        {
            let idx = self.core.index.lock();
            let nodes_of = |p: &String| -> Vec<(RelPath, RNode)> {
                let Some(rel) = RelPath::parse(p) else {
                    return Vec::new();
                };
                let Some(e) = idx.lookup(&rel) else {
                    return Vec::new();
                };
                let nodes = if e.is_dir {
                    idx.members(e.eid)
                } else {
                    e.winner_pid
                        .as_deref()
                        .and_then(|w| idx.node(w))
                        .into_iter()
                        .collect()
                };
                nodes.into_iter().map(|n| (rel.clone(), n)).collect()
            };
            let stays: Vec<(RelPath, RNode)> = kept.iter().flat_map(nodes_of).collect();
            if stays.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "the copy to keep is no longer in the library",
                ));
            }
            let pair = kept.len() == 1 && gone.len() == 1;
            for (rel, n) in gone.iter().flat_map(nodes_of) {
                // It goes because its counterpart stays, or (an extra sidecar, a cover)
                // the kept volume's archive. With neither it is the only one there is: it
                // is no copy of anything kept, and stays too.
                let name = fold(last_name(&rel));
                let stay = stays
                    .iter()
                    .find(|(r, _)| pair || fold(last_name(r)) == name)
                    .or_else(|| {
                        stays.iter().find(|(r, k)| {
                            !k.is_dir
                                && split_name(last_name(r), &HashSet::new()).2 == Part::Archive
                        })
                    });
                if let Some((r, k)) = stay {
                    steps.push(Planned::trash("admin", &n, rel, Stay::of(k, r)));
                }
            }
        }
        if steps.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the copy to remove is no longer in the library",
            ));
        }
        for p in &steps {
            let folder = &p.dest;
            if !folder_for_a_file(p.is_dir, p.stay.as_ref()) {
                // Of two folders one goes with everything in it: where that is for good,
                // only with what Bunko shows.
                if p.is_dir
                    && self.core.caps().trash_is_final
                    && self.holds_unseen(&p.pid).map_err(berr_to_io)?
                {
                    return Err(unseen_in(folder));
                }
                continue;
            }
            let button = match choice {
                ResolveChoice::KeepThis => "Keep that copy",
                ResolveChoice::KeepThat => "Keep this copy",
            };
            let instead = format!(
                "To keep both, rename one of them where the library is stored; \
                 to keep the folder, choose \"{button}\"."
            );
            match self.is_empty(&p.pid) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(io::Error::new(
                        io::ErrorKind::DirectoryNotEmpty,
                        format!(
                            "{folder} is a folder with something in it, which would go too, \
                             so nothing was removed. {instead}"
                        ),
                    ));
                }
                Err(e) => {
                    return Err(io::Error::other(format!(
                        "Bunko could not see whether the folder {folder} is empty ({e}), \
                         so nothing was removed. Try again later. {instead}"
                    )));
                }
            }
        }
        let first = RelPath::parse(&row.this[0]).unwrap_or_default();
        let parent = parent_of(&first);
        let name = last_name(&first).to_string();
        let stems = archive_stems(std::iter::once(name.as_str()));
        let is_dir = self
            .core
            .index
            .lock()
            .lookup(&first)
            .is_some_and(|e| e.is_dir);
        let (key, stem) = if is_dir {
            (fold(&name), false)
        } else {
            (file_key(&name, &stems).0, true)
        };
        let scope = Scope {
            dir: folded(&parent),
            key,
            stem,
            shallow: false,
        };
        let winner = row.that.first().cloned().unwrap_or_default();
        let gid = self.persist_group(
            &scope,
            &parent,
            &winner,
            &row.this,
            "admin",
            &Plan {
                l_trash: steps,
                ..Plan::default()
            },
        )?;
        self.core.state.conflict_resolve(id);
        self.merge.memo.lock().clear();
        self.merge.wake();
        tracing::info!(%gid, "case merge: the admin keeps one copy ({choice:?})");
        Ok(gid)
    }

    /// Open groups left by an earlier run: their scopes are busy again at once.
    pub(crate) fn load_open_groups(&self) {
        let rows: Vec<(String, String)> = self
            .core
            .state
            .with("open_groups", |c| {
                c.prepare("SELECT id, scope FROM merge_group WHERE state = 'open'")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .unwrap_or_default();
        for (id, scope) in rows {
            if let Ok(s) = serde_json::from_str::<Scope>(&scope) {
                self.merge.mark(Some(id), s);
            }
        }
    }

    /// Whether a merge step may reach the provider now.
    fn can_run(&self) -> bool {
        !self.core.crashed.load(Ordering::Acquire)
            && self.core.gate_open()
            && self.core.adopted()
            && LibraryStore::health(self) == Health::Online
    }

    /// Duplicate merges run here: the store's setting, on a provider that allows two
    /// nodes of one name.
    pub(crate) fn dedup_on(&self) -> bool {
        self.cfg.dedup && self.core.caps().duplicate_names
    }

    /// One pass: resume open groups, then merge the duplicate sets and the variant
    /// sets that are ready.
    pub(crate) fn merge_pass(&self) {
        let Some(policy) = self.merge.policy() else {
            return;
        };
        if !self.can_run() {
            return;
        }
        self.settle_not_aside();
        let open = {
            let _journal = self.merge.journal.lock();
            self.open_group_ids()
        };
        for gid in open {
            let made = self.merge.paused.lock().remove(&gid);
            let Ok(end) = self.run_group(&gid, policy.as_ref()) else {
                return;
            };
            let paused = matches!(end, GroupEnd::Paused);
            // One that a look ended now is planned again at once: much may have passed.
            if let Some(made) = made.filter(|_| !matches!(end, GroupEnd::Replan)) {
                self.memo_end(&gid, made, end);
            }
            if paused {
                return;
            }
        }
        if self.dedup_on() {
            for set in self.dup_sets() {
                if !self.can_run() {
                    return;
                }
                if let Err(Crash) = self.try_dup(&set, policy.as_ref()) {
                    return;
                }
            }
        }
        if !self.cfg.case_merge {
            return;
        }
        for set in self.variant_sets() {
            if !self.can_run() {
                return;
            }
            if let Err(Crash) = self.try_set(&set, policy.as_ref()) {
                return;
            }
        }
    }

    fn open_group_ids(&self) -> Vec<String> {
        self.core
            .state
            .with("open_group_ids", |c| {
                c.prepare(
                    "SELECT id FROM merge_group WHERE state = 'open' ORDER BY created_at, rowid",
                )?
                .query_map([], |r| r.get(0))?
                .collect()
            })
            .unwrap_or_default()
    }

    /// The variant sets the index shows: folders (with any file that folds the
    /// same), and same-folder file variants by folded stem.
    fn variant_sets(&self) -> Vec<VariantSet> {
        let idx = self.core.index.lock();
        let mut out: Vec<VariantSet> = Vec::new();
        let mut seen: HashSet<(i64, String)> = HashSet::new();
        for (pe, f) in idx.fold_collisions() {
            let vars = idx.variants(pe, &f);
            if vars.len() < 2 {
                continue;
            }
            let Some(parent) = idx.path_of(pe) else {
                continue;
            };
            let (key, group, stem) = if vars.iter().any(|e| e.is_dir) {
                (f.clone(), f.clone(), false)
            } else {
                let kids = idx.children(pe);
                let stems = archive_stems(kids.iter().map(|k| k.name.as_str()));
                let (key, group) = file_key(&vars[0].name, &stems);
                (key, group, true)
            };
            if !seen.insert((pe, group.clone())) {
                continue;
            }
            out.push(VariantSet {
                scope: Scope {
                    dir: folded(&parent),
                    key,
                    stem,
                    shallow: false,
                },
                group,
                parent,
                parent_eid: pe,
            });
        }
        out
    }

    /// Check one variant set's conditions; plan and run it when they hold.
    fn try_set(&self, set: &VariantSet, policy: &dyn CaseMergePolicy) -> Result<(), Crash> {
        let scope = &set.scope;
        if policy.excluded(set.parent.segments(), &scope.key) {
            return Ok(());
        }
        if self.merge.busy.lock().iter().any(|(_, s)| s == scope) {
            return Ok(());
        }
        // Quiet: no change, no pending op, for quiet_s on either variant.
        if !self.merge.quiet_now(scope) || self.pending_in(scope) {
            return Ok(());
        }
        if self.memoized(scope) {
            return Ok(());
        }
        let (winner, losers) = self.set_paths(set);
        if losers.is_empty() {
            return Ok(());
        }
        if !scope.stem && self.recreations(scope, "auto") >= RECREATE_LIMIT {
            self.block_recreated(&winner, &losers);
            self.merge
                .memo
                .lock()
                .insert(scope.clone(), Memo::new(Instant::now(), None));
            return Ok(());
        }
        // Busy first, then the policy's check: a claim cannot slip in between.
        self.merge.mark(None, scope.clone());
        let busy_paths = self.busy_paths(set, &winner, &losers);
        if busy_paths.iter().any(|p| policy.busy(p)) {
            self.merge.unmark_probe(scope);
            return Ok(());
        }
        let planned = Instant::now();
        let mut plan = match self.plan_set(set, policy) {
            Ok(p) => p,
            Err(why) => {
                tracing::info!(scope = ?scope, "case merge deferred: {why}");
                if !scope.stem {
                    self.deferred(scope, &losers[0], None, why);
                }
                self.merge.unmark_probe(scope);
                return Ok(());
            }
        };
        self.not_deferred(scope, &losers);
        self.record_blocks(&plan.blocks);
        self.leave_out_unseen(scope, &mut plan);
        if !plan.work() {
            self.merge
                .memo
                .lock()
                .insert(scope.clone(), Memo::new(planned, None));
            self.merge.unmark_probe(scope);
            return Ok(());
        }
        let print = plan.fingerprint();
        if self.unchanged_idle(scope, planned, &print) {
            return Ok(());
        }
        let losers_s: Vec<String> = losers.iter().map(ToString::to_string).collect();
        let gid = match self.persist_group(
            scope,
            &set.parent,
            &winner.to_string(),
            &losers_s,
            "auto",
            &plan,
        ) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!("case merge: could not journal the merge: {e}");
                self.merge.unmark_probe(scope);
                return Ok(());
            }
        };
        tracing::info!(
            "[STORAGE] Merging {} into {} (case variants)",
            losers_s.join(", "),
            winner
        );
        let end = self.run_group(&gid, policy)?;
        let made = Made {
            scope: scope.clone(),
            planned,
            print,
        };
        self.memo_end(&gid, made, end);
        Ok(())
    }

    /// The folder set `scope` could not be planned. A storage that gives the same answer
    /// [`DEFERRED_PASSES`] intervals long will hardly give another one: an entry for the
    /// folder `at` (`pid`, else the one its path shows) then says why nothing is merged.
    fn deferred(&self, scope: &Scope, at: &RelPath, pid: Option<&str>, why: Defer) {
        let since = {
            let mut all = self.merge.deferred.lock();
            all.retain(|_, (_, since)| since.elapsed() < EVENT_RETAIN);
            let e = all
                .entry(scope.clone())
                .or_insert_with(|| (why.clone(), Instant::now()));
            if e.0 != why {
                *e = (why.clone(), Instant::now());
            }
            e.1
        };
        if at.is_root() || since.elapsed() < self.merge.interval * DEFERRED_PASSES {
            return;
        }
        let shown = || self.core.index.lock().lookup(at)?.winner_pid;
        if let Some(pid) = pid.map(str::to_string).or_else(shown) {
            let detail = format!("{DEFERRED}: {why}. Look at them where the library is stored");
            let state = &self.core.state;
            state.merge_block_without_copies(&at.to_string(), &pid, &detail);
        }
    }

    /// The folder set `scope` was planned: an entry of [`Self::deferred`] for one of the
    /// folders `at` is over.
    fn not_deferred(&self, scope: &Scope, at: &[RelPath]) {
        self.merge.deferred.lock().remove(scope);
        for c in self.core.state.conflict_rows() {
            if c.kind == ConflictRow::CaseMergeBlocked.as_str()
                && c.detail.starts_with(DEFERRED)
                && at.iter().any(|p| p.to_string() == c.path)
            {
                self.resolve_without_copies(&c);
            }
        }
    }

    /// Resolve an entry that offers no copy. The folder may still be one that stays: the
    /// next merge there runs even with the last one's plan ([`Self::unchanged_idle`] would
    /// skip it), so that it makes the entry again.
    fn resolve_without_copies(&self, c: &Conflict) {
        self.core.state.conflict_resolve(c.id);
        if let Some(path) = RelPath::parse(&c.path) {
            let (segs, dup) = (folded(&path), Scope::dup(&path));
            let mut memo = self.merge.memo.lock();
            memo.retain(|s, _| !s.covers(&segs) && *s != dup);
        }
    }

    /// A finished group that moved and trashed nothing (every step refused, blocked or
    /// skipped) would be planned the same way next pass, journal row, audit and
    /// listings included, every merge interval: it is memoized as of its planning, so
    /// only a change since (or the memo's age) plans it again, and with its plan
    /// (`print`), so that planning the same again journals nothing
    /// ([`Self::unchanged_idle`]). A group a look ended comes without its plan: the same
    /// plan may run next time. One that waits is memoized when it has ended.
    fn memo_end(&self, gid: &str, made: Made, end: GroupEnd) {
        let print = match end {
            GroupEnd::Done => Some(made.print),
            GroupEnd::Replan => None,
            GroupEnd::Paused => {
                self.merge.paused.lock().insert(gid.to_string(), made);
                return;
            }
        };
        let idle = self
            .core
            .state
            .with("merge_group_idle", |c| {
                c.query_row(
                    "SELECT moved + trashed = 0 FROM merge_group WHERE id = ?1 AND state = 'done'",
                    [gid],
                    |r| r.get::<_, bool>(0),
                )
            })
            .unwrap_or(false);
        if idle {
            self.merge
                .memo
                .lock()
                .insert(made.scope, Memo::new(made.planned, print));
        }
    }

    /// Take out of the plan, made from fresh listings, each volume group with a step whose
    /// looks the index would fail: it does not show the copy that stays, or the folder a
    /// file moves into, at that place, or shows the step's own file elsewhere. That is a
    /// change the feed has still to bring (the scope is planned again then), or an old Drive
    /// file with two parents, which the index shows in one of them only. The other groups
    /// go on.
    fn leave_out_unseen(&self, scope: &Scope, plan: &mut Plan) {
        let unseen: HashSet<String> = {
            let idx = self.core.index.lock();
            let seen = |p: &Planned| {
                let from = match (&p.src, p.kind) {
                    (Some(src), StepKind::Move) => src,
                    _ => &p.dest,
                };
                let own = path_in(&idx, &p.pid).is_none_or(|r| r == *from)
                    && idx.lookup(&parent_of(from)).is_some_and(|e| e.is_dir);
                let relied_on = match (&p.stay, p.kind) {
                    (Some(s), _) => path_in(&idx, &s.pid).is_some_and(|r| r.to_string() == s.path),
                    (None, StepKind::Trash | StepKind::Submit) => false,
                    (None, _) => true,
                };
                let into = p.kind != StepKind::Move
                    || p.parent_pid.as_deref().and_then(|d| path_in(&idx, d))
                        == Some(parent_of(&p.dest));
                own && relied_on && into
            };
            plan.ordered()
                .filter(|p| p.kind != StepKind::Finish && !seen(p))
                .map(|p| p.vg.clone())
                .collect()
        };
        if unseen.is_empty() {
            return;
        }
        tracing::info!(
            scope = ?scope,
            volumes = ?unseen,
            "merge deferred for these: the index does not show yet what the provider lists"
        );
        for steps in [
            &mut plan.pre_trash,
            &mut plan.steps,
            &mut plan.submits,
            &mut plan.l_trash,
        ] {
            steps.retain(|p| !unseen.contains(&p.vg));
        }
    }

    /// The scope's last group made no progress and this plan (`print`) is that one
    /// again: it would make none again, so nothing is journaled (no `merge_group` row,
    /// no audit record pushing real history out of "Recent merges") and the scope is
    /// memoized anew as of this planning. Its steps run again once something in the
    /// scope changes the plan, or after a restart (the memo is not kept).
    fn unchanged_idle(&self, scope: &Scope, planned: Instant, print: &str) -> bool {
        let mut memo = self.merge.memo.lock();
        if memo.get(scope).and_then(|m| m.idle.as_deref()) != Some(print) {
            return false;
        }
        memo.insert(scope.clone(), Memo::new(planned, Some(print.to_string())));
        drop(memo);
        self.merge.unmark_probe(scope);
        true
    }

    /// Test-only: expire every memo, as [`EVENT_RETAIN`] without a change would, so the
    /// next pass plans every memoized set again.
    #[cfg(feature = "testing")]
    pub fn expire_merge_memos(&self) {
        let now = Instant::now();
        for m in self.merge.memo.lock().values_mut() {
            m.until = now;
        }
        self.merge.wake();
    }

    /// Planned before with nothing to do (or guarded), and nothing changed since.
    fn memoized(&self, scope: &Scope) -> bool {
        self.merge.memo.lock().get(scope).cloned().is_some_and(|m| {
            self.merge.last_event(scope).is_none_or(|t| t <= m.at) && Instant::now() < m.until
        })
    }

    // ---- duplicates (D5 rev.) -------------------------------------------------------

    /// The duplicate sets ready for this pass: same-named folders under one parent
    /// node (Mokuro Reader's `parentId:name` groups), the shallowest level first and
    /// alone, so a merge moves whole folders before the level below merges what met
    /// (the reader converges the same way, pass by pass). A memoized set does not
    /// hold the levels below it.
    fn dup_sets(&self) -> Vec<DupSet> {
        let mut sets: Vec<(usize, DupSet)> = {
            let idx = self.core.index.lock();
            idx.dup_member_groups()
                .into_iter()
                .filter(|g| g.members.len() > 1)
                .filter_map(|g| {
                    let path = idx.path_of(g.eid)?;
                    Some((
                        g.depth,
                        DupSet {
                            scope: Scope::dup(&path),
                            path,
                            members: g.members,
                        },
                    ))
                })
                .collect()
        };
        sets.retain(|(_, s)| !self.memoized(&s.scope));
        let Some(top) = sets.iter().map(|(d, _)| *d).min() else {
            return Vec::new();
        };
        sets.into_iter()
            .filter(|(d, _)| *d == top)
            .map(|(_, s)| s)
            .collect()
    }

    /// Check one duplicate set's conditions (those of [`Self::try_set`]); plan and
    /// run it when they hold.
    fn try_dup(&self, set: &DupSet, policy: &dyn CaseMergePolicy) -> Result<(), Crash> {
        let scope = &set.scope;
        if self.merge.busy.lock().iter().any(|(_, s)| s == scope) {
            return Ok(());
        }
        if !self.merge.quiet_now(scope) || self.pending_in(scope) {
            return Ok(());
        }
        if self.recreations(scope, "dedup") >= DEDUP_RECREATE_LIMIT {
            tracing::warn!(path = %set.path, "duplicate merge: {DUP_RECREATING}; left alone");
            self.core.state.conflict_once(
                ConflictRow::DupRecreated,
                &set.path.to_string(),
                Some(&set.members[0].pid),
                DUP_RECREATING,
            );
            self.merge
                .memo
                .lock()
                .insert(scope.clone(), Memo::new(Instant::now(), None));
            return Ok(());
        }
        // Busy first, then the policy's check: a claim cannot slip in between.
        self.merge.mark(None, scope.clone());
        if self.dup_busy_paths(set).iter().any(|p| policy.busy(p)) {
            self.merge.unmark_probe(scope);
            return Ok(());
        }
        let planned = Instant::now();
        let mut plan = match self.plan_dup(set) {
            Ok(p) => p,
            Err(why) => {
                tracing::info!(path = %set.path, "duplicate merge deferred: {why}");
                self.deferred(scope, &set.path, Some(&set.members[1].pid), why);
                self.merge.unmark_probe(scope);
                return Ok(());
            }
        };
        self.not_deferred(scope, std::slice::from_ref(&set.path));
        self.leave_out_unseen(scope, &mut plan);
        if !plan.work() {
            self.merge
                .memo
                .lock()
                .insert(scope.clone(), Memo::new(planned, None));
            self.merge.unmark_probe(scope);
            return Ok(());
        }
        let print = plan.fingerprint();
        if self.unchanged_idle(scope, planned, &print) {
            return Ok(());
        }
        let path = set.path.to_string();
        let gid = match self.persist_group(
            scope,
            &parent_of(&set.path),
            &path,
            std::slice::from_ref(&path),
            "dedup",
            &plan,
        ) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!("duplicate merge: could not journal the merge: {e}");
                self.merge.unmark_probe(scope);
                return Ok(());
            }
        };
        tracing::info!(
            "[STORAGE] Merging {} duplicate folders of {}",
            set.members.len(),
            shown(&set.path)
        );
        let end = self.run_group(&gid, policy)?;
        let made = Made {
            scope: scope.clone(),
            planned,
            print,
        };
        self.memo_end(&gid, made, end);
        Ok(())
    }

    /// What a duplicate merge moves: every node directly in a non-canonical member,
    /// as the library path it shows at (the same path afterwards).
    fn dup_busy_paths(&self, set: &DupSet) -> Vec<PathBuf> {
        let idx = self.core.index.lock();
        set.members[1..]
            .iter()
            .flat_map(|m| idx.nodes_under(&m.pid))
            .filter_map(|n| set.path.join(nfc(&n.name_raw)))
            .map(|r| self.core.abs(&r))
            .collect()
    }

    /// Mokuro Reader's merge of one duplicate set (#308 `mergeGroup`), as journal
    /// steps: every other member's items move into the canonical one (`members[0]`),
    /// each against a fresh listing of both. A folder, or a keep-both file
    /// ([`dedup_keeps_both`]), moves in beside the same name; of two files the
    /// strictly newer write stays and the other goes to the trash (a tie or an unknown
    /// time keeps the canonical copy; a `series.json` is submitted first). Every path
    /// survives, so no step runs a DB hook. Each emptied member is trashed only once a
    /// direct listing shows it empty.
    fn plan_dup(&self, set: &DupSet) -> Result<Plan, Defer> {
        let mut plan = Plan::default();
        let canon = &set.members[0];
        let series_dir = set.path.segments().len() == 1;
        let trash = |vg: &str, n: &RNode, rel: RelPath, stay: Stay| {
            let mut p = Planned::trash(vg, n, rel.clone(), stay);
            p.hooks = false;
            if series_dir
                && !n.is_dir
                && bunko_core::names::is_fixed_name(&nfc(&n.name_raw), "series.json")
            {
                p.kind = StepKind::Submit;
                p.series = Some(rel);
            }
            p
        };
        // A copy as the canonical folder holds it once the moves ran.
        let in_canon = |n: &RNode, rel: &RelPath| Stay {
            parent: Some(canon.pid.clone()),
            ..Stay::of(n, rel)
        };
        // What the canonical folder holds once the planned moves ran, by NFC name.
        let mut planned: HashMap<String, RNode> = HashMap::new();
        for d in &set.members[1..] {
            let mut have: HashMap<String, RNode> = HashMap::new();
            for n in self.list(&canon.pid).map_err(defer)? {
                have.entry(nfc(&n.name_raw)).or_insert(n);
            }
            have.extend(planned.iter().map(|(k, v)| (k.clone(), v.clone())));
            let items = self.list(&d.pid).map_err(defer)?;
            let finish = !items.is_empty() || self.emptied(&mut plan, &d.pid)?;
            for item in items {
                let name = nfc(&item.name_raw);
                // A name that is no library path stays (and so does its folder).
                let Some(rel) = set.path.join(name.clone()) else {
                    continue;
                };
                let vg = rel.to_string();
                let mv = |expect_dup: bool| {
                    let mut p = Planned::mv(&vg, &item, rel.clone(), rel.clone(), &canon.pid);
                    p.hooks = false;
                    p.expect_dup = expect_dup;
                    p
                };
                // A folder or a keep-both file may meet its name in the canonical
                // folder by the time it moves (the reader merging too): never a race.
                let twice = item.is_dir || dedup_keeps_both(&name);
                match have.get(&name) {
                    // One file in both folders (Drive files of old may have two parents):
                    // no copy of itself, so it stays in both.
                    Some(ex) if ex.pid == item.pid => {}
                    None => {
                        plan.steps.push(mv(twice));
                        planned.insert(name, item.clone());
                    }
                    Some(ex) if ex.is_dir || twice => {
                        plan.steps.push(mv(true));
                    }
                    Some(ex) if newer(&item, ex) => {
                        // The older copy may itself be a move planned from an earlier
                        // member: it is trashed where it is instead.
                        let ex = ex.clone();
                        plan.steps.retain(|p| p.pid != ex.pid);
                        plan.pre_trash
                            .push(trash(&vg, &ex, rel.clone(), Stay::of(&item, &rel)));
                        // What gave way to the older copy gives way to this one.
                        for p in &mut plan.l_trash {
                            if p.stay.as_ref().is_some_and(|s| s.pid == ex.pid) {
                                p.stay = Some(in_canon(&item, &rel));
                            }
                        }
                        plan.steps.push(mv(false));
                        planned.insert(name.clone(), item.clone());
                        have.insert(name, item.clone());
                    }
                    Some(ex) => {
                        let stay = in_canon(ex, &rel);
                        plan.l_trash.push(trash(&vg, &item, rel.clone(), stay));
                    }
                }
            }
            if !finish {
                continue;
            }
            plan.finishes.push(Planned {
                kind: StepKind::Finish,
                vg: format!("{}/", set.path),
                pid: d.pid.clone(),
                cver: None,
                // Nothing queued follows: the path stays, and writes go to the
                // entry's winner, never to a member that is not canonical.
                src: None,
                dest: set.path.clone(),
                parent_pid: None,
                is_dir: true,
                hooks: false,
                bytes: None,
                series: None,
                expect_dup: false,
                stay: None,
            });
        }
        Ok(plan)
    }

    /// The winner and losers of a set (library paths of the variant entries).
    fn set_paths(&self, set: &VariantSet) -> (RelPath, Vec<RelPath>) {
        let idx = self.core.index.lock();
        let kids = idx.children(set.parent_eid);
        let stems = archive_stems(kids.iter().map(|k| k.name.as_str()));
        let vars: Vec<crate::index::Entry> = if set.scope.stem {
            // The entries of the stem's files, the archives' first, oldest first; one
            // per exact stem (the first is the winner's spelling).
            let mut v: Vec<crate::index::Entry> = kids
                .into_iter()
                .filter(|k| !k.is_dir && file_key(&k.name, &stems).1 == set.group)
                .collect();
            let archive = |e: &crate::index::Entry| split_name(&e.name, &stems).2 == Part::Archive;
            v.sort_by(|a, b| {
                (!archive(a), a.created_ms, &a.winner_pid).cmp(&(
                    !archive(b),
                    b.created_ms,
                    &b.winner_pid,
                ))
            });
            let mut stems_seen = HashSet::new();
            v.retain(|e| stems_seen.insert(split_name(&e.name, &stems).0));
            v
        } else {
            // Files folding like the folders are blocked in the plan, never merged.
            idx.variants(set.parent_eid, &set.scope.key)
                .into_iter()
                .filter(|e| e.is_dir)
                .collect()
        };
        let paths: Vec<RelPath> = vars
            .iter()
            .filter_map(|e| set.parent.join(e.name.clone()))
            .collect();
        match paths.split_first() {
            Some((w, l)) => (w.clone(), l.to_vec()),
            None => (RelPath::root(), Vec::new()),
        }
    }

    /// The paths the policy's busy check covers: each variant, and each stem's
    /// archive.
    fn busy_paths(&self, set: &VariantSet, winner: &RelPath, losers: &[RelPath]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for r in std::iter::once(winner).chain(losers) {
            out.push(self.core.abs(r));
            if set.scope.stem {
                let (stem, _, _) = split_name(last_name(r), &HashSet::new());
                if let Some(cbz) = set.parent.join(format!("{stem}.cbz")) {
                    out.push(self.core.abs(&cbz));
                }
            }
        }
        out
    }

    /// A live op (not a merge step) writes under the scope.
    fn pending_in(&self, scope: &Scope) -> bool {
        self.core
            .ops
            .lock()
            .values()
            .any(|o| o.group.is_none() && o.state.live() && scope.covers(&folded(&o.dest)))
    }

    /// Finished merges of this scope by `origin` (`auto`, `dedup`) in the last 24 h.
    fn recreations(&self, scope: &Scope, origin: &str) -> u64 {
        let since = now_ms() - RECREATE_WINDOW.as_millis() as i64;
        self.core
            .state
            .with("recreations", |c| {
                c.query_row(
                    "SELECT COUNT(*) FROM merge_group WHERE scope = ?1 AND origin = ?3 \
                     AND state = 'done' AND created_at >= ?2 AND moved + trashed > 0",
                    params![scope.json(), since, origin],
                    |r| r.get::<_, i64>(0),
                )
            })
            .unwrap_or(0) as u64
    }

    fn block_recreated(&self, winner: &RelPath, losers: &[RelPath]) {
        for l in losers {
            self.record_blocks(&[Block {
                this: vec![l.clone()],
                that: vec![winner.clone()],
                detail: RECREATING.to_string(),
            }]);
        }
    }

    fn record_blocks(&self, blocks: &[Block]) {
        for b in blocks {
            let Some(first) = b.this.first() else {
                continue;
            };
            let pid = self
                .core
                .index
                .lock()
                .lookup(first)
                .and_then(|e| e.winner_pid);
            let s = |v: &[RelPath]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
            self.core.state.merge_block_add(
                &first.to_string(),
                pid.as_deref(),
                &b.detail,
                &s(&b.this),
                &s(&b.that),
            );
        }
    }

    // ---- planning ---------------------------------------------------------------

    /// [`Backend::contents`] of the folder `pid`: what Bunko lists there, and whether there
    /// is anything else.
    fn contents(&self, pid: &str) -> Result<(Vec<RNode>, Unlisted), BErr> {
        let backend = self.core.backend.clone();
        let pid = pid.to_string();
        self.block_on_as("case merge", Some(ApiClass::Background), async move {
            let mut listed = Vec::new();
            let mut sink = |n: RNode| {
                if !n.trashed {
                    listed.push(n);
                }
            };
            let rest = backend.contents(&pid, &mut sink).await?;
            Ok((listed, rest))
        })
    }

    fn list(&self, pid: &str) -> Result<Vec<RNode>, BErr> {
        let backend = self.core.backend.clone();
        let pid = pid.to_string();
        self.block_on_as("case merge", Some(ApiClass::Background), async move {
            let mut out = Vec::new();
            let r = {
                let mut sink = |n: RNode| {
                    if !n.trashed {
                        out.push(n);
                    }
                };
                backend.list_dir(&pid, &mut sink).await
            };
            r.map(|()| out)
        })
    }

    /// What is in the folder `pid`, asked of the storage now ([`Backend::contents`]).
    fn left_in(&self, pid: &str) -> Result<Left, BErr> {
        let (listed, rest) = self.contents(pid)?;
        Ok(match rest {
            _ if !listed.is_empty() => Left::Listed,
            Unlisted { other: true, .. } => Left::Other,
            Unlisted { young: true, .. } => Left::Young,
            _ => Left::Nothing,
        })
    }

    /// A losing member was listed empty: whether its finish is worth a step. Not while all
    /// there is may be junk later: the step could only find that out again, and the scope is
    /// planned again within [`EVENT_RETAIN`].
    fn emptied(&self, plan: &mut Plan, pid: &str) -> Result<bool, Defer> {
        let left = self.left_in(pid).map_err(defer)?;
        if matches!(left, Left::Nothing | Left::Other) {
            plan.empty.push((pid.to_string(), left));
        }
        Ok(left != Left::Young)
    }

    fn holds_unseen(&self, pid: &str) -> Result<bool, BErr> {
        let (core, pid) = (self.core.clone(), pid.to_string());
        self.block_on_as("case merge", Some(ApiClass::Background), async move {
            core.holds_unseen(&pid).await
        })
    }

    /// Whether the folder `pid` holds nothing: neither in the storage now nor in the index
    /// (which also shows what Bunko has yet to upload there).
    fn is_empty(&self, pid: &str) -> Result<bool, BErr> {
        let indexed = {
            let idx = self.core.index.lock();
            idx.entry_by_pid(pid)
                .is_some_and(|e| !idx.children(e.eid).is_empty())
        };
        Ok(!indexed && self.left_in(pid)? == Left::Nothing)
    }

    fn stat(&self, pid: &str) -> Result<Option<RNode>, BErr> {
        let backend = self.core.backend.clone();
        let pid = pid.to_string();
        self.block_on_as("case merge", Some(ApiClass::Background), async move {
            backend.stat(&pid).await
        })
    }

    /// The bytes of a small file version (pinned, through the blob cache).
    fn bytes_of(&self, n: &RNode) -> Result<Vec<u8>, Defer> {
        if n.size > SMALL_MAX {
            return Err(defer(format!("{} is too large to read whole", n.pid)));
        }
        self.small_bytes(&ver(n)).map(|(d, _)| d).map_err(defer)
    }

    /// The sha256 of a large version from a pinned spooled copy, downloaded in the
    /// background class.
    fn spooled_sha(&self, n: &RNode) -> Result<[u8; 32], BErr> {
        let core = self.core.clone();
        let v = ver(n);
        self.block_on_as("case merge", Some(ApiClass::Background), async move {
            let admitted = core
                .spool
                .admit(&v.key(), v.size, true)
                .await
                .map_err(|e| BErr::Transient(format!("spool: {e}")))?;
            let Some((pin, new)) = admitted else {
                return Err(BErr::Transient("no spool room".into()));
            };
            if new {
                let task_pin = pin.clone_pin();
                tokio::spawn(governor::scoped(
                    ApiClass::Background,
                    core.clone().download(task_pin, v.clone()),
                ));
            }
            let fill = pin.entry.wait(u64::MAX).await;
            match fill.done {
                Some(Ok(())) => pin
                    .entry
                    .sha256
                    .get()
                    .copied()
                    .ok_or_else(|| BErr::Transient("the spooled copy has no hash".into())),
                Some(Err(e)) => Err(e),
                None => Err(BErr::Transient("the spool download stopped".into())),
            }
        })
    }

    /// §5.9 Identical: an equal provider hash of the same kind, else the blob sha256
    /// (files up to 4 MiB), else size and then the sha256 of pinned spooled copies.
    fn identical(&self, a: &RNode, b: &RNode) -> Result<bool, Defer> {
        if a.is_dir || b.is_dir || a.size != b.size {
            return Ok(false);
        }
        if let (Some((ka, ha)), Some((kb, hb))) = (&a.hash, &b.hash)
            && ka == kb
        {
            return Ok(ha.eq_ignore_ascii_case(hb));
        }
        if a.size <= SMALL_MAX {
            let sa = self.small_bytes(&ver(a)).map_err(defer)?.1;
            let sb = self.small_bytes(&ver(b)).map_err(defer)?.1;
            return Ok(sa == sb);
        }
        let sa = self.spooled_sha(a).map_err(defer)?;
        let sb = self.spooled_sha(b).map_err(defer)?;
        Ok(sa == sb)
    }

    fn plan_set(&self, set: &VariantSet, policy: &dyn CaseMergePolicy) -> Result<Plan, Defer> {
        let mut plan = Plan::default();
        let (winner, losers) = self.set_paths(set);
        if set.scope.stem {
            // Same-folder file variants: one folder, renames.
            let (members, target) = {
                let idx = self.core.index.lock();
                let members: Vec<Pid> = idx
                    .members(set.parent_eid)
                    .into_iter()
                    .map(|n| n.pid)
                    .collect();
                let target = if set.parent_eid == ROOT_EID {
                    idx.roots().first().cloned()
                } else {
                    idx.entry(set.parent_eid).and_then(|e| e.winner_pid)
                };
                (members, target)
            };
            let target = target.ok_or_else(|| defer("the folder has no node"))?;
            let mut files = Vec::new();
            for m in &members {
                files.extend(
                    self.list(m)
                        .map_err(defer)?
                        .into_iter()
                        .filter(|n| !n.is_dir),
                );
            }
            let names: Vec<String> = files.iter().map(|n| nfc(&n.name_raw)).collect();
            let stems = archive_stems(names.iter().map(String::as_str));
            let all: Vec<Named> = files.into_iter().map(|n| named(n, &stems)).collect();
            let wstem = split_name(last_name(&winner), &stems).0;
            let group: Vec<Named> = all.iter().filter(|n| n.key == set.group).cloned().collect();
            let (wg, lg): (Vec<Named>, Vec<Named>) =
                group.into_iter().partition(|n| n.stem == wstem);
            let taken: HashSet<String> = all.iter().map(|n| fold(&n.name)).collect();
            plan.taken.insert(target.clone(), taken);
            // Without a file of the winning spelling (the index still shows one) there is
            // nothing to merge with: planned again once the feed brought that.
            if !wg.is_empty() && !lg.is_empty() {
                self.pair(
                    policy,
                    &set.group,
                    &wg,
                    &lg,
                    &target,
                    &set.parent,
                    &set.parent,
                    &mut plan,
                )?;
            }
            return Ok(plan);
        }
        // Folders. A file that folds like them stays (file vs folder).
        let (w_members, files_vs) = {
            let idx = self.core.index.lock();
            let w_members: Vec<Pid> = idx
                .lookup(&winner)
                .map(|e| idx.members(e.eid).into_iter().map(|n| n.pid).collect())
                .unwrap_or_default();
            let files: Vec<RelPath> = idx
                .variants(set.parent_eid, &set.scope.key)
                .into_iter()
                .filter(|e| !e.is_dir)
                .filter_map(|e| set.parent.join(e.name))
                .collect();
            (w_members, files)
        };
        for f in files_vs {
            plan.blocks.push(Block {
                this: vec![f],
                that: vec![winner.clone()],
                detail: FILE_VS_FOLDER.into(),
            });
        }
        if w_members.is_empty() {
            return Err(defer("the winning folder has no node"));
        }
        for l in &losers {
            let l_members: Vec<Pid> = {
                let idx = self.core.index.lock();
                idx.lookup(l)
                    .map(|e| idx.members(e.eid).into_iter().map(|n| n.pid).collect())
                    .unwrap_or_default()
            };
            if l_members.is_empty() {
                continue;
            }
            self.plan_dirs(policy, &winner, &w_members, l, &l_members, &mut plan)?;
        }
        Ok(plan)
    }

    /// Merge the folder `l` (members `l_members`) into `w` (members `w_members`,
    /// the first is the target), recursively.
    fn plan_dirs(
        &self,
        policy: &dyn CaseMergePolicy,
        w: &RelPath,
        w_members: &[Pid],
        l: &RelPath,
        l_members: &[Pid],
        plan: &mut Plan,
    ) -> Result<(), Defer> {
        let target = w_members[0].clone();
        let mut w_kids = Vec::new();
        for m in w_members {
            w_kids.extend(self.list(m).map_err(defer)?);
        }
        let mut l_kids = Vec::new();
        let mut finish = Vec::new();
        for m in l_members {
            let kids = self.list(m).map_err(defer)?;
            if !kids.is_empty() || self.emptied(plan, m)? {
                finish.push(m);
            }
            l_kids.extend(kids);
        }
        let taken: HashSet<String> = w_kids.iter().map(|n| fold(&nfc(&n.name_raw))).collect();
        plan.taken.entry(target.clone()).or_default().extend(taken);
        // Folders: same fold → recursive; else move in whole.
        let mut w_dirs: HashMap<String, Vec<RNode>> = HashMap::new();
        for n in w_kids.iter().filter(|n| n.is_dir) {
            w_dirs
                .entry(fold(&nfc(&n.name_raw)))
                .or_default()
                .push(n.clone());
        }
        for v in w_dirs.values_mut() {
            v.sort_by(|a, b| (a.created_ms, &a.pid).cmp(&(b.created_ms, &b.pid)));
        }
        let w_file_folds: HashMap<String, String> = w_kids
            .iter()
            .filter(|n| !n.is_dir)
            .map(|n| (fold(&nfc(&n.name_raw)), nfc(&n.name_raw)))
            .collect();
        let mut l_dirs: Vec<(String, Vec<RNode>)> = Vec::new();
        for n in l_kids.iter().filter(|n| n.is_dir) {
            let name = nfc(&n.name_raw);
            match l_dirs.iter_mut().find(|(k, _)| *k == name) {
                Some((_, v)) => v.push(n.clone()),
                None => l_dirs.push((name, vec![n.clone()])),
            }
        }
        for (name, nodes) in l_dirs {
            let f = fold(&name);
            let Some(lsub) = l.join(name.clone()) else {
                continue;
            };
            if let Some(wds) = w_dirs.get(&f) {
                let wname = wds
                    .iter()
                    .find(|n| nfc(&n.name_raw) == name)
                    .map_or_else(|| nfc(&wds[0].name_raw), |n| nfc(&n.name_raw));
                let mut sub: Vec<&RNode> =
                    wds.iter().filter(|n| nfc(&n.name_raw) == wname).collect();
                sub.sort_by(|a, b| (a.created_ms, &a.pid).cmp(&(b.created_ms, &b.pid)));
                let sub_members: Vec<Pid> = sub.iter().map(|n| n.pid.clone()).collect();
                let Some(wsub) = w.join(wname) else { continue };
                let mut lsorted = nodes.clone();
                lsorted.sort_by(|a, b| (a.created_ms, &a.pid).cmp(&(b.created_ms, &b.pid)));
                let l_sub: Vec<Pid> = lsorted.iter().map(|n| n.pid.clone()).collect();
                self.plan_dirs(policy, &wsub, &sub_members, &lsub, &l_sub, plan)?;
            } else if let Some(wf) = w_file_folds.get(&f) {
                plan.blocks.push(Block {
                    this: vec![lsub],
                    that: w.join(wf.clone()).into_iter().collect(),
                    detail: FILE_VS_FOLDER.into(),
                });
            } else {
                let Some(dest) = w.join(name.clone()) else {
                    continue;
                };
                for n in &nodes {
                    plan.steps.push(Planned::mv(
                        &format!("{l}/{f}"),
                        n,
                        lsub.clone(),
                        dest.clone(),
                        &target,
                    ));
                }
                plan.taken.entry(target.clone()).or_default().insert(f);
            }
        }
        // Files, as volume groups by folded stem.
        let w_files: Vec<RNode> = w_kids.iter().filter(|n| !n.is_dir).cloned().collect();
        let l_files: Vec<RNode> = l_kids.iter().filter(|n| !n.is_dir).cloned().collect();
        let names: Vec<String> = w_files
            .iter()
            .chain(&l_files)
            .map(|n| nfc(&n.name_raw))
            .collect();
        let stems = archive_stems(names.iter().map(String::as_str));
        let wn: Vec<Named> = w_files.into_iter().map(|n| named(n, &stems)).collect();
        let ln: Vec<Named> = l_files.into_iter().map(|n| named(n, &stems)).collect();
        let w_dir_folds: HashSet<&String> = w_dirs.keys().collect();
        let mut keys: Vec<String> = Vec::new();
        for n in &ln {
            if !keys.contains(&n.key) {
                keys.push(n.key.clone());
            }
        }
        for key in keys {
            let lg: Vec<Named> = ln.iter().filter(|n| n.key == key).cloned().collect();
            if let Some(f) = lg.iter().find(|n| w_dir_folds.contains(&fold(&n.name))) {
                let dir = nfc(&w_dirs[&fold(&f.name)][0].name_raw);
                plan.blocks.push(Block {
                    this: lg.iter().filter_map(|n| l.join(n.name.clone())).collect(),
                    that: w.join(dir).into_iter().collect(),
                    detail: FILE_VS_FOLDER.into(),
                });
                continue;
            }
            let wg: Vec<Named> = wn.iter().filter(|n| n.key == key).cloned().collect();
            self.pair(policy, &key, &wg, &lg, &target, w, l, plan)?;
        }
        for m in finish {
            plan.finishes.push(Planned {
                kind: StepKind::Finish,
                vg: format!("{l}/"),
                pid: m.clone(),
                cver: None,
                // Where Bunko's own writes still queued for the loser go instead.
                src: Some(w.clone()),
                dest: l.clone(),
                parent_pid: None,
                is_dir: true,
                hooks: false,
                bytes: None,
                series: None,
                expect_dup: false,
                stay: None,
            });
        }
        Ok(())
    }

    /// The next free `<stem>.<id>.mokuro` in `target` starting from `base` (`base`
    /// itself first, then `-2`, `-3`, …).
    fn free_layer(plan: &mut Plan, target: &str, stem: &str, base: &str, ext: &str) -> String {
        let taken = plan.taken.entry(target.to_string()).or_default();
        let base = strip_counter(base).to_string();
        let mut n = 1u32;
        loop {
            let id = if n == 1 {
                base.clone()
            } else {
                format!("{base}-{n}")
            };
            let name = format!("{stem}.{id}{ext}");
            if !taken.contains(&fold(&name)) {
                taken.insert(fold(&name));
                return name;
            }
            n += 1;
        }
    }

    /// Pair one loser volume group with the winner's of the same folded stem
    /// (§5.9 Volume groups).
    #[allow(clippy::too_many_arguments)]
    fn pair(
        &self,
        policy: &dyn CaseMergePolicy,
        key: &str,
        wg: &[Named],
        lg: &[Named],
        target: &str,
        w: &RelPath,
        l: &RelPath,
        plan: &mut Plan,
    ) -> Result<(), Defer> {
        let vg = format!("{l}/{key}");
        if lg.iter().any(|n| {
            l.join(n.name.clone())
                .is_some_and(|p| is_series_queue_path(&p))
        }) {
            return self.pair_queue_files(vg, wg, lg, target, w, l, plan);
        }
        let lpath = |n: &Named| l.join(n.name.clone());
        let wpath = |n: &Named| w.join(n.name.clone());
        let block = |plan: &mut Plan, detail: String| {
            plan.blocks.push(Block {
                this: lg.iter().filter_map(lpath).collect(),
                that: wg.iter().filter_map(wpath).collect(),
                detail,
            });
        };
        // One file in both folders (Drive files of old may have two parents) is no copy of
        // itself: trashing "the other one" would trash the only one.
        if let Some(both) = lg
            .iter()
            .find(|lf| wg.iter().any(|wf| wf.node.pid == lf.node.pid))
        {
            block(
                plan,
                format!("{} is one file that is in both folders", both.name),
            );
            return Ok(());
        }
        let series_dir = w.segments().len() == 1;
        let is_series = |n: &Named| {
            series_dir
                && n.part == Part::Other
                && bunko_core::names::is_fixed_name(&n.name, "series.json")
        };
        let wstem = wg
            .iter()
            .find(|n| n.part == Part::Archive)
            .or_else(|| wg.first())
            .map(|n| n.stem.clone());
        let mut lsorted: Vec<&Named> = lg.iter().collect();
        lsorted.sort_by_key(|n| n.part != Part::Archive);
        let (mut moves, mut l_trash, mut submits) = (Vec::new(), Vec::new(), Vec::new());
        let mut archives_identical = false;
        for lf in lsorted {
            let Some(lrel) = lpath(lf) else { continue };
            if is_series(lf) {
                let Some(series) = w.join("series.json") else {
                    continue;
                };
                // It gives way to its facts in Bunko, for the series folder that stays.
                let stay = self.core.index.lock().node(target);
                submits.push(Planned {
                    kind: StepKind::Submit,
                    vg: vg.clone(),
                    pid: lf.node.pid.clone(),
                    cver: Some(lf.node.cver.clone()),
                    src: None,
                    dest: lrel,
                    parent_pid: None,
                    is_dir: false,
                    hooks: true,
                    bytes: None,
                    series: Some(series),
                    expect_dup: false,
                    stay: stay.as_ref().map(|n| Stay::of(n, w)),
                });
                continue;
            }
            let counterpart = wg
                .iter()
                .find(|wf| fold(&wf.suffix) == fold(&lf.suffix) && wf.part == lf.part);
            let Some(wf) = counterpart else {
                // Only the loser has it: in it goes, under the winner's stem.
                let name = match &wstem {
                    Some(s) => format!("{s}{}", lf.suffix),
                    None => lf.name.clone(),
                };
                let Some(dest) = w.join(name.clone()) else {
                    continue;
                };
                plan.taken
                    .entry(target.to_string())
                    .or_default()
                    .insert(fold(&name));
                moves.push(Planned::mv(&vg, &lf.node, lrel, dest, target));
                continue;
            };
            let Some(wrel) = wpath(wf) else { continue };
            if self.identical(&wf.node, &lf.node)? {
                if lf.part == Part::Archive {
                    archives_identical = true;
                }
                l_trash.push(Planned::trash(
                    &vg,
                    &lf.node,
                    lrel,
                    Stay::of(&wf.node, &wrel),
                ));
                continue;
            }
            match &lf.part {
                Part::Archive => {
                    block(plan, format!("{lrel} and {wrel} are different archives"));
                    return Ok(());
                }
                Part::Cover => {
                    l_trash.push(Planned::trash(
                        &vg,
                        &lf.node,
                        lrel,
                        Stay::of(&wf.node, &wrel),
                    ));
                }
                Part::Main => {
                    if !archives_identical || fold(&lf.suffix).ends_with(".gz") {
                        block(
                            plan,
                            format!("{lrel} and {wrel} hold different OCR for this volume"),
                        );
                        return Ok(());
                    }
                    let choice = policy.prefer_main(&self.core.abs(&wrel), &self.core.abs(&lrel));
                    if choice == MergeChoice::Block {
                        block(
                            plan,
                            format!(
                                "{lrel} and {wrel} hold different OCR, and neither (or both) \
                                 matches the primary OCR setting"
                            ),
                        );
                        return Ok(());
                    }
                    // No copy is kept (owner decision, 2026-11-01). A: the loser's main
                    // is trashed below, like any other superseded file. B: its bytes
                    // replace the winner's in place and the loser's node is trashed;
                    // where the provider's replace makes a new node, the winner's old
                    // node goes to the trash too ([`Self::replaced`]).
                    let mut stay = Stay::of(&wf.node, &wrel);
                    if choice == MergeChoice::B {
                        // The version to rely on is the one the replace makes.
                        stay.cver = None;
                        // The loser's main replaces the winner's in place: a new version
                        // of the winner's node, based on the version judged here. The
                        // winner's stays untouched until that replace has committed; a
                        // 412 or any failure blocks the group instead.
                        let new_bytes = self.bytes_of(&lf.node)?;
                        moves.push(Planned {
                            kind: StepKind::Replace,
                            vg: vg.clone(),
                            pid: wf.node.pid.clone(),
                            cver: Some(wf.node.cver.clone()),
                            src: Some(lrel.clone()),
                            dest: wrel.clone(),
                            parent_pid: Some(target.to_string()),
                            is_dir: false,
                            hooks: true,
                            bytes: Some(new_bytes),
                            series: None,
                            expect_dup: false,
                            stay: None,
                        });
                    }
                    l_trash.push(Planned::trash(&vg, &lf.node, lrel, stay));
                }
                Part::Layer(id) if policy.is_unstamped_layer(id) => {
                    let stem = wstem.clone().unwrap_or_else(|| wf.stem.clone());
                    let ext = &lf.suffix[1 + id.len()..];
                    let name = Self::free_layer(plan, target, &stem, id, ext);
                    let Some(dest) = w.join(name) else { continue };
                    moves.push(Planned::mv(&vg, &lf.node, lrel, dest, target));
                }
                // What a file manager keeps for a folder says nothing about the other one.
                Part::Other if is_folder_litter(&lf.name) => {
                    l_trash.push(Planned::trash(
                        &vg,
                        &lf.node,
                        lrel,
                        Stay::of(&wf.node, &wrel),
                    ));
                }
                Part::Layer(_) | Part::Other => {
                    block(plan, format!("{lrel} and {wrel} differ"));
                    return Ok(());
                }
            }
        }
        plan.steps.extend(moves);
        plan.submits.extend(submits);
        plan.l_trash.extend(l_trash);
        Ok(())
    }

    /// The queue file `n` as a reader of the series folder `dir` takes it: its revision and
    /// its bytes, or `None` for one no reader goes by (another Bunko's, another series', or
    /// one that does not parse or that the storage does not give out). Of the files this
    /// Bunko wrote for a series, the last one says all there is to say. An error is one that
    /// may pass.
    fn queue_file_of(&self, n: &RNode, dir: &RelPath) -> Result<Option<(u64, Vec<u8>)>, Defer> {
        if n.is_dir || n.size > SMALL_MAX {
            return Ok(None);
        }
        let bytes = match self.small_version(&ver(n)) {
            Ok((bytes, _)) => bytes,
            Err(e) if retryable(&e) => return Err(defer(e)),
            Err(e) => {
                tracing::info!(%dir, "case merge: the queue file there cannot be read: {e}");
                return Ok(None);
            }
        };
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let ours = body["instance_id"].as_str() == Some(&self.core.instance_id)
            && body["series"].as_str().map(fold) == Some(fold(last_name(dir)));
        let rev = body["rev"].as_u64().filter(|_| ours);
        Ok(rev.map(|r| (r, bytes)))
    }

    /// The OCR queue file of a series, in both folders: they never block each other, as
    /// Bunko writes them. The one readers go by stays, in the winner; the loser's goes to the
    /// trash once it does. One that only the loser has moves in, unread.
    #[allow(clippy::too_many_arguments)]
    fn pair_queue_files(
        &self,
        vg: String,
        wg: &[Named],
        lg: &[Named],
        target: &str,
        w: &RelPath,
        l: &RelPath,
        plan: &mut Plan,
    ) -> Result<(), Defer> {
        if w == l {
            // Two spellings of its name in one folder: the queue file's writer removes the
            // one that is not its own.
            return Ok(());
        }
        if wg.is_empty() {
            // Another copy in the loser waits for the next pass.
            if let Some(lf) = lg.first()
                && let (Some(lrel), Some(dest)) = (l.join(lf.name.clone()), w.join(lf.name.clone()))
            {
                plan.steps
                    .push(Planned::mv(&vg, &lf.node, lrel, dest, target));
            }
            return Ok(());
        }
        type Best = Option<(Option<(u64, Vec<u8>)>, Named)>;
        let rev = |f: &Option<(u64, Vec<u8>)>| f.as_ref().map(|(rev, _)| *rev);
        let best = |files: &[Named], dir: &RelPath| -> Result<Best, Defer> {
            let mut best: Best = None;
            for f in files {
                let file = self.queue_file_of(&f.node, dir)?;
                if best.as_ref().is_none_or(|(b, _)| rev(&file) > rev(b)) {
                    best = Some((file, f.clone()));
                }
            }
            Ok(best)
        };
        let (Some((l_file, lf)), Some((w_file, wf))) = (best(lg, l)?, best(wg, w)?) else {
            return Ok(());
        };
        let Some(lrel) = l.join(lf.name.clone()) else {
            return Ok(());
        };
        let Some(wrel) = w.join(wf.name.clone()) else {
            return Ok(());
        };
        let mut stay = Stay::of(&wf.node, &wrel);
        if rev(&l_file) > rev(&w_file) {
            // The version to rely on is the one the replace makes.
            stay.cver = None;
            plan.steps.push(Planned {
                kind: StepKind::Replace,
                bytes: l_file.map(|(_, bytes)| bytes),
                ..Planned::mv(&vg, &wf.node, lrel, wrel, target)
            });
        }
        for f in lg.iter().filter(|f| f.node.pid != wf.node.pid) {
            if let Some(rel) = l.join(f.name.clone()) {
                plan.l_trash
                    .push(Planned::trash(&vg, &f.node, rel, stay.clone()));
            }
        }
        Ok(())
    }

    // ---- the journal ------------------------------------------------------------

    fn persist_group(
        &self,
        scope: &Scope,
        parent: &RelPath,
        winner: &str,
        losers: &[String],
        origin: &str,
        plan: &Plan,
    ) -> io::Result<String> {
        let gid = random_id();
        let losers_j = serde_json::to_string(losers).unwrap_or_else(|_| "[]".into());
        // A pass sees the group with all its steps, or not yet (`journal`).
        let _journal = self.merge.journal.lock();
        // Busy from now on, until the group closes.
        self.merge.open_group(&gid, scope, || {
            self.core.state.with("merge_group", |c| {
                c.execute(
                    "INSERT INTO merge_group(id, scope, stem, parent, winner, losers, origin, state, created_at) \
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 'open', ?8)",
                    params![
                        gid,
                        scope.json(),
                        scope.stem,
                        parent.to_string(),
                        winner,
                        losers_j,
                        origin,
                        now_ms()
                    ],
                )
                .map(|_| ())
            })
        })?;
        self.core
            .fail_at("MERGE_GROUP")
            .map_err(|_| io::Error::other("the store stopped (failpoint)"))?;
        for p in plan.ordered() {
            let kind = match p.kind {
                StepKind::Move => OpKind::Move,
                StepKind::Replace => OpKind::Put,
                StepKind::Trash | StepKind::Submit | StepKind::Finish => OpKind::Trash,
            };
            let id = self.core.next_seq();
            let mut op = Op::new(
                id,
                kind,
                p.dest.clone(),
                Origin::Admin,
                Durability::Deferred,
            );
            op.src = p.src.clone();
            op.target_pid = Some(p.pid.clone());
            op.parent_pid = p.parent_pid.clone();
            op.group = Some(gid.clone());
            op.extra = serde_json::to_string(&Extra {
                step: p.kind,
                vg: p.vg.clone(),
                is_dir: p.is_dir,
                cver: p.cver.clone(),
                hooks: p.hooks,
                series: p.series.as_ref().map(ToString::to_string),
                expect_dup: p.expect_dup,
                stay: p.stay.clone(),
                aside: None,
            })
            .ok();
            if let Some(bytes) = &p.bytes {
                let tmp = self
                    .core
                    .dir
                    .join("staging")
                    .join(format!("merge-{}", random_id()));
                std::fs::write(&tmp, bytes)?;
                let (name, size, sha) = self.core.take_bytes(&tmp, id)?;
                op.staged = Some(name);
                op.size = size;
                op.sha256 = Some(sha);
                op.mode = match p.kind {
                    StepKind::Replace => Mode::Replace {
                        base: p.cver.clone().map(bunko_store::Version::new),
                    },
                    _ => Mode::CreateNew,
                };
            }
            op.state = OpState::Held;
            self.core.save_op(&op)?;
        }
        Ok(gid)
    }

    fn group_flag(&self, gid: &str, col: &str) -> bool {
        self.core
            .state
            .with("merge_group_flag", |c| {
                c.query_row(
                    &format!("SELECT {col} FROM merge_group WHERE id = ?1"),
                    [gid],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
            })
            .ok()
            .flatten()
            .unwrap_or(0)
            != 0
    }

    fn group_bump(&self, gid: &str, col: &str) {
        let _ = self.core.state.with("merge_group_bump", |c| {
            c.execute(
                &format!("UPDATE merge_group SET {col} = {col} + 1 WHERE id = ?1"),
                [gid],
            )
        });
    }

    fn group_set_no_trash(&self, gid: &str) {
        let _ = self.core.state.with("merge_group_no_trash", |c| {
            c.execute("UPDATE merge_group SET no_trash = 1 WHERE id = ?1", [gid])
        });
    }

    /// Run a group's remaining steps in order; close it when none is left.
    fn run_group(&self, gid: &str, policy: &dyn CaseMergePolicy) -> Result<GroupEnd, Crash> {
        let mut end = GroupEnd::Done;
        self.merge.above.lock().clear();
        loop {
            let next: Option<Op> = self
                .core
                .ops
                .lock()
                .values()
                .find(|o| o.group.as_deref() == Some(gid) && o.state.live())
                .cloned();
            let Some(op) = next else { break };
            if !self.can_run() {
                return Ok(GroupEnd::Paused);
            }
            match self.run_step(gid, op)? {
                StepEnd::Done => {}
                StepEnd::Pause => return Ok(GroupEnd::Paused),
                StepEnd::Replan => end = GroupEnd::Replan,
            }
        }
        self.close_group(gid, policy);
        Ok(end)
    }

    /// Audit the group, then mark it done and its scope free at once: whoever sees
    /// the merge finished (`done` under "Recent merges", or the scope no longer
    /// busy) finds its audit record. A crash between the audit and `done` audits the
    /// group again when it resumes (at least once, never lost).
    fn close_group(&self, gid: &str, policy: &dyn CaseMergePolicy) {
        let at = now_ms();
        // The record as it reads once closed.
        let rec = self
            .recent_merges()
            .into_iter()
            .find(|r| r.id == gid)
            .map(|r| MergeRecord {
                state: "done".into(),
                finished_at: Some(at),
                ..r
            });
        if let Some(rec) = &rec {
            policy.audit(rec);
        }
        self.merge.close_group(gid, || {
            let _ = self.core.state.with("merge_group_close", |c| {
                c.execute(
                    "UPDATE merge_group SET state = 'done', finished_at = ?2 WHERE id = ?1",
                    params![gid, at],
                )
            });
        });
        if let Some(rec) = rec {
            if rec.origin == "dedup" {
                tracing::info!(
                    "[STORAGE] Duplicate merge of {} done: {} moved, {} trashed, {} blocked",
                    RelPath::parse(&rec.winner).map_or_else(|| rec.winner.clone(), |p| shown(&p)),
                    rec.moved,
                    rec.trashed,
                    rec.blocked
                );
            } else {
                tracing::info!(
                    "[STORAGE] Case merge into {} done: {} moved, {} trashed, {} blocked",
                    rec.winner,
                    rec.moved,
                    rec.trashed,
                    rec.blocked
                );
            }
        }
    }

    /// A step met a block: record it, and drop the rest of its volume group. A series' queue
    /// file is Bunko's own, with nothing to choose about: its steps are only dropped.
    fn block_vg(&self, gid: &str, op: &Op, detail: String) {
        let vg = extra_of(op).map(|e| e.vg).unwrap_or_default();
        let this: Vec<RelPath> = op.src.clone().into_iter().collect();
        let that = vec![op.dest.clone()];
        let status = is_series_queue_path(&op.dest);
        if status {
            tracing::info!("case merge: {detail}; planned again later");
        } else if this == that {
            // A duplicate merge's step: both copies are at one path, so there is no
            // copy to keep (a `case-merge-blocked` row would offer to trash the path).
            self.core.state.conflict_once(
                ConflictRow::FailedOp,
                &op.dest.to_string(),
                op.target_pid.as_deref(),
                &detail,
            );
        } else {
            self.record_blocks(&[Block {
                this: if this.is_empty() { that.clone() } else { this },
                that,
                detail,
            }]);
        }
        if !status {
            self.group_bump(gid, "blocked");
        }
        let mut rest = self.live_steps(gid);
        rest.retain(|o| {
            o.id == op.id || extra_of(o).is_some_and(|e| e.vg == vg && e.step != StepKind::Finish)
        });
        // At once: a trash left behind without the replace before it would run.
        self.core.drop_ops(&rest);
    }

    /// The steps of a group that have not run.
    fn live_steps(&self, gid: &str) -> Vec<Op> {
        self.core
            .ops
            .lock()
            .values()
            .filter(|o| o.group.as_deref() == Some(gid) && o.state.live())
            .cloned()
            .collect()
    }

    /// The node of `stay` as the provider has it now, if it is at its place: its folder and
    /// name, and its library path ([`Self::placed`]). An error is one that may pass; anything
    /// else that does not show it is `None`.
    fn in_place(&self, stay: &Stay) -> Result<Option<RNode>, BErr> {
        let n = match self.stat(&stay.pid) {
            Ok(Some(n)) if !n.trashed => n,
            Err(e) if retryable(&e) => return Err(e),
            _ => return Ok(None),
        };
        let path = path_in(&self.core.index.lock(), &n.pid);
        let Some(path) = path.filter(|p| p.to_string() == stay.path) else {
            return Ok(None);
        };
        let there = n.is_dir == stay.is_dir
            && (path.is_root() || n.parent == stay.parent)
            && self.placed(&n, &path)?;
        Ok(there.then_some(n))
    }

    /// Whether `n`, as the provider has just answered, is at the library path `path`: it has
    /// that name, its folder is the one the index shows there, and that folder and every one
    /// above it, up to the library's own, are on the provider where the index has them (the
    /// feed may be a poll behind). Where the id is the path, the answer for `n` says that
    /// already. An error is one that may pass.
    fn placed(&self, n: &RNode, path: &RelPath) -> Result<bool, BErr> {
        let mut above: Vec<RNode> = Vec::new();
        {
            let idx = self.core.index.lock();
            if path.is_root() {
                return Ok(idx.node(&n.pid).is_some_and(|i| same_place(&i, n)));
            }
            if path_in(&idx, &n.pid).is_some_and(|p| p != *path)
                || nfc(&n.name_raw) != last_name(path)
            {
                return Ok(false);
            }
            let mut up = n.parent.clone();
            let mut at = parent_of(path);
            loop {
                let Some(f) = up.filter(|p| path_in(&idx, p).as_ref() == Some(&at)) else {
                    return Ok(false);
                };
                let Some(f) = idx.node(&f) else {
                    return Ok(false);
                };
                up = f.parent.clone();
                above.push(f);
                if at.is_root() {
                    break;
                }
                at = parent_of(&at);
            }
        }
        if self.core.caps().path_ids {
            return Ok(true);
        }
        for f in &above {
            let known = self
                .merge
                .above
                .lock()
                .get(&f.pid)
                .is_some_and(|(at, now)| at.elapsed() < LOOK_KEEP && same_place(f, now));
            if known {
                continue;
            }
            let asked = Instant::now();
            match self.stat(&f.pid) {
                Ok(Some(now)) if same_place(f, &now) => {
                    self.merge.above.lock().insert(f.pid.clone(), (asked, now));
                }
                Err(e) if retryable(&e) => return Err(e),
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// The series' queue file at `path`, if this Bunko wrote the version there and it is
    /// not `judged` (pid and version), the one the plan saw: it was written since, and says
    /// all that any older one says.
    fn newer_queue_file(&self, path: &RelPath, judged: (&str, Option<&str>)) -> Option<RNode> {
        if !is_series_queue_path(path) {
            return None;
        }
        let n = {
            let idx = self.core.index.lock();
            idx.node(&idx.lookup(path)?.winner_pid?)?
        };
        let own = !n.is_dir && self.core.state.is_own(&n.pid, &n.cver);
        (own && (n.pid.as_str(), Some(n.cver.as_str())) != judged).then_some(n)
    }

    /// Whether the copy that stays when a step's file goes is there, now
    /// ([`Self::in_place`]), in the version that makes the other one superfluous
    /// (`facts_in`, a `series.json` whose facts Bunko took: in any; a queue file: also in
    /// one Bunko wrote since).
    fn stays(&self, ex: &Extra, facts_in: bool) -> Result<bool, BErr> {
        let Some(stay) = &ex.stay else {
            return Ok(false);
        };
        let since = RelPath::parse(&stay.path).and_then(|p| {
            let n = self.newer_queue_file(&p, (&stay.pid, stay.cver.as_deref()))?;
            Some(Stay::of(&n, &p))
        });
        let stay = since.as_ref().unwrap_or(stay);
        let Some(n) = self.in_place(stay)? else {
            return Ok(false);
        };
        if facts_in {
            return Ok(true);
        }
        if !stay.is_dir {
            return Ok(stay
                .cver
                .as_ref()
                .is_some_and(|c| unmarked(c) == unmarked(&n.cver)));
        }
        // A folder the owner chose to keep: with something in it.
        match self.list(&stay.pid) {
            Ok(kids) => Ok(!kids.is_empty()),
            Err(e) if retryable(&e) => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// A look said no: the plan no longer fits what is there. The step's file stays where it
    /// is, the group's steps go at once, and a later pass plans again.
    fn replan(&self, gid: &str, op: &Op) -> StepEnd {
        tracing::info!(
            dest = %op.dest,
            "case merge: kept, the file or what the step relies on is gone, elsewhere or changed; \
             planned again later"
        );
        self.core.drop_ops(&self.live_steps(gid));
        StepEnd::Replan
    }

    fn run_step(&self, gid: &str, mut op: Op) -> Result<StepEnd, Crash> {
        let Some(ex) = extra_of(&op) else {
            self.core.drop_op(&op, false);
            return Ok(StepEnd::Done);
        };
        // The submission is answered by the server's hooks: before the op lock. A
        // duplicate merge trashes a refused loser all the same, as the reader's merge
        // does (the refusal is a lost-write conflict); kept, it would hold its member
        // open and the merge would never finish.
        let mut facts_in = false;
        if ex.step == StepKind::Submit {
            let go = match self.submitted(&op, &ex).as_deref() {
                Some("applied") => {
                    facts_in = true;
                    true
                }
                Some("refused") => self.group_origin(gid).as_deref() == Some("dedup"),
                _ => false,
            };
            if !go {
                self.core.drop_op(&op, false);
                return Ok(StepEnd::Done);
            }
        }
        let mut hooks = Vec::new();
        let end = {
            // One op at a time across the store (the §5.7 barrier).
            let _g = self.block_on("case merge", self.core.exec.lock());
            if !self.core.gate_open() {
                return Ok(StepEnd::Pause);
            }
            match ex.step {
                StepKind::Move => self.step_move(gid, &mut op, &ex, &mut hooks),
                StepKind::Trash | StepKind::Submit => {
                    self.step_trash(gid, &mut op, &ex, facts_in, &mut hooks)
                }
                StepKind::Replace => self.step_replace(gid, &mut op, &mut hooks),
                StepKind::Finish => self.step_finish(gid, &mut op, ex, &mut hooks),
            }
        };
        // The DB hooks run once per file, outside the op lock (a hook may write).
        for h in hooks {
            match h {
                HookCall::Merged(a, b, d) => self.core.hooks.merged(&a, &b, d),
                HookCall::Removed(a, d) => self.core.hooks.removed(&a, d),
            }
        }
        end
    }

    fn step_move(
        &self,
        gid: &str,
        op: &mut Op,
        ex: &Extra,
        hooks: &mut Vec<HookCall>,
    ) -> Result<StepEnd, Crash> {
        let (Some(pid), Some(src), Some(parent)) =
            (op.target_pid.clone(), op.src.clone(), op.parent_pid.clone())
        else {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        };
        if let Some(n) = self.newer_queue_file(&op.dest, (&pid, ex.cver.as_deref())) {
            // The winner has got its own since the plan: this one goes instead.
            let ex = Extra {
                stay: Some(Stay::of(&n, &op.dest)),
                ..ex.clone()
            };
            op.dest = src;
            let cver = ex.cver.as_deref();
            return self.trash_node(
                gid,
                op,
                &pid,
                cver,
                ex.hooks,
                false,
                Some((&ex, false)),
                hooks,
            );
        }
        let name = last_name(&op.dest).to_string();
        if op.state == OpState::Uploading
            && let Ok(Some(n)) = self.stat(&pid)
            && !n.trashed
            && n.parent.as_deref() == Some(parent.as_str())
            && nfc(&n.name_raw) == name
        {
            return self.moved(gid, op, &src, &pid, n, ex, hooks, None);
        }
        let current = match self.stat(&pid) {
            Ok(Some(n)) if !n.trashed => n,
            Ok(_) | Err(BErr::NotFound) => {
                // Gone meanwhile (the reader moved or deleted it): re-planned.
                self.core.drop_op(op, false);
                return Ok(StepEnd::Done);
            }
            Err(e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
        };
        // The target folder too: Drive may take a move into a folder that is in the bin.
        let target = self.core.index.lock().node(&parent);
        let there = match &target {
            Some(t) => self.in_place(&Stay::of(t, &parent_of(&op.dest))),
            None => Ok(None),
        };
        // And the file is still where the plan found it: nobody put it elsewhere.
        let there = match there {
            Ok(Some(_)) if current.is_dir != ex.is_dir => Ok(false),
            Ok(Some(_)) => self.placed(&current, &src),
            Ok(None) => Ok(false),
            Err(e) => Err(e),
        };
        match there {
            Ok(true) => {}
            Ok(false) => return Ok(self.replan(gid, op)),
            Err(e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
        }
        op.state = OpState::Uploading;
        let _ = self.core.save_op(op);
        self.core.fail_at("MERGE_MOVE")?;
        let new_parent =
            (current.parent.as_deref() != Some(parent.as_str())).then_some(parent.clone());
        let new_name = (nfc(&current.name_raw) != name).then_some(name.clone());
        let backend = self.core.backend.clone();
        let p2 = pid.clone();
        let window = self.block_on("case merge", self.core.commit_window());
        let r = self.block_on_as("case merge", Some(ApiClass::Background), async move {
            let (parent, name) = (new_parent.as_deref(), new_name.as_deref());
            match current.is_dir {
                true => backend.update_folder(&p2, parent, name).await,
                false => backend.update(&p2, parent, name, None).await,
            }
        });
        match r {
            Ok(n) => {
                self.core.fail_at("MERGE_MOVED")?;
                self.moved(gid, op, &src, &pid, n, ex, hooks, Some(window))
            }
            Err(BErr::NameConflict | BErr::PreconditionFailed) => {
                // WebDAV `Overwrite: F` answered 412: the name is taken.
                self.block_vg(
                    gid,
                    op,
                    format!("{} already exists (the move was refused)", op.dest),
                );
                Ok(StepEnd::Done)
            }
            Err(BErr::NotFound) => {
                self.core.drop_op(op, false);
                Ok(StepEnd::Done)
            }
            Err(e) if retryable(&e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                Ok(StepEnd::Pause)
            }
            Err(e) => {
                self.block_vg(gid, op, format!("the move of {src} failed: {e}"));
                Ok(StepEnd::Done)
            }
        }
    }

    /// COMMITTED for a merge move: ledger, index, events, the DB hooks once, then (on
    /// providers that allow duplicate names) a direct re-list of the winner. `window`
    /// (the commit window, held since the provider call) is released once committed.
    #[allow(clippy::too_many_arguments)]
    fn moved(
        &self,
        gid: &str,
        op: &mut Op,
        src: &RelPath,
        pid: &str,
        n: RNode,
        ex: &Extra,
        hooks: &mut Vec<HookCall>,
        window: Option<OwnedRwLockReadGuard<()>>,
    ) -> Result<StepEnd, Crash> {
        let is_dir = n.is_dir;
        let parent = op.parent_pid.clone().unwrap_or_default();
        let name = nfc(&n.name_raw);
        let dest = op.dest.clone();
        self.core.commit_move(op, src, pid, n)?;
        drop(window);
        self.group_bump(gid, "moved");
        if ex.hooks {
            hooks.push(HookCall::Merged(
                self.core.abs(src),
                self.core.abs(&dest),
                is_dir,
            ));
        }
        if !self.core.caps().path_ids && !ex.expect_dup {
            match self.list(&parent) {
                Ok(kids) => {
                    let same = kids.iter().filter(|k| nfc(&k.name_raw) == name).count();
                    if same > 1 {
                        tracing::warn!(%dest, "case merge: the name now has duplicates; nothing is trashed");
                        self.core.state.conflict_once(
                            ConflictRow::DupFile,
                            &dest.to_string(),
                            Some(pid),
                            "two files have this name after a case merge (a reader upload raced it)",
                        );
                        self.group_set_no_trash(gid);
                    }
                }
                Err(e) => tracing::info!("case merge: re-listing the winner: {e}"),
            }
        }
        Ok(StepEnd::Done)
    }

    fn step_trash(
        &self,
        gid: &str,
        op: &mut Op,
        ex: &Extra,
        facts_in: bool,
        hooks: &mut Vec<HookCall>,
    ) -> Result<StepEnd, Crash> {
        let Some(pid) = op.target_pid.clone() else {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        };
        if self.group_flag(gid, "no_trash") {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        }
        let run_hooks = ex.hooks;
        self.trash_node(
            gid,
            op,
            &pid,
            ex.cver.as_deref(),
            run_hooks,
            ex.is_dir,
            Some((ex, facts_in)),
            hooks,
        )
    }

    /// Trash `pid` if it is still the judged version, of the judged kind (`is_dir`: a
    /// folder), at its place (`op.dest`, [`Self::placed`]), and the copy it gives way to is
    /// there (`relies`, for [`Self::stays`]; `None`: an emptied folder, which gives way to
    /// none). A folder that goes because it is empty, or for good, is asked about once more,
    /// as the last call before it goes. COMMITTED as a ledger trash.
    #[allow(clippy::too_many_arguments)]
    fn trash_node(
        &self,
        gid: &str,
        op: &mut Op,
        pid: &str,
        cver: Option<&str>,
        run_hooks: bool,
        is_dir: bool,
        relies: Option<(&Extra, bool)>,
        hooks: &mut Vec<HookCall>,
    ) -> Result<StepEnd, Crash> {
        let indexed = self.core.index.lock().node(pid);
        let current = match self.stat(pid) {
            Ok(Some(n)) if !n.trashed => n,
            Ok(_) | Err(BErr::NotFound) => {
                let node = indexed;
                if op.state == OpState::Uploading {
                    let dest = op.dest.clone();
                    self.core.commit_trash(op, pid, node)?;
                    self.group_bump(gid, "trashed");
                    if run_hooks {
                        hooks.push(HookCall::Removed(self.core.abs(&dest), is_dir));
                    }
                } else {
                    self.core.drop_op(op, false);
                }
                return Ok(StepEnd::Done);
            }
            Err(e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
        };
        if current.is_dir != is_dir {
            // Where the id is the path (WebDAV, a library folder), a folder can have taken
            // the judged file's place, or a file the folder's: not what was planned.
            return Ok(self.replan(gid, op));
        }
        if !current.is_dir && cver.is_some_and(|c| c != current.cver) {
            // Another version since the plan: left for the next pass.
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        }
        let go = match relies {
            Some((ex, facts_in)) => self.stays(ex, facts_in),
            None => Ok(true),
        };
        let go = match go {
            Ok(true) => self.placed(&current, &op.dest),
            r => r,
        };
        match go {
            Ok(true) => {}
            Ok(false) => return Ok(self.replan(gid, op)),
            Err(e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
        }
        op.state = OpState::Uploading;
        let _ = self.core.save_op(op);
        self.core.fail_at("MERGE_TRASH")?;
        let if_cver =
            (self.core.caps().cas_overwrite && !current.is_dir).then(|| current.cver.clone());
        let core = self.core.clone();
        let p2 = pid.to_string();
        let _window = self.block_on("case merge", self.core.commit_window());
        let empty = match relies {
            None => self.left_in(pid).map(|l| l == Left::Nothing),
            Some((ex, _)) if folder_for_a_file(ex.is_dir, ex.stay.as_ref()) => self.is_empty(pid),
            // Of two folders one was chosen: the other goes with what Bunko shows in it.
            Some(_) if is_dir && self.core.caps().trash_is_final => {
                self.holds_unseen(pid).map(|unseen| !unseen)
            }
            Some(_) => Ok(true),
        };
        match empty {
            Ok(true) => {}
            Err(e) if retryable(&e) => {
                // Nothing was sent.
                op.state = OpState::Held;
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
            Ok(false) | Err(_) => return Ok(self.replan(gid, op)),
        }
        let r = self.block_on_as("case merge", Some(ApiClass::Background), async move {
            core.discard_node(&p2, is_dir.then_some(&[]), false, if_cver.as_deref())
                .await
        });
        match r {
            Ok(_) | Err(BErr::NotFound) => {
                self.core.fail_at("MERGE_TRASHED")?;
                let dest = op.dest.clone();
                let node = indexed.or(Some(current));
                self.core.commit_trash(op, pid, node)?;
                self.group_bump(gid, "trashed");
                if run_hooks {
                    hooks.push(HookCall::Removed(self.core.abs(&dest), is_dir));
                }
                Ok(StepEnd::Done)
            }
            Err(e) if retryable(&e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                Ok(StepEnd::Pause)
            }
            Err(e) => {
                tracing::info!(%pid, "case merge: not trashed ({e}); re-planned later");
                self.core.feed.poll_now(); // a part of it may have gone
                self.core.drop_op(op, false);
                Ok(StepEnd::Done)
            }
        }
    }

    fn step_replace(
        &self,
        gid: &str,
        op: &mut Op,
        hooks: &mut Vec<HookCall>,
    ) -> Result<StepEnd, Crash> {
        let (Some(pid), Some(src), Some(staged)) = (
            op.target_pid.clone(),
            op.src.clone(),
            self.core.staged_path(op),
        ) else {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        };
        let Mode::Replace { base: Some(base) } = op.mode.clone() else {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        };
        let base = base.as_str().to_string();
        if self
            .newer_queue_file(&op.dest, (&pid, Some(&base)))
            .is_some()
        {
            // The winner's is the newer one by now; the loser's still goes.
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        }
        match self.landed_beside(op, &pid) {
            Ok(Some(n)) => return self.replaced(gid, op, &src, &pid, n, hooks),
            Ok(None) => {}
            Err(e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
        }
        let current = match self.stat(&pid) {
            Ok(Some(n)) if !n.trashed => n,
            Ok(_) | Err(BErr::NotFound) => {
                self.block_vg(gid, op, format!("{} is gone", op.dest));
                return Ok(StepEnd::Done);
            }
            Err(e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
        };
        if current.cver != base {
            // An interrupted replace that did land is committed; anything else is
            // another writer: the winner's file stays as it is.
            if op.state == OpState::Uploading {
                let core = self.core.clone();
                let (o, n) = (op.clone(), current.clone());
                let proven = self.block_on("case merge", async move {
                    core.content_proof(&n, &o).await == Proof::Proven
                });
                if proven {
                    return self.replaced(gid, op, &src, &pid, current, hooks);
                }
            }
            self.block_vg(
                gid,
                op,
                format!("{} changed since the merge judged it", op.dest),
            );
            return Ok(StepEnd::Done);
        }
        match self.placed(&current, &op.dest) {
            Ok(true) => {}
            Ok(false) => return Ok(self.replan(gid, op)),
            Err(e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                return Ok(StepEnd::Pause);
            }
        }
        op.state = OpState::Uploading;
        let _ = self.core.save_op(op);
        self.core.fail_at("MERGE_REPLACE")?;
        let (Some(sha), size) = (op.sha256, op.size) else {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        };
        let if_cver = self.core.caps().cas_overwrite.then(|| base.clone());
        let backend = self.core.backend.clone();
        let (p2, s2, oid) = (pid.clone(), staged.clone(), op.op_id());
        // Held through `replaced` (its trash of a superseded node included).
        let _window = self.block_on("case merge", self.core.commit_window());
        let r = self.block_on_as("case merge", Some(ApiClass::Background), async move {
            let mut ctx = OpCtx {
                op_id: oid,
                resume: None,
            };
            backend
                .upload(
                    UploadTarget::Replace {
                        pid: &p2,
                        if_cver: if_cver.as_deref(),
                    },
                    UploadSource::File {
                        path: &s2,
                        size,
                        sha256: sha,
                    },
                    &mut ctx,
                )
                .await
        });
        match r {
            Ok(n) => {
                self.core.fail_at("uploaded")?;
                if n.cver == base || self.core.hash_proof(&n, op, None) == Proof::Mismatch {
                    // Still the version it was to replace, or other bytes.
                    self.block_vg(gid, op, format!("{} was not stored as sent", op.dest));
                    return Ok(StepEnd::Done);
                }
                self.replaced(gid, op, &src, &pid, n, hooks)
            }
            Err(BErr::PreconditionFailed | BErr::NameConflict | BErr::NotFound) => {
                // The winner's file changed (a 412) or went: it is left as it is.
                self.block_vg(
                    gid,
                    op,
                    format!("{} changed while the merge replaced it", op.dest),
                );
                Ok(StepEnd::Done)
            }
            Err(e) if retryable(&e) => {
                op.last_error = Some(e.to_string());
                let _ = self.core.save_op(op);
                Ok(StepEnd::Pause)
            }
            Err(e) => {
                self.block_vg(gid, op, format!("could not replace {}: {e}", op.dest));
                Ok(StepEnd::Done)
            }
        }
    }

    /// The node an interrupted replace of `old` made, where a replace makes a new one: a
    /// file of that name, proven to be what was sent. An error is one that may pass.
    fn landed_beside(&self, op: &Op, old: &str) -> Result<Option<RNode>, BErr> {
        let (OpState::Uploading, false, Some(parent)) =
            (op.state, self.core.caps().atomic_replace, &op.parent_pid)
        else {
            return Ok(None);
        };
        let (core, op, old) = (self.core.clone(), op.clone(), old.to_string());
        let (parent, name) = (parent.clone(), last_name(&op.dest).to_string());
        self.block_on_as("case merge", Some(ApiClass::Background), async move {
            let found = match core.backend.find_named(&parent, &name).await {
                Ok((found, _)) => found,
                Err(e) if retryable(&e) => return Err(e),
                Err(_) => return Ok(None),
            };
            for n in found.into_iter().filter(|n| n.pid != old) {
                if core.content_proof(&n, &op).await == Proof::Proven {
                    return Ok(Some(n));
                }
            }
            Ok(None)
        })
    }

    /// COMMITTED for an in-place replace of the winner's main sidecar; then, where
    /// the provider's replace made a new node, the old node goes to the trash.
    fn replaced(
        &self,
        gid: &str,
        op: &mut Op,
        src: &RelPath,
        old_pid: &str,
        n: RNode,
        hooks: &mut Vec<HookCall>,
    ) -> Result<StepEnd, Crash> {
        let parent = op.parent_pid.clone().unwrap_or_default();
        let dest = op.dest.clone();
        let new_pid = n.pid.clone();
        let old = self.core.index.lock().node(old_pid);
        // The loser's main gives way to the version just made (a new node on MEGA).
        for mut o in self.live_steps(gid) {
            if let Some(mut e) = extra_of(&o)
                && let Some(s) = e.stay.as_mut().filter(|s| s.pid == old_pid)
            {
                *s = Stay {
                    parent: n.parent.clone().or_else(|| op.parent_pid.clone()),
                    ..Stay::of(&n, &op.dest)
                };
                o.extra = serde_json::to_string(&e).ok();
                let _ = self.core.save_op(&o);
            }
        }
        self.core.commit_put(op, n, &parent)?;
        self.group_bump(gid, "moved");
        hooks.push(HookCall::Merged(
            self.core.abs(src),
            self.core.abs(&dest),
            false,
        ));
        if new_pid != old_pid {
            let core = self.core.clone();
            let o2 = old_pid.to_string();
            let r = self.block_on_as("case merge", Some(ApiClass::Background), async move {
                core.discard_node(&o2, None, false, None).await
            });
            match r {
                Ok(_) | Err(BErr::NotFound) => {
                    if self.core.state.ledger_rows(old_pid).is_empty() {
                        if let Some(o) = &old {
                            let _ = self.core.state.ledger_put(&crate::state::LedgerRow {
                                pid: old_pid.to_string(),
                                cver: o.cver.clone(),
                                parent_pid: o.parent.clone(),
                                name: nfc(&o.name_raw),
                                sha256: None,
                                op_id: Some(op.op_id()),
                                trashed: true,
                                echo_only: true,
                            });
                        }
                    } else {
                        let _ = self.core.state.ledger_trash(old_pid);
                    }
                    self.core.feed.own_write(old_pid, false);
                    let idx = self.core.index.lock();
                    let r = idx.begin().and_then(|tx| {
                        idx.remove(&tx, old_pid)?;
                        tx.commit()
                    });
                    if let Err(e) = r {
                        tracing::warn!("case merge: index: {e}");
                    }
                    self.group_bump(gid, "trashed");
                }
                Err(e) => tracing::warn!(
                    pid = old_pid,
                    "case merge: the replaced main sidecar stays beside the new one: {e}"
                ),
            }
        }
        Ok(StepEnd::Done)
    }

    /// A `Submit` step's first half: the losing `series.json` as a submission into
    /// the winner's series key (§9.3): its answer (`applied`, so it may be trashed,
    /// or `refused`), or `None` when there is none to give.
    fn submitted(&self, op: &Op, ex: &Extra) -> Option<String> {
        let (Some(pid), Some(cver), Some(series)) =
            (op.target_pid.clone(), ex.cver.clone(), ex.series.clone())
        else {
            return None;
        };
        let (id, state, _) = self
            .core
            .state
            .submission_open(&series, &pid, &cver, true)?;
        if matches!(state.as_str(), "fetching" | "queued") {
            let core = self.core.clone();
            self.block_on("case merge", core.process_submission(id));
        }
        let state = self
            .core
            .state
            .submission_get(id)
            .map(|r| r.state)
            .unwrap_or_default();
        if state != "applied" {
            tracing::info!(%series, state, "case merge: the losing series.json was not applied");
        }
        Some(state)
    }

    /// The group's origin (`auto`, `admin`, `dedup`).
    fn group_origin(&self, gid: &str) -> Option<String> {
        self.core
            .state
            .with("merge_group_origin", |c| {
                c.query_row("SELECT origin FROM merge_group WHERE id = ?1", [gid], |r| {
                    r.get(0)
                })
            })
            .ok()
    }

    /// Queued Deferred writes (not yet running) under `from` move to `to`: the path,
    /// the pending marker, and the parent folder they upload into.
    fn rebase_pending(&self, from: &RelPath, to: &RelPath) {
        let ops: Vec<Op> = self
            .core
            .ops
            .lock()
            .values()
            .filter(|o| {
                o.group.is_none()
                    && o.durability == Durability::Deferred
                    && matches!(o.state, OpState::Staged | OpState::Held)
                    && o.dest.segments().starts_with(from.segments())
            })
            .cloned()
            .collect();
        for mut o in ops {
            let Some(dest) = RelPath::from_segments(
                to.segments()
                    .iter()
                    .chain(&o.dest.segments()[from.segments().len()..])
                    .cloned(),
            ) else {
                continue;
            };
            tracing::info!(from = %o.dest, to = %dest, "case merge: a queued write follows the merge");
            if let Ok(ch) = self.core.index.lock().clear_pending(&o.op_id()) {
                self.core.emit_changes(&ch);
            }
            o.dest = dest;
            o.parent_pid = self.core.parent_pid_of(&o.dest);
            if self.core.save_staged(&o).is_ok()
                && let Err(e) = self.core.stage_deferred(o)
            {
                tracing::warn!("case merge: re-queueing a write: {e}");
            }
        }
    }

    fn step_finish(
        &self,
        gid: &str,
        op: &mut Op,
        ex: Extra,
        hooks: &mut Vec<HookCall>,
    ) -> Result<StepEnd, Crash> {
        let Some(pid) = op.target_pid.clone() else {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        };
        // A rename that was sent may have landed.
        match self.landed_aside(op, &ex, &pid) {
            Ok(Some(n)) => return self.aside(gid, op, &pid, n),
            Ok(None) => {}
            Err(e) if retryable(&e) => return Ok(self.paused(op, &e)),
            Err(_) => {
                self.core.drop_op(op, false);
                return Ok(StepEnd::Replan);
            }
        }
        if self.group_flag(gid, "no_trash") {
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        }
        // Bunko's own writes still queued under the losing path land in the winner
        // (the folder they were queued for is about to go).
        if let Some(w) = op.src.clone() {
            self.rebase_pending(&op.dest, &w);
        }
        // §5.9 Finishing: only a member that really is empty goes.
        match self.left_in(&pid) {
            Ok(Left::Nothing) => self.trash_node(gid, op, &pid, None, false, true, None, hooks),
            Ok(Left::Other) => self.set_aside(gid, op, ex, &pid),
            Ok(Left::Listed) | Err(BErr::NotFound) => {
                self.core.drop_op(op, false);
                Ok(StepEnd::Done)
            }
            Err(e) if retryable(&e) => Ok(self.paused(op, &e)),
            Ok(Left::Young) | Err(_) => {
                self.core.drop_op(op, false);
                Ok(StepEnd::Replan)
            }
        }
    }

    /// The step waits for a later pass.
    fn paused(&self, op: &mut Op, e: &BErr) -> StepEnd {
        op.last_error = Some(e.to_string());
        let _ = self.core.save_op(op);
        StepEnd::Pause
    }

    /// Rename the losing folder `pid` in its place, as it holds something no listing shows:
    /// it cannot go, and under its own name it would stay a variant of the winner. A free
    /// name is looked for first, as some storages take a name twice.
    fn set_aside(
        &self,
        gid: &str,
        op: &mut Op,
        mut ex: Extra,
        pid: &str,
    ) -> Result<StepEnd, Crash> {
        if op.dest.is_root() {
            // The library's own folder is found by its name.
            tracing::info!("case merge: a second library folder is not empty; it stays");
            self.core.drop_op(op, false);
            return Ok(StepEnd::Done);
        }
        let node = match self.stat(pid) {
            Ok(Some(n)) if !n.trashed && n.is_dir => n,
            Err(e) if retryable(&e) => return Ok(self.paused(op, &e)),
            _ => return Ok(self.replan(gid, op)),
        };
        match self.placed(&node, &op.dest) {
            Ok(true) => {}
            Ok(false) => return Ok(self.replan(gid, op)),
            Err(e) => return Ok(self.paused(op, &e)),
        }
        let Some(parent) = node.parent.clone() else {
            return Ok(self.replan(gid, op));
        };
        let mut taken: HashSet<String> = match self.list(&parent) {
            Ok(kids) => kids.iter().map(|n| fold(&nfc(&n.name_raw))).collect(),
            Err(e) if retryable(&e) => return Ok(self.paused(op, &e)),
            Err(_) => return Ok(self.replan(gid, op)),
        };
        {
            let idx = self.core.index.lock();
            if let Some(e) = idx.lookup(&parent_of(&op.dest)) {
                taken.extend(idx.children(e.eid).iter().map(|k| fold(&k.name)));
            }
        }
        op.parent_pid = Some(parent);
        for n in 1..=ASIDE_MAX {
            let name = aside_name(&nfc(&node.name_raw), n);
            if taken.contains(&fold(&name)) {
                continue;
            }
            ex.aside = Some(name.clone());
            op.extra = serde_json::to_string(&ex).ok();
            op.state = OpState::Uploading;
            let _ = self.core.save_op(op);
            self.core.fail_at("MERGE_ASIDE")?;
            let backend = self.core.backend.clone();
            let p2 = pid.to_string();
            let _window = self.block_on("case merge", self.core.commit_window());
            let r = self.block_on_as("case merge", Some(ApiClass::Background), async move {
                backend.update_folder(&p2, None, Some(&name)).await
            });
            match r {
                Ok(n) => {
                    self.core.fail_at("MERGE_ASIDE_DONE")?;
                    return self.aside(gid, op, pid, n);
                }
                Err(BErr::NameConflict | BErr::PreconditionFailed) => {}
                Err(BErr::Transient(e)) if op.attempts + 1 >= ASIDE_TRIES => {
                    return match (self.landed_aside(op, &ex, pid), self.stat(pid)) {
                        (Ok(Some(n)), _) => self.aside(gid, op, pid, n),
                        // The storage answers for the folder and does not rename it.
                        (Ok(None), Ok(Some(_))) => Ok(self.not_aside(gid, op, pid, &e)),
                        _ => Ok(self.paused(op, &BErr::Transient(e))),
                    };
                }
                Err(e) if retryable(&e) => {
                    op.attempts += u32::from(matches!(e, BErr::Transient(_)));
                    return Ok(self.paused(op, &e));
                }
                Err(BErr::NotFound) => return Ok(self.replan(gid, op)),
                Err(e) => return Ok(self.not_aside(gid, op, pid, &e.to_string())),
            }
        }
        let why = "the names for it are all taken";
        Ok(self.not_aside(gid, op, pid, why))
    }

    /// The folder `pid` as [`Self::set_aside`] renamed it, when its rename was sent before
    /// (`op` says so) and landed.
    fn landed_aside(&self, op: &Op, ex: &Extra, pid: &str) -> Result<Option<RNode>, BErr> {
        let (OpState::Uploading, Some(name), Some(parent)) = (op.state, &ex.aside, &op.parent_pid)
        else {
            return Ok(None);
        };
        let now = match self.stat(pid) {
            Err(BErr::NotFound) => None,
            r => r?.filter(|n| !n.trashed),
        };
        if !self.core.caps().path_ids || now.is_some() {
            return Ok(now.filter(|n| nfc(&n.name_raw) == *name));
        }
        // Where the id is the path, the old one is gone: nothing had the new name before.
        let (backend, parent, name) = (self.core.backend.clone(), parent.clone(), name.clone());
        let (found, _) =
            self.block_on_as("case merge", Some(ApiClass::Background), async move {
                backend.find_named(&parent, &name).await
            })?;
        Ok(found.into_iter().find(|n| n.is_dir))
    }

    /// COMMITTED for a set-aside folder, now `n`: a move like any other.
    fn aside(&self, gid: &str, op: &mut Op, pid: &str, n: RNode) -> Result<StepEnd, Crash> {
        let from = op.dest.clone();
        let Some(to) = parent_of(&from).join(nfc(&n.name_raw)) else {
            return Ok(self.replan(gid, op));
        };
        tracing::warn!(
            "[STORAGE] {from} holds something Bunko cannot list, so it was not removed after \
             the merge: it is now {to}"
        );
        // Another folder of the losing name keeps that path standing.
        let stands = {
            let idx = self.core.index.lock();
            idx.lookup(&from)
                .is_some_and(|e| idx.members(e.eid).iter().any(|m| m.pid != pid))
        };
        op.dest = to.clone();
        self.core
            .commit_move(op, if stands { &to } else { &from }, pid, n)?;
        self.group_bump(gid, "moved");
        Ok(StepEnd::Done)
    }

    /// Resolve the entries of [`Self::not_aside`] and [`Self::deferred`] whose folder is gone
    /// or has another path, or is by now, like every folder above it, the only one of its name.
    /// An entry about two queue files of a series (0.8.0-beta.3 made some) is over in any
    /// case; one about a queue file against a folder of its name stands while that is there.
    fn settle_not_aside(&self) {
        for c in self.core.state.conflict_rows() {
            if c.kind != ConflictRow::CaseMergeBlocked.as_str() {
                continue;
            }
            if RelPath::parse(&c.path).is_some_and(|p| is_series_queue_path(&p)) {
                let folder = c.that.iter().filter_map(|p| RelPath::parse(p)).any(|p| {
                    let idx = self.core.index.lock();
                    idx.lookup(&p).is_some_and(|e| e.is_dir)
                });
                if !folder {
                    self.resolve_without_copies(&c);
                }
                continue;
            }
            if !c.this.is_empty() {
                continue;
            }
            let stands = c.pid.as_ref().is_some_and(|pid| {
                let idx = self.core.index.lock();
                // Its counterpart may be below another spelling of a folder above.
                let up = |e: &Entry| idx.entry(e.parent?);
                let twin = |e: Entry| {
                    let twins = |parent| idx.variants(parent, &fold(&e.name)).len() > 1;
                    e.parent.is_some_and(|p| e.members > 1 || twins(p))
                };
                idx.entry_by_pid(pid).is_some_and(|e| {
                    idx.path_of(e.eid).is_some_and(|p| p.to_string() == c.path)
                        && std::iter::successors(Some(e), up).any(twin)
                })
            });
            if !stands {
                self.resolve_without_copies(&c);
            }
        }
    }

    /// The storage does not rename the folder: it stays as it is, and one entry says why.
    /// There is no copy to choose, so the entry has none.
    fn not_aside(&self, gid: &str, op: &Op, pid: &str, why: &str) -> StepEnd {
        self.core.state.merge_block_without_copies(
            &op.dest.to_string(),
            pid,
            &format!(
                "the folder holds something Bunko cannot list, so it was not removed, and the \
                 storage did not rename it ({why}). Look at it where the library is stored"
            ),
        );
        self.group_bump(gid, "blocked");
        self.core.feed.poll_now(); // a part of it may have moved
        self.core.drop_op(op, false);
        StepEnd::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The admin page words its question before "Keep this copy" by these two details.
    #[test]
    fn the_admin_page_knows_the_details_it_asks_about() {
        let page = include_str!("../../../web/admin/storage.js");
        for detail in [RECREATING, FILE_VS_FOLDER] {
            assert!(page.contains(&format!("'{detail}'")), "{detail}");
        }
    }

    /// Suffixes are read on the one fold: a volume's archive and cover pair with their
    /// other spellings whichever characters spell them.
    #[test]
    fn suffixes_are_read_on_the_fold() {
        let stems = archive_stems(["V.cb\u{200B}z"].into_iter());
        for (name, suffix, part) in [
            ("v.CBZ", ".CBZ", Part::Archive),
            ("V.cb\u{200B}z", ".cb\u{200B}z", Part::Archive),
            ("V.WEBP", ".WEBP", Part::Cover),
            ("V.web\u{200D}p", ".web\u{200D}p", Part::Cover),
        ] {
            let (stem, got, got_part) = split_name(name, &stems);
            assert_eq!((fold(&stem).as_str(), got.as_str()), ("v", suffix));
            assert!(got_part == part, "{name:?}");
        }
    }
}
