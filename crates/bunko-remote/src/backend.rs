//! The provider seam (spec §6): one trait every cloud backend implements, and the
//! values it trades in.
//!
//! The trait uses `impl Future + Send` returns (RPITIT) rather than `async fn` so that a
//! `RemoteStore<B>` can `tokio::spawn` the futures; it is generic, never `dyn`.

use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};

/// A provider id. WebDAV: the path relative to the mount URL (a move changes it), its
/// names as Bunko shows them.
pub type Pid = String;

/// One provider object (file or folder) as the provider lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RNode {
    pub pid: Pid,
    /// `None` only when a root candidate's own parent is unknown.
    pub parent: Option<Pid>,
    /// The provider's name bytes (may be NFD); the index stores the NFC form. The store
    /// gets them as [`crate::names::mark`] shows them: from a driver with
    /// [`BackendCaps::path_ids`] at once, from any other by way of
    /// [`crate::governor::Governed`].
    pub name_raw: Vec<u8>,
    pub is_dir: bool,
    pub size: u64,
    /// The timestamp the reader lists (spec §5.2 table), unix ms.
    pub base_mtime_ms: i64,
    /// Server-assigned creation time, unix ms; 0 when unknown.
    pub created_ms: i64,
    /// Changes on any metadata or content change.
    pub version: String,
    /// Changes on content change only.
    pub cver: String,
    /// A token that pins a read to this version (Drive `headRevisionId`, a strong ETag).
    pub pin: Option<String>,
    pub hash: Option<(HashKind, String)>,
    pub trashed: bool,
}

/// The content hash a provider reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HashKind {
    Sha256,
    Md5,
    QuickXor,
    Sha1,
    NextcloudSha1,
}

impl HashKind {
    /// The stable name stored in the index (`node.hash_kind`).
    pub fn as_str(self) -> &'static str {
        match self {
            HashKind::Sha256 => "sha256",
            HashKind::Md5 => "md5",
            HashKind::QuickXor => "quickxor",
            HashKind::Sha1 => "sha1",
            HashKind::NextcloudSha1 => "nextcloud-sha1",
        }
    }

    /// The inverse of [`HashKind::as_str`].
    pub fn parse(s: &str) -> Option<HashKind> {
        Some(match s {
            "sha256" => HashKind::Sha256,
            "md5" => HashKind::Md5,
            "quickxor" => HashKind::QuickXor,
            "sha1" => HashKind::Sha1,
            "nextcloud-sha1" => HashKind::NextcloudSha1,
            _ => return None,
        })
    }
}

/// A change-feed position, opaque to everything but the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor(pub String);

/// One change-feed item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeItem {
    /// A node was created or changed (a trash is an upsert with `trashed` on providers
    /// that report it that way).
    Upsert(RNode),
    /// A node is gone.
    Removed { pid: Pid },
}

/// One page of the change feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangePage {
    /// `next` is where the following call starts; `more` asks for it now.
    Page {
        items: Vec<ChangeItem>,
        next: Cursor,
        more: bool,
    },
    /// The provider no longer knows the cursor: a full resync is due.
    CursorLost,
}

/// The provider's clock (unix ms from the `Date` header). Lease freshness compares
/// only these (spec §9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ServerTime(pub i64);

/// The signed-in account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    pub id: String,
    pub label: String,
}

/// What a provider can do (spec §6 table, filled by the driver or its probe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendCaps {
    /// Creating a new name fails when it exists (`If-None-Match: *`, conflictBehavior=fail).
    pub cas_create: bool,
    /// A replace honours `if_cver`.
    pub cas_overwrite: bool,
    /// A replace is seen whole or not at all.
    pub atomic_replace: bool,
    pub server_copy: bool,
    pub range: bool,
    /// Reads can be pinned to a version (`RNode::pin`).
    pub pinned_read: bool,
    /// `wait_change` long-polls; otherwise the feed polls.
    pub push: bool,
    pub hash_kind: Option<HashKind>,
    /// G of the effective mtime (D3).
    pub mtime_granularity_ns: i64,
    pub simple_upload_max: u64,
    pub chunk_multiple: u64,
    /// WebDAV: pid == path, so a move changes the pid. Its segments are names as Bunko
    /// shows them ([`crate::names::mark`]); every other driver deals in the provider's
    /// own names.
    pub path_ids: bool,
    /// One folder can hold two items of one name (Drive, MEGA): duplicate folders
    /// and files exist, and the reader's dedup merges them.
    pub duplicate_names: bool,
    /// A file's `cver` names its bytes wherever the file is: two files listed at one
    /// `cver` hold the same bytes, every new content gets a new one, and a rename or a
    /// move keeps it (Drive's `md5Checksum`, OneDrive's `cTag`, MEGA's node handle).
    /// Not a `cver` made of a file's mtime and size (a connected local folder, WebDAV
    /// without an ETag), nor a WebDAV ETag (many hosts make theirs of the same): two
    /// files can share one, and a rewrite at the same size within one tick of the
    /// clock keeps it.
    pub content_versions: bool,
    /// [`Backend::trash`] removes for good, with everything in the folder: a WebDAV
    /// `DELETE`. The other drivers have a bin.
    pub trash_is_final: bool,
}

