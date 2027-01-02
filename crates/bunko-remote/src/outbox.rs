//! The write path (spec §5.7, §5.10; D6, D8, D16, D20, D21, D22).
//!
//! Every write is an outbox op in `state.sqlite`: PREPARED → STAGED → HELD →
//! PREFLIGHT → UPLOADING → COMMITTED → (SUPERSEDE_OLD) → CONFIRMED, or one of the
//! terminal CONFLICT, FAILED, DISCARDED, SUPERSEDED.
//!
//! - **Sync** ops (reader-originated writes, the upgrade swap, moves, deletes,
//!   folders) run inline: the caller blocks through COMMITTED and gets any error.
//!   Nothing is visible to other readers before COMMITTED.
//! - **Deferred** ops (Bunko's own outputs) return after STAGED: the bytes are in
//!   `outbox/<op>` (fsynced), the index shows them at once with `own` (a
//!   `pending_op` marker), and the worker task drains them in `seq` order. A
//!   Deferred op waits (HELD) while the lease gate is shut or its D22 dependencies
//!   are uncommitted. Compiler and status ops coalesce by destination.
//!
//! PREFLIGHT lists the parent for the destination name (never recreating a missing
//! parent) and decides the upload target from the op's mode and base. A Status put
//! of a file the index holds under the destination's parent skips that listing (the
//! Status fast path, queue file v2 §6.6): it overwrites the file by id
//! ([`Backend::overwrite`], one provider write) and falls back to the full path
//! when the file is gone, changed, trashed or moved. A conflict
//! goes to the origin's handler (Ocr: discard and `ocr_discarded`; Thumbs: drop
//! ours; Compiler `series.json`: capture a submission and `series_submission`;
//! Compiler/Status elsewhere: overwrite the foreign version; Upgrade, Dav, Admin:
//! CONFLICT, which a Sync caller sees as `bunko_store::is_conflict`). COMMITTED
//! writes the ledger row, then the node into the index (so the feed's echo changes
//! nothing and runs no hooks), fills the blob cache, and emits the event. A move or
//! trash holds the commit window (`commit_window`) from its provider call through
//! COMMITTED, so a feed poll that lands in between waits for the ledger row instead
//! of taking the change for a reader's. An upload
//! with an uncertain outcome is reconciled at the next PREFLIGHT: a node at the
//! destination is the op's own commit only with a content proof (the provider's
//! sha256 or md5 equal to the staged bytes', a pinned re-download of a small file, or
//! every byte of a larger one compared with the staged bytes); matching sizes alone prove
//! nothing, so a foreign file is never deleted permanently or replaced as own. A shorter
//! node that holds nothing but the start of the staged bytes is what a storage left of the
//! op's own upload: it is replaced.
//!
//! **Integrity.** The staged bytes are re-hashed before every upload (a change
//! since STAGED fails the op); a write response whose size or hash differs from
//! the staged bytes is not own (`corrupt` conflict, retried); a queued write whose
//! destination folder was replaced by another folder of the same name (an opaque
//! id changed) is a conflict, never an upload into the stranger's folder.
//! Permanent deletes go through one helper, `discard_node`, which re-stats the
//! node and trashes anything that is not a proven own version (D16). Where the id is the
//! path, a move or delete looks at it once more: something of the other kind, or the
//! answer about another entry, is left alone. A person hears that something was deleted when
//! the storage removed it; one that shows nothing there can be away.
//!
//! Retries back off exponentially with jitter (`Retry-After` honoured); attempts
//! count only while the provider answers, the pause grows either way. While the storage is
//! full the waiting writes are not tried at all, except as the governor's next probe; one
//! it refused has stored nothing and is back at PREFLIGHT, where a delete cancels it. One
//! in doubt for another reason is over with a delete of its file when the storage has
//! nothing there. A delete of a folder on a provider whose ids are paths ends every write
//! that waits below it, one in doubt too: a folder made again there has the same id. A
//! permanent error
//! (invalid name, too large, unsupported, fatal) ends a Sync op with its caller, who gets
//! that error: its bytes go, and no conflict is noted unless only Bunko waited for it
//! ([`unattended`]). A Deferred op is FAILED then: it keeps its bytes and records a
//! `failed-op` conflict. A result Bunko makes again (OCR, a cover) that the provider refused
//! leaves only that conflict. An op whose staged bytes are gone can never be sent: a Status
//! file's is dropped (its writer writes it again), any other is a `lost-write` conflict.
//!
//! **Startup** (§5.10) applies the state table to the persisted ops. Writes of the
//! root `.mokuro-queue.json` (a 0.8 pre-release's status writer; queue file v2 writes
//! none) are dropped whatever their state, with the conflicts they left: none is ever
//! sent, and the lease holder's series-file sink deletes the file itself. Files no row
//! names go, unless a row could not be read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bunko_core::sidecar_names::cbz_stem;
use bunko_store::{
    Durability, Mode, Origin, Published, Version, WatchEvent, conflict, unavailable,
    unavailable_for,
};
use futures_util::StreamExt;
use rusqlite::params;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::backend::{
    BErr, Backend, HashKind, OpCtx, Pid, RNode, Unlisted, UploadSource, UploadTarget,
};
use crate::cache::{SMALL_MAX, now_ms};
use crate::feed::EngineState;
use crate::governor::{self, ApiClass};
use crate::index::{IndexChange, ROOT_EID, RelPath};
use crate::names::{answers_for, fold, nfc};
use crate::state::{ConflictRow, LedgerRow};
use crate::store::{Core, Ver, berr_to_io};
use crate::write::deferred_under;

/// Decides whether Deferred ops may run (the lease fence, or a caller's gate).
pub type Gate = Arc<dyn Fn() -> bool + Send + Sync>;
/// Test-only crash injection: called with a state name after that state was
/// persisted (with `uploaded` after an upload returned, before COMMITTED is written,
/// and with `settle` before a move or delete waits out a Deferred write of its path
/// that is on its way); `true` stops the store there, as a crash would.
pub type Failpoint = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// How long a Sync move or delete waits for in-flight ops before 503 (§5.7 Barrier).
pub const BARRIER: Duration = Duration::from_secs(30);
/// Overwrite attempts of a Compiler or Status op against foreign versions.
const MAX_OVERWRITES: u32 = 3;
/// Inline attempts of a Sync op.
const SYNC_ATTEMPTS: u32 = 3;

/// What an op does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    /// Upload staged bytes to `dest`.
    Put,
    /// Create the folder `dest`.
    Mkdir,
    /// Move or rename `src` (pid `target_pid`) to `dest`.
    Move,
    /// Move `dest` (pid `target_pid`) to the provider trash.
    Trash,
    /// Delete `dest` (pid `target_pid`) permanently: Bunko's own versions only (D16).
    Delete,
}

impl OpKind {
    fn as_str(self) -> &'static str {
        match self {
            OpKind::Put => "put",
            OpKind::Mkdir => "mkdir",
            OpKind::Move => "move",
            OpKind::Trash => "trash",
            OpKind::Delete => "delete",
        }
    }

    fn parse(s: &str) -> Option<OpKind> {
        Some(match s {
            "put" => OpKind::Put,
            "mkdir" => OpKind::Mkdir,
            "move" => OpKind::Move,
            "trash" => OpKind::Trash,
            "delete" => OpKind::Delete,
            _ => return None,
        })
    }
}

/// An op's state (§5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OpState {
    Prepared,
    Staged,
    Held,
    Preflight,
    Uploading,
    Committed,
    SupersedeOld,
    Confirmed,
    Conflict,
    Failed,
    Discarded,
    Superseded,
}

impl OpState {
    pub fn as_str(self) -> &'static str {
        match self {
            OpState::Prepared => "PREPARED",
            OpState::Staged => "STAGED",
            OpState::Held => "HELD",
            OpState::Preflight => "PREFLIGHT",
            OpState::Uploading => "UPLOADING",
            OpState::Committed => "COMMITTED",
            OpState::SupersedeOld => "SUPERSEDE_OLD",
            OpState::Confirmed => "CONFIRMED",
            OpState::Conflict => "CONFLICT",
            OpState::Failed => "FAILED",
            OpState::Discarded => "DISCARDED",
            OpState::Superseded => "SUPERSEDED",
        }
    }

    fn parse(s: &str) -> Option<OpState> {
        Some(match s {
            "PREPARED" => OpState::Prepared,
            "STAGED" => OpState::Staged,
            "HELD" => OpState::Held,
            "PREFLIGHT" => OpState::Preflight,
            "UPLOADING" => OpState::Uploading,
            "COMMITTED" => OpState::Committed,
            "SUPERSEDE_OLD" => OpState::SupersedeOld,
            "CONFIRMED" => OpState::Confirmed,
            "CONFLICT" => OpState::Conflict,
            "FAILED" => OpState::Failed,
            "DISCARDED" => OpState::Discarded,
            "SUPERSEDED" => OpState::Superseded,
            _ => return None,
        })
    }

    /// Not yet committed and not given up: the op still owes its write.
    pub fn live(self) -> bool {
        matches!(
            self,
            OpState::Staged | OpState::Held | OpState::Preflight | OpState::Uploading
        )
    }
}

fn origin_str(o: &Origin) -> String {
    match o {
        Origin::Compiler => "compiler".into(),
        Origin::Ocr { claim } => format!("ocr:{claim}"),
        Origin::Upgrade => "upgrade".into(),
        Origin::Thumbs => "thumbs".into(),
        Origin::Status => "status".into(),
        Origin::Dav { user: Some(u) } => format!("dav:{u}"),
        Origin::Dav { user: None } => "dav".into(),
        Origin::Admin => "admin".into(),
    }
}

fn origin_parse(s: &str) -> Origin {
    match s {
        "compiler" => Origin::Compiler,
        "upgrade" => Origin::Upgrade,
        "thumbs" => Origin::Thumbs,
        "status" => Origin::Status,
        "dav" => Origin::Dav { user: None },
        "admin" => Origin::Admin,
        s if s.starts_with("ocr:") => Origin::Ocr {
            claim: s[4..].to_string(),
        },
        s if s.starts_with("dav:") => Origin::Dav {
            user: Some(s[4..].to_string()),
        },
        _ => Origin::Admin,
    }
}

/// One outbox op.
#[derive(Debug, Clone)]
pub(crate) struct Op {
    pub id: u64,
    pub kind: OpKind,
    pub dest: RelPath,
    pub src: Option<RelPath>,
    pub mode: Mode,
    pub origin: Origin,
    pub durability: Durability,
    pub target_pid: Option<Pid>,
    pub parent_pid: Option<Pid>,
    /// The file name under `outbox/`.
    pub staged: Option<String>,
    pub sha256: Option<[u8; 32]>,
    pub size: u64,
    pub state: OpState,
    pub attempts: u32,
    pub next_at: i64,
    pub last_error: Option<String>,
    pub result_pid: Option<Pid>,
    pub result_cver: Option<String>,
    pub superseded_pid: Option<Pid>,
    pub created_at: i64,
    /// Not persisted: a Sync op found UPLOADING at startup is only looked up.
    pub reconcile_only: bool,
    /// Not persisted: overwrites of foreign versions so far.
    pub overwrites: u32,
    /// Not persisted: tries in a row while the feed failed. They do not count as
    /// `attempts`, and the pause between two of them grows with them.
    pub offline_tries: u32,
    /// Not persisted: the files ([`Core::files_under`]) the folder this op removes for good
    /// showed when that was asked for. Another one that is there by now stops the delete.
    pub shown: Option<Arc<HashMap<String, String>>>,
    /// Not persisted: the archives ([`Core::archives_in`]) in the folder this op removes when
    /// that was asked for, where the id is the path. One that the storage does not list by now
    /// stops the delete.
    pub archives: Vec<Pid>,
    /// Not persisted: this op removes or moves a folder, else a file. Where the id is the path, the
    /// other kind can have taken its place by the time it runs: that one is left alone.
    pub folder: bool,
    /// A case-merge journal group (§5.9, `merge.rs`) this op is a step of: the merge
    /// runs it, never the outbox worker.
    pub group: Option<String>,
    /// The merge step's own fields (JSON, `merge.rs`).
    pub extra: Option<String>,
}

impl Op {
    pub(crate) fn new(
        id: u64,
        kind: OpKind,
        dest: RelPath,
        origin: Origin,
        durability: Durability,
    ) -> Op {
        Op {
            id,
            kind,
            dest,
            src: None,
            mode: Mode::Replace { base: None },
            origin,
            durability,
            target_pid: None,
            parent_pid: None,
            staged: None,
            sha256: None,
            size: 0,
            state: OpState::Prepared,
            attempts: 0,
            next_at: 0,
            last_error: None,
            result_pid: None,
            result_cver: None,
            superseded_pid: None,
            created_at: now_ms(),
            reconcile_only: false,
            overwrites: 0,
            offline_tries: 0,
            shown: None,
            archives: Vec::new(),
            folder: false,
            group: None,
            extra: None,
        }
    }

    pub(crate) fn op_id(&self) -> String {
        self.id.to_string()
    }

    fn base(&self) -> Option<&str> {
        match &self.mode {
            Mode::Replace { base: Some(b) } => Some(b.as_str()),
            _ => None,
        }
    }

    fn coalesces(&self) -> bool {
        self.kind == OpKind::Put
            && self.durability == Durability::Deferred
            && matches!(self.origin, Origin::Compiler | Origin::Status)
    }

    fn series_compile(&self) -> bool {
        self.kind == OpKind::Put
            && self.origin == Origin::Compiler
            && crate::submissions::is_series_json(&self.dest)
    }
}

/// What an admin (or a test) sees of one op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpSummary {
    pub id: u64,
    pub kind: &'static str,
    pub dest: String,
    pub origin: String,
    pub deferred: bool,
    pub state: &'static str,
    pub attempts: u32,
    pub last_error: Option<String>,
}

impl From<&Op> for OpSummary {
    fn from(op: &Op) -> OpSummary {
        OpSummary {
            id: op.id,
            kind: op.kind.as_str(),
            dest: op.dest.to_string(),
            origin: origin_str(&op.origin),
            deferred: op.durability == Durability::Deferred,
            state: op.state.as_str(),
            attempts: op.attempts,
            last_error: op.last_error.clone(),
        }
    }
}

/// The store stopped at a failpoint (a simulated crash).
#[derive(Debug)]
pub(crate) struct Crash;

impl From<Crash> for io::Error {
    fn from(_: Crash) -> io::Error {
        io::Error::other("the store stopped at a failpoint")
    }
}

/// How a run of an op ended.
pub(crate) enum Step {
    /// Committed (or finished another way); the published result.
    Done(Published),
    /// Waiting for the gate or a dependency, or stopped by the store closing: the op
    /// stays as it was saved.
    Blocked,
    /// A transient failure; try again (after the provider's delay, if it gave one).
    Retry(String, Option<Duration>),
    /// Given up: the error a Sync caller sees.
    Gave(io::Error),
}

/// A write only Bunko itself waits for (a new OCR result, an upgrade of one): no person
/// is told how it ends, unless a conflict says it.
pub(crate) fn unattended(origin: &Origin) -> bool {
    matches!(origin, Origin::Ocr { .. } | Origin::Upgrade)
}

enum Class {
    Conflict,
    Gone,
    Retry(Option<Duration>),
    Permanent,
}

