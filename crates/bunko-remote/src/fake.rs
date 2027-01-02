//! An in-memory [`Backend`] for tests (feature `testing`).
//!
//! One tree behind a mutex, a change log whose cursor is the log index, and a server
//! clock on `tokio::time` (create the fake inside the runtime when the test pauses
//! time). A profile picks the provider behaviour that matters to the store: id scheme,
//! name uniqueness, CAS, pinned reads, how a replace and a trash look in the feed.
//!
//! Content hashes: every [`HashKind`] is stood in for by the sha256 hex of the bytes,
//! so equal bytes compare equal under any kind (only `Sha256` is the real function).
//! The `reader_*` helpers act as Mokuro Reader would on that provider; they bypass call
//! counting and fault injection.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::backend::{
    AccountInfo, BErr, Backend, BackendCaps, ChangeItem, ChangePage, Cursor, HashKind, Held, OpCtx,
    Pid, RNode, RemoteBody, ServerTime, Unlisted, UploadSource, UploadTarget,
};

/// The fake server clock's value at construction (unix ms).
pub const EPOCH_MS: i64 = 1_760_000_000_000;
const READ_CHUNK: usize = 64 * 1024;

/// Called by `list_all` after each node it hands to the sink, with the count so far.
pub type ListHook = std::sync::Arc<dyn Fn(usize) + Send + Sync>;
/// Called with every backend call as it starts (before latency and fault
/// injection), outside the fake's lock: a test can act as the reader at that moment.
pub type CallHook = std::sync::Arc<dyn Fn(FakeOp) + Send + Sync>;

/// A change page held between being cut and being answered
/// ([`FakeBackend::hold_page_with`]): a provider whose answer is slow, so the page
/// describes the tree as it was before whatever happens meanwhile. Dropping it
/// releases the page.
pub struct PageHold {
    inner: std::sync::Arc<HoldInner>,
}

struct HoldInner {
    pid: Pid,
    cut: Mutex<bool>,
    cut_cv: parking_lot::Condvar,
    released: std::sync::atomic::AtomicBool,
    release: Notify,
}

impl PageHold {
    /// Wait (blocking) until a page with the pid has been cut; false on timeout.
    pub fn wait_cut(&self, timeout: Duration) -> bool {
        let mut cut = self.inner.cut.lock();
        if !*cut {
            let _ = self.inner.cut_cv.wait_for(&mut cut, timeout);
        }
        *cut
    }

    /// Let the held page be answered.
    pub fn release(&self) {
        self.inner
            .released
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.release.notify_waiters();
    }
}

impl Drop for PageHold {
    fn drop(&mut self) {
        self.release();
    }
}