/// What a folder holds that Bunko does not list ([`Backend::contents`]). A leftover that
/// is certainly nobody's any more ([`crate::names::junk_after`]) is not counted at all:
/// it may go with the folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unlisted {
    /// Such a leftover that is not old enough yet, or a file still being written: a look
    /// at a later time tells more.
    pub young: bool,
    /// Anything else: a name no path can hold, an entry the storage reports an error for
    /// or gives no address, a link, a file that does not decrypt.
    pub other: bool,
}

#[cfg(any(feature = "folder", feature = "webdav", feature = "testing"))]
impl Unlisted {
    /// Count the plain file `name`, last written at `mtime_ms`, as of `now_ms` on the
    /// same clock. One without a usable time is no leftover: nothing says how old it is.
    pub(crate) fn file(&mut self, name: &str, mtime_ms: Option<i64>, now_ms: i64) {
        let left = |after: Duration| {
            let after = i64::try_from(after.as_millis()).ok()?;
            let age = now_ms - mtime_ms.filter(|t| *t > 0)?;
            (age >= -after).then_some(age < after)
        };
        match crate::names::junk_after(name).and_then(left) {
            Some(young) => self.young |= young,
            None => self.other = true,
        }
    }
}

/// Where an upload goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadTarget<'a> {
    New {
        parent: &'a str,
        name: &'a str,
    },
    /// A new content version of `pid`; with `if_cver`, only if it is still that version
    /// (where `cas_overwrite`).
    Replace {
        pid: &'a str,
        if_cver: Option<&'a str>,
    },
}

/// The bytes to upload: a local file whose size and sha256 are already known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadSource<'a> {
    File {
        path: &'a Path,
        size: u64,
        sha256: [u8; 32],
    },
}

/// Per-operation context. A resumable upload stores its session in `resume` so the
/// outbox can persist it and continue after a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpCtx {
    pub op_id: String,
    pub resume: Option<String>,
}

/// A read's body.
pub type RemoteBody = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

/// Collect a [`RemoteBody`] into memory.
pub async fn read_to_vec(mut body: RemoteBody) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

/// Collect a [`RemoteBody`] of at most `max` bytes: a longer body fails as soon as
/// it passes `max` (InvalidData), so a provider that streams more than it listed
/// cannot make Bunko buffer it.
pub async fn read_to_vec_max(mut body: RemoteBody, max: u64) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(max.min(1 << 20) as usize);
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if out.len() as u64 + chunk.len() as u64 > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("the body is longer than the expected {max} bytes"),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// A backend failure, classified for the governor and the outbox.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BErr {
    #[error("throttled (retry after {0:?})")]
    Throttled(Option<Duration>),
    #[error("transient error: {0}")]
    Transient(String),
    #[error("authorization expired")]
    AuthExpired,
    #[error("authorization revoked")]
    AuthRevoked,
    #[error("not found")]
    NotFound,
    #[error("precondition failed")]
    PreconditionFailed,
    #[error("name already exists")]
    NameConflict,
    #[error("storage full")]
    StorageFull,
    #[error("transfer quota exceeded (retry after {0:?})")]
    TransferQuota(Option<Duration>),
    /// The provider's daily request limit (Drive `dailyLimitExceeded`, project-wide):
    /// every call pauses (`Health::Blocked(DailyLimit)`).
    #[error("the provider's daily limit is reached (retry after {0:?})")]
    DailyLimit(Option<Duration>),
    #[error("change cursor lost")]
    CursorLost,
    #[error("too large")]
    TooLarge,
    #[error("invalid name")]
    InvalidName,
    #[error("unsupported by this provider")]
    Unsupported,
    #[error("{0}")]
    Fatal(String),
}

/// A node as the index holds it ([`Backend::held`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub pid: Pid,
    pub version: String,
    pub is_dir: bool,
}