fn classify(e: &BErr) -> Class {
    match e {
        BErr::PreconditionFailed | BErr::NameConflict => Class::Conflict,
        BErr::NotFound => Class::Gone,
        BErr::Throttled(d) | BErr::TransferQuota(d) | BErr::DailyLimit(d) => Class::Retry(*d),
        BErr::Transient(_)
        | BErr::AuthExpired
        | BErr::AuthRevoked
        | BErr::StorageFull
        | BErr::CursorLost => Class::Retry(None),
        BErr::InvalidName | BErr::TooLarge | BErr::Unsupported | BErr::Fatal(_) => Class::Permanent,
    }
}

/// Whether a provider node holds an op's staged bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Proof {
    Proven,
    Mismatch,
    /// Nothing Bunko can check says either way.
    Unknown,
}

impl Proof {
    fn of(equal: bool) -> Proof {
        if equal {
            Proof::Proven
        } else {
            Proof::Mismatch
        }
    }
}

/// A staged file's size and digests.
pub(crate) struct Digests {
    pub size: u64,
    pub sha256: [u8; 32],
    pub md5: [u8; 16],
}

/// Hash a local file (blocking).
pub(crate) fn digest_file(p: &Path) -> io::Result<Digests> {
    let mut f = std::fs::File::open(p)?;
    let mut sha = Sha256::new();
    let mut md5 = <md5::Md5 as md5::Digest>::new();
    let mut buf = vec![0u8; 256 << 10];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        sha.update(&buf[..n]);
        md5::Digest::update(&mut md5, &buf[..n]);
    }
    Ok(Digests {
        size,
        sha256: sha.finalize().into(),
        md5: md5::Digest::finalize(md5).into(),
    })
}

/// The worker's claim on the op it took: cleared when the run ends, however it ends.
struct Running<'a>(&'a std::sync::atomic::AtomicU64);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

/// The governor class an op's calls run in (§5.11 priorities). Status files (each
/// series' queue file) run in the background class, so a pass over hundreds of series
/// never delays a heartbeat (queue file v2 §6.6).
fn class_of(op: &Op) -> ApiClass {
    match &op.origin {
        Origin::Dav { .. } => ApiClass::Interactive,
        // The marker is the lease's own call, never an op.
        Origin::Status => ApiClass::Background,
        Origin::Ocr { .. } => ApiClass::Ocr,
        Origin::Compiler | Origin::Upgrade | Origin::Thumbs | Origin::Admin => ApiClass::Background,
    }
}

/// A series' queue file (`<Series>/.mokuro-series-queue.json`, queue file v2): a Status
/// write two segments deep (or deeper) whose name folds to the file's.
pub(crate) fn is_series_queue_op(op: &Op) -> bool {
    op.origin == Origin::Status && crate::names::is_series_queue_path(&op.dest)
}

/// A write of the root `.mokuro-queue.json` (in any spelling the fold joins): a 0.8
/// pre-release's status writer made them; queue file v2 makes none (§3).
fn is_root_queue_put(op: &Op) -> bool {
    op.kind == OpKind::Put
        && op.origin == Origin::Status
        && matches!(op.dest.segments(), [name]
            if bunko_core::names::is_fixed_name(name, crate::names::ROOT_QUEUE_FILE))
}

fn parent_of(rel: &RelPath) -> RelPath {
    let s = rel.segments();
    RelPath::from_segments(s[..s.len().saturating_sub(1)].iter().cloned()).unwrap_or_default()
}

fn last_name(rel: &RelPath) -> &str {
    rel.segments().last().map_or("", String::as_str)
}

fn under(rel: &RelPath, dir: &RelPath) -> bool {
    rel.segments().starts_with(dir.segments())
}

fn rebase_rel(rel: &RelPath, from: &RelPath, to: &RelPath) -> Option<RelPath> {
    if !under(rel, from) {
        return None;
    }
    RelPath::from_segments(
        to.segments()
            .iter()
            .chain(&rel.segments()[from.segments().len()..])
            .cloned(),
    )
}

fn rebase_pid(pid: &str, old: &str, new: &str) -> Option<String> {
    if pid == old {
        Some(new.to_string())
    } else {
        pid.strip_prefix(old)
            .filter(|rest| rest.starts_with('/'))
            .map(|rest| format!("{new}{rest}"))
    }
}

/// Why the folder `dir` was not removed ([`Core::holds_unseen`]).
pub(crate) fn unseen_in(dir: &RelPath) -> io::Error {
    io::Error::new(
        io::ErrorKind::DirectoryNotEmpty,
        format!("{dir}: the folder holds something Bunko does not show, so it was not removed"),
    )
}

/// Why `rel` was neither removed nor moved: it was asked for as a folder (`asked`) or as a
/// file, and this is what is there.
fn other_there(rel: &RelPath, asked: bool, folder: bool) -> io::Error {
    let now = match folder {
        _ if asked == folder => "another one",
        true => "a folder",
        false => "a file",
    };
    conflict(format!("{rel}: this is {now} by now, so it was left alone"))
}

// ---- persistence ------------------------------------------------------------------

/// The pause before an op's next try: up to five minutes by its counted `attempts`. Tries
/// made while the feed failed add up to a minute, so that a write does not wait long once
/// an outage ends; they never make the pause shorter.
fn pause(base: Duration, attempts: u32, offline_tries: u32) -> Duration {
    let grown = |n: u32, most: u64| {
        base.saturating_mul(2u32.pow(n.min(10)))
            .min(Duration::from_secs(most))
    };
    grown(attempts, 300).max(grown(attempts.saturating_add(offline_tries), 60))
}

impl<B: Backend> Core<B> {
    /// The shared side of the commit window ([`Core::commit_gate`]): taken just
    /// before a provider call that changes a node, held through its COMMITTED
    /// rewrite of the ledger and the index.
    pub(crate) async fn commit_window(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        self.commit_gate.clone().read_owned().await
    }

    pub(crate) fn outbox_dir(&self) -> PathBuf {
        self.dir.join("outbox")
    }

    pub(crate) fn staged_path(&self, op: &Op) -> Option<PathBuf> {
        op.staged.as_ref().map(|s| self.outbox_dir().join(s))
    }

    /// Persist `op` (and mirror it in memory).
    pub(crate) fn save_op(&self, op: &Op) -> io::Result<()> {
        self.persist_op(op)?;
        self.ops.lock().insert(op.id, op.clone());
        Ok(())
    }

    /// [`Core::save_op`] for a Deferred op that [`Core::stage_deferred`] shows in the
    /// index next. The worker leaves it alone until then: the op's commit clears the
    /// pending marker, so the marker is set first.
    pub(crate) fn save_staged(&self, op: &Op) -> io::Result<()> {
        self.unshown.lock().insert(op.id);
        self.save_op(op).inspect_err(|_| {
            self.unshown.lock().remove(&op.id);
        })
    }

    /// Write `op`'s row only (the caller mirrors it, under `ops` when it must not
    /// race a supersede).
    fn persist_op(&self, op: &Op) -> io::Result<()> {
        let (mode, base) = match &op.mode {
            Mode::CreateNew => ("create", None),
            Mode::Replace { base } => ("replace", base.as_ref().map(|b| b.as_str().to_string())),
        };
        self.state.with("save_op", |c| {
            c.execute(
                "INSERT OR REPLACE INTO outbox(op_id, seq, kind, dest, src, mode, origin, durability, base_cver, \
                 target_pid, parent_pid, name, staged, sha256, size, state, attempts, next_at, last_error, \
                 result_pid, result_cver, superseded_pid, created_at, group_id, resume) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
                params![
                    op.op_id(),
                    op.id as i64,
                    op.kind.as_str(),
                    op.dest.to_string(),
                    op.src.as_ref().map(ToString::to_string),
                    mode,
                    origin_str(&op.origin),
                    if op.durability == Durability::Sync { "sync" } else { "deferred" },
                    base,
                    op.target_pid,
                    op.parent_pid,
                    last_name(&op.dest),
                    op.staged,
                    op.sha256.map(hex::encode),
                    op.size as i64,
                    op.state.as_str(),
                    op.attempts,
                    op.next_at,
                    op.last_error,
                    op.result_pid,
                    op.result_cver,
                    op.superseded_pid,
                    op.created_at,
                    op.group,
                    op.extra,
                ],
            )
            .map(|_| ())
        })
    }

    /// Forget a finished op: its row, its bytes (unless `keep_bytes`).
    pub(crate) fn drop_op(&self, op: &Op, keep_bytes: bool) {
        if !keep_bytes && let Some(p) = self.staged_path(op) {
            let _ = std::fs::remove_file(p);
        }
        let _ = self.state.with("drop_op", |c| {
            c.execute("DELETE FROM outbox WHERE op_id = ?1", [op.op_id()])
        });
        self.ops.lock().remove(&op.id);
    }

    /// Forget several ops at once. Their rows go in one transaction: a process that ends
    /// in between leaves all of them or none. Bytes go only after their row.
    pub(crate) fn drop_ops(&self, ops: &[Op]) {
        let gone = self.state.with("drop_ops", |c| {
            let tx = c.transaction()?;
            for op in ops {
                tx.execute("DELETE FROM outbox WHERE op_id = ?1", [op.op_id()])?;
            }
            tx.commit()
        });
        if gone.is_ok() {
            for p in ops.iter().filter_map(|op| self.staged_path(op)) {
                let _ = std::fs::remove_file(p);
            }
        }
        let mut live = self.ops.lock();
        for op in ops {
            live.remove(&op.id);
        }
    }

    /// Every persisted op, by `seq`, and whether that is all of them (`false`: the table or
    /// a row of it could not be read).
    pub(crate) fn load_ops(&self) -> (Vec<Op>, bool) {
        self.state
            .with("load_ops", |c| {
                let mut s = c.prepare(
                    "SELECT seq, kind, dest, src, mode, origin, durability, base_cver, target_pid, parent_pid, \
                     staged, sha256, size, state, attempts, next_at, last_error, result_pid, result_cver, \
                     superseded_pid, created_at, group_id, resume FROM outbox ORDER BY seq",
                )?;
                let rows = s.query_map([], |r| {
                    let kind: String = r.get(1)?;
                    let dest: String = r.get(2)?;
                    let src: Option<String> = r.get(3)?;
                    let mode: String = r.get(4)?;
                    let origin: String = r.get(5)?;
                    let dur: String = r.get(6)?;
                    let base: Option<String> = r.get(7)?;
                    let sha: Option<String> = r.get(11)?;
                    let state: String = r.get(13)?;
                    Ok((
                        r.get::<_, i64>(0)?,
                        kind,
                        dest,
                        src,
                        mode,
                        origin,
                        dur,
                        base,
                        (r.get::<_, Option<String>>(8)?, r.get::<_, Option<String>>(9)?),
                        r.get::<_, Option<String>>(10)?,
                        sha,
                        r.get::<_, i64>(12)?,
                        state,
                        (r.get::<_, u32>(14)?, r.get::<_, i64>(15)?, r.get::<_, Option<String>>(16)?),
                        (
                            r.get::<_, Option<String>>(17)?,
                            r.get::<_, Option<String>>(18)?,
                            r.get::<_, Option<String>>(19)?,
                        ),
                        r.get::<_, i64>(20)?,
                        (r.get::<_, Option<String>>(21)?, r.get::<_, Option<String>>(22)?),
                    ))
                })?;
                let mut out = Vec::new();
                let mut all = true;
                for row in rows {
                    let (seq, kind, dest, src, mode, origin, dur, base, (target, parent), staged, sha, size, state, (attempts, next_at, last_error), (rp, rc, sp), created, (group, extra)) = row?;
                    let (Some(kind), Some(dest), Some(state)) =
                        (OpKind::parse(&kind), RelPath::parse(&dest), OpState::parse(&state))
                    else {
                        tracing::warn!(seq, "outbox: unreadable op row skipped");
                        all = false;
                        continue;
                    };
                    out.push(Op {
                        id: seq as u64,
                        kind,
                        dest,
                        src: src.as_deref().and_then(RelPath::parse),
                        mode: if mode == "create" {
                            Mode::CreateNew
                        } else {
                            Mode::Replace {
                                base: base.map(Version::new),
                            }
                        },
                        origin: origin_parse(&origin),
                        durability: if dur == "sync" {
                            Durability::Sync
                        } else {
                            Durability::Deferred
                        },
                        target_pid: target,
                        parent_pid: parent,
                        staged,
                        sha256: sha
                            .and_then(|h| hex::decode(h).ok())
                            .and_then(|b| <[u8; 32]>::try_from(b).ok()),
                        size: size as u64,
                        state,
                        attempts,
                        next_at,
                        last_error,
                        result_pid: rp,
                        result_cver: rc,
                        superseded_pid: sp,
                        created_at: created,
                        reconcile_only: false,
                        overwrites: 0,
                        offline_tries: 0,
                        shown: None,
                        archives: Vec::new(),
                        folder: false,
                        group,
                        extra,
                    });
                }
                Ok((out, all))
            })
            .unwrap_or_default()
    }

    /// The highest `seq` ever used.
    pub(crate) fn max_seq(&self) -> u64 {
        self.state
            .with("max_seq", |c| {
                c.query_row("SELECT COALESCE(MAX(seq), 0) FROM outbox", [], |r| {
                    r.get::<_, i64>(0)
                })
            })
            .unwrap_or(0)
            .max(
                self.state
                    .meta_get("outbox_seq")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
            ) as u64
    }

    pub(crate) fn next_seq(&self) -> u64 {
        let id = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.state.meta_set("outbox_seq", &id.to_string());
        id
    }

    // ---- gate, failpoints, events -----------------------------------------------------

    /// Writes may reach the provider: the lease fence is open (when the lease runs).
    /// A series' queue-file op ended: committed (`ok`) or not (its sink).
    pub(crate) fn series_queue_outcome(&self, op: u64, ok: bool) {
        if let Some(s) = &self.series_queue {
            s.outcome(op, ok);
        }
    }

    /// The provider pushed back on a series' queue-file op (its sink's budget).
    pub(crate) fn series_queue_throttled(&self) {
        if let Some(s) = &self.series_queue {
            s.throttled();
        }
    }

    pub(crate) fn fence_open(&self) -> bool {
        !self.crashed.load(Ordering::Acquire)
            && (!self.lease_on || self.fence.get().is_some_and(|f| f.ok()))
    }

    /// The fence is shut because this Bunko is still claiming the lease (the cases
    /// [`Self::fence_refusal`] names `storage-lease-claiming`): its first sync, or the
    /// claim's marker write. False: the fence is open, or another Bunko holds the
    /// lease, or this one released it, or the store stopped.
    pub(crate) fn claiming(&self) -> bool {
        use crate::status::LeaseRecordState;
        if self.fence_open() || self.crashed.load(Ordering::Acquire) {
            return false;
        }
        let Some(fence) = self.fence.get() else {
            return true;
        };
        if fence.is_shut() {
            return false;
        }
        match fence.state() {
            LeaseRecordState::None | LeaseRecordState::Holder => true,
            LeaseRecordState::Standby | LeaseRecordState::Lost | LeaseRecordState::Released => {
                false
            }
        }
    }

