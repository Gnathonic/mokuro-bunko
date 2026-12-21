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
//! sha256 or md5 equal to the staged bytes', or a pinned re-download of a small
//! file); a larger file without a usable hash is never adopted, so it is never
//! deleted permanently or replaced as own.
//!
//! **Integrity.** The staged bytes are re-hashed before every upload (a change
//! since STAGED fails the op); a write response whose size or hash differs from
//! the staged bytes is not own (`corrupt` conflict, retried); a queued write whose
//! destination folder was replaced by another folder of the same name (an opaque
//! id changed) is a conflict, never an upload into the stranger's folder.
//! Permanent deletes go through one helper, `discard_node`, which re-stats the
//! node and trashes anything that is not a proven own version (D16).
//!
//! Retries back off exponentially with jitter (`Retry-After` honoured); attempts
//! count only while the feed is steady. FAILED is for permanent errors only
//! (invalid name, too large, unsupported, fatal): the op keeps its bytes and records
//! a `failed-op` conflict. An op whose staged bytes are gone can never be sent: a
//! Status file's is dropped (its writer writes it again), any other is a `lost-write`
//! conflict.
//!
//! **Receipts.** A COMMITTED put keeps its row and its bytes until the feed brings its echo
//! (CONFIRMED), or the next start, which drops every COMMITTED row. No echo ever names a
//! version Bunko itself wrote over before the feed got to it, so one more thing settles it
//! (`Core::settle`): this Bunko's own later put of the same file, at the same destination,
//! that wrote its bytes there and is on record. A move, a trash, a delete or anything done
//! to a folder settles nothing: those wait for the echo or the start, as before. Whose an
//! echo is, the ledger says, with or without a receipt.
//!
//! **Refused writes.** An OCR result the provider refused for good stands for its file
//! until a later operation of Bunko commits there or the admin retries that volume
//! (`Op::refused`). While it stands, the OCR is not run again
//! ([`bunko_store::LibraryStore::refused`]). A cover or a compiled file is sent again on
//! each pass as before, but a refusal of the very bytes a kept refusal holds is not kept a
//! second time (`Core::refused_like`).
//!
//! **Startup** (§5.10) applies the state table to the persisted ops. Writes of the
//! root `.mokuro-queue.json` (a 0.8 pre-release's status writer; queue file v2 writes
//! none) are dropped whatever their state, with the conflicts they left: none is ever
//! sent, and the lease holder's series-file sink deletes the file itself. Files no row
//! names go, unless a row could not be read.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bunko_store::{
    Durability, Mode, Origin, Published, Version, WatchEvent, conflict, unavailable,
    unavailable_for,
};
use rusqlite::params;
use sha2::{Digest, Sha256};

use crate::backend::{BErr, Backend, HashKind, OpCtx, Pid, RNode, UploadSource, UploadTarget};
use crate::cache::{SMALL_MAX, now_ms};
use crate::feed::EngineState;
use crate::governor::{self, ApiClass};
use crate::index::{IndexChange, ROOT_EID, RelPath};
use crate::names::nfc;
use crate::state::{ConflictRow, LedgerRow};
use crate::store::{Core, Ver};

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