impl BErr {
    /// It passes by itself: the provider is away, or wants a pause.
    pub fn passes(&self) -> bool {
        matches!(
            self,
            BErr::Transient(_) | BErr::Throttled(_) | BErr::TransferQuota(_) | BErr::DailyLimit(_)
        )
    }
}

/// A cloud provider. Ranges are HTTP-style: `(first, Some(last))` with `last`
/// inclusive, or `(first, None)` to the end.
pub trait Backend: Send + Sync + 'static {
    /// What the provider can do. A driver that has to ask (WebDAV) gives the least there
    /// is until the provider has answered; the CAS, pin and replace flags change then.
    fn caps(&self) -> BackendCaps;
    /// The governor's limits for this provider (§5.11 Defaults).
    fn limits(&self) -> crate::governor::Limits {
        crate::governor::Limits::unlimited()
    }
    fn account(&self) -> impl Future<Output = Result<AccountInfo, BErr>> + Send;
    /// Every folder named exactly `name` that the reader would use as its root,
    /// ordered canonical first: top-level, then oldest created, then smallest pid
    /// ([`crate::names::sort_roots_canonical`]). The first is the write root.
    fn locate_roots(&self, name: &str) -> impl Future<Output = Result<Vec<RNode>, BErr>> + Send;
    fn create_root(&self, name: &str) -> impl Future<Output = Result<RNode, BErr>> + Send;
    /// A cursor at the current head of the change feed.
    fn start_cursor(&self) -> impl Future<Output = Result<Cursor, BErr>> + Send;
    /// Every live descendant of `roots` (not the roots themselves), streamed to `sink`.
    fn list_all(
        &self,
        roots: &[Pid],
        sink: &mut (dyn FnMut(RNode) + Send),
    ) -> impl Future<Output = Result<(), BErr>> + Send;
    /// The live children of `dir`.
    fn list_dir(
        &self,
        dir: &str,
        sink: &mut (dyn FnMut(RNode) + Send),
    ) -> impl Future<Output = Result<(), BErr>> + Send;
    /// Everything that really is in the folder `dir`: `sink` gets what
    /// [`Backend::list_dir`] gives, the answer says what that leaves out. Asked before a
    /// folder is removed because it is empty. An answer that does not say what `dir`
    /// itself is counts as an error. By default a driver leaves nothing out.
    fn contents(
        &self,
        dir: &str,
        sink: &mut (dyn FnMut(RNode) + Send),
    ) -> impl Future<Output = Result<Unlisted, BErr>> + Send {
        async move {
            self.list_dir(dir, sink).await?;
            Ok(Unlisted::default())
        }
    }
    /// The live children of `parent` named exactly `name`, and the provider's clock.
    fn find_named(
        &self,
        parent: &str,
        name: &str,
    ) -> impl Future<Output = Result<(Vec<RNode>, ServerTime), BErr>> + Send;
    fn changes(&self, c: &Cursor) -> impl Future<Output = Result<ChangePage, BErr>> + Send;
    /// Nodes the index holds, told by the feed of a path-id provider before it asks for
    /// changes: all of them after a start or a full listing, then what Bunko wrote. A
    /// driver that compares listings reports the removal of these too, although no listing
    /// may have shown them. The same node may be told again. By default a driver has no use
    /// for it.
    fn held(&self, _nodes: Vec<Held>) {}
    /// Push backends: return when the feed has moved past `c`, or after `max`.
    fn wait_change(
        &self,
        c: &Cursor,
        max: Duration,
    ) -> impl Future<Output = Result<(), BErr>> + Send;
    /// Bunko removed `pid` or moved it away: its index knows nothing at or below it any
    /// more. The next change page names what is there by then, also what looks as it did
    /// before: needed from a driver that finds changes by comparing two listings. A
    /// provider's own feed names it as it is.
    fn removed(&self, _pid: &str) {}
    fn stat(&self, pid: &str) -> impl Future<Output = Result<Option<RNode>, BErr>> + Send;
    /// Where the ids are paths: is anything at `pid`, also what no listing gives (a link, a file
    /// that is still being written)? By default only what [`Backend::stat`] finds.
    fn occupied(&self, pid: &str) -> impl Future<Output = Result<bool, BErr>> + Send {
        async move {
            let there = self.stat(pid).await?;
            Ok(there.is_some_and(|n| crate::names::answers_for(&n.pid, pid)))
        }
    }
    fn read(
        &self,
        pid: &str,
        pin: Option<&str>,
        range: Option<(u64, Option<u64>)>,
    ) -> impl Future<Output = Result<RemoteBody, BErr>> + Send;
    fn upload(
        &self,
        to: UploadTarget<'_>,
        src: UploadSource<'_>,
        op: &mut OpCtx,
    ) -> impl Future<Output = Result<RNode, BErr>> + Send;
    /// The upload `op` to `to` was interrupted and is not taken up again: remove what is
    /// there of it under a temporary name. By default there is none that can be told.
    fn drop_upload(&self, _to: UploadTarget<'_>, _op: &OpCtx) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// New bytes for the file `pid` that the caller's index holds, in as few requests
    /// as the provider allows (the Status fast path, queue file v2 §6.6): no preflight
    /// read, no same-content check, and where the write's answer describes the new
    /// version, no stat after it. `if_cver` goes along only where `cas_overwrite`.
    ///
    /// `NotFound` (the file is gone) and `PreconditionFailed` (it changed) tell the
    /// caller to take the full path. A provider that lets a trashed file be written
    /// (Drive) answers with the node as it is, trashed or moved: the caller checks.
    /// By default this is a [`UploadTarget::Replace`].
    fn overwrite(
        &self,
        pid: &str,
        if_cver: Option<&str>,
        src: UploadSource<'_>,
        op: &mut OpCtx,
    ) -> impl Future<Output = Result<RNode, BErr>> + Send {
        async move {
            self.upload(UploadTarget::Replace { pid, if_cver }, src, op)
                .await
        }
    }
    /// May a new entry be called `name` (`at_root`: directly in the library folder)?
    /// [`BErr::InvalidName`] when the provider would refuse the name, or would not
    /// give it back as it was sent. The store asks this before it takes the bytes of a
    /// new file, and never about an entry that is listed: that one keeps its name.
    ///
    /// Answered without a request, except where only the server can tell (WebDAV, once
    /// per connection): then any other error means that it could not be asked now. By
    /// default every name is taken.
    fn accepts_name(
        &self,
        _name: &str,
        _at_root: bool,
    ) -> impl Future<Output = Result<(), BErr>> + Send {
        async { Ok(()) }
    }
    fn mkdir(
        &self,
        parent: &str,
        name: &str,
        op: &OpCtx,
    ) -> impl Future<Output = Result<RNode, BErr>> + Send;
    /// Move and/or rename. For a folder ask [`Backend::update_folder`], as with
    /// [`Backend::trash`].
    fn update(
        &self,
        pid: &str,
        parent: Option<&str>,
        name: Option<&str>,
        if_cver: Option<&str>,
    ) -> impl Future<Output = Result<RNode, BErr>> + Send;
    /// [`Backend::update`] for what the caller was asked to move as a folder.
    fn update_folder(
        &self,
        pid: &str,
        parent: Option<&str>,
        name: Option<&str>,
    ) -> impl Future<Output = Result<RNode, BErr>> + Send {
        async move { self.update(pid, parent, name, None).await }
    }
    /// Server-side copy; `Unsupported` where the provider has none.
    fn copy(
        &self,
        pid: &str,
        parent: &str,
        name: &str,
    ) -> impl Future<Output = Result<RNode, BErr>> + Send;
    /// Could the file `pid` be removed now? Asked before the first of several goes; it changes
    /// nothing, and costs no request. By default yes: only a folder on this computer can tell.
    fn removable(&self, _pid: &str) -> impl Future<Output = Result<(), BErr>> + Send {
        async { Ok(()) }
    }
    /// Move to the provider's trash (D16). For a folder ask [`Backend::trash_folder`]: where
    /// the id is the path, a folder can have taken the place of the file `pid` by now, and
    /// this never asks a server a second time for one it refused.
    fn trash(
        &self,
        pid: &str,
        if_cver: Option<&str>,
    ) -> impl Future<Output = Result<(), BErr>> + Send;
    /// [`Backend::trash`] for what the caller was asked to remove as a folder. `archives`:
    /// those Bunko shows in it, for a driver that can look for them right before it goes.
    fn trash_folder(
        &self,
        pid: &str,
        archives: &[Pid],
    ) -> impl Future<Output = Result<(), BErr>> + Send {
        let _ = archives;
        async move { self.trash(pid, None).await }
    }
    /// Permanent delete of a file: Bunko's own ledger versions only (D16).
    fn delete_permanent(&self, pid: &str) -> impl Future<Output = Result<(), BErr>> + Send;
    fn quota(&self) -> impl Future<Output = Result<Option<bunko_store::Capacity>, BErr>> + Send;
}