    /// Why a Sync write may not reach the provider now (the fence is shut): this
    /// Bunko is still claiming the lease (its first sync, or the claim's marker
    /// write), or another Bunko holds it, or this one released it.
    pub(crate) fn fence_refusal(&self) -> io::Error {
        use crate::status::LeaseRecordState;
        const SOON: Duration = Duration::from_secs(30);
        // The claim is one marker write.
        const CLAIM_SOON: Duration = Duration::from_secs(5);
        if self.crashed.load(Ordering::Acquire) {
            return io::Error::other("the store stopped at a failpoint");
        }
        let claiming = bunko_store::LEASE_CLAIMING;
        let Some(fence) = self.fence.get() else {
            return unavailable_for(
                format!(
                    "{claiming}: this Bunko is still reading the library before it claims it; \
                     changes through Bunko wait until then"
                ),
                SOON,
            );
        };
        if fence.is_shut() {
            return unavailable("storage-lease: this Bunko released the library");
        }
        match fence.state() {
            LeaseRecordState::Standby | LeaseRecordState::Lost => {
                unavailable("storage-lease: another Bunko manages this library")
            }
            LeaseRecordState::Released => {
                unavailable("storage-lease: this Bunko released the library")
            }
            // The claim failed (an outage, a throttle, a folder it cannot write):
            // retry when the lease tries again.
            LeaseRecordState::None | LeaseRecordState::Holder => match fence.retry_in() {
                Some(d) => {
                    let after = d.max(Duration::from_secs(1));
                    unavailable_for(
                        format!(
                            "{claiming}: this Bunko could not claim the library yet; it \
                             tries again in about {}",
                            crate::status::about(after)
                        ),
                        after,
                    )
                }
                None => unavailable_for(
                    format!(
                        "{claiming}: this Bunko is claiming the library; changes through \
                         Bunko wait a moment"
                    ),
                    CLAIM_SOON,
                ),
            },
        }
    }

    /// Deferred ops may run: the fence is open and the caller's gate agrees.
    pub(crate) fn gate_open(&self) -> bool {
        let custom = self.gate.lock().clone();
        self.fence_open() && custom.is_none_or(|g| g())
    }

    pub(crate) fn fail_at(&self, point: &str) -> Result<(), Crash> {
        if self.crashed.load(Ordering::Acquire) {
            return Err(Crash);
        }
        let fp = self.failpoint.lock().clone();
        if fp.is_some_and(|f| f(point)) {
            tracing::warn!(point, "failpoint: the store stops here");
            self.crashed.store(true, Ordering::Release);
            return Err(Crash);
        }
        Ok(())
    }

    pub(crate) fn abs(&self, rel: &RelPath) -> PathBuf {
        let mut p = self.root.clone();
        for s in rel.segments() {
            p.push(s);
        }
        p
    }

    pub(crate) fn emit_changes(&self, changes: &[IndexChange]) {
        for c in changes {
            match c {
                IndexChange::Added { rel, is_dir } => (self.emit)(WatchEvent::Added {
                    path: self.abs(rel),
                    is_dir: *is_dir,
                }),
                IndexChange::Removed { rel, is_dir } => (self.emit)(WatchEvent::Removed {
                    path: self.abs(rel),
                    is_dir: *is_dir,
                }),
                IndexChange::Moved { from, to, is_dir } => {
                    (self.emit)(WatchEvent::Removed {
                        path: self.abs(from),
                        is_dir: *is_dir,
                    });
                    (self.emit)(WatchEvent::Added {
                        path: self.abs(to),
                        is_dir: *is_dir,
                    });
                }
                IndexChange::ContentChanged { rel } => (self.emit)(WatchEvent::Added {
                    path: self.abs(rel),
                    is_dir: false,
                }),
            }
        }
    }

    /// The provider answers (retries count only then, §5.7 Retries). While removals wait
    /// for the admin, or the library is listed again, writes are sent all the same.
    fn answers(&self) -> bool {
        matches!(
            self.feed.state(),
            EngineState::Steady | EngineState::Suspect { .. } | EngineState::FullSync { .. }
        ) && self.gov.health().is_none()
    }

    /// Bytes of Deferred writes still owed to the provider (§5.11 outbox limits).
    pub(crate) fn outbox_bytes(&self) -> u64 {
        self.ops
            .lock()
            .values()
            .filter(|o| o.durability == Durability::Deferred && o.state.live())
            .map(|o| o.size)
            .sum()
    }

    /// The parent folder's pid of `dest`, from the index.
    pub(crate) fn parent_pid_of(&self, dest: &RelPath) -> Option<Pid> {
        let idx = self.index.lock();
        let p = idx.lookup(&parent_of(dest)).filter(|e| e.is_dir)?;
        if p.eid == ROOT_EID {
            return idx.winner_node(ROOT_EID).map(|n| n.pid);
        }
        p.winner_pid
    }

    /// Where a Deferred op's destination is now (its marker moves with its folder).
    fn current_dest(&self, op: &Op) -> RelPath {
        if op.durability == Durability::Deferred
            && let Some(p) = self.index.lock().pending_path(&op.op_id())
        {
            return p;
        }
        op.dest.clone()
    }

    // ---- D22 ------------------------------------------------------------------------

    /// Every op this one must wait for has committed (D22): a Compiler `series.json`
    /// waits for the Deferred ops in its series folder that are neither Compiler nor
    /// Status ones, `catalog.json` for every `series.json`, a series' queue file for
    /// the earlier OCR and Compiler ops in its folder (queue file v2 §6.6). The
    /// `series.json` rule leaves Status ops out: the queue file waits for it, so the
    /// two would otherwise wait for each other.
    ///
    /// Any op waits while the removal of the folder it writes into is held back (D19), and
    /// none waits for such a one.
    fn deps_done(&self, op: &Op, ops: &BTreeMap<u64, Op>) -> bool {
        let others = || {
            ops.values().filter(move |o| {
                o.id != op.id && o.durability == Durability::Deferred && o.state.live()
            })
        };
        if self.feed.holds_back(&op.dest) {
            return false;
        }
        let name = last_name(&op.dest);
        match (&op.origin, name) {
            // INGEST_FACTS first (§9.4): no compile write before the adoption.
            (Origin::Compiler, _) if !self.adopted() => false,
            (Origin::Compiler, _) if op.series_compile() => {
                let series = parent_of(&op.dest);
                // §9.3: an unanswered submission for the series holds its compile.
                !self.state.submission_unanswered(&op.dest.to_string())
                    && !others().any(|o| {
                        !matches!(o.origin, Origin::Compiler | Origin::Status)
                            && under(&o.dest, &series)
                            && !self.feed.holds_back(&o.dest)
                    })
            }
            (Origin::Compiler, "catalog.json") if op.dest.segments().len() == 1 => {
                !others().any(|o| {
                    crate::submissions::is_series_json(&o.dest) && !self.feed.holds_back(&o.dest)
                })
            }
            (Origin::Status, _) if is_series_queue_op(op) => {
                let series = parent_of(&op.dest);
                !others().any(|o| {
                    o.id < op.id
                        && matches!(o.origin, Origin::Ocr { .. } | Origin::Compiler)
                        && under(&o.dest, &series)
                        && !self.feed.holds_back(&o.dest)
                })
            }
            _ => true,
        }
    }

    // ---- staging a Deferred op ---------------------------------------------------------

    /// After STAGED: coalesce older Compiler/Status ops for the same destination,
    /// mark the index (read-after-write) and emit the event (D21).
    ///
    /// Two writers may stage one file at once. Only older ops (a lower `seq`) are
    /// superseded, and whether this op was itself superseded meanwhile (a newer write
    /// of the file took it out of the map between `stage_put` and here) is decided
    /// under the same lock: it is then left superseded, never saved again. Saved again,
    /// it came back without its bytes, and failed at UPLOADING for good ("the staged
    /// bytes cannot be read", attempts 0).
    pub(crate) fn stage_deferred(&self, mut op: Op) -> io::Result<Op> {
        if op.coalesces() {
            // Taken out of the map under the lock the worker takes an op under: an
            // op is either superseded here or sent, never both (its bytes go with
            // it).
            let (older, saved) = {
                let mut ops = self.ops.lock();
                if !ops.contains_key(&op.id) {
                    self.unshown.lock().remove(&op.id);
                    tracing::debug!(
                        op = op.id,
                        dest = %op.dest,
                        "a newer write of the file superseded this one"
                    );
                    op.state = OpState::Superseded;
                    return Ok(op);
                }
                let running = self.running.load(Ordering::Acquire);
                let ids: Vec<u64> = ops
                    .values()
                    .filter(|o| {
                        o.id < op.id
                            && o.id != running
                            && o.coalesces()
                            && o.dest == op.dest
                            && matches!(o.state, OpState::Staged | OpState::Held)
                    })
                    .map(|o| o.id)
                    .collect();
                let older: Vec<Op> = ids.iter().filter_map(|id| ops.remove(id)).collect();
                // A base on the replaced op means the base that op had.
                let inherited = older
                    .iter()
                    .find(|old| op.base() == Some(&format!("pending:{}", old.id)))
                    .map(|old| old.mode.clone());
                let mut saved = Ok(());
                if let Some(mode) = inherited
                    && let Some(cur) = ops.get_mut(&op.id)
                {
                    op.mode = mode.clone();
                    cur.mode = mode;
                    saved = self.persist_op(cur);
                }
                (older, saved)
            };
            for mut old in older {
                old.state = OpState::Superseded;
                self.drop_op(&old, false);
            }
            saved.inspect_err(|_| {
                self.unshown.lock().remove(&op.id);
            })?;
        }
        let change = {
            // The worker may take it from here on: its commit waits for the index.
            let idx = self.index.lock();
            let staged = self.ops.lock().contains_key(&op.id);
            if !self.unshown.lock().remove(&op.id) || !staged {
                // Its file was removed meanwhile, or a case merge showed it already.
                return Ok(op);
            }
            idx.set_pending(&op.dest, &op.op_id())
                .map_err(crate::disk::sql_io)?
        };
        if let Some(c) = change {
            self.emit_changes(&[c]);
        }
        self.wake.notify_one();
        Ok(op)
    }

    // ---- running ops ------------------------------------------------------------------

    /// Run a Sync op through COMMITTED (or its error), inline.
    pub(crate) async fn run_sync(self: &Arc<Self>, op: Op) -> io::Result<Published> {
        // A bridge write waits out pauses up to `upload_wait` (60 s), then answers
        // 503; others run in their origin's class unless the caller set one.
        match (&op.origin, governor::current_class()) {
            (Origin::Dav { .. }, None | Some(ApiClass::Interactive)) => {
                let wait = self.gov.limits().upload_wait;
                governor::scoped_interactive(wait, self.run_sync_inner(op)).await
            }
            (_, Some(_)) => self.run_sync_inner(op).await,
            (_, None) => {
                let class = class_of(&op);
                governor::scoped(class, self.run_sync_inner(op)).await
            }
        }
    }

    async fn run_sync_inner(self: &Arc<Self>, mut op: Op) -> io::Result<Published> {
        let barrier = matches!(op.kind, OpKind::Move | OpKind::Trash | OpKind::Delete);
        let _g = if barrier {
            match tokio::time::timeout(BARRIER, self.exec.lock()).await {
                Ok(g) => g,
                Err(_) => {
                    self.finish(&mut op, OpState::Discarded);
                    return Err(unavailable(
                        "pending writes under the path did not finish in time",
                    ));
                }
            }
        } else {
            self.exec.lock().await
        };
        if !self.fence_open() {
            self.finish(&mut op, OpState::Discarded);
            return Err(self.fence_refusal());
        }
        // A status file's delete gets one try: its sink looks again next window, and the
        // op lock is not held through the back-off of one after another that is refused.
        let tries = if op.origin == Origin::Status {
            1
        } else {
            SYNC_ATTEMPTS
        };
        let mut last = String::new();
        for attempt in 0..tries {
            match self.drive(&mut op).await? {
                Step::Done(p) => return Ok(p),
                Step::Gave(e) => return Err(e),
                Step::Blocked => break,
                // A pause the caller should not wait out (a long Retry-After, an
                // interactive call past its wait): 503 with the delay now.
                Step::Retry(msg, Some(after)) if after > Duration::from_secs(5) => {
                    self.finish(&mut op, OpState::Discarded);
                    return Err(unavailable_for(
                        format!("the provider asked to wait: {msg}"),
                        after,
                    ));
                }
                Step::Retry(msg, after) => {
                    last = msg;
                    if attempt + 1 == tries {
                        break;
                    }
                    let d = after
                        .unwrap_or(self.retry_base * 2u32.pow(attempt))
                        .min(Duration::from_secs(5));
                    tokio::time::sleep(d).await;
                }
            }
        }
        self.finish(&mut op, OpState::Discarded);
        Err(unavailable(format!(
            "the provider did not take the write: {last}"
        )))
    }

    /// One run of `op` from wherever it stands.
    pub(crate) async fn drive(self: &Arc<Self>, op: &mut Op) -> Result<Step, Crash> {
        loop {
            let step = match op.kind {
                OpKind::Put => self.drive_put(op).await?,
                OpKind::Mkdir => self.drive_mkdir(op).await?,
                OpKind::Move => self.drive_move(op).await?,
                OpKind::Trash | OpKind::Delete => self.drive_trash(op).await?,
            };
            // A handler may ask for one more round (an overwrite of a foreign version).
            if let Some(s) = step {
                return Ok(s);
            }
        }
    }