impl HoldInner {
    async fn wait_released(&self) {
        loop {
            let notified = self.release.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.released.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

/// Marker writes held until released ([`FakeBackend::hold_marker_writes`]): a
/// provider slow to take the lease marker, so a store stays "claiming" as long as a
/// test needs. Dropping it releases them.
pub struct MarkerHold {
    inner: std::sync::Arc<HoldInner>,
}

impl MarkerHold {
    /// Wait (blocking) until a marker write is being held; false on timeout. The
    /// claim has then recorded its epoch and sent its marker, which has not landed.
    pub fn wait_held(&self, timeout: Duration) -> bool {
        let mut held = self.inner.cut.lock();
        if !*held {
            let _ = self.inner.cut_cv.wait_for(&mut held, timeout);
        }
        *held
    }

    /// Let the held marker writes (and later ones) through.
    pub fn release(&self) {
        self.inner
            .released
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.release.notify_waiters();
    }
}

impl Drop for MarkerHold {
    fn drop(&mut self) {
        self.release();
    }
}

/// A backend call, for [`FakeBackend::fail_next`] and [`FakeBackend::calls`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FakeOp {
    Account,
    LocateRoots,
    CreateRoot,
    StartCursor,
    ListAll,
    ListDir,
    Contents,
    FindNamed,
    Changes,
    WaitChange,
    Stat,
    Read,
    Upload,
    AcceptsName,
    Removable,
    Mkdir,
    Update,
    Copy,
    Trash,
    DeletePermanent,
    Quota,
}

/// One [`Backend::read`] call, for [`FakeBackend::read_log`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeRead {
    pub pid: Pid,
    pub pin: Option<String>,
    pub range: Option<(u64, Option<u64>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ids {
    /// pid = path from the account root; a move changes it.
    Path,
    Opaque,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Names {
    Duplicates,
    Exact,
    CaseInsensitive,
}

#[derive(Debug, Clone)]
struct Profile {
    name: &'static str,
    caps: BackendCaps,
    ids: Ids,
    names: Names,
    /// A replace makes a new node and removes the old one (MEGA).
    replace_is_new_node: bool,
    /// An upload over a node makes a new node beside it and leaves the old one, as the
    /// MEGA driver's replace does (Bunko's SUPERSEDE_OLD removes it): see
    /// [`FakeBackend::replace_keeps_old`].
    replace_keeps_old: bool,
    /// Old content versions stay readable by their pin (Drive revisions).
    keeps_revisions: bool,
    /// `locate_roots` finds the name anywhere, not only at the top level.
    roots_anywhere: bool,
    /// A trash is an upsert with `trashed` (Drive), not a removal.
    trash_flags: bool,
}

#[derive(Debug, Clone)]
struct FNode {
    pid: Pid,
    parent: Option<Pid>,
    name: Vec<u8>,
    is_dir: bool,
    data: Bytes,
    created_ms: i64,
    mtime_ms: i64,
    version: u64,
    cver: u64,
    trashed: bool,
    /// No listing and no feed page shows it ([`FakeBackend::reader_put_sealed`]).
    sealed: bool,
}

#[derive(Default)]
struct State {
    nodes: HashMap<Pid, FNode>,
    children: HashMap<Pid, BTreeSet<Pid>>,
    revisions: HashMap<(Pid, u64), Bytes>,
    log: Vec<ChangeItem>,
    log_floor: usize,
    /// A cursor equal to `log_floor` was issued after the loss (and so is valid).
    floor_reissued: bool,
    next_id: u64,
    next_ver: u64,
    last_ms: i64,
    calls: HashMap<FakeOp, usize>,
    /// Change pages answered, counted as each one copies the log.
    change_pages: usize,
    fail: HashMap<FakeOp, VecDeque<BErr>>,
    latency: Duration,
    /// Nodes `find_named` leaves out: a provider's name search lagging behind its
    /// files (Drive's `files.list` with a `q`).
    search_hidden: std::collections::HashSet<Pid>,
    throttle_until: Option<Instant>,
    reorder: bool,
    reverse_lists: bool,
    duplicate: bool,
    page_size: usize,
    quota: Option<u64>,
    trashed_log: Vec<Pid>,
    deleted_log: Vec<Pid>,
    read_log: Vec<FakeRead>,
    /// A misbehaving provider: these bytes answer every read of the pid.
    serve_instead: HashMap<Pid, Bytes>,
    /// [`FakeBackend::fail_reads_of`].
    failing_reads: HashMap<Pid, BErr>,
    upload_log: Vec<String>,
    /// A misbehaving provider: this many next uploads store their bytes with the
    /// last one dropped.
    mangle_uploads: usize,
    /// A misbehaving provider: this many next replaces store nothing and are answered
    /// as if they had.
    lose_replaces: usize,
    /// `(folder, file)`: files that are in a second folder too ([`FakeBackend::also_in`]).
    second_parents: Vec<(Pid, Pid)>,
    /// A misbehaving provider: `list_all` leaves these nodes and what is below them
    /// out, and still answers `Ok`.
    unlisted: HashSet<Pid>,
    /// Writes to these nodes and to what is directly in them are refused.
    refusing: HashSet<Pid>,
    /// Characters the provider refuses in a new name.
    refused_chars: &'static str,
    /// Versions after this one have the mark of a weak entity tag
    /// ([`FakeBackend::weak_new_versions`]).
    weak_after: Option<u64>,
    /// [`FakeBackend::name_versions_by_content`].
    by_content: bool,
    /// Pids told by [`Backend::held`] since [`FakeBackend::take_held`].
    held: Vec<Pid>,
}

/// The in-memory provider.
pub struct FakeBackend {
    profile: Profile,
    state: Mutex<State>,
    notify: Notify,
    list_hook: Mutex<Option<ListHook>>,
    call_hook: Mutex<Option<CallHook>>,
    after_hook: Mutex<Option<CallHook>>,
    page_holds: Mutex<Vec<std::sync::Arc<HoldInner>>>,
    marker_hold: Mutex<Option<std::sync::Arc<HoldInner>>>,
    clock0: Instant,
}

fn base_caps() -> BackendCaps {
    BackendCaps {
        cas_create: false,
        cas_overwrite: false,
        atomic_replace: true,
        server_copy: true,
        range: true,
        pinned_read: true,
        push: false,
        hash_kind: None,
        mtime_granularity_ns: 1_000_000_000,
        simple_upload_max: u64::MAX,
        chunk_multiple: 1,
        path_ids: false,
        duplicate_names: false,
        content_versions: true,
        trash_is_final: false,
    }
}

impl FakeBackend {
    /// Google Drive: opaque ids, duplicate names, no CAS, reads pinned by revision
    /// (old revisions stay readable), a trash is an upsert with `trashed`, 1 ms mtimes.
    pub fn drive_like() -> Self {
        Self::new(Profile {
            name: "drive_like",
            caps: BackendCaps {
                hash_kind: Some(HashKind::Sha256),
                mtime_granularity_ns: 1_000_000,
                simple_upload_max: 5 << 20,
                chunk_multiple: 256 << 10,
                duplicate_names: true,
                ..base_caps()
            },
            ids: Ids::Opaque,
            names: Names::Duplicates,
            replace_is_new_node: false,
            replace_keeps_old: false,
            keeps_revisions: true,
            roots_anywhere: true,
            trash_flags: true,
        })
    }

    /// WebDAV whose host honours `If-Match` / `If-None-Match: *`: path ids, unique
    /// case-sensitive names, strong ETags as pins.
    pub fn webdav_cas() -> Self {
        Self::webdav("webdav_cas", true)
    }

    /// WebDAV without conditional requests: a PUT to an existing name overwrites it,
    /// reads cannot be pinned.
    pub fn webdav_plain() -> Self {
        Self::webdav("webdav_plain", false)
    }

    fn webdav(name: &'static str, cas: bool) -> Self {
        Self::new(Profile {
            name,
            caps: BackendCaps {
                cas_create: cas,
                cas_overwrite: cas,
                pinned_read: cas,
                path_ids: true,
                // A WebDAV host's ETag (or mtime and size) names no file's bytes.
                content_versions: false,
                trash_is_final: true,
                ..base_caps()
            },
            ids: Ids::Path,
            names: Names::Exact,
            replace_is_new_node: false,
            replace_keeps_old: false,
            keeps_revisions: false,
            roots_anywhere: false,
            trash_flags: false,
        })
    }

    /// A local folder (`folder::FolderBackend`) on a case-sensitive filesystem: path
    /// ids, unique exact names, creates that never replace (no CAS on a replace),
    /// unpinned reads, a push feed, atomic replaces, 1 ms mtimes, a trash that
    /// removes.
    pub fn folder_like() -> Self {
        Self::folder("folder_like", Names::Exact)
    }

    /// A local folder on a filesystem that folds case (NTFS, APFS): as
    /// [`FakeBackend::folder_like`], with one name per spelling-insensitive key.
    pub fn folder_like_ci() -> Self {
        Self::folder("folder_like_ci", Names::CaseInsensitive)
    }

    fn folder(name: &'static str, names: Names) -> Self {
        Self::new(Profile {
            name,
            caps: BackendCaps {
                cas_create: true,
                cas_overwrite: false,
                pinned_read: false,
                push: true,
                atomic_replace: true,
                mtime_granularity_ns: 1_000_000,
                path_ids: true,
                // `folder::FolderBackend`'s version is the file's mtime and size.
                content_versions: false,
                ..base_caps()
            },
            ids: Ids::Path,
            names,
            replace_is_new_node: false,
            replace_keeps_old: false,
            keeps_revisions: false,
            roots_anywhere: false,
            trash_flags: false,
        })
    }

    /// OneDrive: opaque ids, case-insensitive unique names, CAS, cTag pins.
    pub fn onedrive_like() -> Self {
        Self::new(Profile {
            name: "onedrive_like",
            caps: BackendCaps {
                cas_create: true,
                cas_overwrite: true,
                hash_kind: Some(HashKind::QuickXor),
                simple_upload_max: 4 << 20,
                chunk_multiple: 320 << 10,
                ..base_caps()
            },
            ids: Ids::Opaque,
            names: Names::CaseInsensitive,
            replace_is_new_node: false,
            replace_keeps_old: false,
            keeps_revisions: false,
            roots_anywhere: false,
            trash_flags: false,
        })
    }

    /// MEGA: opaque ids, duplicate names, a replace is a new node, push feed, no copy.
    pub fn mega_like() -> Self {
        Self::new(Profile {
            name: "mega_like",
            caps: BackendCaps {
                atomic_replace: false,
                server_copy: false,
                push: true,
                duplicate_names: true,
                ..base_caps()
            },
            ids: Ids::Opaque,
            names: Names::Duplicates,
            replace_is_new_node: true,
            replace_keeps_old: false,
            keeps_revisions: false,
            roots_anywhere: true,
            trash_flags: false,
        })
    }

    /// An upload over a file (`UploadTarget::Replace`) makes a new node of the same
    /// name beside it and leaves the old node in place, as the MEGA driver's replace
    /// does: the replaced node goes only when Bunko's SUPERSEDE_OLD step removes it.
    /// Without this a replace removes the old node itself, so SUPERSEDE_OLD finds
    /// nothing to remove. Needs a profile with duplicate names.
    pub fn replace_keeps_old(mut self) -> Self {
        assert!(
            self.profile.names == Names::Duplicates,
            "replace_keeps_old needs duplicate names"
        );
        self.profile.replace_keeps_old = true;
        self
    }

    /// The same provider, claiming it cannot hold two nodes of one name: a gate that
    /// reads `caps.duplicate_names`, tested on duplicates that are really there.
    pub fn without_duplicate_names(mut self) -> Self {
        self.profile.caps.duplicate_names = false;
        self
    }

    fn new(profile: Profile) -> Self {
        let root = account_root(profile.ids);
        let mut st = State {
            page_size: 500,
            last_ms: EPOCH_MS,
            floor_reissued: true,
            ..State::default()
        };
        st.nodes.insert(
            root.clone(),
            FNode {
                pid: root,
                parent: None,
                name: Vec::new(),
                is_dir: true,
                data: Bytes::new(),
                created_ms: EPOCH_MS,
                mtime_ms: EPOCH_MS,
                version: 0,
                cver: 0,
                trashed: false,
                sealed: false,
            },
        );
        FakeBackend {
            profile,
            state: Mutex::new(st),
            notify: Notify::new(),
            list_hook: Mutex::new(None),
            call_hook: Mutex::new(None),
            after_hook: Mutex::new(None),
            page_holds: Mutex::new(Vec::new()),
            marker_hold: Mutex::new(None),
            clock0: Instant::now(),
        }
    }

    // ---- knobs ------------------------------------------------------------------

    /// The provider refuses a new name that holds one of `chars` (OneDrive refuses `?`).
    /// Names already there, and those the `reader_*` helpers make, stay as they are.
    pub fn refuse_in_new_names(&self, chars: &'static str) {
        self.state.lock().refused_chars = chars;
    }

    /// The next `n` uploads store their bytes minus the last one (and answer with
    /// that node), as a provider that corrupts a transfer would.
    pub fn mangle_uploads(&self, n: usize) {
        self.state.lock().mangle_uploads = n;
    }

    /// The next `n` uploads over an existing file keep the old bytes and answer with the
    /// node as it is, as a server that says "stored" without storing would.
    pub fn lose_replaces(&self, n: usize) {
        self.state.lock().lose_replaces = n;
    }

    /// The file `pid` is in the folder `dir` too, as a Drive file from before September
    /// 2020 may be: one id in two listings, its first parent everywhere else.
    pub fn also_in(&self, pid: &str, dir: &str) {
        let mut st = self.state.lock();
        st.second_parents.push((dir.to_string(), pid.to_string()));
    }

    /// Every backend call waits this long first.
    pub fn set_latency(&self, d: Duration) {
        self.state.lock().latency = d;
    }

    /// `find_named` leaves `pid` out until [`FakeBackend::search_catches_up`]: a name
    /// search lagging behind the files, as Drive's can. `stat` and reads still see it.
    pub fn hide_from_search(&self, pid: &str) {
        self.state.lock().search_hidden.insert(pid.to_string());
    }

    /// The name search sees every file again.
    pub fn search_catches_up(&self) {
        self.state.lock().search_hidden.clear();
    }

    /// The next call of `op` fails with `e` (queued: several calls fail in order).
    pub fn fail_next(&self, op: FakeOp, e: BErr) {
        self.state.lock().fail.entry(op).or_default().push_back(e);
    }

    /// Every call fails with `Throttled(remaining)` for `d`.
    pub fn throttle_for(&self, d: Duration) {
        self.state.lock().throttle_until = Some(Instant::now() + d);
    }

    /// Every cursor issued so far becomes `CursorLost`.
    pub fn lose_cursor(&self) {
        let mut st = self.state.lock();
        st.log_floor = st.log.len();
        st.floor_reissued = false;
    }

    /// Deliver each page's items in reverse order.
    pub fn reorder_changes(&self, on: bool) {
        self.state.lock().reorder = on;
    }

    /// List every folder's children in reverse order (an unordered `files.list`).
    pub fn reverse_listings(&self, on: bool) {
        self.state.lock().reverse_lists = on;
    }

    /// Deliver each change item twice.
    pub fn duplicate_deliveries(&self, on: bool) {
        self.state.lock().duplicate = on;
    }

    /// Items per change page (default 500).
    pub fn set_page_size(&self, n: usize) {
        self.state.lock().page_size = n.max(1);
    }

    /// Full listings (`list_all`) leave out the nodes at `paths` and everything below
    /// them, and still succeed: a server that cut its listing short. Every other call
    /// (`stat`, `changes`) answers for them as before. An empty `paths` ends it.
    pub fn leave_out_of_listings(&self, paths: &[&str]) {
        let mut st = self.state.lock();
        st.unlisted = paths
            .iter()
            .map(|p| {
                st.resolve(&self.profile, p)
                    .unwrap_or_else(|| panic!("no node at {p}"))
            })
            .collect();
    }

    /// Files written from now on have the mark of a weak entity tag in their version
    /// (`W/c7`), as Apache gives it for a new file. `false` ends it: each of them changes to
    /// the version without the mark. For a profile without conditional writes and pins.
    pub fn weak_new_versions(&self, on: bool) {
        {
            let mut st = self.state.lock();
            if on {
                st.weak_after = Some(st.next_ver);
                return;
            }
            let Some(after) = st.weak_after.take() else {
                return;
            };
            let mut files: Vec<Pid> = st
                .nodes
                .values()
                .filter(|n| !n.is_dir && n.cver > after)
                .map(|n| n.pid.clone())
                .collect();
            files.sort();
            for pid in files {
                st.log_upsert(&self.profile, &pid);
            }
        }
        self.notify.notify_waiters();
    }

    /// A file's version names its content, as Google Drive's checksum does: the same bytes
    /// written again later are the same version again.
    pub fn name_versions_by_content(&self) {
        self.state.lock().by_content = true;
    }

    /// Uploads and deletes of the nodes at `paths`, and of anything directly in them, are
    /// refused the way a driver answers for one folder the account may not write to; reads
    /// go on. An empty `paths` ends it.
    pub fn refuse_writes_in(&self, paths: &[&str]) {
        let mut st = self.state.lock();
        st.refusing = paths
            .iter()
            .map(|p| {
                st.resolve(&self.profile, p)
                    .unwrap_or_else(|| panic!("no node at {p}"))
            })
            .collect();
    }

    /// `list_all` calls `hook` after every node it streams (to observe the consumer
    /// mid-listing); `None` removes it.
    pub fn set_list_hook(&self, hook: Option<ListHook>) {
        *self.list_hook.lock() = hook;
    }

    /// Every backend call runs `hook` first (see [`CallHook`]); `None` removes it.
    pub fn set_call_hook(&self, hook: Option<CallHook>) {
        *self.call_hook.lock() = hook;
    }

    /// Every mutating call that succeeded runs `hook` after its change is in the
    /// fake (and in the change log, push waiters woken) and before it answers: a
    /// slow answer, so a test can let the feed poll in between. `None` removes it.
    pub fn set_after_hook(&self, hook: Option<CallHook>) {
        *self.after_hook.lock() = hook;
    }

    /// Every upload of a file named `.mokuro-bunko.json` (the lease marker) waits until
    /// the [`MarkerHold`] is released or dropped: a claim never lands meanwhile.
    pub fn hold_marker_writes(&self) -> MarkerHold {
        let inner = std::sync::Arc::new(HoldInner {
            pid: Pid::new(),
            cut: Mutex::new(false),
            cut_cv: parking_lot::Condvar::new(),
            released: std::sync::atomic::AtomicBool::new(false),
            release: Notify::new(),
        });
        *self.marker_hold.lock() = Some(inner.clone());
        MarkerHold { inner }
    }

    /// The next change page that holds an item for `pid` is cut as usual (the log as
    /// it is then), then waits to be answered until the [`PageHold`] is released or
    /// dropped. Pages without such an item pass. One let go before that holds no page.
    pub fn hold_page_with(&self, pid: &str) -> PageHold {
        let inner = std::sync::Arc::new(HoldInner {
            pid: pid.to_string(),
            cut: Mutex::new(false),
            cut_cv: parking_lot::Condvar::new(),
            released: std::sync::atomic::AtomicBool::new(false),
            release: Notify::new(),
        });
        self.page_holds.lock().push(inner.clone());
        PageHold { inner }
    }

    /// The names of successful uploads (new files and new versions), in order.
    pub fn upload_log(&self) -> Vec<String> {
        self.state.lock().upload_log.clone()
    }

    /// Make every read of `pid` return `data` whatever its range or pin (a provider
    /// that lies about sizes); `None` restores honest reads.
    pub fn serve_instead(&self, pid: &str, data: Option<Vec<u8>>) {
        let mut st = self.state.lock();
        match data {
            Some(d) => st.serve_instead.insert(pid.to_string(), Bytes::from(d)),
            None => st.serve_instead.remove(pid),
        };
    }

    /// Every read of `pid` fails with `e`; `None` ends it.
    pub fn fail_reads_of(&self, pid: &str, e: Option<BErr>) {
        let mut st = self.state.lock();
        match e {
            Some(e) => st.failing_reads.insert(pid.to_string(), e),
            None => st.failing_reads.remove(pid),
        };
    }

    /// Account storage limit in bytes; `None` (the default) reports no quota.
    pub fn set_quota(&self, total: Option<u64>) {
        self.state.lock().quota = total;
    }

    // ---- inspection -------------------------------------------------------------

    /// How many times `op` was called through the [`Backend`] trait.
    pub fn calls(&self, op: FakeOp) -> usize {
        self.state.lock().calls.get(&op).copied().unwrap_or(0)
    }

    /// How many change pages [`Backend::changes`] has answered. A page holds the
    /// log as it was when it was counted here: a change made after that is in a
    /// later page. [`FakeBackend::calls`] counts a call when it starts, before its
    /// page is cut. [`FakeBackend::reset_calls`] leaves this count alone.
    pub fn change_pages(&self) -> usize {
        self.state.lock().change_pages
    }

    /// Reset every call counter and the read log.
    pub fn reset_calls(&self) {
        let mut st = self.state.lock();
        st.calls.clear();
        st.read_log.clear();
    }

    /// Pids passed to [`Backend::held`] since the last call, in order.
    pub fn take_held(&self) -> Vec<Pid> {
        std::mem::take(&mut self.state.lock().held)
    }

    /// Pids passed to [`Backend::trash`], in order.
    pub fn trashed_log(&self) -> Vec<Pid> {
        self.state.lock().trashed_log.clone()
    }

    /// Pids passed to [`Backend::delete_permanent`], in order.
    pub fn deleted_log(&self) -> Vec<Pid> {
        self.state.lock().deleted_log.clone()
    }

    /// Every [`Backend::read`] call since the last [`FakeBackend::reset_calls`], in
    /// order (failed ones included).
    pub fn read_log(&self) -> Vec<FakeRead> {
        self.state.lock().read_log.clone()
    }

    /// The server clock (unix ms).
    pub fn now_ms(&self) -> i64 {
        EPOCH_MS + self.clock0.elapsed().as_millis() as i64
    }

    /// The pid of the account's top folder (the parent of top-level roots).
    pub fn account_root(&self) -> Pid {
        account_root(self.profile.ids)
    }

    /// The live node at `path` (`/`-separated from the account root; the oldest of
    /// duplicate names).
    pub fn node_at(&self, path: &str) -> Option<RNode> {
        let st = self.state.lock();
        let pid = st.resolve(&self.profile, path)?;
        Some(st.rnode(&self.profile, &pid))
    }

    /// The current bytes of a file.
    pub fn content(&self, pid: &str) -> Option<Vec<u8>> {
        let st = self.state.lock();
        st.nodes.get(pid).map(|n| n.data.to_vec())
    }

    // ---- the reader -------------------------------------------------------------

    /// The reader creates `path` (and missing parents) or writes a new version of it.
    pub fn reader_put(&self, path: &str, bytes: &[u8]) -> RNode {
        let (parent, name) = split(path);
        let now = self.now_ms();
        let out = {
            let mut st = self.state.lock();
            let dir = st.mkdir_p(&self.profile, parent, now);
            let data = Bytes::copy_from_slice(bytes);
            let pid = match st.child_named(&dir, name.as_bytes()) {
                Some(pid) => {
                    assert!(!st.nodes[&pid].is_dir, "reader_put over a folder: {path}");
                    st.replace(&self.profile, &pid, data, now)
                }
                None => {
                    if let Some(p) = st.name_taken(&self.profile, &dir, name, None) {
                        panic!("reader_put: {path} collides with {p}");
                    }
                    let pid = st.insert(&self.profile, &dir, name, false, data, now);
                    st.log_upsert(&self.profile, &pid);
                    pid
                }
            };
            st.rnode(&self.profile, &pid)
        };
        self.notify.notify_waiters();
        out
    }

    /// The reader deletes `path` the way it does on this provider (trash, or a
    /// permanent delete on MEGA).
    pub fn reader_delete(&self, path: &str) {
        {
            let mut st = self.state.lock();
            let pid = st
                .resolve(&self.profile, path)
                .unwrap_or_else(|| panic!("reader_delete: no {path}"));
            st.trash(&self.profile, &pid);
        }
        self.notify.notify_waiters();
    }

    /// The reader moves or renames `from` to `to` (missing parents are created).
    pub fn reader_rename(&self, from: &str, to: &str) -> RNode {
        let now = self.now_ms();
        let out = {
            let mut st = self.state.lock();
            let pid = st
                .resolve(&self.profile, from)
                .unwrap_or_else(|| panic!("reader_rename: no {from}"));
            let (parent, name) = split(to);
            let dir = st.mkdir_p(&self.profile, parent, now);
            if let Some(p) = st.name_taken(&self.profile, &dir, name, Some(&pid)) {
                panic!("reader_rename: {to} collides with {p}");
            }
            let pid = st.move_node(&self.profile, &pid, &dir, name);
            st.rnode(&self.profile, &pid)
        };
        self.notify.notify_waiters();
        out
    }

    /// The first half of a move that the feed reports in two steps (a MEGA delete and
    /// create of the same handle spanning two batches; opaque ids only): `path` leaves
    /// the tree and the feed logs `Removed` for it. [`FakeBackend::reader_attach`]
    /// finishes the move.
    pub fn reader_detach(&self, path: &str) -> Pid {
        assert_eq!(
            self.profile.ids,
            Ids::Opaque,
            "reader_detach needs opaque ids"
        );
        let pid = {
            let mut st = self.state.lock();
            let pid = st
                .resolve(&self.profile, path)
                .unwrap_or_else(|| panic!("reader_detach: no {path}"));
            let parent = st.nodes[&pid].parent.clone().unwrap_or_default();
            if let Some(set) = st.children.get_mut(&parent) {
                set.remove(&pid);
            }
            let n = st.nodes.get_mut(&pid).expect("resolved node");
            n.trashed = true;
            st.log.push(ChangeItem::Removed { pid: pid.clone() });
            pid
        };
        self.notify.notify_waiters();
        pid
    }

    /// The second half of [`FakeBackend::reader_detach`]: `pid` reappears at `to`
    /// (missing parents are created) and the feed logs one `Upsert` for it.
    pub fn reader_attach(&self, pid: &str, to: &str) -> RNode {
        let now = self.now_ms();
        let out = {
            let mut st = self.state.lock();
            let (parent, name) = split(to);
            let dir = st.mkdir_p(&self.profile, parent, now);
            let v = st.next_ver();
            let n = st.nodes.get_mut(pid).expect("reader_attach: unknown pid");
            n.trashed = false;
            n.parent = Some(dir.clone());
            n.name = name.as_bytes().to_vec();
            n.version = v;
            st.children.entry(dir).or_default().insert(pid.to_string());
            st.log_upsert(&self.profile, pid);
            st.rnode(&self.profile, pid)
        };
        self.notify.notify_waiters();
        out
    }

    /// The reader creates the folder `path` (and missing parents).
    pub fn reader_mkdir(&self, path: &str) -> RNode {
        let now = self.now_ms();
        let out = {
            let mut st = self.state.lock();
            let pid = st.mkdir_p(&self.profile, path, now);
            st.rnode(&self.profile, &pid)
        };
        self.notify.notify_waiters();
        out
    }

    /// The reader puts a file at `path` that no client of this provider can list (one that
    /// does not decrypt on MEGA, one a WebDAV server reports an error for): only
    /// [`Backend::contents`] says that something is there. It moves and goes with its
    /// folder like any other. Its name and time count there as a driver counts them.
    pub fn reader_put_sealed(&self, path: &str, bytes: &[u8]) -> Pid {
        let (parent, name) = split(path);
        let now = self.now_ms();
        let mut st = self.state.lock();
        let dir = st.mkdir_p(&self.profile, parent, now);
        let data = Bytes::copy_from_slice(bytes);
        let pid = st.insert(&self.profile, &dir, name, false, data, now);
        st.nodes.get_mut(&pid).expect("just made").sealed = true;
        pid
    }

    // ---- the reader, by pid (duplicate names) ------------------------------------

    /// The reader creates a new folder `name` in `parent`: always a new node (a
    /// second one of the same name where the provider allows duplicates).
    pub fn reader_mkdir_in(&self, parent: &str, name: &str) -> RNode {
        self.reader_create_in(parent, name, true, b"")
    }

    /// The reader uploads a new file `name` into `parent`: always a new node.
    pub fn reader_put_in(&self, parent: &str, name: &str, bytes: &[u8]) -> RNode {
        self.reader_create_in(parent, name, false, bytes)
    }

    fn reader_create_in(&self, parent: &str, name: &str, is_dir: bool, bytes: &[u8]) -> RNode {
        let now = self.now_ms();
        let out = {
            let mut st = self.state.lock();
            st.live_dir(parent)
                .unwrap_or_else(|_| panic!("reader_*_in: no folder {parent}"));
            if let Some(p) = st.name_taken(&self.profile, parent, name, None) {
                panic!("reader_*_in: {name} collides with {p}");
            }
            let data = Bytes::copy_from_slice(bytes);
            let pid = st.insert(&self.profile, parent, name, is_dir, data, now);
            st.log_upsert(&self.profile, &pid);
            st.rnode(&self.profile, &pid)
        };
        self.notify.notify_waiters();
        out
    }

    /// The reader moves `pid` into `new_parent`, keeping its name (twice, where the
    /// provider allows it).
    pub fn reader_move(&self, pid: &str, new_parent: &str) -> RNode {
        let out = {
            let mut st = self.state.lock();
            st.live(pid)
                .unwrap_or_else(|| panic!("reader_move: no {pid}"));
            st.live_dir(new_parent)
                .unwrap_or_else(|_| panic!("reader_move: no folder {new_parent}"));
            let name = String::from_utf8_lossy(&st.nodes[pid].name).into_owned();
            if let Some(p) = st.name_taken(&self.profile, new_parent, &name, Some(pid)) {
                panic!("reader_move: {name} collides with {p}");
            }
            let pid = st.move_node(&self.profile, pid, new_parent, &name);
            st.rnode(&self.profile, &pid)
        };
        self.notify.notify_waiters();
        out
    }

    /// The reader removes `pid` the way it deletes on this provider (the trash, or a
    /// permanent delete on MEGA).
    pub fn reader_trash_pid(&self, pid: &str) {
        {
            let mut st = self.state.lock();
            st.live(pid)
                .unwrap_or_else(|| panic!("reader_trash_pid: no {pid}"));
            st.trash(&self.profile, pid);
        }
        self.notify.notify_waiters();
    }

    /// The reader deletes `pid` and its subtree permanently (Mokuro Reader 1.10 on
    /// Drive): every node is logged as `Removed`.
    pub fn reader_delete_pid(&self, pid: &str) {
        {
            let mut st = self.state.lock();
            assert!(st.nodes.contains_key(pid), "reader_delete_pid: no {pid}");
            st.remove_subtree(pid);
        }
        self.notify.notify_waiters();
    }

    /// Set a node's server creation and modification times (a new metadata version).
    pub fn set_times(&self, pid: &str, created_ms: i64, mtime_ms: i64) -> RNode {
        let out = {
            let mut st = self.state.lock();
            let v = st.next_ver();
            let n = st.nodes.get_mut(pid).expect("set_times: unknown pid");
            n.created_ms = created_ms;
            n.mtime_ms = mtime_ms;
            n.version = v;
            st.log_upsert(&self.profile, pid);
            st.rnode(&self.profile, pid)
        };
        self.notify.notify_waiters();
        out
    }

    /// Mokuro Reader's folder dedup (its `mergeGroup`, #308), run to convergence on
    /// the `mokuro-reader` folders and everything under them. Pass by pass: folders
    /// named alike under one parent are a group; the oldest (then smallest pid) is
    /// canonical and every other member's items move into it. A same-name collision
    /// keeps both when either is a folder or the name is a keep-both file
    /// ([`crate::names::dedup_keeps_both`]); otherwise the strictly newer write
    /// stays and the other copy goes (trash; MEGA deletes). A member found empty
    /// afterwards goes the same way; one that is not waits for the next pass. Returns
    /// the groups merged.
    pub fn run_reader_dedup(&self) -> usize {
        const MAX_PASSES: usize = 20;
        let mut merged = 0;
        {
            let mut st = self.state.lock();
            for _ in 0..MAX_PASSES {
                let groups = st.dup_groups(&self.profile, b"mokuro-reader");
                if groups.is_empty() {
                    break;
                }
                for group in groups {
                    st.merge_group(&self.profile, &group);
                    merged += 1;
                }
            }
        }
        self.notify.notify_waiters();
        merged
    }

    // ---- plumbing ---------------------------------------------------------------

    /// Count the call, apply latency, throttling and injected failures.
    async fn enter(&self, op: FakeOp) -> Result<(), BErr> {
        let hook = self.call_hook.lock().clone();
        if let Some(h) = hook {
            h(op);
        }
        let latency = {
            let mut st = self.state.lock();
            *st.calls.entry(op).or_default() += 1;
            st.latency
        };
        if !latency.is_zero() {
            tokio::time::sleep(latency).await;
        }
        let mut st = self.state.lock();
        if let Some(e) = st.fail.get_mut(&op).and_then(VecDeque::pop_front) {
            return Err(e);
        }
        if let Some(until) = st.throttle_until {
            let now = Instant::now();
            if now < until {
                return Err(BErr::Throttled(Some(until - now)));
            }
            st.throttle_until = None;
        }
        Ok(())
    }

    /// Run a mutation under the lock, then wake push waiters (and, when it
    /// succeeded, run the after-hook).
    fn mutate<T>(
        &self,
        op: FakeOp,
        f: impl FnOnce(&mut State, &Profile, i64) -> Result<T, BErr>,
    ) -> Result<T, BErr> {
        let now = self.now_ms();
        let out = f(&mut self.state.lock(), &self.profile, now);
        self.notify.notify_waiters();
        if out.is_ok() {
            let hook = self.after_hook.lock().clone();
            if let Some(h) = hook {
                h(op);
            }
        }
        out
    }
}

fn account_root(ids: Ids) -> Pid {
    match ids {
        Ids::Path => String::new(),
        Ids::Opaque => "root".into(),
    }
}

fn split(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((p, n)) => (p, n),
        None => ("", path),
    }
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

/// The case-insensitive name rule: the one fold (which normalizes on its own).
fn fold(name: &[u8]) -> String {
    crate::names::fold(&String::from_utf8_lossy(name))
}

impl State {
    /// Cursors issued before the last `lose_cursor` are lost (positions are reused,
    /// so one equal to the floor counts only once it is reissued).
    fn valid_cursor(&self, at: usize) -> bool {
        at <= self.log.len()
            && (at > self.log_floor || (at == self.log_floor && self.floor_reissued))
    }

    fn issued(&mut self, at: usize) {
        if at == self.log_floor {
            self.floor_reissued = true;
        }
    }

    fn tick(&mut self, now: i64) -> i64 {
        self.last_ms = now.max(self.last_ms + 1);
        self.last_ms
    }

    fn next_ver(&mut self) -> u64 {
        self.next_ver += 1;
        self.next_ver
    }

    fn rnode(&self, prof: &Profile, pid: &str) -> RNode {
        let n = &self.nodes[pid];
        let file = !n.is_dir;
        let weak = file && self.weak_after.is_some_and(|v| n.cver > v);
        let mark = if weak { "W/" } else { "" };
        RNode {
            pid: n.pid.clone(),
            parent: n.parent.clone(),
            name_raw: n.name.clone(),
            is_dir: n.is_dir,
            size: n.data.len() as u64,
            base_mtime_ms: n.mtime_ms,
            created_ms: n.created_ms,
            version: format!("{mark}v{}", n.version),
            cver: match file && self.by_content {
                true => format!("m{}", hex::encode(&Sha256::digest(&n.data)[..16])),
                false => format!("{mark}c{}", n.cver),
            },
            pin: (file && prof.caps.pinned_read).then(|| format!("c{}", n.cver)),
            hash: prof
                .caps
                .hash_kind
                .filter(|_| file)
                .map(|k| (k, hex::encode(Sha256::digest(&n.data)))),
            trashed: n.trashed,
        }
    }

    fn log_upsert(&mut self, prof: &Profile, pid: &str) {
        if !self.nodes[pid].sealed {
            let n = self.rnode(prof, pid);
            self.log.push(ChangeItem::Upsert(n));
        }
    }

    fn live(&self, pid: &str) -> Option<&FNode> {
        self.nodes.get(pid).filter(|n| !n.trashed)
    }

    /// [`FakeBackend::refuse_writes_in`]: may `pid`, or something new in it, be written?
    fn may_write(&self, pid: &str) -> Result<(), BErr> {
        let parent = self.nodes.get(pid).and_then(|n| n.parent.as_deref());
        if self.refusing.contains(pid) || parent.is_some_and(|p| self.refusing.contains(p)) {
            return Err(BErr::Transient("refused here (403)".into()));
        }
        Ok(())
    }

    fn check_new_name(&self, name: &str) -> Result<(), BErr> {
        if name.contains(|c| self.refused_chars.contains(c)) {
            return Err(BErr::InvalidName);
        }
        Ok(())
    }

    fn live_dir(&self, pid: &str) -> Result<(), BErr> {
        match self.live(pid) {
            Some(n) if n.is_dir => Ok(()),
            _ => Err(BErr::NotFound),
        }
    }

    fn live_children(&self, pid: &str) -> Vec<Pid> {
        let mut out: Vec<Pid> = self
            .children
            .get(pid)
            .into_iter()
            .flatten()
            .filter(|c| self.live(c).is_some())
            .cloned()
            .collect();
        out.sort_by_key(|c| (self.nodes[c].created_ms, c.clone()));
        out
    }

    fn child_named(&self, parent: &str, name: &[u8]) -> Option<Pid> {
        self.live_children(parent)
            .into_iter()
            .find(|c| self.nodes[c].name == name)
    }

    /// The existing live child a new `name` would collide with under this profile.
    fn name_taken(
        &self,
        prof: &Profile,
        parent: &str,
        name: &str,
        except: Option<&str>,
    ) -> Option<Pid> {
        let want = fold(name.as_bytes());
        self.live_children(parent).into_iter().find(|c| {
            Some(c.as_str()) != except
                && match prof.names {
                    Names::Duplicates => false,
                    Names::Exact => self.nodes[c].name == name.as_bytes(),
                    Names::CaseInsensitive => fold(&self.nodes[c].name) == want,
                }
        })
    }

    fn resolve(&self, prof: &Profile, path: &str) -> Option<Pid> {
        let mut cur = account_root(prof.ids);
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            cur = self.child_named(&cur, seg.as_bytes())?;
        }
        Some(cur)
    }

    fn mkdir_p(&mut self, prof: &Profile, path: &str, now: i64) -> Pid {
        let mut cur = account_root(prof.ids);
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            cur = match self.child_named(&cur, seg.as_bytes()) {
                Some(c) => c,
                None => {
                    let pid = self.insert(prof, &cur, seg, true, Bytes::new(), now);
                    self.log_upsert(prof, &pid);
                    pid
                }
            };
        }
        cur
    }

    fn insert(
        &mut self,
        prof: &Profile,
        parent: &str,
        name: &str,
        is_dir: bool,
        data: Bytes,
        now: i64,
    ) -> Pid {
        let pid = match prof.ids {
            Ids::Path => join(parent, name),
            Ids::Opaque => {
                self.next_id += 1;
                format!("id-{}", self.next_id)
            }
        };
        let t = self.tick(now);
        let v = self.next_ver();
        self.nodes.insert(
            pid.clone(),
            FNode {
                pid: pid.clone(),
                parent: Some(parent.to_string()),
                name: name.as_bytes().to_vec(),
                is_dir,
                data,
                created_ms: t,
                mtime_ms: t,
                version: v,
                cver: v,
                trashed: false,
                sealed: false,
            },
        );
        self.children
            .entry(parent.to_string())
            .or_default()
            .insert(pid.clone());
        pid
    }

    /// A new content version of `pid`; returns the pid that now holds it.
    fn replace(&mut self, prof: &Profile, pid: &str, data: Bytes, now: i64) -> Pid {
        if prof.replace_is_new_node {
            let n = self.nodes[pid].clone();
            self.remove_subtree(pid);
            let parent = n.parent.unwrap_or_default();
            let new = self.insert(
                prof,
                &parent,
                &String::from_utf8_lossy(&n.name),
                false,
                data,
                now,
            );
            self.log_upsert(prof, &new);
            return new;
        }
        let t = self.tick(now);
        let v = self.next_ver();
        let keep = prof.keeps_revisions;
        let n = self.nodes.get_mut(pid).expect("replace of a missing node");
        let old = std::mem::replace(&mut n.data, data);
        let old_cver = n.cver;
        n.cver = v;
        n.version = v;
        n.mtime_ms = t;
        if keep {
            self.revisions.insert((pid.to_string(), old_cver), old);
        }
        self.log_upsert(prof, pid);
        pid.to_string()
    }

    /// Remove `pid` and everything under it; logs `Removed`, children first.
    fn remove_subtree(&mut self, pid: &str) {
        let kids: Vec<Pid> = self.children.remove(pid).into_iter().flatten().collect();
        for k in kids {
            self.remove_subtree(&k);
        }
        if let Some(n) = self.nodes.remove(pid) {
            if let Some(p) = &n.parent
                && let Some(set) = self.children.get_mut(p)
            {
                set.remove(pid);
            }
            self.revisions.retain(|(p, _), _| p != pid);
            self.log.push(ChangeItem::Removed {
                pid: pid.to_string(),
            });
        }
    }

    fn trash(&mut self, prof: &Profile, pid: &str) {
        if prof.trash_flags {
            let v = self.next_ver();
            let n = self.nodes.get_mut(pid).expect("trash of a missing node");
            n.trashed = true;
            n.version = v;
            self.log_upsert(prof, pid);
        } else {
            self.remove_subtree(pid);
        }
    }

    /// Move `pid` under `parent` as `name`; returns its (possibly new) pid.
    fn move_node(&mut self, prof: &Profile, pid: &str, parent: &str, name: &str) -> Pid {
        let old_parent = self.nodes[pid].parent.clone().unwrap_or_default();
        if prof.ids == Ids::Opaque {
            let v = self.next_ver();
            let n = self.nodes.get_mut(pid).expect("move of a missing node");
            n.parent = Some(parent.to_string());
            n.name = name.as_bytes().to_vec();
            n.version = v;
            if let Some(set) = self.children.get_mut(&old_parent) {
                set.remove(pid);
            }
            self.children
                .entry(parent.to_string())
                .or_default()
                .insert(pid.to_string());
            self.log_upsert(prof, pid);
            return pid.to_string();
        }
        // Path ids: every pid in the subtree changes.
        let new_top = join(parent, name);
        if new_top == pid {
            return new_top;
        }
        let mut order = Vec::new();
        self.preorder(pid, &mut order);
        let mut map: HashMap<Pid, Pid> = HashMap::new();
        for p in &order {
            let new = if p == pid {
                new_top.clone()
            } else {
                let n = &self.nodes[p];
                let np = &map[n.parent.as_ref().expect("child has a parent")];
                join(np, &String::from_utf8_lossy(&n.name))
            };
            map.insert(p.clone(), new);
        }
        if let Some(set) = self.children.get_mut(&old_parent) {
            set.remove(pid);
        }
        let v = self.next_ver();
        let mut moved = Vec::new();
        for p in &order {
            let mut n = self.nodes.remove(p).expect("subtree node");
            let kids = self.children.remove(p);
            n.pid = map[p].clone();
            if p == pid {
                n.parent = Some(parent.to_string());
                n.name = name.as_bytes().to_vec();
                n.version = v;
            } else {
                n.parent = n.parent.as_ref().map(|q| map[q].clone());
            }
            if let Some(kids) = kids {
                self.children.insert(
                    n.pid.clone(),
                    kids.into_iter().map(|k| map[&k].clone()).collect(),
                );
            }
            moved.push(n);
        }
        for n in moved {
            self.nodes.insert(n.pid.clone(), n);
        }
        self.children
            .entry(parent.to_string())
            .or_default()
            .insert(new_top.clone());
        for p in order.iter().rev() {
            self.log.push(ChangeItem::Removed { pid: p.clone() });
        }
        for p in &order {
            self.log_upsert(prof, &map[p]);
        }
        new_top
    }

    /// The library's duplicate folder groups (same name, same parent), each oldest
    /// first, then smallest pid: what the reader's pass lists.
    fn dup_groups(&self, prof: &Profile, root_name: &[u8]) -> Vec<Vec<Pid>> {
        let top = account_root(prof.ids);
        let mut stack: Vec<Pid> = self
            .nodes
            .values()
            .filter(|n| {
                n.is_dir
                    && !n.trashed
                    && n.name == root_name
                    && (prof.roots_anywhere || n.parent.as_deref() == Some(top.as_str()))
                    && self.live_ancestry(&n.pid)
            })
            .map(|n| n.pid.clone())
            .collect();
        let mut seen: BTreeSet<Pid> = BTreeSet::new();
        while let Some(p) = stack.pop() {
            if seen.insert(p.clone()) {
                stack.extend(
                    self.live_children(&p)
                        .into_iter()
                        .filter(|c| self.nodes[c].is_dir),
                );
            }
        }
        let mut by_key: HashMap<(Option<Pid>, Vec<u8>), Vec<Pid>> = HashMap::new();
        for p in seen {
            let n = &self.nodes[&p];
            by_key
                .entry((n.parent.clone(), n.name.clone()))
                .or_default()
                .push(p);
        }
        let mut groups: Vec<Vec<Pid>> = by_key.into_values().filter(|g| g.len() > 1).collect();
        for g in &mut groups {
            g.sort_by_key(|p| (self.nodes[p].created_ms, p.clone()));
        }
        groups.sort();
        groups
    }

    /// `pid` and every folder above it are live (a trashed folder hides its subtree).
    fn live_ancestry<'a>(&'a self, mut pid: &'a str) -> bool {
        loop {
            match self.live(pid) {
                Some(n) => match n.parent.as_deref() {
                    Some(p) => pid = p,
                    None => return true,
                },
                None => return false,
            }
        }
    }

    /// The reader's `mergeGroup`: everything of the later members into the first.
    fn merge_group(&mut self, prof: &Profile, group: &[Pid]) {
        let canonical = &group[0];
        for dup in &group[1..] {
            if self.live(dup).is_none() {
                continue;
            }
            let mut have: HashMap<Vec<u8>, Pid> = self
                .live_children(canonical)
                .into_iter()
                .map(|c| (self.nodes[&c].name.clone(), c))
                .collect();
            for item in self.live_children(dup) {
                let (name, is_dir, mtime) = {
                    let n = &self.nodes[&item];
                    (n.name.clone(), n.is_dir, n.mtime_ms)
                };
                let label = String::from_utf8_lossy(&name).into_owned();
                match have.get(&name).cloned() {
                    None => {
                        let moved = self.move_node(prof, &item, canonical, &label);
                        have.insert(name, moved);
                    }
                    Some(ex)
                        if is_dir
                            || self.nodes[&ex].is_dir
                            || crate::names::dedup_keeps_both(&label) =>
                    {
                        self.move_node(prof, &item, canonical, &label);
                    }
                    Some(ex) if mtime > self.nodes[&ex].mtime_ms => {
                        self.trash(prof, &ex);
                        let moved = self.move_node(prof, &item, canonical, &label);
                        have.insert(name, moved);
                    }
                    Some(_) => self.trash(prof, &item),
                }
            }
            // Removed only once a fresh listing shows it empty.
            if self.live_children(dup).is_empty() {
                self.trash(prof, dup);
            }
        }
    }

    fn preorder(&self, pid: &str, out: &mut Vec<Pid>) {
        out.push(pid.to_string());
        if let Some(kids) = self.children.get(pid) {
            for k in kids {
                self.preorder(k, out);
            }
        }
    }

    fn is_ancestor_or_self<'a>(&'a self, anc: &str, mut pid: &'a str) -> bool {
        loop {
            if pid == anc {
                return true;
            }
            match self.nodes.get(pid).and_then(|n| n.parent.as_deref()) {
                Some(p) => pid = p,
                None => return false,
            }
        }
    }