/// `Op::extra` of a write whose bytes an OCR job made (an OCR result, an upgrade's). A row
/// without it (from before this mark) is never taken for a refusal that stands.
pub(crate) const OCR_RESULT: &str = "ocr";
/// `Op::extra` of a refused OCR result that no longer stands for its file: a later
/// operation of this Bunko there committed, or the admin asked for another try. The row
/// and its bytes stay as they are.
const RELEASED: &str = "released";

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
    /// Not persisted: saved, and not marked in the index yet ([`Core::stage_deferred`]).
    /// The worker leaves it: a marker set after the op was sent would never be cleared.
    pub staging: bool,
    /// Not persisted: overwrites of foreign versions so far.
    pub overwrites: u32,
    /// A case-merge journal group (§5.9, `merge.rs`) this op is a step of: the merge
    /// runs it, never the outbox worker.
    pub group: Option<String>,
    /// The merge step's own fields (JSON, `merge.rs`). On a write outside a merge:
    /// [`OCR_RESULT`] or [`RELEASED`].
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
            staging: false,
            overwrites: 0,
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

    /// An OCR result (marked so when it was staged, [`OCR_RESULT`]) the provider refused
    /// for good; nothing has overtaken it or released it since ([`RELEASED`]).
    fn refused(&self) -> bool {
        self.group.is_none()
            && self.kind == OpKind::Put
            && self.state == OpState::Failed
            && self.extra.as_deref() == Some(OCR_RESULT)
    }

    /// Its upload made this version.
    pub(crate) fn wrote(&self, pid: &str, cver: &str) -> bool {
        self.result_pid.as_deref() == Some(pid) && self.result_cver.as_deref() == Some(cver)
    }

    /// It made this version and waits for its echo: sent and not settled (UPLOADING with a
    /// result whose COMMITTED row could not be saved yet, COMMITTED, SUPERSEDE_OLD).
    pub(crate) fn awaits(&self, pid: &str, cver: &str) -> bool {
        self.wrote(pid, cver)
            && matches!(
                self.state,
                OpState::Uploading | OpState::Committed | OpState::SupersedeOld
            )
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

/// Uploaded writes that wait for their echo (COMMITTED), found just before a put of the same
/// file: `(op, destination, pid, version)`. When that put is through, they are settled
/// ([`Core::settle`]).
#[derive(Default)]
pub(crate) struct Receipts(Vec<(u64, RelPath, Pid, String)>);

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
    /// Waiting for the gate or a dependency.
    Blocked,
    /// A transient failure; try again (after the provider's delay, if it gave one).
    Retry(String, Option<Duration>),
    /// Given up: the error a Sync caller sees.
    Gave(io::Error),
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

/// The worker may take `o` now, as far as `o` itself says: an interrupted Sync op to look
/// up, a replace that still has the old version to remove, or a Deferred op that is live
/// and staged in full (not [`Op::staging`]). Never a merge's step.
fn takeable(o: &Op) -> bool {
    o.group.is_none()
        && (o.reconcile_only
            || o.state == OpState::SupersedeOld
            || (o.durability == Durability::Deferred && o.state.live() && !o.staging))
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

// ---- persistence ------------------------------------------------------------------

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
        self.mirror(&mut self.ops.lock(), op.clone());
        Ok(())
    }

    /// `op` as the op map holds it now, under `ops`. The echo of a version it no longer
    /// waits for, and no other op does, is forgotten (ops → echoed).
    pub(crate) fn mirror(&self, ops: &mut BTreeMap<u64, Op>, op: Op) {
        let old = ops.insert(op.id, op);
        if let Some(old) = old {
            self.retire_echo(ops, &old);
        }
    }

    /// `gone` no longer waits for its version: forget that echo unless another op does.
    fn retire_echo(&self, ops: &BTreeMap<u64, Op>, gone: &Op) {
        if let (Some(pid), Some(cver)) = (&gone.result_pid, &gone.result_cver)
            && !ops.values().any(|o| o.awaits(pid, cver))
        {
            self.echoed.lock().remove(&(pid.clone(), cver.clone()));
        }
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
        let mut ops = self.ops.lock();
        if let Some(old) = ops.remove(&op.id) {
            self.retire_echo(&ops, &old);
        }
        self.retire_echo(&ops, op);
    }

    /// Forget the receipt `o` (COMMITTED, waiting for its echo) by everything that names
    /// it: its number, destination, state and version, in one statement. Its bytes go only
    /// when exactly that row did: a row that is another write's by now (another process on
    /// the same folder took the number) keeps its file. `false`: nothing was removed.
    fn drop_receipt(&self, o: &Op) -> bool {
        let removed = self.state.with("drop_receipt", |c| {
            c.execute(
                "DELETE FROM outbox WHERE op_id = ?1 AND dest = ?2 AND state = ?3 \
                 AND result_pid IS ?4 AND result_cver IS ?5",
                params![
                    o.op_id(),
                    o.dest.to_string(),
                    OpState::Committed.as_str(),
                    o.result_pid,
                    o.result_cver,
                ],
            )
        });
        if removed.ok() != Some(1) {
            return false;
        }
        {
            let mut ops = self.ops.lock();
            let same = ops.get(&o.id).is_some_and(|m| {
                m.state == OpState::Committed
                    && m.result_pid == o.result_pid
                    && m.result_cver == o.result_cver
            });
            if same && let Some(old) = ops.remove(&o.id) {
                self.retire_echo(&ops, &old);
            }
        }
        if let Some(p) = self.staged_path(o) {
            let _ = std::fs::remove_file(p);
        }
        true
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
                        staging: false,
                        overwrites: 0,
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

    /// A point a test may pause at (its failpoint is asked and answers `false`). Never a
    /// crash: the store goes on as if nothing was asked.
    pub(crate) fn pause_at(&self, point: &str) {
        let fp = self.failpoint.lock().clone();
        if let Some(f) = fp {
            f(point);
        }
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

    /// The feed is steady (retries count only then, §5.7 Retries).
    fn online(&self) -> bool {
        self.feed.state() == EngineState::Steady && self.gov.health().is_none()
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
    fn deps_done(&self, op: &Op, ops: &BTreeMap<u64, Op>) -> bool {
        let others = || {
            ops.values().filter(move |o| {
                o.id != op.id && o.durability == Durability::Deferred && o.state.live()
            })
        };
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
                    })
            }
            (Origin::Compiler, "catalog.json") if op.dest.segments().len() == 1 => {
                !others().any(|o| crate::submissions::is_series_json(&o.dest))
            }
            (Origin::Status, _) if is_series_queue_op(op) => {
                let series = parent_of(&op.dest);
                !others().any(|o| {
                    o.id < op.id
                        && matches!(o.origin, Origin::Ocr { .. } | Origin::Compiler)
                        && under(&o.dest, &series)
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
    pub(crate) fn stage_deferred(&self, op: Op) -> io::Result<Op> {
        let id = op.id;
        let staged = self.mark_staged(op);
        // After an error too: the op is in the outbox, and is sent.
        if let Some(o) = self.ops.lock().get_mut(&id) {
            o.staging = false;
        }
        self.wake.notify_one();
        staged
    }

    fn mark_staged(&self, mut op: Op) -> io::Result<Op> {
        if op.coalesces() {
            // Taken out of the map under the lock the worker takes an op under: an
            // op is either superseded here or sent, never both (its bytes go with
            // it).
            let (older, saved) = {
                let mut ops = self.ops.lock();
                if !ops.contains_key(&op.id) {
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
            saved?;
        }
        let change = self
            .index
            .lock()
            .set_pending(&op.dest, &op.op_id())
            .map_err(crate::disk::sql_io)?;
        if let Some(c) = change {
            self.emit_changes(&[c]);
        }
        Ok(op)
    }

    // ---- receipts: uploaded writes that wait for their echo --------------------------------

    /// The receipts a put of `op` would write over when it replaces the file `pid`: the
    /// uploads of that very file at the same destination that wait for their echo. Taken
    /// before the provider is asked, under `exec`, so in the order the operations run.
    ///
    /// The same file is the same id. Where the id is the path (WebDAV, a folder library),
    /// that is the path Bunko put twice: whatever happened there in between, by any hand,
    /// what the path holds after the second put are its bytes, and the first put is over.
    fn receipts_of(&self, op: &Op, pid: &str) -> Receipts {
        if op.group.is_some() || op.kind != OpKind::Put {
            // A merge settles its own steps.
            return Receipts::default();
        }
        let ops = self.ops.lock();
        Receipts(
            ops.values()
                .filter(|o| {
                    o.id != op.id
                        && o.group.is_none()
                        && o.kind == OpKind::Put
                        && o.state == OpState::Committed
                        && o.dest == op.dest
                        && o.result_pid.as_deref() == Some(pid)
                })
                .filter_map(|o| {
                    Some((
                        o.id,
                        o.dest.clone(),
                        o.result_pid.clone()?,
                        o.result_cver.clone()?,
                    ))
                })
                .collect(),
        )
    }

    /// `by`, a put of the file `node` is, went through: its upload wrote the bytes there
    /// (`wrote`, the driver's word: not a node that was there already, an earlier attempt
    /// found landed, or a write the server only accepted), and its row, ledger and index say
    /// so (`recorded`). The uploads `receipts` found before it of that same file are over,
    /// and nothing will ask for their bytes. Each goes only if it is still as it was found,
    /// and not when it made the very version `by` did. Under `exec`, as every run is.
    ///
    /// A late echo of the old version is known by its ledger row, which does not depend on
    /// the receipt ([`crate::state::StateDb::is_echo`]).
    fn settle(&self, by: &Op, node: &RNode, wrote: bool, recorded: bool, receipts: Receipts) {
        if receipts.0.is_empty() || !wrote || !recorded || by.state != OpState::Committed {
            return;
        }
        for (id, dest, pid, cver) in receipts.0 {
            if pid != node.pid || cver == node.cver || dest != by.dest {
                continue;
            }
            let same = self
                .ops
                .lock()
                .get(&id)
                .filter(|o| o.state == OpState::Committed && o.wrote(&pid, &cver))
                .cloned();
            if let Some(o) = same
                && self.drop_receipt(&o)
            {
                tracing::debug!(op = o.id, by = by.id, dest = %o.dest, "outbox: written over");
            }
        }
    }

    // ---- refused writes --------------------------------------------------------------------

    /// The refused OCR result that stands for `dest`, if one does. The newest write the
    /// outbox has there decides; a failed write that is no OCR result of Bunko's (a reader's
    /// upload the provider refused) changed nothing there and is passed over. A released
    /// refusal, a write that landed or one on its way end it.
    fn standing_refusal(&self, dest: &RelPath) -> Option<Op> {
        let ops = self.ops.lock();
        let newest = ops
            .values()
            .rev()
            .filter(|o| o.group.is_none() && (o.dest == *dest || o.src.as_ref() == Some(dest)))
            .find(|o| !(o.state == OpState::Failed && o.extra.is_none()))?;
        newest.refused().then(|| newest.clone())
    }

    /// The provider's answer to the OCR result for `dest` it refused for good, while that
    /// refusal stands.
    pub(crate) fn refused_ocr(&self, dest: &RelPath) -> Option<String> {
        self.standing_refusal(dest)
            .map(|o| o.last_error.unwrap_or_default())
    }

    /// The refused OCR results `which` picks no longer stand for their files. Rows and bytes
    /// stay. Each row is changed only if it still is what was read (number, destination,
    /// state and mark), so nothing another writer put there since is written back. How
    /// many were released; an error leaves the rest as they are.
    pub(crate) fn release_refused(&self, which: impl Fn(&Op) -> bool) -> io::Result<usize> {
        let found: Vec<Op> = {
            let ops = self.ops.lock();
            ops.values().filter(|o| o.refused()).cloned().collect()
        };
        // Asked with the ops free: the answer may need the index, which is locked first.
        let mut n = 0;
        for op in found.into_iter().filter(which) {
            let changed = self.state.with("release_refused", |c| {
                c.execute(
                    "UPDATE outbox SET resume = ?1 WHERE op_id = ?2 AND dest = ?3 \
                     AND state = ?4 AND resume = ?5",
                    params![
                        RELEASED,
                        op.op_id(),
                        op.dest.to_string(),
                        OpState::Failed.as_str(),
                        OCR_RESULT,
                    ],
                )
            })?;
            self.released_in_memory(&op);
            n += changed;
        }
        Ok(n)
    }

    /// The op map's copy of the refusal `op` no longer stands (if it still is that one).
    fn released_in_memory(&self, op: &Op) {
        if let Some(o) = self.ops.lock().get_mut(&op.id)
            && o.refused()
            && o.dest == op.dest
        {
            o.extra = Some(RELEASED.into());
        }
    }

    /// An operation of this Bunko commits at the paths `there`: what was refused there
    /// before is history. On record before the operation is, whose own row may be gone soon.
    /// Not on record (a full disk): released for this run all the same, and a refusal that
    /// comes back at the next start blocks only an OCR whose file is missing again.
    fn outdate_refusals(&self, there: impl Fn(&RelPath) -> bool) {
        let which = |o: &Op| there(&o.dest);
        if let Err(e) = self.release_refused(which) {
            tracing::warn!("outbox: an older refusal is released for this run only: {e}");
            let found: Vec<Op> = {
                let ops = self.ops.lock();
                ops.values()
                    .filter(|o| o.refused() && which(o))
                    .cloned()
                    .collect()
            };
            for op in &found {
                self.released_in_memory(op);
            }
        }
    }

    /// `op`, a cover or a compiled file the provider has just refused for good, has the very
    /// bytes of a refusal the outbox keeps already: same destination, same maker, same
    /// size and hash, and those kept bytes are intact. Kept a second time, they would only
    /// be one more copy.
    fn refused_like(&self, op: &Op) -> Option<u64> {
        if op.group.is_some()
            || op.kind != OpKind::Put
            || !matches!(op.origin, Origin::Compiler | Origin::Thumbs)
            || op.sha256.is_none()
        {
            return None;
        }
        let kept: Vec<Op> = {
            let ops = self.ops.lock();
            ops.values()
                .filter(|o| {
                    o.id != op.id
                        && o.group.is_none()
                        && o.kind == OpKind::Put
                        && o.state == OpState::Failed
                        && o.dest == op.dest
                        && o.origin == op.origin
                        && o.size == op.size
                        && o.sha256 == op.sha256
                })
                .cloned()
                .collect()
        };
        kept.into_iter()
            .find(|o| {
                self.staged_path(o).is_some_and(|p| {
                    digest_file(&p).is_ok_and(|d| d.size == o.size && Some(d.sha256) == o.sha256)
                })
            })
            .map(|o| o.id)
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
        let mut last = String::new();
        for attempt in 0..SYNC_ATTEMPTS {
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
        let kept = matches!(state, OpState::Failed | OpState::Conflict);
        if kept && self.save_op(op).is_err() {
            // Not on record (a full disk): this run knows of it all the same, so a refused
            // OCR result is not taken for one that never ran.
            self.mirror(&mut self.ops.lock(), op.clone());
        }
        if kept {
            self.pause_at("KEPT");
        }
        // After the op's end is known: a look in between finds the file neither marked nor
        // refused.
        if op.durability == Durability::Deferred
            && let Ok(ch) = self.index.lock().clear_pending(&op.op_id())
        {
            self.emit_changes(&ch);
        }
        match state {
            // The bytes of a conflicting op are of no use any more.
            OpState::Conflict => {
                if let Some(p) = self.staged_path(op) {
                    let _ = std::fs::remove_file(p);
                }
            }
            OpState::Failed => {}
            _ => self.drop_op(op, false),
        }
    }

    fn retry(&self, op: &mut Op, msg: String, after: Option<Duration>) -> Step {
        if self.online() {
            op.attempts += 1;
        }
        let exp = self
            .retry_base
            .saturating_mul(2u32.saturating_pow(op.attempts.min(10)))
            .min(Duration::from_secs(300));
        let jitter = Duration::from_millis(
            crate::names::version_salt(&op.op_id(), &op.attempts.to_string()) % 250,
        );
        let d = after.unwrap_or(exp) + jitter;
        op.next_at = now_ms() + d.as_millis() as i64;
        op.last_error = Some(msg.clone());
        if self.save_op(op).is_err() {
            // Not saved (a full disk): the delay holds in memory all the same, so the
            // worker does not send it again at once.
            self.mirror(&mut self.ops.lock(), op.clone());
        }
        Step::Retry(msg, after)
    }

    /// The provider refused `op` for good. Kept with its bytes as FAILED, unless the outbox
    /// keeps a refusal of these very bytes already ([`Self::refused_like`]): then this one
    /// goes, and that one stands for both.
    fn refused_for_good(&self, op: &mut Op, msg: String) -> Step {
        let Some(kept) = self.refused_like(op) else {
            return self.give_up(op, msg);
        };
        tracing::info!(
            op = op.id,
            kept,
            dest = %op.dest,
            "outbox: refused again with the bytes it keeps already: {msg}"
        );
        op.last_error = Some(msg.clone());
        self.finish(op, OpState::Discarded);
        Step::Gave(io::Error::other(msg))
    }

    fn give_up(&self, op: &mut Op, msg: String) -> Step {
        tracing::warn!(op = op.id, dest = %op.dest, "outbox op failed: {msg}");
        op.last_error = Some(msg.clone());
        self.state.conflict_add(
            ConflictRow::FailedOp,
            &op.dest.to_string(),
            op.target_pid.as_deref(),
            &msg,
        );
        self.finish(op, OpState::Failed);
        Step::Gave(io::Error::other(msg))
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
                Some(self.retry(op, e.to_string(), after))
            }
            Class::Permanent => Some(self.refused_for_good(op, e.to_string())),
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
                if op.durability == Durability::Deferred {
                    self.state.conflict_add(
                        ConflictRow::LostWrite,
                        &dest,
                        current.as_ref().map(|n| n.pid.as_str()),
                        &why,
                    );
                }
                self.finish(op, OpState::Conflict);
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
    /// [`SMALL_MAX`] whose sha256 matches. A larger file without a usable hash is
    /// never adopted: matching sizes prove nothing, and adopting a foreign file as
    /// own would let a later permanent delete or replace destroy it.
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

    /// D16, structurally: the one place an op removes a provider node. `pid` is
    /// deleted permanently only when `permanent` is asked for **and** the
    /// provider's current version of it is a ledger version Bunko wrote with a
    /// content proof ([`StateDb::is_own_proven`](crate::state::StateDb::is_own_proven));
    /// anything else (a foreign file, a folder, a version a reader replaced since
    /// it was judged) goes to the provider trash, guarded by `if_cver` where the
    /// provider has CAS. `Ok(true)`: deleted permanently.
    pub(crate) async fn discard_node(
        &self,
        pid: &str,
        permanent: bool,
        if_cver: Option<&str>,
    ) -> Result<bool, BErr> {
        if permanent {
            match self.backend.stat(pid).await? {
                None => return Err(BErr::NotFound),
                Some(n) if n.trashed => return Ok(false),
                Some(n) if !n.is_dir && self.state.is_own_proven(pid, &n.cver) => {
                    self.backend.delete_permanent(pid).await?;
                    return Ok(true);
                }
                Some(n) => {
                    tracing::info!(pid, "not Bunko's proven version: trashed, not deleted");
                    let cas = (self.caps.cas_overwrite && !n.is_dir).then_some(n.cver);
                    return self
                        .backend
                        .trash(pid, cas.as_deref().or(if_cver))
                        .await
                        .map(|_| false);
                }
            }
        }
        self.backend.trash(pid, if_cver).await.map(|_| false)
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
        if !self.caps.path_ids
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
                    return self.commit_put(op, n, &parent).map(Some);
                }
            }
        }
        if op.reconcile_only {
            self.finish(op, OpState::Discarded);
            return Ok(Some(Step::Gave(io::Error::other(
                "the interrupted write did not land",
            ))));
        }
        let target = match (&current, &op.mode) {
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
            .filter(|_| self.caps.cas_overwrite)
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
            wrote: false,
        };
        let overtaken = target
            .as_ref()
            .map(|n| self.receipts_of(op, &n.pid))
            .unwrap_or_default();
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
                let (step, recorded) = self.commit_put_recorded(op, node.clone(), &parent)?;
                match &target {
                    Some(old) if old.pid == node.pid => {
                        self.settle(op, &node, ctx.wrote, recorded, overtaken);
                    }
                    Some(old) if !self.caps.atomic_replace => self.supersede(op, old).await,
                    _ => {}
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
                // still hold the bytes, and is kept with them.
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
    /// read, FAILED with a `failed-op` conflict, keeping it for the Disconnect export.
    fn bytes_lost(&self, op: &mut Op, why: String, gone: bool) -> Step {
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
            // Not the provider's word on the file: the next write of it is sent.
            op.extra = Some(RELEASED.into());
            return self.give_up(op, why);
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
        let if_cver = self.caps.cas_overwrite.then(|| known.cver.clone());
        let mut ctx = OpCtx {
            op_id: op.op_id(),
            resume: None,
            wrote: false,
        };
        let overtaken = self.receipts_of(op, &known.pid);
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
                let (step, recorded) = self.commit_put_recorded(op, node.clone(), parent)?;
                if node.pid == known.pid {
                    self.settle(op, &node, ctx.wrote, recorded, overtaken);
                } else if !self.caps.atomic_replace {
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
            return self.give_up(op, "the provider keeps storing other bytes".into());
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
        self.commit_put_recorded(op, node, parent)
            .map(|(step, _)| step)
    }

    /// [`Self::commit_put`], and whether all of it is on record: the COMMITTED row, the
    /// ledger row and the index.
    fn commit_put_recorded(
        &self,
        op: &mut Op,
        node: RNode,
        parent: &str,
    ) -> Result<(Step, bool), Crash> {
        self.feed.own_write(&node.pid, false);
        op.result_pid = Some(node.pid.clone());
        op.result_cver = Some(node.cver.clone());
        {
            // From here on the feed may bring the echo (its ledger row is next): the version
            // this op waits for, none heard of before. A version it made at an earlier try
            // is no longer waited for.
            let mut ops = self.ops.lock();
            if let Some(o) = ops.get(&op.id) {
                let mut o = o.clone();
                o.result_pid.clone_from(&op.result_pid);
                o.result_cver.clone_from(&op.result_cver);
                self.mirror(&mut ops, o);
            }
            self.echoed
                .lock()
                .remove(&(node.pid.clone(), node.cver.clone()));
        }
        let name = nfc(&node.name_raw);
        let sha = op.sha256.map(hex::encode);
        let ledger = self.state.ledger_put(&LedgerRow {
            pid: node.pid.clone(),
            cver: node.cver.clone(),
            parent_pid: node.parent.clone().or_else(|| Some(parent.to_string())),
            name,
            sha256: sha,
            op_id: Some(op.op_id()),
            trashed: false,
            echo_only: false,
        });
        let (rel, indexed) = {
            let idx = self.index.lock();
            let r = idx.begin().and_then(|tx| {
                let ch =
                    idx.upsert(&tx, &node, idx.generation(), self.caps.mtime_granularity_ns)?;
                tx.commit()?;
                Ok(ch)
            });
            if let Err(e) = &r {
                tracing::warn!("outbox commit: index: {e}");
            }
            let cleared = idx.clear_pending(&op.op_id());
            let rel = idx
                .entry_by_pid(&node.pid)
                .and_then(|e| idx.path_of(e.eid))
                .unwrap_or_else(|| op.dest.clone());
            (rel, r.is_ok() && cleared.is_ok())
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
        self.outdate_refusals(|d| *d == op.dest || *d == rel);
        // Last: whoever waits for the op to stop being live sees all of the above.
        op.state = OpState::Committed;
        let saved = self.save_op(op);
        self.fail_at("COMMITTED")?;
        let recorded = ledger.is_ok() && indexed && saved.is_ok();
        Ok((
            Step::Done(Published {
                version: Some(Version::new(node.cver)),
                sha256: op.sha256,
                op: (op.durability == Durability::Deferred).then_some(bunko_store::OpId(op.id)),
            }),
            recorded,
        ))
    }

    /// SUPERSEDE_OLD (MEGA-style replaces): the previous node goes away — trashed
    /// for an upgrade swap or a version Bunko did not write, else deleted. A failure
    /// that may pass (a dropped connection, a throttle) keeps the op at SUPERSEDE_OLD:
    /// the worker tries again after a back-off, while the fence is open. A node that
    /// is gone already, or a removal the provider refuses for good, ends the op (the
    /// node then stays, a duplicate the index hides).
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
            .discard_node(&old.pid, op.origin != Origin::Upgrade, None)
            .await
        {
            Ok(_) => {
                let _ = self.state.ledger_trash(&old.pid);
            }
            Err(e) => match classify(&e) {
                Class::Gone => {}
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
            wrote: false,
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
                    let ch =
                        idx.upsert(&tx, &node, idx.generation(), self.caps.mtime_granularity_ns)?;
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
            return Ok(Some(self.give_up(op, "a move without its source".into())));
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
        op.state = OpState::Uploading;
        op.parent_pid = Some(parent.clone());
        let _ = self.save_op(op);
        self.fail_at("UPLOADING")?;
        let new_parent =
            (node.parent.as_deref() != Some(parent.as_str())).then_some(parent.as_str());
        let new_name = (nfc(&node.name_raw) != name).then_some(name.as_str());
        let window = self.commit_window().await;
        match self.backend.update(&pid, new_parent, new_name, None).await {
            Ok(n) => {
                self.fail_at("uploaded")?;
                let step = self.commit_move(op, &src, &pid, n).map(Some);
                drop(window);
                step
            }
            Err(e) => {
                drop(window);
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
        let rebased = self.caps.path_ids && node.pid != old_pid;
        if rebased {
            let _ = self.state.ledger_rebase(old_pid, &node.pid);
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
                let ch =
                    idx.upsert(&tx, &node, idx.generation(), self.caps.mtime_granularity_ns)?;
                tx.commit()?;
                Ok(ch)
            });
            r.unwrap_or_else(|e| {
                tracing::warn!("outbox move commit: index: {e}");
                Vec::new()
            })
        };
        // Pending ops follow the moved path (and, on path-id providers, the pids). Changed
        // where they are, under `ops`: a copy saved back later would undo what happened to
        // the op meanwhile (its staging finished, say).
        let dest = op.dest.clone();
        {
            let mut ops = self.ops.lock();
            for o in ops.values_mut().filter(|o| o.id != op.id && o.state.live()) {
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
                    let _ = self.persist_op(o);
                }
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
        self.outdate_refusals(|d| under(d, src) || under(d, &dest));
        op.state = OpState::Committed;
        self.drop_op(op, true);
        self.fail_at("COMMITTED")?;
        Ok(Step::Done(Published::default()))
    }

    // ---- Trash / Delete -------------------------------------------------------------

    async fn drive_trash(self: &Arc<Self>, op: &mut Op) -> Result<Option<Step>, Crash> {
        let Some(pid) = op.target_pid.clone() else {
            return Ok(Some(self.give_up(op, "a delete without its node".into())));
        };
        let node = self.index.lock().node(&pid);
        if op.state == OpState::Uploading {
            match self.backend.stat(&pid).await {
                Ok(None) => return self.commit_trash(op, &pid, node).map(Some),
                Ok(Some(n)) if n.trashed => return self.commit_trash(op, &pid, node).map(Some),
                _ if op.reconcile_only => {
                    self.finish(op, OpState::Discarded);
                    return Ok(Some(Step::Done(Published::default())));
                }
                _ => {}
            }
        }
        op.state = OpState::Uploading;
        let _ = self.save_op(op);
        self.fail_at("UPLOADING")?;
        let if_cver = node
            .as_ref()
            .filter(|n| self.caps.cas_overwrite && !n.is_dir)
            .map(|n| n.cver.clone());
        let window = self.commit_window().await;
        let r = self
            .discard_node(&pid, op.kind == OpKind::Delete, if_cver.as_deref())
            .await;
        match r {
            Ok(_) | Err(BErr::NotFound) => {
                self.fail_at("uploaded")?;
                let step = self.commit_trash(op, &pid, node).map(Some);
                drop(window);
                step
            }
            Err(e) => {
                drop(window);
                Ok(self.on_error(op, e, None).await)
            }
        }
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
            (self.emit)(WatchEvent::Removed {
                path: self.abs(&op.dest),
                is_dir,
            });
        }
        self.outdate_refusals(|d| under(d, &op.dest));
        op.state = OpState::Committed;
        self.drop_op(op, true);
        self.fail_at("COMMITTED")?;
        Ok(Step::Done(Published::default()))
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
        for mut op in committed {
            let (Some(p), Some(c)) = (&op.result_pid, &op.result_cver) else {
                continue;
            };
            let echoed = self.echoed.lock().remove(&(p.clone(), c.clone()));
            if echoed {
                op.state = OpState::Confirmed;
                self.drop_op(&op, false);
            }
        }
    }

    /// The next op the worker may run, by `seq`; live Deferred ops that must wait
    /// are marked HELD on the way.
    fn next_ready(&self) -> Result<Option<u64>, Crash> {
        let now = now_ms();
        let gate = self.gate_open();
        let mut hold = Vec::new();
        let mut ops = self.ops.lock();
        let pick = {
            let mut pick = None;
            for o in ops.values() {
                // Case-merge steps run in their journal group (merge.rs).
                if o.group.is_some() {
                    continue;
                }
                if o.reconcile_only {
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
                if !takeable(o) {
                    continue;
                }
                if gate && self.deps_done(o, &ops) {
                    if o.next_at <= now {
                        pick = pick.or(Some(o.id));
                    }
                } else if o.state == OpState::Staged {
                    hold.push(o.id);
                }
            }
            pick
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
            #[cfg(feature = "testing")]
            self.rounds.fetch_add(1, Ordering::AcqRel);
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
            // Taken under the lock a newer write supersedes under (stage_deferred), and
            // only if it may still be taken: while this waited, a rename may have put it
            // back half staged, or something else ended it.
            let claimed = {
                let ops = self.ops.lock();
                let op = ops.get(&id).filter(|o| takeable(o)).cloned();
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