    /// End an op that will not commit.
    pub(crate) fn finish(&self, op: &mut Op, state: OpState) {
        op.state = state;
        if is_series_queue_op(op) {
            self.series_queue_outcome(op.id, false);
        }
        if op.durability == Durability::Deferred
            && let Ok(ch) = self.index.lock().clear_pending(&op.op_id())
        {
            self.emit_changes(&ch);
        }
        match state {
            OpState::Failed | OpState::Conflict => {
                let _ = self.save_op(op);
                if state == OpState::Conflict {
                    // The bytes of a conflicting op are of no use any more.
                    if let Some(p) = self.staged_path(op) {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
            _ => self.drop_op(op, false),
        }
    }

    fn retry(&self, op: &mut Op, msg: String, after: Option<Duration>) -> Step {
        if self.answers() {
            op.attempts += 1;
            op.offline_tries = 0;
        } else if self.gov.health().is_none() {
            // The governor's own pauses (a throttle, a full storage) time the others.
            op.offline_tries = op.offline_tries.saturating_add(1);
        }
        let exp = pause(self.retry_base, op.attempts, op.offline_tries);
        let jitter = Duration::from_millis(
            crate::names::version_salt(&op.op_id(), &op.attempts.to_string()) % 250,
        );
        let d = after.unwrap_or(exp) + jitter;
        op.next_at = now_ms() + d.as_millis() as i64;
        op.last_error = Some(msg.clone());
        if self.save_op(op).is_err() {
            // Not saved (a full disk): the delay holds in memory all the same, so the
            // worker does not send it again at once.
            self.ops.lock().insert(op.id, op.clone());
        }
        Step::Retry(msg, after)
    }

    /// The op can never be sent. Its caller, if one still waits for it (a Sync op of
    /// this run), gets `e` as it is, and the op goes with its bytes: that caller knows,
    /// and can write again. One that only Bunko waits for leaves a `failed-op` conflict,
    /// one per path: the same result is made and refused again each time its job runs.
    /// So does a Deferred one of Bunko's own that the provider refused; the next result
    /// there is sent while its job waits ([`RemoteStore::publish_impl`]). Any other op is
    /// FAILED: it keeps its bytes and leaves a `failed-op` conflict.
    ///
    /// Not while the store closes: its runtime cancels the tasks a write waits for
    /// (hashing or reading the staged file, the credentials), and that error says
    /// nothing about the write. It stays as it was saved, and the next start sends it (a
    /// caller that waits gets a 503).
    ///
    /// A status file's delete is dropped without a warning: its sink tries again at its
    /// next look, and each refusal would log one.
    fn give_up(&self, op: &mut Op, e: io::Error) -> Step {
        if self.closing.load(Ordering::Acquire) {
            return Step::Blocked;
        }
        if op.origin == Origin::Status && matches!(op.kind, OpKind::Trash | OpKind::Delete) {
            self.finish(op, OpState::Discarded);
            return Step::Gave(e);
        }
        let msg = e.to_string();
        tracing::warn!(op = op.id, dest = %op.dest, "outbox op failed: {msg}");
        if matches!(op.kind, OpKind::Move | OpKind::Trash | OpKind::Delete) {
            // A part of a folder may have gone all the same (a WebDAV 207).
            self.feed.poll_now();
        }
        // An OCR result that only this machine could not read back is worth keeping.
        let refused = || e.get_ref().is_some_and(|e| e.is::<BErr>());
        let remade = match op.origin {
            Origin::Thumbs | Origin::Compiler | Origin::Status => true,
            _ => unattended(&op.origin) && (op.durability == Durability::Sync || refused()),
        };
        if !op.reconcile_only && (op.durability == Durability::Sync || remade) {
            if remade {
                self.state.conflict_once(
                    ConflictRow::FailedOp,
                    &op.dest.to_string(),
                    op.target_pid.as_deref(),
                    &msg,
                );
            }
            self.finish(op, OpState::Discarded);
            return Step::Gave(e);
        }
        op.last_error = Some(msg.clone());
        self.state.conflict_add(
            ConflictRow::FailedOp,
            &op.dest.to_string(),
            op.target_pid.as_deref(),
            &msg,
        );
        self.finish(op, OpState::Failed);
        Step::Gave(e)
    }

    /// Handle a backend error of an upload or call (`None`: try another round).
    async fn on_error(
        self: &Arc<Self>,
        op: &mut Op,
        e: BErr,
        current: Option<RNode>,
    ) -> Option<Step> {
        match classify(&e) {
            // A Sync caller hears of a full provider at once (507); a Deferred op
            // stays in the outbox until writes are accepted again.
            Class::Retry(_) if e == BErr::StorageFull && op.durability == Durability::Sync => {
                self.finish(op, OpState::Discarded);
                Some(Step::Gave(io::Error::new(io::ErrorKind::StorageFull, e)))
            }
            Class::Retry(after) => {
                if is_series_queue_op(op) && matches!(e, BErr::Throttled(_)) {
                    // The provider pushed back on a queue file: its sink halves its
                    // budget (queue file v2 §6.4).
                    self.series_queue_throttled();
                }
                if e == BErr::StorageFull && op.kind == OpKind::Put {
                    // Nothing was stored: a delete of the file cancels the write, as one
                    // that never left.
                    op.state = OpState::Preflight;
                    op.target_pid = None;
                }
                Some(self.retry(op, e.to_string(), after))
            }
            Class::Permanent => Some(self.give_up(op, berr_to_io(e))),
            Class::Conflict => self.on_conflict(op, e.to_string(), current).await,
            Class::Gone => self.on_conflict(op, format!("gone: {e}"), None).await,
        }
    }

    /// The per-origin conflict handlers (§5.7). `None`: run the op again.
    async fn on_conflict(
        self: &Arc<Self>,
        op: &mut Op,
        why: String,
        current: Option<RNode>,
    ) -> Option<Step> {
        let path = self.abs(&op.dest);
        let dest = op.dest.to_string();
        tracing::info!(op = op.id, %dest, "outbox conflict: {why}");
        match (&op.origin, &current) {
            (Origin::Ocr { .. }, Some(_)) if op.kind == OpKind::Put => {
                self.state.conflict_add(
                    ConflictRow::Discarded,
                    &dest,
                    current.as_ref().map(|n| n.pid.as_str()),
                    "discarded: a sidecar appeared in the cloud",
                );
                self.hooks.ocr_discarded(&path);
                self.finish(op, OpState::Conflict);
                Some(Step::Done(Published::default()))
            }
            (Origin::Thumbs, _) if op.kind == OpKind::Put => {
                // Keep the reader's cover.
                self.finish(op, OpState::Conflict);
                Some(Step::Done(Published::default()))
            }
            (Origin::Compiler | Origin::Status, Some(n))
                if op.kind == OpKind::Put && op.overwrites < MAX_OVERWRITES =>
            {
                // Derived or Bunko-owned: overwrite the version that is there now.
                op.overwrites += 1;
                op.mode = Mode::Replace {
                    base: Some(Version::new(n.cver.clone())),
                };
                None
            }
            _ => {
                // One conflict per path, and one op with it: the same result is made and
                // lost again each time its job runs.
                let noted = op.durability == Durability::Deferred
                    && self
                        .state
                        .conflict_note(
                            ConflictRow::LostWrite,
                            &dest,
                            current.as_ref().map(|n| n.pid.as_str()),
                            &why,
                        )
                        .is_some_and(|(_, new)| !new);
                self.finish(
                    op,
                    if noted {
                        OpState::Discarded
                    } else {
                        OpState::Conflict
                    },
                );
                Some(Step::Gave(conflict(format!("{dest}: {why}"))))
            }
        }
    }

    // ---- Put ----------------------------------------------------------------------

    /// What the provider's own report on `n` (size, and a hash Bunko can compute)
    /// says about whether it holds the op's staged bytes. `digest` is the staged
    /// file's, when already computed.
    pub(crate) fn hash_proof(&self, n: &RNode, op: &Op, digest: Option<&Digests>) -> Proof {
        if n.is_dir || n.size != op.size {
            return Proof::Mismatch;
        }
        match (&n.hash, op.sha256) {
            (Some((HashKind::Sha256, h)), Some(sha)) => {
                Proof::of(h.eq_ignore_ascii_case(&hex::encode(sha)))
            }
            (Some((HashKind::Md5, h)), _) => {
                let md5 = match digest {
                    Some(d) => Some(d.md5),
                    None => self
                        .staged_path(op)
                        .and_then(|p| digest_file(&p).ok())
                        .map(|d| d.md5),
                };
                md5.map_or(Proof::Unknown, |m| {
                    Proof::of(hex::encode(m).eq_ignore_ascii_case(h))
                })
            }
            // QuickXor, SHA-1: not computed here, so they prove nothing either way.
            _ => Proof::Unknown,
        }
    }

    /// Whether the node `n` found at the destination is the op's own upload
    /// (§5.7 own-version capture, D16): the provider's sha256 or md5 equal to the
    /// staged bytes', or — with no such hash — a pinned re-download of a file up to
    /// [`SMALL_MAX`] whose sha256 matches. Of a larger file matching sizes prove nothing
    /// ([`Self::holds_start`] compares the bytes), and adopting a foreign file as own would
    /// let a later permanent delete or replace destroy it.
    pub(crate) async fn content_proof(&self, n: &RNode, op: &Op) -> Proof {
        match self.hash_proof(n, op, None) {
            Proof::Unknown if n.size <= SMALL_MAX => {
                let Some(sha) = op.sha256 else {
                    return Proof::Unknown;
                };
                let v = Ver {
                    pid: n.pid.clone(),
                    cver: n.cver.clone(),
                    pin: n.pin.clone(),
                    size: n.size,
                    hash: n.hash.clone(),
                };
                match self.read_pinned(&v, None).await {
                    Ok(data) => Proof::of(<[u8; 32]>::from(Sha256::digest(&data)) == sha),
                    Err(_) => Proof::Unknown,
                }
            }
            p => p,
        }
    }

    /// Does `n` hold the start of the op's staged bytes and nothing else, or all of them?
    async fn holds_start(&self, n: &RNode, op: &Op) -> Result<bool, BErr> {
        let staged = self.staged_path(op).filter(|_| n.size <= op.size);
        let Some(staged) = staged else {
            return Ok(false);
        };
        let Ok(mut staged) = tokio::fs::File::open(staged).await else {
            return Ok(false);
        };
        let pin = n.pin.as_deref().filter(|_| self.caps().pinned_read);
        let mut body = self.backend.read(&n.pid, pin, None).await?;
        let (mut size, mut ours) = (0, Vec::new());
        while let Some(piece) = body.next().await {
            let piece = piece.map_err(|e| BErr::Transient(format!("read body: {e}")))?;
            ours.resize(piece.len(), 0);
            if staged.read_exact(&mut ours).await.is_err() || ours != piece {
                return Ok(false);
            }
            size += piece.len() as u64;
        }
        drop(body);
        // Still the version that `n` is.
        let now = self.backend.stat(&n.pid).await?;
        if size != n.size || now.is_none_or(|now| now.cver != n.cver) {
            return Err(BErr::Transient("the file changed while it was read".into()));
        }
        Ok(true)
    }

    /// D16, structurally: the one place an op removes a provider node. `pid` is
    /// deleted permanently only when `permanent` is asked for **and** the
    /// provider's current version of it is a ledger version Bunko wrote with a
    /// content proof ([`StateDb::is_own_proven`](crate::state::StateDb::is_own_proven));
    /// anything else (a foreign file, a folder, a version a reader replaced since
    /// it was judged) goes to the provider trash, guarded by `if_cver` where the
    /// provider has CAS. `folder`: it was asked for as one, with the archives that must be in
    /// it ([`Self::archives_below`]). `Ok(false)`: it was in the bin already.
    pub(crate) async fn discard_node(
        &self,
        pid: &str,
        folder: Option<&[Pid]>,
        permanent: bool,
        if_cver: Option<&str>,
    ) -> Result<bool, BErr> {
        if permanent {
            match self.backend.stat(pid).await? {
                None => return Err(BErr::NotFound),
                Some(n) if n.trashed => return Ok(false),
                // Asked for a file Bunko wrote: something else has its path by now.
                Some(n) if self.caps().path_ids && (n.is_dir || !answers_for(&n.pid, pid)) => {
                    return Err(BErr::PreconditionFailed);
                }
                Some(n) if !n.is_dir && self.state.is_own_proven(pid, &n.cver) => {
                    self.backend.delete_permanent(pid).await?;
                    return Ok(true);
                }
                Some(n) => {
                    tracing::info!(pid, "not Bunko's proven version: trashed, not deleted");
                    let cas = (self.caps().cas_overwrite && !n.is_dir).then_some(n.cver);
                    return self
                        .backend
                        .trash(pid, cas.as_deref().or(if_cver))
                        .await
                        .map(|_| true);
                }
            }
        }
        match folder {
            Some(archives) => self.backend.trash_folder(pid, archives).await,
            None => self.backend.trash(pid, if_cver).await,
        }
        .map(|_| true)
    }

    /// `rel` (`pid`, a folder or not) is in the storage as the index shows it, so a move of
    /// it finds it. Asked before what has the destination is removed. The error is the one
    /// the move would end with.
    pub(crate) async fn still_there(
        &self,
        rel: &RelPath,
        pid: &str,
        folder: bool,
    ) -> io::Result<()> {
        let now = match self.backend.stat(pid).await {
            Ok(n) => n.filter(|n| !n.trashed),
            Err(BErr::NotFound) => None,
            Err(e) => return Err(berr_to_io(e)),
        };
        let gone = match now {
            None => conflict(format!("{rel}: it is gone from the storage")),
            Some(n)
                if self.caps().path_ids && (n.is_dir != folder || !answers_for(&n.pid, pid)) =>
            {
                other_there(rel, folder, n.is_dir)
            }
            Some(_) => return Ok(()),
        };
        self.feed.poll_now();
        Err(gone)
    }

    /// [`Backend::removable`], as patient as the removal of the file `pid` itself: another
    /// program often lets go of it soon.
    pub(crate) async fn removable(&self, pid: &str) -> Result<(), BErr> {
        let mut attempt = 0;
        loop {
            match self.backend.removable(pid).await {
                Err(BErr::Transient(_)) if attempt + 1 < SYNC_ATTEMPTS => {
                    tokio::time::sleep(self.retry_base * 2u32.pow(attempt)).await;
                    attempt += 1;
                }
                answer => return answer,
            }
        }
    }

    /// Whether the storage has one of `rels` now, whatever the index shows: every folder on the
    /// way there is listed afresh, once, and names are compared by their [`fold`]. Where the ids
    /// are paths, and a listing says that it left something out, the path itself is asked for
    /// too ([`Backend::occupied`]).
    pub(crate) async fn has_any(&self, rels: &[RelPath]) -> Result<bool, BErr> {
        let roots = self.index.lock().roots();
        if roots.is_empty() {
            return Err(BErr::NotFound);
        }
        // By folder: its entries (the folded name, whether it is a folder, its id), and
        // whether that is all there is.
        type Entries = Vec<(String, bool, Pid)>;
        let mut listed: HashMap<Pid, (Entries, bool)> = HashMap::new();
        for rel in rels {
            let mut dirs = roots.clone();
            let mut found = false;
            for seg in rel.segments() {
                let name = fold(seg);
                found = false;
                let mut below = Vec::new();
                for dir in &dirs {
                    if !listed.contains_key(dir) {
                        let mut entries = Entries::new();
                        let mut take = |n: RNode| {
                            let name = fold(&String::from_utf8_lossy(&n.name_raw));
                            entries.push((name, n.is_dir, n.pid));
                        };
                        let left_out = self.backend.contents(dir, &mut take).await?;
                        let all = left_out == Unlisted::default();
                        listed.insert(dir.clone(), (entries, all));
                    }
                    let (entries, all) = &listed[dir];
                    let mut here = entries.iter().filter(|(n, ..)| *n == name).peekable();
                    if here.peek().is_none() && !all && self.caps().path_ids {
                        let above = if dir.is_empty() { "" } else { "/" };
                        if self.backend.occupied(&format!("{dir}{above}{seg}")).await? {
                            return Ok(true);
                        }
                    }
                    found |= here.peek().is_some();
                    below.extend(
                        here.filter(|(_, is_dir, _)| *is_dir)
                            .map(|(.., pid)| pid.clone()),
                    );
                }
                dirs = below;
            }
            if found {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether something would go with the folder `pid` that nobody was shown: the storage
    /// is asked ([`Backend::contents`]) about it and every folder the index has below it.
    /// Where the index shows no file there, that is anything but junk. Where it shows
    /// files, the storage has to delete for good, and what counts is what Bunko cannot list
    /// and what is listed but not in the index (yet: the feed looks at once).
    ///
    /// A write of Bunko's own is in the storage a moment before it is in the index. Under
    /// the op lock there is none.
    pub(crate) async fn holds_unseen(&self, pid: &str) -> Result<bool, BErr> {
        let mut dirs = vec![pid.to_string()];
        // Counted by the composed form: a server on macOS can give the name of a file just
        // written back decomposed. And by the kind: a folder can have taken a file's place.
        let same = |pid: &str| nfc(pid.as_bytes());
        let mut held: HashMap<(String, bool), usize> = HashMap::new();
        let mut bare = true;
        {
            let idx = self.index.lock();
            let mut at = 0;
            while let Some(d) = dirs.get(at).cloned() {
                for n in idx.nodes_under(&d) {
                    *held.entry((same(&n.pid), n.is_dir)).or_default() += 1;
                    if n.is_dir {
                        dirs.push(n.pid);
                    } else {
                        bare = false;
                    }
                }
                at += 1;
            }
        }
        if !bare && !self.caps().trash_is_final {
            return Ok(false);
        }
        // What the answers about the folders above showed.
        let mut shown = HashSet::new();
        for d in &dirs {
            let mut listed = Vec::new();
            let left = match self.backend.contents(d, &mut |n| listed.push(n)).await {
                Ok(left) => left,
                // Gone; or its parent still shows it, and nothing says what is in it.
                Err(BErr::NotFound) => {
                    if shown.contains(&same(d)) || d == pid && self.parent_shows(pid).await? {
                        return Ok(true);
                    }
                    continue;
                }
                // A file has its place by now, or the server takes the name for another one.
                Err(e) if self.caps().path_ids && matches!(classify(&e), Class::Permanent) => {
                    match self.backend.stat(d).await? {
                        Some(n) if !n.is_dir || !answers_for(&n.pid, d) => {
                            self.feed.poll_now();
                            return Ok(true);
                        }
                        _ => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            };
            if left.other || bare && left.young {
                return Ok(true);
            }
            for n in listed.iter().filter(|n| !n.trashed) {
                let id = same(&n.pid);
                match held.get_mut(&(id.clone(), n.is_dir)) {
                    Some(left) if *left > 0 => *left -= 1,
                    _ => {
                        self.feed.poll_now();
                        return Ok(true);
                    }
                }
                shown.insert(id);
            }
        }
        Ok(false)
    }

    /// The files the index has in the folder `pid` and below it: their versions by id.
    pub(crate) fn files_under(&self, pid: &str) -> HashMap<String, String> {
        let idx = self.index.lock();
        let (mut dirs, mut files) = (vec![pid.to_string()], HashMap::new());
        while let Some(d) = dirs.pop() {
            for n in idx.nodes_under(&d) {
                if n.is_dir {
                    dirs.push(n.pid);
                } else {
                    files.insert(n.pid, n.cver);
                }
            }
        }
        files
    }

    /// Whether the index has a file in the folder `pid` that is not among the `shown` ones
    /// ([`Self::files_under`]) and that Bunko did not write: the feed brought it since.
    pub(crate) fn brought(&self, pid: &str, shown: &HashMap<String, String>) -> bool {
        let now = self.files_under(pid);
        now.iter()
            .any(|(p, cver)| !shown.contains_key(p) && !self.state.is_own(p, cver))
    }

    /// Whether the storage lists the folder `pid` in the one it is in.
    async fn parent_shows(&self, pid: &str) -> Result<bool, BErr> {
        let node = self.index.lock().node(pid);
        let Some(parent) = node.and_then(|n| n.parent) else {
            return Ok(false);
        };
        let mut found = false;
        let mut sink =
            |n: RNode| found |= !n.trashed && nfc(n.pid.as_bytes()) == nfc(pid.as_bytes());
        match self.backend.list_dir(&parent, &mut sink).await {
            Ok(()) => Ok(found),
            Err(BErr::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// A compile can replace its own base or a Bunko version. A baseless
    /// compile may also have been held for this exact submission. After a
    /// failed conditional write the previous lookup is stale, so defer to
    /// the merge's recompile even if the feed has just applied it.
    fn needs_series_merge(&self, op: &Op, dest: &RelPath, n: &RNode) -> bool {
        if !op.series_compile() || self.state.is_own(&n.pid, &n.cver) {
            return false;
        }
        match op.base() {
            Some(base) => base != n.cver,
            None => {
                op.overwrites > 0
                    || !self
                        .state
                        .submission_answered(&dest.to_string(), &n.pid, &n.cver)
            }
        }
    }

    /// `Ok(None)`: ask again (an overwrite); otherwise how the run ended.
    async fn drive_put(self: &Arc<Self>, op: &mut Op) -> Result<Option<Step>, Crash> {
        let deferred = op.durability == Durability::Deferred;
        if deferred && !op.reconcile_only {
            let ready = self.gate_open() && self.deps_done(op, &self.ops.lock());
            if !ready {
                return Ok(Some(Step::Blocked));
            }
        }
        let uncertain = op.state == OpState::Uploading;
        if !uncertain {
            op.state = OpState::Preflight;
            let _ = self.save_op(op);
            self.fail_at("PREFLIGHT")?;
        }
        let mut dest = self.current_dest(op);
        let name = last_name(&dest).to_string();
        let Some(parent) = self.parent_pid_of(&dest) else {
            return Ok(self
                .on_conflict(op, "the parent folder is gone".into(), None)
                .await);
        };
        // The folder at the destination's path is no longer the one the write was
        // queued for (deleted and recreated while Bunko was down, say): never land
        // in a stranger's folder. Path-id providers cannot tell, and their pids
        // follow renames, so this holds for opaque ids only.
        if !self.caps().path_ids
            && let Some(was) = &op.parent_pid
            && *was != parent
        {
            return Ok(self
                .on_conflict(op, "the destination folder was replaced".into(), None)
                .await);
        }
        if !uncertain && let Some(step) = self.status_fast_put(op, &dest, &parent).await? {
            return Ok(step);
        }
        let mut existing = match self.backend.find_named(&parent, &name).await {
            Ok((nodes, _)) => nodes,
            Err(BErr::NotFound) => {
                return Ok(self
                    .on_conflict(op, "the parent folder is gone".into(), None)
                    .await);
            }
            Err(e) => return Ok(self.on_error(op, e, None).await),
        };
        // A create was rejected but the exact-name search still finds
        // nothing. The search may lag, or OneDrive may be preserving the
        // reader's capitalization. Only fall back to listing on this race.
        if existing.is_empty() && op.overwrites > 0 && op.series_compile() {
            let listed = self
                .backend
                .list_dir(&parent, &mut |n| {
                    if bunko_core::names::is_fixed_name(&nfc(&n.name_raw), "series.json") {
                        existing.push(n);
                    }
                })
                .await;
            if let Err(e) = listed {
                return Ok(self.on_error(op, e, None).await);
            }
            if let [n] = existing.as_slice() {
                // Record the submission under the name the compiler will see.
                if let Some(actual) = parent_of(&dest).join(nfc(&n.name_raw)) {
                    dest = actual;
                }
            } else {
                // Leave genuinely ambiguous spellings to the case merger.
                existing.retain(|n| nfc(&n.name_raw) == name);
            }
        }
        if existing.iter().any(|n| n.is_dir) {
            return Ok(self
                .on_conflict(op, "a folder holds the name".into(), None)
                .await);
        }
        let indexed = self.index.lock().lookup(&dest).and_then(|e| e.winner_pid);
        // The index's file at this very name, which the provider spells otherwise in
        // its bytes (a decomposed `Cafe\u{301}.cbz` is the index's NFC `Café.cbz`, and
        // a name search matches bytes): it IS this name, so it is replaced, never
        // written beside as a second file of that name. Asked of the provider only for
        // such a file: one the index spells as searched is gone when the search says so.
        let spelled_otherwise = indexed
            .as_ref()
            .filter(|p| !existing.iter().any(|n| &n.pid == *p))
            .filter(|p| {
                self.index.lock().node(p).is_some_and(|n| {
                    n.name_raw != name.as_bytes() && nfc(&n.name_raw) == nfc(name.as_bytes())
                })
            });
        if let Some(pid) = spelled_otherwise {
            match self.backend.stat(pid).await {
                Ok(Some(n))
                    if !n.is_dir
                        && !n.trashed
                        && n.parent.as_deref() == Some(parent.as_str())
                        && nfc(&n.name_raw) == nfc(name.as_bytes()) =>
                {
                    existing.push(n);
                }
                Ok(_) | Err(BErr::NotFound) => {}
                Err(e) => return Ok(self.on_error(op, e, None).await),
            }
        }
        let current = existing
            .iter()
            .find(|n| Some(&n.pid) == indexed.as_ref())
            .or_else(|| {
                existing
                    .iter()
                    .max_by_key(|n| (n.created_ms, n.pid.clone()))
            })
            .cloned();
        if uncertain {
            for n in &existing {
                if self.content_proof(n, op).await == Proof::Proven {
                    let n = n.clone();
                    let step = self.commit_put(op, n, &parent)?;
                    if op.reconcile_only {
                        // As at a start: the echo is not needed.
                        self.drop_op(op, false);
                    }
                    return Ok(Some(step));
                }
            }
        }
        let mut broken_off = false;
        if uncertain
            && !op.reconcile_only
            && let Some(n) = &current
        {
            match Box::pin(self.holds_start(n, op)).await {
                Ok(true) if n.size == op.size => {
                    return self.commit_put(op, n.clone(), &parent).map(Some);
                }
                Ok(own) => broken_off = own,
                Err(e) => match classify(&e) {
                    Class::Permanent => {}
                    Class::Retry(after) => {
                        return Ok(Some(self.retry(op, e.to_string(), after)));
                    }
                    _ => return Ok(Some(self.retry(op, e.to_string(), None))),
                },
            }
        }
        if op.reconcile_only {
            let to = match &op.target_pid {
                None => UploadTarget::New {
                    parent: &parent,
                    name: &name,
                },
                Some(pid) => UploadTarget::Replace { pid, if_cver: None },
            };
            let ctx = OpCtx {
                op_id: op.op_id(),
                resume: None,
            };
            self.backend.drop_upload(to, &ctx).await;
            self.finish(op, OpState::Discarded);
            return Ok(Some(Step::Gave(io::Error::other(
                "the interrupted write did not land",
            ))));
        }
        let target = match (&current, &op.mode) {
            (Some(n), _) if broken_off => Some(n.clone()),
            (None, Mode::CreateNew | Mode::Replace { base: None }) => None,
            (None, Mode::Replace { base: Some(_) }) => {
                if matches!(op.origin, Origin::Compiler | Origin::Status) {
                    None
                } else {
                    return Ok(self.on_conflict(op, "the file is gone".into(), None).await);
                }
            }
            (Some(n), _) if self.needs_series_merge(op, &dest, n) => {
                if !self.capture_submission(&dest, n, &op.op_id()).await {
                    return Ok(Some(self.retry(
                        op,
                        "could not record the series update".into(),
                        None,
                    )));
                }
                // The merge recompiles from both sets of facts. The old output
                // is obsolete, even if the feed already handled this version.
                self.finish(op, OpState::Superseded);
                return Ok(Some(Step::Done(Published::default())));
            }
            (Some(n), Mode::CreateNew) => {
                let n = n.clone();
                return Ok(self
                    .on_conflict(op, "the name exists".into(), Some(n))
                    .await);
            }
            (Some(n), Mode::Replace { base }) => {
                let ok = match base.as_ref().map(Version::as_str) {
                    None => true,
                    Some(b) if b == n.cver => true,
                    Some(b) => {
                        let own_base = b.starts_with("pending:") || self.state.is_own(&n.pid, b);
                        own_base && self.state.is_own(&n.pid, &n.cver)
                    }
                };
                if !ok {
                    let n = n.clone();
                    return Ok(self
                        .on_conflict(op, "the file changed since its base".into(), Some(n))
                        .await);
                }
                Some(n.clone())
            }
        };
        op.state = OpState::Uploading;
        op.parent_pid = Some(parent.clone());
        op.target_pid = target.as_ref().map(|n| n.pid.clone());
        let _ = self.save_op(op);
        self.fail_at("UPLOADING")?;
        let (staged, digest) = match self.staged_bytes(op).await {
            Ok(x) => x,
            Err(step) => return Ok(Some(step)),
        };
        let sha = digest.sha256;
        let if_cver = target
            .as_ref()
            .filter(|_| self.caps().cas_overwrite)
            .map(|n| n.cver.clone());
        let to = match &target {
            None => UploadTarget::New {
                parent: &parent,
                name: &name,
            },
            Some(n) => UploadTarget::Replace {
                pid: &n.pid,
                if_cver: if_cver.as_deref(),
            },
        };
        let mut ctx = OpCtx {
            op_id: op.op_id(),
            resume: None,
        };
        let r = self
            .backend
            .upload(
                to,
                UploadSource::File {
                    path: &staged,
                    size: op.size,
                    sha256: sha,
                },
                &mut ctx,
            )
            .await;
        match r {
            Ok(node) => {
                self.fail_at("uploaded")?;
                if self.hash_proof(&node, op, Some(&digest)) == Proof::Mismatch {
                    return Ok(Some(self.corrupt_upload(op, node, target.is_none()).await));
                }
                let step = self.commit_put(op, node.clone(), &parent)?;
                if let Some(old) = &target
                    && old.pid != node.pid
                    && !self.caps().atomic_replace
                {
                    self.supersede(op, old).await;
                }
                Ok(Some(step))
            }
            Err(e @ (BErr::NameConflict | BErr::PreconditionFailed)) if op.series_compile() => {
                // A reader won the race after find_named. The old lookup is
                // missing or stale: repeat it before deciding what to merge.
                op.state = OpState::Preflight;
                op.target_pid = None;
                op.overwrites += 1;
                if op.overwrites > MAX_OVERWRITES {
                    return Ok(Some(self.retry(op, e.to_string(), None)));
                }
                Ok(None)
            }
            // The rest of the broken-off upload may have come only now: look again.
            Err(e @ BErr::PreconditionFailed) if broken_off => {
                Ok(Some(self.retry(op, e.to_string(), None)))
            }
            // The folder is there and shows no file of that name: made again, the result
            // would be refused again.
            Err(e @ (BErr::NameConflict | BErr::PreconditionFailed | BErr::NotFound))
                if target.is_none() && unattended(&op.origin) =>
            {
                let why = format!("the storage does not take a new file of this name: {e}");
                Ok(Some(self.give_up(op, berr_to_io(BErr::Fatal(why)))))
            }
            Err(e) => Ok(self.on_error(op, e, current).await),
        }
    }

    /// The op's staged file, its bytes still the ones hashed at STAGED (a writer that
    /// kept its handle open, a truncated or tampered outbox file fail the op). An op
    /// without them can never be sent: see [`Self::bytes_lost`].
    async fn staged_bytes(&self, op: &mut Op) -> Result<(PathBuf, Digests), Step> {
        let Some(staged) = self.staged_path(op) else {
            return Err(self.bytes_lost(op, "the op has no staged bytes".into(), true));
        };
        let digest = {
            let p = staged.clone();
            bunko_core::mem::spawn_blocking(move || digest_file(&p))
                .await
                .map_err(io::Error::other)
                .and_then(|r| r)
        };
        match digest {
            Ok(d) if d.size == op.size && Some(d.sha256) == op.sha256 => Ok((staged, d)),
            Ok(_) => Err(self.bytes_lost(
                op,
                "the staged bytes changed after they were staged".into(),
                false,
            )),
            Err(e) => {
                // Gone only when there is no such file: one that cannot be read for
                // another reason (permissions, an I/O error, too many open files) may
                // still hold the bytes, and a Deferred op is kept with it.
                let gone = e.kind() == io::ErrorKind::NotFound;
                Err(self.bytes_lost(op, format!("the staged bytes cannot be read: {e}"), gone))
            }
        }
    }

    /// The op's staged bytes are not the ones it staged (`gone`: there is no such
    /// file), so it can never be sent. A Status file is dropped: its writer stages it
    /// again (the series-file sink hears the op failed and marks its series again, and
    /// no Bunko writes the root queue file any more), so a FAILED op would only stand
    /// in the outbox for good. Anything else is reported: without bytes, as a
    /// `lost-write` conflict naming its path (the op ends CONFLICT, as an op whose
    /// destination went does); with other bytes, or a file that is there but cannot be
    /// read, it is given up ([`Self::give_up`]): a Deferred op is kept, FAILED with a
    /// `failed-op` conflict, for the Disconnect export. While the store closes nothing
    /// is judged.
    fn bytes_lost(&self, op: &mut Op, why: String, gone: bool) -> Step {
        if self.closing.load(Ordering::Acquire) {
            return Step::Blocked;
        }
        if op.origin == Origin::Status {
            tracing::info!(
                op = op.id,
                dest = %op.dest,
                "outbox: a status file's write is dropped (written again when due): {why}"
            );
            op.last_error = Some(why.clone());
            self.finish(op, OpState::Discarded);
            return Step::Gave(io::Error::other(why));
        }
        if !gone {
            return self.give_up(op, io::Error::other(why));
        }
        tracing::warn!(op = op.id, dest = %op.dest, "outbox: a write is lost: {why}");
        op.last_error = Some(why.clone());
        if op.durability == Durability::Deferred {
            self.state.conflict_add(
                ConflictRow::LostWrite,
                &op.dest.to_string(),
                op.target_pid.as_deref(),
                &format!("lost before it was uploaded: {why}"),
            );
        }
        self.finish(op, OpState::Conflict);
        Step::Gave(io::Error::other(why))
    }

    /// The Status fast path (queue file v2 §6.6). A Status replace whose destination
    /// the index holds as a file under the destination's parent is overwritten by id:
    /// no listing of the parent first, and the provider's one write
    /// ([`Backend::overwrite`]; `if_cver` where the provider has CAS). Only a first,
    /// certain attempt takes it: an op that overwrote a foreign version, or whose
    /// upload may have landed, goes the full way.
    ///
    /// `Ok(None)`: take the full path — it does not apply (the index holds no file
    /// of exactly that name under that parent), or the file is gone
    /// (`NotFound`), changed (`PreconditionFailed`), or the write found it trashed or
    /// moved (Drive writes into a trashed file; what landed there is not at the
    /// destination, so the full path writes it again).
    async fn status_fast_put(
        self: &Arc<Self>,
        op: &mut Op,
        dest: &RelPath,
        parent: &str,
    ) -> Result<Option<Option<Step>>, Crash> {
        if op.origin != Origin::Status
            || op.reconcile_only
            || op.overwrites > 0
            || !matches!(op.mode, Mode::Replace { base: None })
        {
            return Ok(None);
        }
        let known = {
            let idx = self.index.lock();
            idx.lookup(dest)
                .filter(|e| !e.is_dir)
                .and_then(|e| e.winner_pid)
                .and_then(|pid| idx.node(&pid))
        };
        // The very name: an entry whose winner is another spelling (a case merge) is
        // not overwritten in place (the full path writes the exact name, and the sink
        // tidies the other).
        let Some(known) = known.filter(|n| {
            !n.is_dir && n.parent.as_deref() == Some(parent) && nfc(&n.name_raw) == last_name(dest)
        }) else {
            return Ok(None);
        };
        let (staged, digest) = match self.staged_bytes(op).await {
            Ok(x) => x,
            Err(step) => return Ok(Some(Some(step))),
        };
        op.state = OpState::Uploading;
        op.parent_pid = Some(parent.to_string());
        op.target_pid = Some(known.pid.clone());
        let _ = self.save_op(op);
        self.fail_at("UPLOADING")?;
        let if_cver = self.caps().cas_overwrite.then(|| known.cver.clone());
        let mut ctx = OpCtx {
            op_id: op.op_id(),
            resume: None,
        };
        let r = self
            .backend
            .overwrite(
                &known.pid,
                if_cver.as_deref(),
                UploadSource::File {
                    path: &staged,
                    size: op.size,
                    sha256: digest.sha256,
                },
                &mut ctx,
            )
            .await;
        let back_to_preflight = |this: &Self, op: &mut Op| {
            op.state = OpState::Preflight;
            op.target_pid = None;
            let _ = this.save_op(op);
        };
        match r {
            Ok(node)
                if node.trashed
                    || node.is_dir
                    || node.parent.as_deref().is_some_and(|p| p != parent) =>
            {
                tracing::info!(
                    op = op.id,
                    dest = %op.dest,
                    pid = %node.pid,
                    "status fast path: the file is no longer at the destination"
                );
                back_to_preflight(self, op);
                Ok(None)
            }
            Ok(mut node) => {
                self.fail_at("uploaded")?;
                if node.created_ms == 0 {
                    node.created_ms = known.created_ms;
                }
                if self.hash_proof(&node, op, Some(&digest)) == Proof::Mismatch {
                    return Ok(Some(Some(self.corrupt_upload(op, node, false).await)));
                }
                let step = self.commit_put(op, node.clone(), parent)?;
                if node.pid != known.pid && !self.caps().atomic_replace {
                    self.supersede(op, &known).await;
                }
                Ok(Some(Some(step)))
            }
            Err(e @ (BErr::NotFound | BErr::PreconditionFailed)) => {
                tracing::debug!(op = op.id, dest = %op.dest, "status fast path: {e}; the full path");
                back_to_preflight(self, op);
                Ok(None)
            }
            Err(e) => Ok(Some(self.on_error(op, e, None).await)),
        }
    }

    /// The write response shows other bytes than were staged (size or hash): the
    /// version is not own. A node the upload created goes to the trash; a replaced
    /// one is overwritten again (its corrupt version becomes the op's base), at
    /// most [`MAX_OVERWRITES`] times.
    async fn corrupt_upload(&self, op: &mut Op, node: RNode, created: bool) -> Step {
        let dest = op.dest.to_string();
        tracing::warn!(op = op.id, %dest, "the provider stored other bytes than were uploaded");
        self.state.conflict_add(
            ConflictRow::Corrupt,
            &dest,
            Some(&node.pid),
            "the provider stored other bytes than were uploaded",
        );
        op.overwrites += 1;
        if op.overwrites > MAX_OVERWRITES {
            return self.give_up(
                op,
                io::Error::other("the provider keeps storing other bytes"),
            );
        }
        if created {
            if let Err(e) = self.backend.trash(&node.pid, None).await {
                tracing::warn!(pid = %node.pid, "trashing a corrupt upload: {e}");
            }
        } else if matches!(op.mode, Mode::Replace { .. }) {
            op.mode = Mode::Replace {
                base: Some(Version::new(node.cver)),
            };
        }
        self.retry(
            op,
            "the provider stored other bytes than were uploaded".into(),
            None,
        )
    }

    /// COMMITTED (§5.7 step 6): ledger, index, caches, event.
    pub(crate) fn commit_put(&self, op: &mut Op, node: RNode, parent: &str) -> Result<Step, Crash> {
        self.feed.own_write(&node.pid, false);
        let name = nfc(&node.name_raw);
        let sha = op.sha256.map(hex::encode);
        let _ = self.state.ledger_put(&LedgerRow {
            pid: node.pid.clone(),
            cver: node.cver.clone(),
            parent_pid: node.parent.clone().or_else(|| Some(parent.to_string())),
            name,
            sha256: sha,
            op_id: Some(op.op_id()),
            trashed: false,
            echo_only: false,
        });
        let rel = {
            let idx = self.index.lock();
            let r = idx.begin().and_then(|tx| {
                let ch = idx.upsert(
                    &tx,
                    &node,
                    idx.generation(),
                    self.caps().mtime_granularity_ns,
                )?;
                tx.commit()?;
                Ok(ch)
            });
            if let Err(e) = &r {
                tracing::warn!("outbox commit: index: {e}");
            }
            let _ = idx.clear_pending(&op.op_id());
            idx.entry_by_pid(&node.pid)
                .and_then(|e| idx.path_of(e.eid))
                .unwrap_or_else(|| op.dest.clone())
        };
        if node.size <= SMALL_MAX
            && let (Some(p), Some(sha)) = (self.staged_path(op), op.sha256)
            && let Ok(data) = std::fs::read(&p)
            && let Err(e) = self.blobs.insert(&node.pid, &node.cver, &data, sha)
        {
            tracing::warn!("outbox commit: blob cache: {e}");
        }
        (self.emit)(WatchEvent::Added {
            path: self.abs(&rel),
            is_dir: false,
        });
        if is_series_queue_op(op) {
            self.series_queue_outcome(op.id, true);
        }
        if op.series_compile() {
            self.state.resolve_series_create_races(&rel.to_string());
        }
        if !matches!(op.origin, Origin::Dav { .. } | Origin::Admin) {
            // Refused before ([`Self::give_up`]), and taken now.
            let refused = [ConflictRow::FailedOp];
            self.state
                .conflicts_resolve_at(&refused, &op.dest.to_string());
        }
        // Last: whoever waits for the op to stop being live sees all of the above.
        op.state = OpState::Committed;
        op.result_pid = Some(node.pid.clone());
        op.result_cver = Some(node.cver.clone());
        let _ = self.save_op(op);
        self.fail_at("COMMITTED")?;
        Ok(Step::Done(Published {
            version: Some(Version::new(node.cver)),
            sha256: op.sha256,
            op: (op.durability == Durability::Deferred).then_some(bunko_store::OpId(op.id)),
        }))
    }

    /// SUPERSEDE_OLD (MEGA-style replaces): the previous node goes away — trashed
    /// for an upgrade swap or a version Bunko did not write, else deleted. A failure
    /// that may pass (a dropped connection, a throttle) keeps the op at SUPERSEDE_OLD:
    /// the worker tries again after a back-off, while the fence is open. A node that
    /// is gone already, or a removal the provider refuses for good, ends the op (the
    /// node then stays, a duplicate the index hides). While the store closes nothing is
    /// judged ([`Self::give_up`]): the next start finishes it.
    async fn supersede(&self, op: &mut Op, old: &RNode) {
        op.state = OpState::SupersedeOld;
        op.superseded_pid = Some(old.pid.clone());
        let _ = self.save_op(op);
        if self.fail_at("SUPERSEDE_OLD").is_err() {
            return;
        }
        // An upgrade swap always trashes (D4); otherwise only a proven own version
        // is deleted permanently (D16, decided by `discard_node`).
        match self
            .discard_node(&old.pid, None, op.origin != Origin::Upgrade, None)
            .await
        {
            Ok(_) => {
                let _ = self.state.ledger_trash(&old.pid);
            }
            Err(e) => match classify(&e) {
                Class::Gone => {}
                Class::Conflict | Class::Permanent if self.closing.load(Ordering::Acquire) => {
                    self.retry(op, format!("removing the replaced version: {e}"), None);
                    return;
                }
                Class::Retry(after) => {
                    tracing::info!(
                        op = op.id,
                        dest = %op.dest,
                        pid = %old.pid,
                        "the replaced version was not removed yet: {e}; trying again"
                    );
                    self.retry(op, format!("removing the replaced version: {e}"), after);
                    return;
                }
                Class::Conflict | Class::Permanent => {
                    tracing::warn!(
                        op = op.id,
                        dest = %op.dest,
                        pid = %old.pid,
                        "the replaced version stays: {e}"
                    );
                }
            },
        }
        op.state = OpState::Committed;
        let _ = self.save_op(op);
    }

    // ---- Mkdir --------------------------------------------------------------------

    async fn drive_mkdir(self: &Arc<Self>, op: &mut Op) -> Result<Option<Step>, Crash> {
        let uncertain = op.state == OpState::Uploading;
        let dest = op.dest.clone();
        let name = last_name(&dest).to_string();
        let Some(parent) = self.parent_pid_of(&dest) else {
            return Ok(self
                .on_conflict(op, "the parent folder is gone".into(), None)
                .await);
        };
        if uncertain && let Ok((nodes, _)) = self.backend.find_named(&parent, &name).await {
            if let Some(n) = nodes.into_iter().find(|n| n.is_dir) {
                return self.commit_mkdir(op, n, false).map(Some);
            }
            if op.reconcile_only {
                self.finish(op, OpState::Discarded);
                return Ok(Some(Step::Done(Published::default())));
            }
        }
        op.state = OpState::Uploading;
        op.parent_pid = Some(parent.clone());
        let _ = self.save_op(op);
        self.fail_at("UPLOADING")?;
        let ctx = OpCtx {
            op_id: op.op_id(),
            resume: None,
        };
        match self.backend.mkdir(&parent, &name, &ctx).await {
            Ok(n) => {
                self.fail_at("uploaded")?;
                self.commit_mkdir(op, n, true).map(Some)
            }
            Err(BErr::NameConflict) => match self.backend.find_named(&parent, &name).await {
                // Somebody made it first: it exists, which is all create_dir_all wants.
                Ok((nodes, _)) if nodes.iter().any(|n| n.is_dir) => {
                    let n = nodes.into_iter().find(|n| n.is_dir).expect("checked");
                    self.commit_mkdir(op, n, false).map(Some)
                }
                _ => Ok(self
                    .on_conflict(op, "a file holds the name".into(), None)
                    .await),
            },
            Err(e) => Ok(self.on_error(op, e, None).await),
        }
    }

    fn commit_mkdir(&self, op: &mut Op, node: RNode, own: bool) -> Result<Step, Crash> {
        self.feed.own_write(&node.pid, false);
        let _ = self.state.ledger_put(&LedgerRow {
            pid: node.pid.clone(),
            cver: node.cver.clone(),
            parent_pid: node.parent.clone(),
            name: nfc(&node.name_raw),
            sha256: None,
            op_id: Some(op.op_id()),
            trashed: false,
            echo_only: !own,
        });
        op.state = OpState::Committed;
        op.result_pid = Some(node.pid.clone());
        op.result_cver = Some(node.cver.clone());
        let changes = {
            let idx = self.index.lock();
            idx.begin()
                .and_then(|tx| {
                    if own && self.caps().path_ids {
                        // It is empty: what the index still knows below its path was in an
                        // earlier folder.
                        idx.forget_below(&tx, &node.pid)?;
                    }
                    let ch = idx.upsert(
                        &tx,
                        &node,
                        idx.generation(),
                        self.caps().mtime_granularity_ns,
                    )?;
                    tx.commit()?;
                    Ok(ch)
                })
                .unwrap_or_default()
        };
        self.emit_changes(&changes);
        self.drop_op(op, true);
        self.fail_at("COMMITTED")?;
        Ok(Step::Done(Published::default()))
    }

    // ---- Move ---------------------------------------------------------------------

    async fn drive_move(self: &Arc<Self>, op: &mut Op) -> Result<Option<Step>, Crash> {
        let uncertain = op.state == OpState::Uploading;
        let (Some(pid), Some(src)) = (op.target_pid.clone(), op.src.clone()) else {
            let e = io::Error::other("a move without its source");
            return Ok(Some(self.give_up(op, e)));
        };
        let dest = op.dest.clone();
        let name = last_name(&dest).to_string();
        let Some(parent) = self.parent_pid_of(&dest) else {
            return Ok(self
                .on_conflict(op, "the destination folder is gone".into(), None)
                .await);
        };
        if uncertain && let Ok(Some(n)) = self.backend.stat(&pid).await {
            if n.parent.as_deref() == Some(parent.as_str()) && nfc(&n.name_raw) == name {
                return self.commit_move(op, &src, &pid, n).map(Some);
            }
            if op.reconcile_only {
                self.finish(op, OpState::Discarded);
                return Ok(Some(Step::Done(Published::default())));
            }
        }
        let node = self.index.lock().node(&pid);
        let Some(node) = node else {
            return Ok(self
                .on_conflict(op, "the source is gone".into(), None)
                .await);
        };
        // Asked again, as for a delete.
        if self.caps().path_ids {
            match self.backend.stat(&pid).await {
                Ok(Some(n)) if n.is_dir != op.folder || !answers_for(&n.pid, &pid) => {
                    return Ok(Some(self.leave_other(op, &src, n.is_dir)));
                }
                Ok(_) | Err(BErr::NotFound) => {}
                Err(e) => return Ok(self.on_error(op, e, None).await),
            }
        }
        op.state = OpState::Uploading;
        op.parent_pid = Some(parent.clone());
        let _ = self.save_op(op);
        self.fail_at("UPLOADING")?;
        let new_parent =
            (node.parent.as_deref() != Some(parent.as_str())).then_some(parent.as_str());
        let new_name = (nfc(&node.name_raw) != name).then_some(name.as_str());
        let window = self.commit_window().await;
        // The feed can have had the gate until now.
        let now = self.index.lock().node(&pid);
        if self.caps().path_ids && now.is_some_and(|n| n.is_dir != op.folder) {
            drop(window);
            return Ok(Some(self.leave_other(op, &src, !op.folder)));
        }
        let moved = match op.folder {
            true => self.backend.update_folder(&pid, new_parent, new_name).await,
            false => self.backend.update(&pid, new_parent, new_name, None).await,
        };
        match moved {
            Ok(n) => {
                self.fail_at("uploaded")?;
                let step = self.commit_move(op, &src, &pid, n).map(Some);
                drop(window);
                step
            }
            Err(e) => {
                drop(window);
                if matches!(e, BErr::PreconditionFailed | BErr::NameConflict) {
                    self.feed.poll_now(); // something else is there than the index shows
                }
                Ok(self.on_error(op, e, None).await)
            }
        }
    }

    /// COMMITTED for a move: the ledger row follows the node (or an `echo_only` row
    /// is written), the index relocates it (path-id subtrees are rebased first), and
    /// pending ops under the moved path follow.
    pub(crate) fn commit_move(
        &self,
        op: &mut Op,
        src: &RelPath,
        old_pid: &str,
        node: RNode,
    ) -> Result<Step, Crash> {
        self.feed.own_write(old_pid, node.is_dir);
        if node.pid != old_pid {
            self.feed.own_write(&node.pid, node.is_dir);
        }
        let name = nfc(&node.name_raw);
        let rebased = self.caps().path_ids && node.pid != old_pid;
        if rebased {
            let _ = self.state.ledger_rebase(old_pid, &node.pid);
            self.backend.removed(old_pid);
        }
        if self.state.ledger_rows(old_pid).is_empty() {
            let _ = self.state.ledger_put(&LedgerRow {
                pid: node.pid.clone(),
                cver: node.cver.clone(),
                parent_pid: node.parent.clone(),
                name,
                sha256: None,
                op_id: Some(op.op_id()),
                trashed: false,
                echo_only: true,
            });
        } else {
            let cver = (!node.is_dir).then_some(node.cver.as_str());
            let _ = self
                .state
                .ledger_move(old_pid, &node.pid, cver, node.parent.as_deref(), &name);
        }
        let changes = {
            let idx = self.index.lock();
            let r = idx.begin().and_then(|tx| {
                if rebased {
                    idx.rebase_pids(&tx, old_pid, &node.pid)?;
                }
                let ch = idx.upsert(
                    &tx,
                    &node,
                    idx.generation(),
                    self.caps().mtime_granularity_ns,
                )?;
                tx.commit()?;
                Ok(ch)
            });
            r.unwrap_or_else(|e| {
                tracing::warn!("outbox move commit: index: {e}");
                Vec::new()
            })
        };
        // Pending ops follow the moved path (and, on path-id providers, the pids).
        let dest = op.dest.clone();
        let follow: Vec<Op> = self
            .ops
            .lock()
            .values()
            .filter(|o| o.id != op.id && o.state.live())
            .cloned()
            .collect();
        for mut o in follow {
            let mut changed = false;
            if let Some(d) = rebase_rel(&o.dest, src, &dest) {
                o.dest = d;
                changed = true;
            }
            if rebased {
                for p in [&mut o.target_pid, &mut o.parent_pid].into_iter().flatten() {
                    if let Some(np) = rebase_pid(p, old_pid, &node.pid) {
                        *p = np;
                        changed = true;
                    }
                }
            }
            if changed {
                let _ = self.save_op(&o);
            }
        }
        if *src == dest {
            // Between members of one merged folder (a duplicate merge): the path stays,
            // so announce only what its readers now see (usually nothing).
            self.emit_changes(&changes);
        } else {
            (self.emit)(WatchEvent::Removed {
                path: self.abs(src),
                is_dir: node.is_dir,
            });
            (self.emit)(WatchEvent::Added {
                path: self.abs(&dest),
                is_dir: node.is_dir,
            });
        }
        op.state = OpState::Committed;
        self.drop_op(op, true);
        self.fail_at("COMMITTED")?;
        Ok(Step::Done(Published::default()))
    }

    // ---- Trash / Delete -------------------------------------------------------------

    async fn drive_trash(self: &Arc<Self>, op: &mut Op) -> Result<Option<Step>, Crash> {
        let Some(pid) = op.target_pid.clone() else {
            let e = io::Error::other("a delete without its node");
            return Ok(Some(self.give_up(op, e)));
        };
        let node = self.index.lock().node(&pid);
        if op.state == OpState::Uploading {
            // After a stop nobody waits any more who would forget what Bunko knows of it.
            // Where a file has an id of its own, the feed finds it gone, and does that.
            let by_feed = op.reconcile_only && !self.caps().path_ids && op.group.is_none();
            match self.backend.stat(&pid).await {
                Ok(n) if !by_feed && n.as_ref().is_none_or(|n| n.trashed) => {
                    return match self.nothing_was_there(op).await {
                        Ok(()) => self.trashed(op, &pid, node, None).await.map(Some),
                        Err(e) => Ok(Some(self.not_deleted(op, e))),
                    };
                }
                _ if op.reconcile_only => {
                    self.finish(op, OpState::Discarded);
                    self.feed.poll_now();
                    return Ok(Some(Step::Done(Published::default())));
                }
                _ => {}
            }
        }
        // Asked again: the op may have waited since its caller asked. What it was made for can
        // be gone by now, and another one have its path, also one of the other kind, which
        // the feed can have brought into the index by then.
        let kind = match &node {
            Some(n) if !self.caps().path_ids || n.is_dir && self.caps().trash_is_final => {
                Some(n.is_dir)
            }
            _ => match self.backend.stat(&pid).await {
                Ok(Some(n)) if self.caps().path_ids && !answers_for(&n.pid, &pid) => {
                    return Ok(Some(self.leave_other(op, &op.dest.clone(), n.is_dir)));
                }
                Ok(n) => n.filter(|n| !n.trashed).map(|n| n.is_dir),
                Err(BErr::NotFound) => None,
                Err(e) => return Ok(self.on_error(op, e, None).await),
            },
        };
        if kind.is_none()
            && let Err(e) = self.nothing_was_there(op).await
        {
            return Ok(Some(self.not_deleted(op, e)));
        }
        if self.caps().path_ids && kind.is_some_and(|folder| folder != op.folder) {
            return Ok(Some(self.leave_other(op, &op.dest.clone(), !op.folder)));
        }
        let folder = kind == Some(true);
        if folder {
            // The index last: it can have got a file while the storage was asked.
            let unseen = self.holds_unseen(&pid).await;
            let brought = || op.shown.as_ref().is_some_and(|s| self.brought(&pid, s));
            match unseen.map(|unseen| unseen || brought()) {
                Ok(false) => {}
                Ok(true) => {
                    self.finish(op, OpState::Discarded);
                    self.feed.poll_now();
                    return Ok(Some(Step::Gave(unseen_in(&op.dest))));
                }
                Err(e) => return Ok(self.on_error(op, e, None).await),
            }
        }
        op.state = OpState::Uploading;
        let _ = self.save_op(op);
        self.fail_at("UPLOADING")?;
        let if_cver = node
            .as_ref()
            .filter(|n| self.caps().cas_overwrite && !n.is_dir)
            .map(|n| n.cver.clone());
        let window = self.commit_window().await;
        // The feed can have had the gate until now.
        let now = self.index.lock().node(&pid);
        if self.caps().path_ids && now.is_some_and(|n| n.is_dir != op.folder) {
            drop(window);
            return Ok(Some(self.leave_other(op, &op.dest.clone(), !op.folder)));
        }
        // Last of all: nothing else stands between this look and the removal.
        let mut archives = Vec::new();
        if folder && self.caps().path_ids && op.group.is_none() {
            match self.archives_below(&pid).await {
                Ok(Some(listed)) if op.archives.iter().all(|a| listed.contains(a)) => {
                    archives = listed;
                }
                Ok(_) => {
                    let e = self.not_shown(&op.dest);
                    return Ok(Some(self.not_deleted(op, e)));
                }
                Err(e) => {
                    drop(window);
                    return Ok(self.on_error(op, e, None).await);
                }
            }
        }
        self.fail_at("TRASHING")?;
        let permanent = op.kind == OpKind::Delete;
        let r = self
            .discard_node(
                &pid,
                folder.then_some(&*archives),
                permanent,
                if_cver.as_deref(),
            )
            .await;
        if matches!(r, Ok(false) | Err(BErr::NotFound))
            && let Err(e) = self.nothing_was_there(op).await
        {
            return Ok(Some(self.not_deleted(op, e)));
        }
        match r {
            Ok(_) | Err(BErr::NotFound) => {
                self.fail_at("uploaded")?;
                self.trashed(op, &pid, node, Some(window)).await.map(Some)
            }
            Err(e) => {
                drop(window);
                if matches!(e, BErr::PreconditionFailed) {
                    self.feed.poll_now(); // something else is there than the index shows
                }
                Ok(self.on_error(op, e, None).await)
            }
        }
    }

    /// Nothing was at `op`'s place to remove, or it is in the bin already. That is what Bunko
    /// wants of its own clean-up, and no yes to a person: an empty folder where a disk was
    /// shows nothing either. Where a file has an id of its own, the storage can say that it is
    /// gone, as long as the library folder is there and not in the bin itself.
    async fn nothing_was_there(&self, op: &Op) -> io::Result<()> {
        if op.group.is_some()
            || op.origin == Origin::Status
            || op.reconcile_only
            || op.durability != Durability::Sync
        {
            return Ok(());
        }
        let roots = match self.caps().path_ids {
            true => Vec::new(),
            false => self.index.lock().roots(),
        };
        let mut there = !roots.is_empty();
        for root in &roots {
            there &= match self.backend.stat(root).await {
                Ok(n) => n.is_some_and(|n| !n.trashed),
                Err(BErr::NotFound) => false,
                Err(e @ BErr::Transient(_)) => return Err(unavailable(e.to_string())),
                Err(e) => return Err(berr_to_io(e)),
            };
        }
        match there {
            true => Ok(()),
            false => Err(self.not_shown(&op.dest)),
        }
    }

    /// The archives that the index shows in the folder `pid` or below it.
    pub(crate) fn archives_in(&self, pid: &str) -> Vec<Pid> {
        let idx = self.index.lock();
        let (mut dirs, mut all) = (vec![pid.to_string()], Vec::new());
        while let Some(dir) = dirs.pop() {
            for n in idx.nodes_under(&dir) {
                if n.is_dir {
                    dirs.push(n.pid);
                } else if cbz_stem(&nfc(&n.name_raw)).is_some() {
                    all.push(n.pid);
                }
            }
        }
        all
    }

    /// Ids that are paths: the archives that the index shows in the folder `pid` or below
    /// it. `None`: the storage does not list one of them, so it can be another folder.
    async fn archives_below(&self, pid: &str) -> Result<Option<Vec<Pid>>, BErr> {
        let mut dirs = vec![pid.to_string()];
        let mut all = Vec::new();
        while let Some(dir) = dirs.pop() {
            let mut archives = HashSet::new();
            for n in self.index.lock().nodes_under(&dir) {
                if n.is_dir {
                    dirs.push(n.pid);
                } else if cbz_stem(&nfc(&n.name_raw)).is_some() {
                    archives.insert(nfc(n.pid.as_bytes()));
                    all.push(n.pid);
                }
            }
            if archives.is_empty() {
                continue;
            }
            let mut listed = |n: RNode| {
                if !n.is_dir {
                    archives.remove(&nfc(n.pid.as_bytes()));
                }
            };
            match self.backend.contents(&dir, &mut listed).await {
                Ok(_) if archives.is_empty() => {}
                Ok(_) | Err(BErr::NotFound) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(Some(all))
    }

    /// Why `rel` was not deleted; the feed looks again soon.
    pub(crate) fn not_shown(&self, rel: &RelPath) -> io::Error {
        self.feed.look_again();
        unavailable(format!("{rel}: the storage does not show it now"))
    }

    fn not_deleted(&self, op: &mut Op, e: io::Error) -> Step {
        self.finish(op, OpState::Discarded);
        Step::Gave(e)
    }

    /// The delete or move `op` found something else (`folder`: a folder) at `rel` than it
    /// was asked for: nothing happens to it.
    fn leave_other(&self, op: &mut Op, rel: &RelPath, folder: bool) -> Step {
        self.finish(op, OpState::Discarded);
        self.feed.poll_now();
        Step::Gave(other_there(rel, op.folder, folder))
    }

    /// The delete `op` is done. The feed can have listed a file while a write of it still
    /// waited: that one goes with it.
    async fn trashed(
        &self,
        op: &mut Op,
        pid: &str,
        node: Option<RNode>,
        window: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    ) -> Result<Step, Crash> {
        let step = self.commit_trash(op, pid, node)?;
        drop(window);
        if !op.folder && op.group.is_none() {
            self.end_unlanded(&op.dest, op.id).await;
        }
        Ok(step)
    }

    pub(crate) fn commit_trash(
        &self,
        op: &mut Op,
        pid: &str,
        node: Option<RNode>,
    ) -> Result<Step, Crash> {
        let is_dir = node.as_ref().is_some_and(|n| n.is_dir);
        self.feed.own_write(pid, is_dir);
        if self.state.ledger_rows(pid).is_empty() {
            if let Some(n) = &node {
                let _ = self.state.ledger_put(&LedgerRow {
                    pid: pid.to_string(),
                    cver: n.cver.clone(),
                    parent_pid: n.parent.clone(),
                    name: nfc(&n.name_raw),
                    sha256: None,
                    op_id: Some(op.op_id()),
                    trashed: true,
                    echo_only: true,
                });
            }
        } else {
            let _ = self.state.ledger_trash(pid);
        }
        if self.caps().path_ids {
            let _ = self.state.ledger_forget_below(pid);
            self.backend.removed(pid);
        }
        let (changes, standing) = {
            let idx = self.index.lock();
            let r = idx.begin().and_then(|tx| {
                let ch = idx.remove(&tx, pid)?;
                tx.commit()?;
                Ok(ch)
            });
            let changes = r.unwrap_or_else(|e| {
                tracing::warn!("outbox trash commit: index: {e}");
                Vec::new()
            });
            (changes, idx.lookup(&op.dest).is_some())
        };
        if standing {
            // A duplicate (§5.9): the path stays. Announce only what its readers now
            // see: another copy's bytes, a merged folder's lost children, or (a
            // shadowed copy, or the feed got there first) nothing.
            self.emit_changes(&changes);
        } else {
            if is_dir {
                self.feed.folder_removed(&op.dest);
            }
            (self.emit)(WatchEvent::Removed {
                path: self.abs(&op.dest),
                is_dir,
            });
            if self.caps().path_ids && op.group.is_none() && (is_dir || op.folder) {
                self.end_writes_under(&op.dest);
            }
        }
        op.state = OpState::Committed;
        self.drop_op(op, true);
        self.fail_at("COMMITTED")?;
        Ok(Step::Done(Published::default()))
    }

    /// The folder `dir` is gone, and the next one made at its path has its id: a Deferred
    /// write that still waits below it (its last try may have sent something) is over, so
    /// that it never lands in that one. Under the op lock (`exec`): none of them runs.
    fn end_writes_under(&self, dir: &RelPath) {
        let ended: Vec<Op> = {
            let mut ops = self.ops.lock();
            let ids: Vec<u64> = ops
                .values()
                .filter(|o| deferred_under(o, dir) && o.state.live())
                .map(|o| o.id)
                .collect();
            ids.iter().filter_map(|id| ops.remove(id)).collect()
        };
        for o in ended {
            self.deleted_unsent(o, dir);
        }
    }

    /// The file `rel` was deleted while Deferred writes of it (older than the op `before`)
    /// wait for another try, the last one's outcome in doubt. With nothing at `rel` in the
    /// storage they are over, so that none lands there afterwards. One that landed, or that
    /// nobody can ask about now, is settled at its next run. Under the op lock (`exec`):
    /// none of them runs.
    pub(crate) async fn end_unlanded(&self, rel: &RelPath, before: u64) {
        let mut over: Vec<Op> = {
            let ops = self.ops.lock();
            let sent = |o: &&Op| {
                o.id < before
                    && o.durability == Durability::Deferred
                    && o.group.is_none()
                    && o.state == OpState::Uploading
            };
            ops.values().filter(sent).cloned().collect()
        };
        over.retain(|o| self.current_dest(o) == *rel);
        if over.is_empty() {
            return;
        }
        let Some(parent) = self.parent_pid_of(rel) else {
            return;
        };
        // Without its folder nobody can say: the storage can be away.
        let found = self.backend.find_named(&parent, last_name(rel)).await;
        if !found.is_ok_and(|(found, _)| found.is_empty()) {
            return;
        }
        for o in over {
            let op = self.ops.lock().remove(&o.id);
            if let Some(op) = op {
                self.deleted_unsent(op, rel);
            }
        }
    }

    /// End the Deferred write `op` (out of the op map already): its destination went with
    /// a delete of `rel`. Deleting the pending file itself is intended; anything under a
    /// deleted folder is a lost write.
    pub(crate) fn deleted_unsent(&self, mut op: Op, rel: &RelPath) {
        if op.dest != *rel {
            self.state.conflict_add(
                ConflictRow::LostWrite,
                &op.dest.to_string(),
                None,
                "its destination was deleted before it was uploaded",
            );
        }
        self.finish(&mut op, OpState::Superseded);
    }

    // ---- the worker -----------------------------------------------------------------

    /// COMMITTED ops whose echo the feed delivered: CONFIRMED, bytes deleted.
    ///
    /// Under the op lock (`exec`), which every run of an op holds: an op can be
    /// COMMITTED in the middle of its run (a MEGA-style replace commits, then removes
    /// the version it replaced at SUPERSEDE_OLD). Confirmed then, its row went while
    /// that step still had to run, or right after the step had written it: a stop at
    /// SUPERSEDE_OLD then left the replaced node for good, and a run that went on
    /// wrote the op back as COMMITTED with its echo used up.
    async fn confirm_echoes(&self) {
        if !self
            .ops
            .lock()
            .values()
            .any(|o| o.state == OpState::Committed)
        {
            return;
        }
        let _g = self.exec.lock().await;
        if self.crashed.load(Ordering::Acquire) {
            return;
        }
        let committed: Vec<Op> = self
            .ops
            .lock()
            .values()
            .filter(|o| o.state == OpState::Committed)
            .cloned()
            .collect();
        let mut echoed = self.echoed.lock();
        for mut op in committed {
            if let (Some(p), Some(c)) = (&op.result_pid, &op.result_cver)
                && echoed.remove(&(p.clone(), c.clone()))
            {
                op.state = OpState::Confirmed;
                self.drop_op(&op, false);
            }
        }
    }

    /// The next op the worker may run, by `seq`; live Deferred ops that must wait
    /// are marked HELD on the way.
    ///
    /// While the storage is full a write is taken only as its next probe, so that the
    /// waiting ones ask nothing between two probes. The one tried longest ago goes first: a
    /// file too large for what is left does not keep back the others.
    fn next_ready(&self) -> Result<Option<u64>, Crash> {
        let now = now_ms();
        let gate = self.gate_open();
        let full = self.gov.storage_probe_due();
        let mut probe: Option<(i64, u64)> = None;
        let mut hold = Vec::new();
        let mut ops = self.ops.lock();
        let pick = {
            let mut pick = None;
            let unshown = self.unshown.lock();
            for o in ops.values() {
                // Case-merge steps run in their journal group (merge.rs); a write its
                // writer is still staging waits for it.
                if o.group.is_some() || unshown.contains(&o.id) {
                    continue;
                }
                // An ended one keeps the mark: it must not come up again.
                if o.reconcile_only && o.state.live() {
                    pick = pick.or(Some(o.id));
                    continue;
                }
                // Finishing a replace removes the version it replaced: only while this
                // Bunko holds the library (a crash leftover waits in standby).
                if o.state == OpState::SupersedeOld {
                    if gate && o.next_at <= now {
                        pick = pick.or(Some(o.id));
                    }
                    continue;
                }
                if o.durability != Durability::Deferred || !o.state.live() {
                    continue;
                }
                if gate && self.deps_done(o, &ops) {
                    match full {
                        _ if o.next_at > now => {}
                        None => pick = pick.or(Some(o.id)),
                        Some(true) if probe.is_none_or(|p| (o.next_at, o.id) < p) => {
                            probe = Some((o.next_at, o.id));
                        }
                        Some(_) => {}
                    }
                } else if o.state == OpState::Staged {
                    hold.push(o.id);
                }
            }
            pick.or(probe.map(|(_, id)| id))
        };
        // Under the lock: a newer write may supersede (and drop) these ops the
        // moment it is released, and a HELD row written after that would bring a
        // dropped op back without its bytes.
        let held = hold.len();
        for id in hold {
            if let Some(o) = ops.get_mut(&id) {
                o.state = OpState::Held;
                let _ = self.persist_op(o);
            }
        }
        drop(ops);
        for _ in 0..held {
            self.fail_at("HELD")?;
        }
        Ok(pick)
    }

    /// Drain Deferred ops (and reconcile interrupted Sync ones) until the store stops.
    pub(crate) async fn worker(self: Arc<Self>) {
        loop {
            if self.crashed.load(Ordering::Acquire) {
                return;
            }
            self.confirm_echoes().await;
            let Ok(next) = self.next_ready() else {
                return;
            };
            let Some(id) = next else {
                let notified = self.wake.notified();
                let _ = tokio::time::timeout(Duration::from_millis(200), notified).await;
                continue;
            };
            // Wait out a pause or an empty budget before taking the op lock, so a
            // Sync write (a bridge PUT) is never queued behind a governed wait.
            let Some(class) = self.ops.lock().get(&id).map(class_of) else {
                continue;
            };
            self.gov.ready(class, self.gov.limits().costs.upload).await;
            let _g = self.exec.lock().await;
            // Taken under the lock a newer write supersedes under (stage_deferred).
            let claimed = {
                let ops = self.ops.lock();
                let unshown = self.unshown.lock().contains(&id);
                let op = ops.get(&id).filter(|_| !unshown).cloned();
                if op.is_some() {
                    self.running.store(id, Ordering::Release);
                }
                op
            };
            let Some(mut op) = claimed else {
                continue;
            };
            let running = Running(&self.running);
            if op.state == OpState::SupersedeOld {
                // The fence may have shut while this waited for the governor and the
                // op lock (a release, a lost lease): the old node stays for now.
                if !self.gate_open() {
                    continue;
                }
                // Interrupted at SUPERSEDE_OLD: finish it.
                if let (Some(old), Some(cver)) = (op.superseded_pid.clone(), op.result_cver.clone())
                {
                    let n = RNode {
                        pid: old,
                        parent: None,
                        name_raw: Vec::new(),
                        is_dir: false,
                        size: 0,
                        base_mtime_ms: 0,
                        created_ms: 0,
                        version: String::new(),
                        cver,
                        pin: None,
                        hash: None,
                        trashed: false,
                    };
                    governor::scoped(class, self.supersede(&mut op, &n)).await;
                } else {
                    op.state = OpState::Committed;
                    let _ = self.save_op(&op);
                }
                continue;
            }
            match governor::scoped(class, self.drive(&mut op)).await {
                Err(Crash) => return,
                Ok(Step::Blocked) => {
                    drop(running);
                    drop(_g);
                    let notified = self.wake.notified();
                    let _ = tokio::time::timeout(Duration::from_millis(100), notified).await;
                }
                Ok(_) => {}
            }
        }
    }

    // ---- startup (§5.10) ----------------------------------------------------------

    /// Apply the startup table to the persisted ops and load the survivors.
    pub(crate) fn replay(&self) {
        let (ops, all) = self.load_ops();
        let mut keep = std::collections::HashSet::new();
        let root_queue = ops.iter().filter(|o| is_root_queue_put(o)).count();
        if root_queue > 0 {
            // What the pre-release's writes left for the admin: FAILED ops' `failed-op`
            // rows, an op that gave up on a foreign version's `lost-write` row. Resolved
            // before the ops go, so a start cut short in between finds an op still
            // there next time and resolves them then (the other way round, the rows
            // would stand for good with no op left to say why).
            let resolved = self.state.conflicts_resolve_at(
                &[ConflictRow::FailedOp, ConflictRow::LostWrite],
                crate::names::ROOT_QUEUE_FILE,
            );
            tracing::info!(
                ops = root_queue,
                conflicts = resolved,
                "outbox: the root queue file's writes are dropped (queue file v2 writes none)"
            );
        }
        for mut op in ops {
            if op.state == OpState::Conflict && op.series_compile() && op.target_pid.is_none() {
                self.state.resolve_series_create_races(&op.dest.to_string());
            }
            if is_root_queue_put(&op) {
                // A pre-release's root queue file (queue file v2 §3): never sent. A
                // live one's marker goes too, so the sink's leftover rule, which waits
                // for a pending write of the file, deletes it.
                let _ = self.index.lock().clear_pending(&op.op_id());
                op.state = OpState::Superseded;
                self.drop_op(&op, false);
                continue;
            }
            if (op.origin == Origin::Status
                && matches!(op.state, OpState::Failed | OpState::Conflict))
                || (op.series_compile() && op.state == OpState::Failed)
            {
                // Bunko makes these files again by itself: an old write that ended badly
                // tells nobody anything, and nobody could clear it. (What became of a
                // `series.json` in CONFLICT is still asked, so its entry stays.)
                let kinds: &[ConflictRow] = match op.origin {
                    Origin::Status => &[ConflictRow::FailedOp, ConflictRow::LostWrite],
                    _ => &[ConflictRow::FailedOp],
                };
                self.state.conflicts_resolve_at(kinds, &op.dest.to_string());
                self.drop_op(&op, false);
                continue;
            }
            let sync = op.durability == Durability::Sync;
            match op.state {
                OpState::Prepared => self.drop_op(&op, false),
                OpState::Staged | OpState::Held | OpState::Preflight if sync => {
                    self.drop_op(&op, false)
                }
                OpState::Uploading if sync => {
                    op.reconcile_only = true;
                    keep.extend(op.staged.clone());
                    self.ops.lock().insert(op.id, op);
                }
                OpState::Staged | OpState::Held | OpState::Preflight | OpState::Uploading => {
                    keep.extend(op.staged.clone());
                    // A restart retries at once.
                    op.next_at = 0;
                    // A case-merge step shows nothing early: it applies at COMMITTED.
                    if op.group.is_none() {
                        let _ = self.index.lock().set_pending(&op.dest, &op.op_id());
                    }
                    self.ops.lock().insert(op.id, op);
                }
                // The node and its ledger row are durable; the echo is not needed.
                OpState::Committed
                | OpState::Confirmed
                | OpState::Discarded
                | OpState::Superseded => self.drop_op(&op, false),
                OpState::SupersedeOld | OpState::Conflict | OpState::Failed => {
                    keep.extend(op.staged.clone());
                    if op.state == OpState::SupersedeOld {
                        // A restart tries a failed removal again at once.
                        op.next_at = 0;
                    }
                    self.ops.lock().insert(op.id, op);
                }
            }
        }
        // Unreferenced outbox files. With a row unread nobody knows which those are.
        if !all {
            tracing::warn!(
                "outbox: its rows could not all be read; this start skips the sweep of files no row names"
            );
            return;
        }
        // A pending marker stands only for a write still to be sent: one whose op is gone
        // or has ended would keep its file listed after a removal.
        let idx = self.index.lock();
        for id in idx.pending_ops() {
            let live = |id| self.ops.lock().get(&id).is_some_and(|o| o.state.live());
            if !id.parse().is_ok_and(live) {
                let _ = idx.clear_pending(&id);
            }
        }
        drop(idx);
        if let Ok(rd) = std::fs::read_dir(self.outbox_dir()) {
            for f in rd.flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                if !keep.contains(&name) {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
    }

    // ---- staging bytes ------------------------------------------------------------

    /// Take `src` into `outbox/<id>` (a rename where possible), fsync it, and return
    /// its name, size and sha256.
    pub(crate) fn take_bytes(&self, src: &Path, id: u64) -> io::Result<(String, u64, [u8; 32])> {
        let dir = self.outbox_dir();
        std::fs::create_dir_all(&dir)?;
        let name = id.to_string();
        let dst = dir.join(&name);
        if std::fs::rename(src, &dst).is_err() {
            // A copy (another filesystem) takes its whole length again: room for it
            // above the floor first.
            let len = std::fs::metadata(src)?.len();
            if !self.room.make(len, None) {
                return Err(bunko_store::local_disk_full(format!(
                    "not enough free disk space on the server to copy {len} bytes: it keeps {} bytes free",
                    self.room.floor
                )));
            }
            if let Err(e) = std::fs::copy(src, &dst) {
                let _ = std::fs::remove_file(&dst);
                return Err(e);
            }
            std::fs::remove_file(src)?;
        }
        let mut f = std::fs::File::open(&dst)?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 256 << 10];
        let mut size = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            h.update(&buf[..n]);
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dst)?
            .sync_all()?;
        Ok((name, size, h.finalize().into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tries made while the feed failed make the pause grow to a minute, and never cut
    /// short the one the counted tries give.
    #[test]
    fn the_pause_grows_with_counted_and_with_offline_tries() {
        let secs = |attempts, offline| pause(Duration::from_secs(1), attempts, offline).as_secs();
        assert_eq!(
            [1, 2, 5, 8, 9, 40].map(|n| secs(n, 0)),
            [2, 4, 32, 256, 300, 300]
        );
        assert_eq!([1, 2, 5, 6, 40].map(|n| secs(0, n)), [2, 4, 32, 60, 60]);
        assert_eq!(secs(2, 2), 16);
        assert_eq!(secs(8, 3), 256);
        assert_eq!(secs(u32::MAX, u32::MAX), 300);
    }

    /// Only a Status write of the root queue file is a pre-release's (dropped at
    /// startup): not a deletion of it (the series-file sink's leftover rule), not
    /// another origin's op, not the name in a series folder.
    #[test]
    fn a_root_queue_write_is_a_status_put_at_the_root() {
        let op = |kind, dest: &str, origin| {
            Op::new(
                1,
                kind,
                RelPath::parse(dest).unwrap(),
                origin,
                Durability::Deferred,
            )
        };
        assert!(is_root_queue_put(&op(
            OpKind::Put,
            ".mokuro-queue.json",
            Origin::Status
        )));
        assert!(is_root_queue_put(&op(
            OpKind::Put,
            ".MOKURO-Queue.json",
            Origin::Status
        )));
        assert!(!is_root_queue_put(&op(
            OpKind::Delete,
            ".mokuro-queue.json",
            Origin::Status
        )));
        assert!(!is_root_queue_put(&op(
            OpKind::Put,
            ".mokuro-queue.json",
            Origin::Admin
        )));
        assert!(!is_root_queue_put(&op(
            OpKind::Put,
            "S/.mokuro-queue.json",
            Origin::Status
        )));
        assert!(!is_root_queue_put(&op(
            OpKind::Put,
            ".mokuro-series-queue.json",
            Origin::Status
        )));
    }
}