    fn used(&self) -> u64 {
        self.nodes
            .values()
            .filter(|n| !n.is_dir)
            .map(|n| n.data.len() as u64)
            .sum()
    }

    fn check_quota(&self, adding: u64, freeing: u64) -> Result<(), BErr> {
        match self.quota {
            Some(total) if self.used().saturating_sub(freeing) + adding > total => {
                Err(BErr::StorageFull)
            }
            _ => Ok(()),
        }
    }

    fn check_cas(&self, prof: &Profile, pid: &str, if_cver: Option<&str>) -> Result<(), BErr> {
        if let (true, Some(want)) = (prof.caps.cas_overwrite, if_cver)
            && format!("c{}", self.nodes[pid].cver) != want
        {
            return Err(BErr::PreconditionFailed);
        }
        Ok(())
    }
}

fn load_source(src: UploadSource<'_>) -> Result<Bytes, BErr> {
    let UploadSource::File { path, size, sha256 } = src;
    let data = std::fs::read(path)
        .map_err(|e| BErr::Fatal(format!("upload source {}: {e}", path.display())))?;
    if data.len() as u64 != size || <[u8; 32]>::from(Sha256::digest(&data)) != sha256 {
        return Err(BErr::Fatal(format!(
            "upload source {} changed",
            path.display()
        )));
    }
    Ok(Bytes::from(data))
}

fn body(data: Bytes) -> RemoteBody {
    let chunks: Vec<std::io::Result<Bytes>> = (0..data.len())
        .step_by(READ_CHUNK)
        .map(|i| Ok(data.slice(i..(i + READ_CHUNK).min(data.len()))))
        .collect();
    futures_util::stream::iter(chunks).boxed()
}

impl Backend for FakeBackend {
    fn caps(&self) -> BackendCaps {
        self.profile.caps.clone()
    }

    async fn account(&self) -> Result<AccountInfo, BErr> {
        self.enter(FakeOp::Account).await?;
        Ok(AccountInfo {
            id: "fake-account".into(),
            label: self.profile.name.into(),
        })
    }

    async fn locate_roots(&self, name: &str) -> Result<Vec<RNode>, BErr> {
        self.enter(FakeOp::LocateRoots).await?;
        let st = self.state.lock();
        let top = account_root(self.profile.ids);
        let found: Vec<&FNode> = st
            .nodes
            .values()
            .filter(|n| {
                n.is_dir
                    && !n.trashed
                    && n.name == name.as_bytes()
                    && (self.profile.roots_anywhere || n.parent.as_deref() == Some(top.as_str()))
            })
            .collect();
        let mut out: Vec<RNode> = found
            .iter()
            .map(|n| st.rnode(&self.profile, &n.pid))
            .collect();
        crate::names::sort_roots_canonical(&mut out, Some(&top));
        Ok(out)
    }

    async fn create_root(&self, name: &str) -> Result<RNode, BErr> {
        self.enter(FakeOp::CreateRoot).await?;
        self.mutate(FakeOp::CreateRoot, |st, prof, now| {
            let top = account_root(prof.ids);
            if st.name_taken(prof, &top, name, None).is_some() {
                return Err(BErr::NameConflict);
            }
            let pid = st.insert(prof, &top, name, true, Bytes::new(), now);
            st.log_upsert(prof, &pid);
            Ok(st.rnode(prof, &pid))
        })
    }

    async fn start_cursor(&self) -> Result<Cursor, BErr> {
        self.enter(FakeOp::StartCursor).await?;
        let mut st = self.state.lock();
        let at = st.log.len();
        st.issued(at);
        Ok(Cursor(at.to_string()))
    }

    async fn list_all(
        &self,
        roots: &[Pid],
        sink: &mut (dyn FnMut(RNode) + Send),
    ) -> Result<(), BErr> {
        self.enter(FakeOp::ListAll).await?;
        let nodes = {
            let st = self.state.lock();
            let mut out = Vec::new();
            let mut stack: Vec<Pid> = Vec::new();
            for r in roots {
                st.live_dir(r)?;
                stack.extend(st.live_children(r).into_iter().rev());
            }
            while let Some(p) = stack.pop() {
                if st.unlisted.contains(&p) || st.nodes[&p].sealed {
                    continue;
                }
                stack.extend(st.live_children(&p).into_iter().rev());
                out.push(st.rnode(&self.profile, &p));
            }
            out
        };
        let hook = self.list_hook.lock().clone();
        for (i, n) in nodes.into_iter().enumerate() {
            sink(n);
            if let Some(h) = &hook {
                h(i + 1);
            }
        }
        Ok(())
    }

    async fn list_dir(&self, dir: &str, sink: &mut (dyn FnMut(RNode) + Send)) -> Result<(), BErr> {
        self.enter(FakeOp::ListDir).await?;
        let nodes: Vec<RNode> = {
            let st = self.state.lock();
            // Drive searches with `trashed=false`: a folder in the bin lists as empty.
            let binned =
                self.profile.trash_flags && st.nodes.contains_key(dir) && !st.live_ancestry(dir);
            if !binned {
                st.live_dir(dir)?;
            }
            let mut v: Vec<RNode> = st
                .live_children(dir)
                .iter()
                .filter(|c| !binned && !st.nodes[*c].sealed)
                .map(|c| st.rnode(&self.profile, c))
                .collect();
            for (_, p) in st.second_parents.iter().filter(|(d, _)| d == dir) {
                if st.live(p).is_some() {
                    v.push(RNode {
                        parent: Some(dir.to_string()),
                        ..st.rnode(&self.profile, p)
                    });
                }
            }
            if st.reverse_lists {
                v.reverse();
            }
            v
        };
        nodes.into_iter().for_each(sink);
        Ok(())
    }

    /// Calls [`Backend::list_dir`] too (a call of its own in the counts).
    async fn contents(
        &self,
        dir: &str,
        sink: &mut (dyn FnMut(RNode) + Send),
    ) -> Result<Unlisted, BErr> {
        self.enter(FakeOp::Contents).await?;
        self.list_dir(dir, sink).await?;
        let st = self.state.lock();
        let mut rest = Unlisted::default();
        for c in st.live_children(dir) {
            let n = &st.nodes[&c];
            if n.sealed {
                rest.file(&crate::names::nfc(&n.name), Some(n.mtime_ms), self.now_ms());
            }
        }
        Ok(rest)
    }

    async fn find_named(&self, parent: &str, name: &str) -> Result<(Vec<RNode>, ServerTime), BErr> {
        self.enter(FakeOp::FindNamed).await?;
        let st = self.state.lock();
        st.live_dir(parent)?;
        let found = st
            .live_children(parent)
            .iter()
            .filter(|c| st.nodes[*c].name == name.as_bytes())
            .map(|c| st.rnode(&self.profile, c))
            .filter(|n: &RNode| !st.search_hidden.contains(&n.pid))
            .collect();
        Ok((found, ServerTime(self.now_ms())))
    }

    fn held(&self, nodes: Vec<Held>) {
        let pids = nodes.into_iter().map(|n| n.pid);
        self.state.lock().held.extend(pids);
    }

    async fn changes(&self, c: &Cursor) -> Result<ChangePage, BErr> {
        self.enter(FakeOp::Changes).await?;
        let (items, next, more) = {
            let mut st = self.state.lock();
            let at: usize = match c.0.parse() {
                Ok(at) if st.valid_cursor(at) => at,
                _ => return Ok(ChangePage::CursorLost),
            };
            let end = (at + st.page_size).min(st.log.len());
            let mut items: Vec<ChangeItem> = st.log[at..end].to_vec();
            if st.reorder {
                items.reverse();
            }
            if st.duplicate {
                items = items.into_iter().flat_map(|i| [i.clone(), i]).collect();
            }
            st.issued(end);
            st.change_pages += 1;
            (items, Cursor(end.to_string()), end < st.log.len())
        };
        let hold = {
            let mut holds = self.page_holds.lock();
            holds.retain(|h| !h.released.load(std::sync::atomic::Ordering::SeqCst));
            let at = holds.iter().position(|h| {
                items.iter().any(|i| match i {
                    ChangeItem::Upsert(n) => n.pid == h.pid,
                    ChangeItem::Removed { pid } => *pid == h.pid,
                })
            });
            at.map(|i| holds.remove(i))
        };
        if let Some(h) = hold {
            *h.cut.lock() = true;
            h.cut_cv.notify_all();
            h.wait_released().await;
        }
        Ok(ChangePage::Page { items, next, more })
    }

    async fn wait_change(&self, c: &Cursor, max: Duration) -> Result<(), BErr> {
        self.enter(FakeOp::WaitChange).await?;
        if !self.profile.caps.push {
            return Err(BErr::Unsupported);
        }
        let at: usize = c.0.parse().map_err(|_| BErr::CursorLost)?;
        let deadline = Instant::now() + max;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().log.len() > at {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(());
            }
        }
    }

    async fn stat(&self, pid: &str) -> Result<Option<RNode>, BErr> {
        self.enter(FakeOp::Stat).await?;
        let st = self.state.lock();
        Ok(st.nodes.contains_key(pid).then(|| RNode {
            // Drive's `trashed` covers a file whose folder (or one above) is in the trash.
            trashed: !st.live_ancestry(pid),
            ..st.rnode(&self.profile, pid)
        }))
    }

    async fn read(
        &self,
        pid: &str,
        pin: Option<&str>,
        range: Option<(u64, Option<u64>)>,
    ) -> Result<RemoteBody, BErr> {
        self.state.lock().read_log.push(FakeRead {
            pid: pid.to_string(),
            pin: pin.map(str::to_string),
            range,
        });
        self.enter(FakeOp::Read).await?;
        if let Some(e) = self.state.lock().failing_reads.get(pid).cloned() {
            return Err(e);
        }
        let lie = self.state.lock().serve_instead.get(pid).cloned();
        if let Some(d) = lie {
            return Ok(body(d));
        }
        let data = {
            let st = self.state.lock();
            let n = st.live(pid).filter(|n| !n.is_dir).ok_or(BErr::NotFound)?;
            match pin {
                Some(p) if self.profile.caps.pinned_read && p != format!("c{}", n.cver) => {
                    let rev = p.strip_prefix('c').and_then(|v| v.parse::<u64>().ok());
                    rev.and_then(|v| st.revisions.get(&(pid.to_string(), v)))
                        .cloned()
                        .ok_or(BErr::PreconditionFailed)?
                }
                _ => n.data.clone(),
            }
        };
        let data = match range {
            None => data,
            Some((first, last)) => {
                let len = data.len() as u64;
                if first >= len {
                    return Err(BErr::Fatal(format!(
                        "range {first}- not satisfiable (size {len})"
                    )));
                }
                let end = last.map_or(len, |l| (l + 1).min(len));
                data.slice(first as usize..end as usize)
            }
        };
        Ok(body(data))
    }

    async fn upload(
        &self,
        to: UploadTarget<'_>,
        src: UploadSource<'_>,
        _op: &mut OpCtx,
    ) -> Result<RNode, BErr> {
        self.enter(FakeOp::Upload).await?;
        let hold = self.marker_hold.lock().clone();
        if let Some(hold) = hold {
            let name = match &to {
                UploadTarget::New { name, .. } => name.as_bytes().to_vec(),
                UploadTarget::Replace { pid, .. } => self
                    .state
                    .lock()
                    .nodes
                    .get(*pid)
                    .map(|n| n.name.clone())
                    .unwrap_or_default(),
            };
            if name == b".mokuro-bunko.json" {
                *hold.cut.lock() = true;
                hold.cut_cv.notify_all();
                hold.wait_released().await;
            }
        }
        let mut data = load_source(src)?;
        self.mutate(FakeOp::Upload, |st, prof, now| {
            if st.mangle_uploads > 0 && !data.is_empty() {
                st.mangle_uploads -= 1;
                data = data.slice(..data.len() - 1);
            }
            st.may_write(match &to {
                UploadTarget::New { parent, .. } => parent,
                UploadTarget::Replace { pid, .. } => pid,
            })?;
            let pid = match to {
                UploadTarget::New { parent, name } => {
                    st.check_new_name(name)?;
                    st.live_dir(parent)?;
                    match st.name_taken(prof, parent, name, None) {
                        Some(existing) if st.nodes[&existing].is_dir => {
                            return Err(BErr::NameConflict);
                        }
                        Some(_) if prof.ids == Ids::Opaque => return Err(BErr::NameConflict),
                        // Another spelling holds the name (case-insensitive path ids,
                        // a local folder on NTFS or APFS): not this file's race.
                        Some(existing) if st.nodes[&existing].name != name.as_bytes() => {
                            return Err(BErr::NameConflict);
                        }
                        Some(_) if prof.caps.cas_create => return Err(BErr::PreconditionFailed),
                        Some(existing) => {
                            let freeing = st.nodes[&existing].data.len() as u64;
                            st.check_quota(data.len() as u64, freeing)?;
                            st.replace(prof, &existing, data, now)
                        }
                        None => {
                            st.check_quota(data.len() as u64, 0)?;
                            let pid = st.insert(prof, parent, name, false, data, now);
                            st.log_upsert(prof, &pid);
                            pid
                        }
                    }
                }
                UploadTarget::Replace { pid, if_cver } => {
                    if st.live(pid).is_none_or(|n| n.is_dir) {
                        return Err(BErr::NotFound);
                    }
                    st.check_cas(prof, pid, if_cver)?;
                    if st.lose_replaces > 0 {
                        st.lose_replaces -= 1;
                        return Ok(st.rnode(prof, pid));
                    }
                    if prof.replace_keeps_old {
                        st.check_quota(data.len() as u64, 0)?;
                        let n = st.nodes[pid].clone();
                        let parent = n.parent.unwrap_or_default();
                        let name = String::from_utf8_lossy(&n.name).into_owned();
                        let new = st.insert(prof, &parent, &name, false, data, now);
                        st.log_upsert(prof, &new);
                        new
                    } else {
                        st.check_quota(data.len() as u64, st.nodes[pid].data.len() as u64)?;
                        st.replace(prof, pid, data, now)
                    }
                }
            };
            let name = String::from_utf8_lossy(&st.nodes[&pid].name).into_owned();
            st.upload_log.push(name);
            Ok(st.rnode(prof, &pid))
        })
    }

    async fn accepts_name(&self, name: &str, _at_root: bool) -> Result<(), BErr> {
        // No request: no latency, no throttling.
        let mut st = self.state.lock();
        *st.calls.entry(FakeOp::AcceptsName).or_default() += 1;
        if let Some(e) = st
            .fail
            .get_mut(&FakeOp::AcceptsName)
            .and_then(VecDeque::pop_front)
        {
            return Err(e);
        }
        st.check_new_name(name)
    }

    async fn removable(&self, _pid: &str) -> Result<(), BErr> {
        // No request, as with a name.
        let mut st = self.state.lock();
        *st.calls.entry(FakeOp::Removable).or_default() += 1;
        let fail = st.fail.get_mut(&FakeOp::Removable);
        fail.and_then(VecDeque::pop_front).map_or(Ok(()), Err)
    }

    async fn mkdir(&self, parent: &str, name: &str, _op: &OpCtx) -> Result<RNode, BErr> {
        self.enter(FakeOp::Mkdir).await?;
        self.mutate(FakeOp::Mkdir, |st, prof, now| {
            st.check_new_name(name)?;
            st.live_dir(parent)?;
            if st.name_taken(prof, parent, name, None).is_some() {
                return Err(BErr::NameConflict);
            }
            let pid = st.insert(prof, parent, name, true, Bytes::new(), now);
            st.log_upsert(prof, &pid);
            Ok(st.rnode(prof, &pid))
        })
    }

    async fn update(
        &self,
        pid: &str,
        parent: Option<&str>,
        name: Option<&str>,
        if_cver: Option<&str>,
    ) -> Result<RNode, BErr> {
        self.enter(FakeOp::Update).await?;
        self.mutate(FakeOp::Update, |st, prof, _now| {
            let n = st.live(pid).ok_or(BErr::NotFound)?;
            let new_parent = parent
                .map(str::to_string)
                .or_else(|| n.parent.clone())
                .ok_or(BErr::Unsupported)?;
            let new_name = name
                .map(str::to_string)
                .unwrap_or_else(|| String::from_utf8_lossy(&n.name).into_owned());
            if new_name.as_bytes() != n.name {
                st.check_new_name(&new_name)?;
            }
            // Whether Drive takes a move into a folder in the bin is not known: here it does.
            if !(prof.trash_flags && st.nodes.get(&new_parent).is_some_and(|d| d.is_dir)) {
                st.live_dir(&new_parent)?;
            }
            st.check_cas(prof, pid, if_cver)?;
            if st.is_ancestor_or_self(pid, &new_parent) {
                return Err(BErr::Fatal("move into itself".into()));
            }
            if st
                .name_taken(prof, &new_parent, &new_name, Some(pid))
                .is_some()
            {
                return Err(BErr::NameConflict);
            }
            let pid = st.move_node(prof, pid, &new_parent, &new_name);
            Ok(st.rnode(prof, &pid))
        })
    }

    async fn copy(&self, pid: &str, parent: &str, name: &str) -> Result<RNode, BErr> {
        self.enter(FakeOp::Copy).await?;
        if !self.profile.caps.server_copy {
            return Err(BErr::Unsupported);
        }
        self.mutate(FakeOp::Copy, |st, prof, now| {
            let data = match st.live(pid) {
                Some(n) if n.is_dir => return Err(BErr::Unsupported),
                Some(n) => n.data.clone(),
                None => return Err(BErr::NotFound),
            };
            st.check_new_name(name)?;
            st.live_dir(parent)?;
            if st.name_taken(prof, parent, name, None).is_some() {
                return Err(BErr::NameConflict);
            }
            st.check_quota(data.len() as u64, 0)?;
            let new = st.insert(prof, parent, name, false, data, now);
            st.log_upsert(prof, &new);
            Ok(st.rnode(prof, &new))
        })
    }

    async fn trash(&self, pid: &str, if_cver: Option<&str>) -> Result<(), BErr> {
        self.enter(FakeOp::Trash).await?;
        self.mutate(FakeOp::Trash, |st, prof, _now| {
            st.live(pid).ok_or(BErr::NotFound)?;
            st.may_write(pid)?;
            st.check_cas(prof, pid, if_cver)?;
            st.trash(prof, pid);
            st.trashed_log.push(pid.to_string());
            Ok(())
        })
    }

    async fn delete_permanent(&self, pid: &str) -> Result<(), BErr> {
        self.enter(FakeOp::DeletePermanent).await?;
        self.mutate(FakeOp::DeletePermanent, |st, _prof, _now| {
            if !st.nodes.contains_key(pid) {
                return Err(BErr::NotFound);
            }
            st.may_write(pid)?;
            st.remove_subtree(pid);
            st.deleted_log.push(pid.to_string());
            Ok(())
        })
    }

    async fn quota(&self) -> Result<Option<bunko_store::Capacity>, BErr> {
        self.enter(FakeOp::Quota).await?;
        let st = self.state.lock();
        Ok(st.quota.map(|total| bunko_store::Capacity {
            total,
            available: total.saturating_sub(st.used()),
        }))
    }
}
