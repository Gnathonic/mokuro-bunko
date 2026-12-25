//! Where the library lives (0.8 design §1, §5.1, §11): on this disk, or in a cloud
//! folder behind a `bunko_remote::RemoteStore`.
//!
//! [`open_library_store`] builds the store `storage.library` names and returns it
//! mounted at its synthetic root `<base>/cloud/<store-id>/library` (D2), which never
//! exists on disk: every library access in the server goes through the mount. The
//! store id is `sha256(provider ‖ pairing ‖ account_id ‖ folder)[..16]` (§5.1); its
//! local state (index, caches, spool) lives in `<base>/cloud/<store-id>/`.
//!
//! * **webdav**: the URL and user from config; the password from
//!   `MOKURO_WEBDAV_PASSWORD_FILE` or the credentials file. The account id is
//!   `user@url`.
//! * **gdrive / onedrive**: the sign-in from the credentials file
//!   (`<base>/cloud/credentials.json`). The entry whose own store id matches the
//!   configured provider, pairing and folder is used; its `account_id` is part of the id.
//! * **mega**: the session on file (`mega_session`, from `library connect mega`);
//!   the password is never stored, so a lapsed session means a new sign-in.
//! * **folder**: `storage.library.path`, a folder on this computer opened exactly like
//!   a cloud folder (the folder plays the role Drive's `mokuro-reader` folder plays).
//!   The account id is the path ([`bunko_remote::folder::account_id`]); its
//!   credentials entry holds no secret and is written when missing ([`folder`]).
//!
//! A storage that is away when Bunko starts changes nothing about the library: its store is
//! opened as the index has it, and the change feed goes on by itself once the storage
//! answers. The start waits [`START_WAIT`] at most for that first answer.
//!
//! A cloud library that cannot be opened (not signed in, a refused password, the pairing
//! changed) is not a startup failure either: an [`UnconnectedStore`] is mounted instead, the
//! server runs with an empty library, and the admin panel reports why
//! ([`StoreHandle::status_json`]).
//!
//! With the `testing` feature, [`testing::register`] hands a `FakeBackend` to the next
//! server opened over a storage base path, whatever cloud backend its config names.

pub mod case_merge;
pub mod connect;
mod control;
pub mod disconnect;
pub mod doctor;
pub mod folder;
pub mod folder_look;
pub mod hooks;
mod unconnected;

pub mod test_cloud;
#[cfg(feature = "testing")]
pub mod testing;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bunko_core::config::{GoogleProject, LibraryBackend, LibraryConfig};
use bunko_core::names::fold_name;
use bunko_core::{Config, StorageLayout};
use bunko_remote::{
    BErr, Backend, CacheStats, CloudHooks, EngineState, RemoteStore, RemoteStoreConfig,
};
use bunko_store::{Health, LibraryStore, MountGuard};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub use case_merge::ServerCaseMergePolicy;
pub use control::{StorageControl, storage_problems};
pub use hooks::ServerCloudHooks;
pub use unconnected::UnconnectedStore;

/// `MOKURO_WEBDAV_PASSWORD_FILE`: a file holding the WebDAV password (§11).
pub const WEBDAV_PASSWORD_FILE_ENV: &str = "MOKURO_WEBDAV_PASSWORD_FILE";

/// The store id of §5.1: the first 16 hex digits of
/// `sha256(provider ‖ pairing ‖ account_id ‖ folder)`, fields NUL-separated.
pub fn store_id(provider: &str, pairing: &str, account_id: &str, folder: &str) -> String {
    let mut h = Sha256::new();
    for (i, part) in [provider, pairing, account_id, folder].iter().enumerate() {
        if i > 0 {
            h.update([0u8]);
        }
        h.update(part.as_bytes());
    }
    hex::encode(h.finalize())[..16].to_string()
}

/// `id` has the shape [`store_id`] gives: 16 lowercase hex digits. Checked before any
/// path is built from an id (a credentials file, a request), so `<base>/cloud/<id>` is
/// always one plain directory name.
pub fn is_store_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The Google pairing part of the store id (D25): `release`, `beta`, or
/// `custom:<client_id>` (the Desktop override's id, else the device override's). Empty
/// for every other provider.
pub fn pairing_of(lib: &LibraryConfig) -> String {
    if lib.backend != LibraryBackend::GDrive {
        return String::new();
    }
    let o = &lib.oauth.google;
    if lib.google_project == GoogleProject::Custom || o.any() {
        let id = o
            .client_id
            .as_deref()
            .or(o.device_client_id.as_deref())
            .unwrap_or("");
        return format!("custom:{id}");
    }
    lib.google_project.as_str().to_string()
}

/// The provider defaults of the poll cadence (§5.3), overridden by `storage.library.poll`.
fn poll_intervals(lib: &LibraryConfig) -> (Duration, Duration) {
    let (active, idle) = match lib.backend {
        LibraryBackend::GDrive => (30, 300),
        LibraryBackend::Local
        | LibraryBackend::OneDrive
        | LibraryBackend::Mega
        | LibraryBackend::WebDav
        | LibraryBackend::Folder => (60, 300),
    };
    (
        Duration::from_secs(u64::from(lib.poll.active_s.unwrap_or(active).max(1))),
        Duration::from_secs(u64::from(lib.poll.idle_s.unwrap_or(idle).max(1))),
    )
}

/// What the admin panel and `library status` show of a running cloud store.
pub trait CloudStore: Send + Sync {
    fn health(&self) -> Health;
    fn engine_state(&self) -> EngineState;
    /// The last error the change feed got from the storage, until it answers again.
    fn feed_failing(&self) -> Option<String>;
    /// The change feed's poll cadence now (§5.3).
    fn poll_cadence(&self) -> bunko_remote::PollCadence;
    fn cache_stats(&self) -> CacheStats;
    /// `index.sqlite`: its size, unused part, upkeep.
    fn index_stats(&self) -> bunko_remote::upkeep::IndexStats;
    /// The store's disk: free space, the floor, ok / low / full, each part's bytes
    /// against its budget.
    fn disk_report(&self) -> bunko_remote::room::DiskReport;
    /// Block (a content-kind call: never from inside an async task) until the change
    /// feed is steady; false on timeout.
    fn wait_steady(&self, timeout: Duration) -> bool;
    /// The same for the first sync of this run: the index is whole, though the feed may
    /// hold removals back.
    fn wait_synced(&self, timeout: Duration) -> bool;
    fn set_hooks(&self, hooks: Arc<dyn CloudHooks>);
    /// The OCR queue the store's series-file sink writes from (queue file v2 §6).
    fn set_series_queue_source(&self, src: Arc<dyn bunko_remote::SeriesQueueSource>);
    /// The series-file sink's status (`{"state": "off"}` with `status_files` off).
    fn series_queue_status(&self) -> Value;
    /// Every op in the outbox.
    fn outbox(&self) -> Vec<bunko_remote::outbox::OpSummary>;
    /// Unresolved conflict rows `(kind, path, detail)`.
    fn conflicts(&self) -> Vec<(String, String, String)>;
    /// Submission rows `(path, cver, state)`.
    fn submissions(&self) -> Vec<(String, String, String)>;
    /// Block until no op waits to commit; false on timeout.
    fn wait_outbox_idle(&self, timeout: Duration) -> bool;
    /// Copy the owed results' bytes to a folder (Disconnect → Export).
    fn export_outbox(&self, to: &Path) -> io::Result<Vec<PathBuf>>;
    /// Write `released` into the marker (Disconnect step 2).
    fn release_lease(&self, timeout: Duration) -> io::Result<bool>;
    /// The lease's latest event (`None`: no lease runs yet).
    fn lease_event(&self) -> Option<bunko_remote::status::LeaseEvent>;
    /// Why this Bunko may write nothing: the library did not take its marker.
    fn claim_refused(&self) -> Option<String>;
    /// Why this Bunko may write nothing: it could not read who uses the library.
    fn claim_unread(&self) -> Option<String>;
    /// The other Bunko whose expired marker this one's last claim replaced (§9.2).
    fn lease_replaced(&self) -> Option<bunko_remote::status::Marker>;
    /// The instance the admin left the library to ("Leave it to …"), if any.
    fn lease_left_to(&self) -> Option<String>;
    /// Remember (or forget) the instance the admin left the library to.
    fn set_lease_left_to(&self, instance_id: Option<&str>) -> io::Result<()>;
    /// The lease's persisted state (our epoch, when it was last confirmed).
    fn lease_record(&self) -> Option<bunko_remote::status::LeaseRecord>;
    /// The admin's Take over (blocking).
    fn take_over(&self, timeout: Duration) -> io::Result<()>;
    /// The provider's storage quota (one call).
    fn quota(&self, timeout: Duration) -> io::Result<Option<bunko_store::Capacity>>;
    /// This install's id.
    fn instance_id(&self) -> String;
    /// Install the server's case-merge policy (§5.9): merges may run from now on.
    fn set_case_merge_policy(&self, p: Arc<dyn bunko_remote::CaseMergePolicy>);
    /// Unresolved conflicts with their ids (and a blocked merge's two sides).
    fn conflict_rows(&self) -> Vec<bunko_remote::Conflict>;
    /// "Keep this copy" / "Keep that copy" of a `case-merge-blocked` conflict.
    fn resolve_conflict(&self, id: i64, choice: bunko_remote::ResolveChoice) -> io::Result<String>;
    /// The latest case merges, newest first.
    fn recent_merges(&self) -> Vec<bunko_remote::MergeRecord>;
    /// First adoption (§9.4) is done: every `series.json`'s facts were handed over.
    fn adopted(&self) -> bool;
}

impl<B: Backend> CloudStore for RemoteStore<B> {
    fn health(&self) -> Health {
        LibraryStore::health(self)
    }
    fn engine_state(&self) -> EngineState {
        RemoteStore::engine_state(self)
    }
    fn feed_failing(&self) -> Option<String> {
        self.feed().failing()
    }
    fn poll_cadence(&self) -> bunko_remote::PollCadence {
        RemoteStore::poll_cadence(self)
    }
    fn cache_stats(&self) -> CacheStats {
        RemoteStore::cache_stats(self)
    }
    fn index_stats(&self) -> bunko_remote::upkeep::IndexStats {
        RemoteStore::index_stats(self)
    }
    fn disk_report(&self) -> bunko_remote::room::DiskReport {
        RemoteStore::disk_report(self)
    }
    fn wait_steady(&self, timeout: Duration) -> bool {
        RemoteStore::wait_steady(self, timeout)
    }
    fn wait_synced(&self, timeout: Duration) -> bool {
        RemoteStore::wait_synced(self, timeout)
    }
    fn set_hooks(&self, hooks: Arc<dyn CloudHooks>) {
        RemoteStore::set_hooks(self, hooks)
    }
    fn set_series_queue_source(&self, src: Arc<dyn bunko_remote::SeriesQueueSource>) {
        RemoteStore::set_series_queue_source(self, src)
    }
    fn series_queue_status(&self) -> Value {
        match self.series_queue() {
            Some(sink) => sink.status_json(),
            None => json!({"state": "off"}),
        }
    }
    fn outbox(&self) -> Vec<bunko_remote::outbox::OpSummary> {
        RemoteStore::outbox(self)
    }
    fn conflicts(&self) -> Vec<(String, String, String)> {
        RemoteStore::conflicts(self)
    }
    fn submissions(&self) -> Vec<(String, String, String)> {
        RemoteStore::submissions(self)
    }
    fn wait_outbox_idle(&self, timeout: Duration) -> bool {
        RemoteStore::wait_outbox_idle(self, timeout)
    }
    fn export_outbox(&self, to: &Path) -> io::Result<Vec<PathBuf>> {
        RemoteStore::export_outbox(self, to)
    }
    fn release_lease(&self, timeout: Duration) -> io::Result<bool> {
        RemoteStore::release_lease(self, timeout)
    }
    fn lease_event(&self) -> Option<bunko_remote::status::LeaseEvent> {
        self.lease().map(|l| l.event())
    }
    fn claim_refused(&self) -> Option<String> {
        RemoteStore::claim_refused(self)
    }
    fn claim_unread(&self) -> Option<String> {
        RemoteStore::claim_unread(self)
    }
    fn lease_replaced(&self) -> Option<bunko_remote::status::Marker> {
        self.lease().and_then(|l| l.fence().replaced())
    }
    fn lease_left_to(&self) -> Option<String> {
        RemoteStore::lease_left_to(self)
    }
    fn set_lease_left_to(&self, instance_id: Option<&str>) -> io::Result<()> {
        RemoteStore::set_lease_left_to(self, instance_id)
    }
    fn lease_record(&self) -> Option<bunko_remote::status::LeaseRecord> {
        self.lease().map(|l| l.fence().record())
    }
    fn take_over(&self, timeout: Duration) -> io::Result<()> {
        RemoteStore::take_over_lease(self, timeout)
    }
    fn adopted(&self) -> bool {
        RemoteStore::adopted(self)
    }
    fn quota(&self, timeout: Duration) -> io::Result<Option<bunko_store::Capacity>> {
        RemoteStore::quota(self, timeout)
    }
    fn instance_id(&self) -> String {
        RemoteStore::instance_id(self).to_string()
    }
    fn set_case_merge_policy(&self, p: Arc<dyn bunko_remote::CaseMergePolicy>) {
        RemoteStore::set_case_merge_policy(self, p)
    }
    fn conflict_rows(&self) -> Vec<bunko_remote::Conflict> {
        RemoteStore::conflict_rows(self)
    }
    fn resolve_conflict(&self, id: i64, choice: bunko_remote::ResolveChoice) -> io::Result<String> {
        RemoteStore::resolve_conflict(self, id, choice)
    }
    fn recent_merges(&self) -> Vec<bunko_remote::MergeRecord> {
        RemoteStore::recent_merges(self)
    }
}

/// Keeps the runtime a driver connected on alive (its pooled connections run there),
/// and shuts it down without waiting when the store goes.
struct ConnectRuntime(Option<tokio::runtime::Runtime>);

impl Drop for ConnectRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

/// The opened cloud library: what it is, and the running store (or why there is none).
pub struct StoreHandle {
    pub backend: LibraryBackend,
    pub folder: String,
    /// `None` until a store could be identified (no sign-in yet).
    pub store_id: Option<String>,
    /// The synthetic library root the store is mounted at.
    pub root: PathBuf,
    /// The account's display label (never a secret).
    pub account: Option<String>,
    /// The Google pairing (D25); `None` for other providers.
    pub pairing: Option<String>,
    /// A folder library's folder (`storage.library.path`, as the store id names it).
    pub path: Option<PathBuf>,
    store: Option<Arc<dyn CloudStore>>,
    /// Why there is no store.
    problem: Option<String>,
    /// D25: the configured Google pairing differs from the connected store's
    /// (configured, connected); held with `storage-auth` until Disconnect.
    pub pairing_change: Option<(String, String)>,
    /// `<base>/cloud`.
    pub cloud_dir: PathBuf,
    /// When the feed was last seen in sync (sampled by every status read).
    synced_at: parking_lot::Mutex<Option<std::time::SystemTime>>,
    /// The provider quota, asked at most every [`QUOTA_EVERY`].
    quota: parking_lot::Mutex<Option<(std::time::Instant, Value)>>,
    #[cfg(feature = "testing")]
    fake: Option<Arc<RemoteStore<bunko_remote::fake::FakeBackend>>>,
    #[cfg(feature = "testing")]
    folder_store: Option<Arc<RemoteStore<bunko_remote::folder::FolderBackend>>>,
    // Last: the store (and its runtime) goes first.
    _connect_rt: Option<ConnectRuntime>,
}

/// How often the admin status asks the provider for its quota.
pub const QUOTA_EVERY: Duration = Duration::from_secs(600);

impl StoreHandle {
    fn unconnected(lib: &LibraryConfig, root: PathBuf, problem: String) -> StoreHandle {
        tracing::warn!(
            "[STORAGE] The {} library is not connected: {problem}",
            lib.backend.as_str()
        );
        StoreHandle {
            backend: lib.backend,
            folder: lib.folder.clone(),
            store_id: None,
            root,
            account: None,
            pairing: (lib.backend == LibraryBackend::GDrive).then(|| pairing_of(lib)),
            path: folder_path(lib),
            store: None,
            problem: Some(problem),
            pairing_change: None,
            cloud_dir: PathBuf::new(),
            synced_at: parking_lot::Mutex::new(None),
            quota: parking_lot::Mutex::new(None),
            #[cfg(feature = "testing")]
            fake: None,
            #[cfg(feature = "testing")]
            folder_store: None,
            _connect_rt: None,
        }
    }

    /// A store runs (it may still be syncing, offline or need a new sign-in).
    pub fn connected(&self) -> bool {
        self.store.is_some()
    }

    /// The connected store's instance id (the lease marker's), if a store runs.
    pub fn instance_id(&self) -> Option<String> {
        self.store.as_ref().map(|s| s.instance_id())
    }

    /// First adoption is done (true without a store: there is nothing to adopt).
    pub fn adopted(&self) -> bool {
        self.store.as_ref().is_none_or(|s| s.adopted())
    }

    /// Why no store runs, if none does.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    pub fn health(&self) -> Health {
        match &self.store {
            Some(s) => s.health(),
            None => Health::NeedsReauth,
        }
    }

    pub fn engine_state(&self) -> Option<EngineState> {
        self.store.as_ref().map(|s| s.engine_state())
    }

    /// Block until the feed is steady (true at once without a store: there is nothing
    /// to wait for). Never call from inside an async task.
    pub fn wait_steady(&self, timeout: Duration) -> bool {
        match &self.store {
            Some(s) => s.wait_steady(timeout),
            None => true,
        }
    }

    /// Block until the first sync of this run is over (true at once without a store).
    /// Removals held back since the last run do not keep it waiting: the index is whole.
    /// Never call from inside an async task.
    pub fn wait_synced(&self, timeout: Duration) -> bool {
        match &self.store {
            Some(s) => s.wait_synced(timeout),
            None => true,
        }
    }

    /// The OCR queue the store's series-file sink writes from (queue file v2 §6);
    /// nothing without a store.
    pub fn set_series_queue_source(&self, src: Arc<dyn bunko_remote::SeriesQueueSource>) {
        if let Some(s) = &self.store {
            s.set_series_queue_source(src);
        }
    }

    /// Install the server's cloud hooks (D20).
    pub fn set_hooks(&self, hooks: Arc<dyn CloudHooks>) {
        if let Some(s) = &self.store {
            s.set_hooks(hooks);
        }
    }

    /// Install the server's case-merge policy (§5.9).
    pub fn set_case_merge_policy(&self, p: Arc<dyn bunko_remote::CaseMergePolicy>) {
        if let Some(s) = &self.store {
            s.set_case_merge_policy(p);
        }
    }

    /// "Keep this copy" / "Keep that copy" (§5.9) of conflict `id`: the other side goes
    /// to the provider trash through a merge journal group.
    pub fn resolve_conflict(
        &self,
        id: i64,
        choice: bunko_remote::ResolveChoice,
    ) -> io::Result<String> {
        match &self.store {
            Some(s) => s.resolve_conflict(id, choice),
            None => Err(io::Error::other("the library is not connected")),
        }
    }

    /// The test fake behind this store (feature `testing`).
    #[cfg(feature = "testing")]
    pub fn fake_store(&self) -> Option<&Arc<RemoteStore<bunko_remote::fake::FakeBackend>>> {
        self.fake.as_ref()
    }

    /// A folder library's store (feature `testing`): its outbox, failpoints and feed.
    #[cfg(feature = "testing")]
    pub fn folder_store(&self) -> Option<&Arc<RemoteStore<bunko_remote::folder::FolderBackend>>> {
        self.folder_store.as_ref()
    }

    /// The admin status's `library.storage` block (§11): what the store is, its
    /// health and sync, caches, the outbox, conflicts, the lease, the provider quota,
    /// the series queue files' sink (`series_queue`: why it writes nothing yet, the
    /// files it wrote, its backlog) and the `problems[]` of kinds `storage-*`. Never a
    /// secret.
    pub fn status_json(&self) -> Value {
        let (engine, progress) = match self.engine_state() {
            None => ("unconnected".to_string(), Value::Null),
            Some(e) => engine_json(&e),
        };
        let health = self.health();
        let now = std::time::SystemTime::now();
        if self.store.is_some() && health == Health::Online && engine == "steady" {
            *self.synced_at.lock() = Some(now);
        }
        let synced_at = *self.synced_at.lock();
        let cache = self.store.as_ref().map(|s| {
            let c = s.cache_stats();
            json!({
                "blobs": c.blobs,
                "blob_bytes": c.blob_bytes,
                "zipdirs": c.zipdirs,
                "zipdir_bytes": c.zipdir_bytes,
                "blocks": c.blocks,
                "block_bytes": c.block_bytes,
                "spools": c.spools,
                "spool_bytes": c.spool_bytes,
            })
        });
        let index = self.store.as_ref().map(|s| index_json(&s.index_stats()));
        let disk_report = self.store.as_ref().map(|s| s.disk_report());
        let disk = disk_report.as_ref().map(disk_json);
        let poll = self.store.as_ref().map(|s| poll_json(&s.poll_cadence()));
        let outbox = self.store.as_ref().map(|s| outbox_json(&s.outbox()));
        let series_queue = self.store.as_ref().map(|s| s.series_queue_status());
        let conflicts: Vec<Value> = self
            .store
            .as_ref()
            .map(|s| s.conflict_rows())
            .unwrap_or_default()
            .into_iter()
            .map(|c| {
                // A blocked case merge offers "Keep this copy" / "Keep that copy".
                let resolvable = c.kind == "case-merge-blocked" && !c.this.is_empty();
                // The file names as the merge compares them, for the page's question.
                let folded = |paths: &[String]| -> Vec<String> {
                    let name = |p: &String| fold_name(p.rsplit('/').next().unwrap_or(p));
                    paths.iter().map(name).collect()
                };
                json!({"id": c.id, "kind": c.kind, "path": c.path, "detail": c.detail,
                       "first_seen": c.first_seen, "this": c.this, "that": c.that,
                       "this_names": folded(&c.this), "that_names": folded(&c.that),
                       "resolvable": resolvable})
            })
            .collect();
        let merges: Vec<Value> = self
            .store
            .as_ref()
            .map(|s| s.recent_merges())
            .unwrap_or_default()
            .into_iter()
            .take(20)
            .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
            .collect();
        let submissions = self.store.as_ref().map(|s| {
            let rows = s.submissions();
            let waiting = rows
                .iter()
                .filter(|(_, _, st)| !matches!(st.as_str(), "applied" | "refused"))
                .count();
            json!({"total": rows.len(), "waiting": waiting})
        });
        let lease = self.store.as_ref().map(|s| {
            lease_json(
                s.lease_event(),
                s.lease_record(),
                LeaseOurs {
                    instance_id: &s.instance_id(),
                    instance_name: &instance_name(),
                    left_to: s.lease_left_to().as_deref(),
                    replaced: s.lease_replaced().as_ref(),
                },
            )
        });
        // Why the held uploads wait, when it is the library as a whole that holds them,
        // and whether the Uploads card needs the admin (`attention`).
        let outbox = match (outbox, &self.store, &submissions) {
            (Some(mut ob), Some(s), Some(sub)) => {
                let held = ob["held"].as_u64().unwrap_or(0) > 0;
                ob["attention"] = json!(outbox_needs_attention(
                    conflicts.len(),
                    ob["held"].as_u64().unwrap_or(0),
                    ob["failed"].as_u64().unwrap_or(0),
                    held_while_starting(self.adopted(), s.lease_event()),
                ));
                let why = held_because(
                    self.adopted(),
                    (
                        sub["waiting"].as_u64().unwrap_or(0),
                        sub["total"].as_u64().unwrap_or(0),
                    ),
                    s.lease_event(),
                );
                if let (true, Some(why)) = (held, why) {
                    ob["held_because"] = json!(why);
                }
                Some(ob)
            }
            (ob, _, _) => ob,
        };
        let problems = storage_problems(self, &health, conflicts.len(), disk_report.as_ref());
        json!({
            "backend": self.backend.as_str(),
            "provider": connect::provider_name(self.backend),
            "folder": self.folder,
            "store_id": self.store_id,
            "account": self.account,
            "pairing": self.pairing,
            "pairing_label": self.pairing.as_deref().map(connect::pairing_label),
            "path": self.path,
            "pairing_change": self.pairing_change.as_ref().map(|(configured, connected)| json!({
                "configured": configured, "connected": connected,
            })),
            "connected": self.connected(),
            "problem": self.problem,
            "health": health_json(&health),
            "engine": engine,
            "adopted": self.adopted(),
            "sync": progress,
            "poll": poll,
            "synced_at": synced_at.map(unix_s),
            "cache": cache,
            "index": index,
            "disk": disk,
            "outbox": outbox,
            "conflicts": conflicts,
            "recent_merges": merges,
            "submissions": submissions,
            "lease": lease,
            "quota": self.quota_json(),
            "series_queue": series_queue,
            "problems": problems,
        })
    }

    /// The provider's quota, asked at most every [`QUOTA_EVERY`] (`null` until then,
    /// or when the provider reports none).
    fn quota_json(&self) -> Value {
        let Some(store) = &self.store else {
            return Value::Null;
        };
        if let Some((at, v)) = &*self.quota.lock()
            && at.elapsed() < QUOTA_EVERY
        {
            return v.clone();
        }
        let v = match store.quota(Duration::from_secs(10)) {
            Ok(Some(c)) => json!({"total": c.total, "available": c.available,
                "used": c.total.saturating_sub(c.available)}),
            Ok(None) => Value::Null,
            Err(e) => json!({"error": e.to_string()}),
        };
        *self.quota.lock() = Some((std::time::Instant::now(), v.clone()));
        v
    }

    /// The admin's Take over (§9.2).
    pub fn take_over(&self) -> io::Result<()> {
        match &self.store {
            Some(s) => s.take_over(Duration::from_secs(60)),
            None => Err(io::Error::other("the library is not connected")),
        }
    }

    /// "Leave it to {name}": do not ask about that Bunko again while it holds the
    /// library. This one still takes the library by itself once that one quits or its
    /// marker runs out.
    pub fn leave_lease_to(&self, instance_id: &str) -> io::Result<()> {
        match &self.store {
            Some(s) => s.set_lease_left_to(Some(instance_id)),
            None => Err(io::Error::other("the library is not connected")),
        }
    }
}

fn unix_s(t: std::time::SystemTime) -> f64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The outbox as the Storage panel shows it: counts by state, the oldest op still
/// owed, the last error, the held and failed ops.
fn outbox_json(ops: &[bunko_remote::outbox::OpSummary]) -> Value {
    use bunko_remote::outbox::OpSummary;
    let owed: Vec<&OpSummary> = ops
        .iter()
        .filter(|o| {
            matches!(
                o.state,
                "PREPARED" | "STAGED" | "HELD" | "PREFLIGHT" | "UPLOADING" | "FAILED"
            )
        })
        .collect();
    let count = |st: &str| ops.iter().filter(|o| o.state == st).count();
    let op = |o: &OpSummary| {
        json!({"id": o.id, "kind": o.kind, "path": o.dest, "state": o.state,
               "attempts": o.attempts, "last_error": o.last_error, "origin": o.origin})
    };
    let last_error = owed.iter().rev().find_map(|o| o.last_error.clone());
    json!({
        "owed": owed.len(),
        "uploading": count("UPLOADING") + count("PREFLIGHT"),
        "held": count("HELD"),
        "failed": count("FAILED"),
        "oldest": owed.iter().min_by_key(|o| o.id).map(|o| op(o)),
        "last_error": last_error,
        "owed_ops": owed.iter().take(50).map(|o| op(o)).collect::<Vec<_>>(),
        "held_ops": ops.iter().filter(|o| o.state == "HELD").take(20).map(op).collect::<Vec<_>>(),
        "failed_ops": ops.iter().filter(|o| o.state == "FAILED").take(20).map(op).collect::<Vec<_>>(),
    })
}

/// Why nothing reaches the cloud library yet, while that is so for every upload (§5.3:
/// the series.json files are read, then this Bunko claims the library, then it writes).
/// `None` once this Bunko holds the library: an upload still held then waits for the
/// earlier ones of its series.
fn held_because(
    adopted: bool,
    (waiting, total): (u64, u64),
    lease: Option<bunko_remote::status::LeaseEvent>,
) -> Option<String> {
    use bunko_remote::status::LeaseEvent;
    if !adopted {
        return Some(format!(
            "Nothing is written to the library before its series.json files are read \
             ({waiting} of {total} still to read) and this Bunko has claimed it."
        ));
    }
    match lease {
        None => Some(
            "Nothing is written to the library before this Bunko has claimed it: the claim \
             starts once the library's first sync is done."
                .into(),
        ),
        Some(LeaseEvent::Claiming) => {
            Some("This Bunko is claiming the library: nothing is written to it until then.".into())
        }
        Some(LeaseEvent::Standby { .. } | LeaseEvent::Lost { .. }) => {
            Some("Another Bunko manages this library: nothing is written to it from here.".into())
        }
        Some(LeaseEvent::Released) => {
            Some("This Bunko released the library: nothing is written to it.".into())
        }
        Some(LeaseEvent::Acquired | LeaseEvent::HeartbeatFailed { .. }) => None,
    }
}

/// Uploads held while this Bunko first reads the library and claims it: they wait as
/// they should (every upload does until then), nothing the admin has to do.
fn held_while_starting(adopted: bool, lease: Option<bunko_remote::status::LeaseEvent>) -> bool {
    use bunko_remote::status::LeaseEvent;
    !adopted || matches!(lease, None | Some(LeaseEvent::Claiming))
}

/// Whether the Library tab's "Uploads, caches and conflicts" card needs the admin: a
/// conflict, a failed upload, or a held one that is not only waiting for the library's
/// first claim (`starting`, [`held_while_starting`]).
fn outbox_needs_attention(conflicts: usize, held: u64, failed: u64, starting: bool) -> bool {
    conflicts > 0 || failed > 0 || (held > 0 && !starting)
}

/// What the lease card needs to know about this Bunko besides the lease event.
struct LeaseOurs<'a> {
    instance_id: &'a str,
    /// This computer's name, as this Bunko writes it into its marker.
    instance_name: &'a str,
    /// The instance the admin left the library to ("Leave it to …"): not asked again.
    left_to: Option<&'a str>,
    /// The other Bunko whose expired marker this one's last claim replaced.
    replaced: Option<&'a bunko_remote::status::Marker>,
}

/// Who the other Bunko seems to be, for the question's wording: `own-copy` (this
/// install's id with a run it never recorded: a restored backup or a copied data
/// folder), `earlier-install` (this computer's name: a reinstall), or `other`.
fn other_kind(m: &bunko_remote::status::Marker, ours: &LeaseOurs) -> &'static str {
    if m.instance_id == ours.instance_id {
        "own-copy"
    } else if !m.instance_name.is_empty() && m.instance_name == ours.instance_name {
        "earlier-install"
    } else {
        "other"
    }
}

/// The lease as the Storage panel shows it (holder, epoch, last seen). While another
/// Bunko holds it, `ask` says whether to ask the admin which one should look after the
/// library (false once they left it to that one), and `kind` how to word it.
fn lease_json(
    ev: Option<bunko_remote::status::LeaseEvent>,
    record: Option<bunko_remote::status::LeaseRecord>,
    ours: LeaseOurs,
) -> Value {
    use bunko_remote::status::LeaseEvent;
    let holder = |m: &bunko_remote::status::Marker| {
        json!({
            "instance_id": m.instance_id,
            "name": m.instance_name,
            "epoch": m.epoch,
            "last_seen": m.heartbeat_at,
            "claimed_at": m.claimed_at,
            "version": m.bunko_version,
            "ours": m.instance_id == ours.instance_id,
        })
    };
    let other = |state: &str, m: &bunko_remote::status::Marker| {
        json!({"state": state, "can_take_over": true, "holder": holder(m),
            "kind": other_kind(m, &ours),
            "ask": ours.left_to != Some(m.instance_id.as_str())})
    };
    match ev {
        None => json!({"state": "not-started", "can_take_over": false}),
        // The first sync is done and this Bunko is writing its marker.
        Some(LeaseEvent::Claiming) => json!({"state": "claiming", "can_take_over": false}),
        // Held: our own marker's epoch, and when the lease was last confirmed (claim
        // or heartbeat); the Bunko whose expired marker the claim replaced, if any.
        Some(LeaseEvent::Acquired) => json!({"state": "held", "can_take_over": false,
            "holder": {"instance_id": ours.instance_id, "ours": true,
                "epoch": record.as_ref().map(|r| r.lease_epoch),
                "last_seen": record.and_then(|r| r.lease_ok_at)
                    .map(bunko_remote::status::format_iso_ms)},
            "took_over_from": ours.replaced.map(|m| json!({
                "name": m.instance_name, "instance_id": m.instance_id,
                "last_seen": m.heartbeat_at}))}),
        Some(LeaseEvent::Standby { holder: m }) => other("standby", &m),
        // Another Bunko took the library over: it stays theirs while their marker is
        // fresh (this one never claims it back by itself).
        Some(LeaseEvent::Lost { holder: m }) => other("lost", &m),
        Some(LeaseEvent::HeartbeatFailed { error, .. }) => {
            json!({"state": "heartbeat-failed", "can_take_over": false, "error": error})
        }
        Some(LeaseEvent::Released) => json!({"state": "released", "can_take_over": false}),
    }
}

/// D25: the configured Google pairing and the one the Drive sign-in on file was made
/// with, when they differ (configured, connected). Overrides count as `custom`.
pub fn pairing_change(lib: &LibraryConfig, cloud: &Path) -> Option<(String, String)> {
    if lib.backend != LibraryBackend::GDrive {
        return None;
    }
    let configured = pairing_of(lib);
    let creds = bunko_remote::auth::CredentialStore::open(cloud).ok()?;
    let mut connected = None;
    for id in creds.store_ids().ok()? {
        let Ok(Some(c)) = creds.get(&id) else {
            continue;
        };
        if c.provider != "gdrive" {
            continue;
        }
        let Some(account) = c.account_id.as_deref() else {
            continue;
        };
        if store_id("gdrive", &configured, account, &lib.folder) == id {
            return None;
        }
        let theirs = match c.client_id.as_deref().and_then(connect::pairing_of_client) {
            Some(p) => p.as_str().to_string(),
            None => format!("custom:{}", c.client_id.as_deref().unwrap_or("")),
        };
        if theirs != configured {
            connected = Some(theirs);
        }
    }
    connected.map(|c| (configured, c))
}

/// `{"state": "online" | ..., ...}` of a store's health.
pub fn health_json(h: &Health) -> Value {
    match h {
        Health::Online => json!({"state": "online"}),
        Health::Syncing { done, total } => {
            json!({"state": "syncing", "done": done, "total": total})
        }
        Health::Degraded { retry_at } => json!({
            "state": "degraded",
            "retry_at": retry_at
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64()),
        }),
        Health::Offline => json!({"state": "offline"}),
        Health::NeedsReauth => json!({"state": "needs-reauth"}),
        Health::Blocked(b) => json!({"state": "blocked", "reason": format!("{b:?}")}),
        Health::Suspect => json!({"state": "suspect"}),
        Health::LeaseHeld { by } => json!({"state": "lease-held", "by": by}),
    }
}

/// `n` bytes for a sentence (KiB, MiB, GiB).
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut x = n as f64;
    let mut u = 0;
    while x >= 1024.0 && u + 1 < UNITS.len() {
        x /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{x:.1} {}", UNITS[u])
    }
}

/// The disk budgets `lib` sets, bytes (`None`: the store sizes it to its disk).
pub(crate) fn explicit_budgets(
    lib: &bunko_core::config::LibraryConfig,
) -> bunko_remote::room::Explicit {
    bunko_remote::room::Explicit {
        cache: lib.cache_mb.map(|m| u64::from(m) << 20),
        spool: lib.spool_gb.map(|g| u64::from(g) << 30),
        outbox_hold: lib.outbox_hold_mb.map(|m| u64::from(m) << 20),
        outbox_max: lib.outbox_max_gb.map(|g| u64::from(g) << 30),
    }
}

/// What a disk that cannot be read means for the store, from the sizing in force
/// (`sized_to`: the disk size the budgets were sized to at start).
pub(crate) fn unknown_disk_text(sized_to: Option<u64>) -> String {
    match sized_to {
        Some(t) => format!(
            "the library budgets stay as they were sized at start (to a {} disk) and no free space is kept until it can be read again",
            human_bytes(t)
        ),
        None => "the library budgets not set in the config are their former defaults and no free space is kept".to_string(),
    }
}

/// The store's disk in the status: the filesystem's size and free bytes, the floor
/// Bunko keeps free (`null`: none while the disk cannot be read), `state` (`ok`,
/// `low`: under the floor, `full`: a write failed for lack of room, `unknown`) and
/// each part's bytes against its budget (`null`: none of its own).
pub(crate) fn disk_json(d: &bunko_remote::room::DiskReport) -> Value {
    use bunko_remote::room::{DiskState, Listed, Part};
    let part = |p: &Part| json!({"bytes": p.bytes, "budget_bytes": p.budget});
    // No figure when the folder cannot be listed; when some of it cannot be read, the
    // figure is of the rest, and says so.
    let mut outbox = part(&d.outbox);
    if d.outbox_listed == Listed::Unreadable {
        outbox["bytes"] = Value::Null;
    }
    outbox["listed"] = json!(d.outbox_listed.as_str());
    // What the budget limits: `bytes` is of every file, uploaded and refused ones too.
    outbox["waiting_bytes"] = json!(d.outbox_waiting);
    let detail = match d.state {
        DiskState::Ok => None,
        DiskState::Low => Some(format!(
            "Less than {} is free on the disk that holds Bunko's data. Before it writes, Bunko deletes cached archives, then cached small files; what still does not fit is served without caching, new OCR work waits and uploads are refused until there is room.",
            human_bytes(d.floor.unwrap_or_default())
        )),
        DiskState::Full => Some(
            "The disk that holds Bunko's data is full: it serves the library without caching and refuses uploads until there is room."
                .to_string(),
        ),
        DiskState::Unknown => Some(format!(
            "The size and free space of the disk that holds Bunko's data cannot be read: {}.",
            unknown_disk_text(d.sized_to)
        )),
    };
    json!({
        "total_bytes": d.total,
        "free_bytes": d.available,
        "floor_bytes": d.floor,
        "sized_to_bytes": d.sized_to,
        "state": d.state.as_str(),
        "detail": detail,
        "parts": {
            "blobs": part(&d.blobs),
            "spool": part(&d.spool),
            "directories": part(&d.zipdir),
            "index_file": part(&d.index_file),
            "outbox": outbox,
        },
        "outbox_hold_bytes": d.outbox_hold,
    })
}

/// `index.sqlite` in the status: its size, the part of it a compaction gives back,
/// and the upkeep's state (`detail`: what the admin reads when the file is larger than
/// its contents).
fn index_json(i: &bunko_remote::upkeep::IndexStats) -> Value {
    use bunko_remote::upkeep::IndexUpkeep as U;
    let (state, need) = match i.upkeep {
        U::Done => ("done", None),
        U::Trimming => ("trimming", None),
        U::WaitingForRoom { need } => ("waiting-for-room", Some(need)),
        U::Retrying => ("retrying", None),
        U::CheckpointPending => ("checkpoint-pending", None),
    };
    let detail = match i.upkeep {
        U::WaitingForRoom { need } => Some(format!(
            "The library index file is {} larger than its contents; it shrinks once {} are free on its disk.",
            human_bytes(i.reclaimable_bytes),
            human_bytes(need)
        )),
        U::Trimming => {
            Some("Archive directories cached by an older version are being trimmed.".to_string())
        }
        U::Retrying => Some(
            "Trimming or compacting the library index could not finish (the disk may be full); it is tried again in a few minutes."
                .to_string(),
        ),
        U::CheckpointPending => Some(
            "The library index is rewritten; its file shrinks when a reader lets go of it."
                .to_string(),
        ),
        U::Done => None,
    };
    json!({
        "file_bytes": i.file_bytes,
        "reclaimable_bytes": i.reclaimable_bytes,
        "upkeep": state,
        "need_free_bytes": need,
        "detail": detail,
    })
}

/// How often the change feed asks the provider for changes, and why (§5.3):
/// `{push, every_s, active, because: ["bridge" | "ocr" | "reader"]}`.
fn poll_json(c: &bunko_remote::PollCadence) -> Value {
    json!({
        "push": c.push,
        "every_s": c.every.as_secs(),
        "active": c.active,
        "because": c.because.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
    })
}

fn engine_json(e: &EngineState) -> (String, Value) {
    match e {
        EngineState::Init => ("init".into(), Value::Null),
        EngineState::LocateRoots => ("locate-roots".into(), Value::Null),
        EngineState::FullSync { done, total } => {
            ("full-sync".into(), json!({"done": done, "total": total}))
        }
        EngineState::Steady => ("steady".into(), Value::Null),
        EngineState::Suspect {
            pending_removals,
            root_changed,
        } => (
            "suspect".into(),
            json!({"pending_removals": pending_removals, "root_changed": root_changed}),
        ),
        EngineState::Offline => ("offline".into(), Value::Null),
        EngineState::NeedsReauth => ("needs-reauth".into(), Value::Null),
    }
}

/// A mounted library store, its mount, and (for a cloud library) its handle.
pub type OpenedStore = (Arc<dyn LibraryStore>, MountGuard, Arc<StoreHandle>);

/// What identifies the store `storage.library` names, and how to open it.
#[allow(clippy::large_enum_variant)] // one short-lived value per start
enum Plan {
    WebDav {
        id: String,
        cfg: Box<bunko_remote::webdav::WebDavConfig>,
        account: String,
    },
    OAuth {
        id: String,
        account: Option<String>,
        backend: OAuthBackend,
    },
    Mega {
        id: String,
        account: Option<String>,
        session: bunko_remote::mega::SessionBlob,
    },
    Folder {
        id: String,
        path: PathBuf,
        account: String,
    },
    #[cfg(feature = "testing")]
    Fake {
        id: String,
        fake: Arc<bunko_remote::fake::FakeBackend>,
        tune: Option<testing::Tune>,
    },
    Unconnected(String),
}

/// A folder library's folder as the store id names it (`None` for other backends, or
/// no path set).
fn folder_path(lib: &LibraryConfig) -> Option<PathBuf> {
    if lib.backend != LibraryBackend::Folder {
        return None;
    }
    lib.path
        .as_deref()
        .map(|p| PathBuf::from(bunko_remote::folder::account_id(p)))
}

enum OAuthBackend {
    GDrive(bunko_remote::auth::OAuthClient),
    OneDrive(bunko_remote::auth::OAuthClient),
}

/// Open the library store `config` names and mount it. `None` for a local library (the
/// server mounts its `LocalStore` itself). A cloud library is always mounted: its
/// `RemoteStore`, or an [`UnconnectedStore`] (with the reason in the handle) when it
/// cannot be opened yet. The only error is a store directory that cannot be created.
pub fn open_library_store(
    config: &Config,
    layout: &StorageLayout,
) -> io::Result<Option<OpenedStore>> {
    let cloud = layout.cloud_dir();
    // What a Disconnect left for this start to remove (nothing has it open now).
    disconnect::sweep_disconnected(&cloud);
    if !config.is_cloud_library() {
        return Ok(None);
    }
    let lib = &config.storage.library;
    // Provider errors answer clients by class (412, 503 + Retry-After, 507; §3.5).
    bunko_store::register_classifier(classify_berr);
    let plan = plan(lib, layout)?;
    let open_remote = |id: &str| -> (PathBuf, RemoteStoreConfig) {
        let dir = cloud.join(id);
        let root = dir.join("library");
        let (active, idle) = poll_intervals(lib);
        let mut rc = RemoteStoreConfig::new(root.clone(), dir, lib.folder.clone());
        // Not set: the store sizes them to its disk.
        let e = explicit_budgets(lib);
        rc.cache_bytes = e.cache;
        rc.spool_bytes = e.spool;
        rc.outbox_hold_bytes = e.outbox_hold;
        rc.outbox_max_bytes = e.outbox_max;
        rc.quiet = Duration::from_secs(u64::from(lib.quiet_s));
        rc.poll_active = active;
        rc.poll_idle = idle;
        rc.mount_id = u64::from_str_radix(&id[..id.len().min(15)], 16).unwrap_or(1) | 1;
        rc.instance_name = instance_name();
        rc.bunko_version = bunko_core::VERSION.to_string();
        rc.per_user_files = bunko_core::reader_tree::advertised();
        // This computer's other store folders (another pairing or folder path of the
        // same library): the markers they wrote are this computer's, not another
        // Bunko's.
        rc.also_ours = connect::other_stores(&cloud, &cloud.join(id));
        rc.dedup = lib.dedup;
        // Each series' OCR queue file and the marker's queue block (queue file v2 §6.10).
        rc.status_files = lib.status_files;
        // A unit test's store never reads the real disk (its tune may set another).
        #[cfg(test)]
        {
            rc.disk = bunko_remote::disk::DiskProbe::roomy();
        }
        test_cloud::StoreTune::current().apply(&mut rc);
        #[cfg(feature = "testing")]
        test_cloud::apply_tune(&layout.base, &mut rc);
        (root, rc)
    };
    let cloud_test = test_cloud::Overrides::current();
    let unconnected_root = layout
        .clone()
        .with_library_root(
            cloud
                .join(bunko_core::storage::UNCONNECTED_STORE)
                .join("library"),
        )
        .library();
    let pairing = (lib.backend == LibraryBackend::GDrive).then(|| pairing_of(lib));
    let handle_of = |id: String, root: PathBuf, account: Option<String>| StoreHandle {
        backend: lib.backend,
        folder: lib.folder.clone(),
        store_id: Some(id),
        root,
        account,
        pairing: pairing.clone(),
        path: folder_path(lib),
        store: None,
        problem: None,
        pairing_change: None,
        cloud_dir: PathBuf::new(),
        synced_at: parking_lot::Mutex::new(None),
        quota: parking_lot::Mutex::new(None),
        #[cfg(feature = "testing")]
        fake: None,
        #[cfg(feature = "testing")]
        folder_store: None,
        _connect_rt: None,
    };
    let opened: (Arc<dyn LibraryStore>, StoreHandle) = match plan {
        Plan::Unconnected(problem) => {
            let store = Arc::new(UnconnectedStore::new(unconnected_root.clone(), &problem));
            (
                store,
                StoreHandle::unconnected(lib, unconnected_root, problem),
            )
        }
        Plan::WebDav { id, cfg, account } => {
            let (root, rc) = open_remote(&id);
            let mut cfg = *cfg;
            cfg.state_dir = rc.dir.clone();
            match connect_on_own_runtime(async move {
                let backend = bunko_remote::webdav::WebDavBackend::new(cfg)?;
                first_answer("the WebDAV server", backend.ready()).await?;
                Ok(backend)
            }) {
                Ok((backend, rt)) => {
                    let store = RemoteStore::open(rc, backend)?;
                    let mut h = handle_of(id, root, Some(account));
                    h.store = Some(store.clone());
                    h._connect_rt = Some(rt);
                    (store, h)
                }
                Err(e) => {
                    let problem = match e {
                        BErr::AuthExpired | BErr::AuthRevoked => "the WebDAV server refused the sign-in: check the username and password, then connect the library again".to_string(),
                        e => format!("could not open the WebDAV library: {e}"),
                    };
                    let store = Arc::new(UnconnectedStore::new(unconnected_root.clone(), &problem));
                    (
                        store,
                        StoreHandle::unconnected(lib, unconnected_root, problem),
                    )
                }
            }
        }
        Plan::OAuth {
            id,
            account,
            backend,
        } => {
            let (root, rc) = open_remote(&id);
            let creds = Arc::new(
                bunko_remote::auth::CredentialStore::open(&cloud).map_err(io::Error::other)?,
            );
            let mut h = handle_of(id.clone(), root, account);
            let store: Arc<dyn LibraryStore> = match backend {
                OAuthBackend::GDrive(mut client) => {
                    cloud_test.apply_oauth(&mut client);
                    let token = token_source(client, &id, creds);
                    let mut gc = bunko_remote::gdrive::GDriveConfig::new(rc.dir.clone());
                    cloud_test.apply_gdrive(&mut gc);
                    let b = bunko_remote::gdrive::GDriveBackend::new(token, gc)
                        .map_err(bunko_remote::berr_to_io)?;
                    let s = RemoteStore::open(rc, b)?;
                    h.store = Some(s.clone());
                    s
                }
                OAuthBackend::OneDrive(mut client) => {
                    cloud_test.apply_oauth(&mut client);
                    let token = token_source(client, &id, creds);
                    let mut oc = bunko_remote::onedrive::OneDriveConfig::default();
                    cloud_test.apply_onedrive(&mut oc);
                    let b = bunko_remote::onedrive::OneDriveBackend::new(token, oc)
                        .map_err(bunko_remote::berr_to_io)?;
                    let s = RemoteStore::open(rc, b)?;
                    h.store = Some(s.clone());
                    s
                }
            };
            (store, h)
        }
        Plan::Mega {
            id,
            account,
            session,
        } => {
            let (root, rc) = open_remote(&id);
            let mut mc = bunko_remote::mega::MegaConfig::new(rc.dir.clone());
            cloud_test.apply_mega(&mut mc);
            match connect_on_own_runtime(async move {
                let backend = bunko_remote::mega::MegaBackend::new(&session, mc);
                first_answer("MEGA", backend.ready()).await?;
                Ok(backend)
            }) {
                Ok((backend, rt)) => {
                    let store = RemoteStore::open(rc, backend)?;
                    let mut h = handle_of(id, root, account);
                    h.store = Some(store.clone());
                    h._connect_rt = Some(rt);
                    (store, h)
                }
                Err(e) => {
                    let problem = format!(
                        "could not resume the MEGA session ({e}): sign in again with `mokuro-bunko library connect mega`"
                    );
                    let store = Arc::new(UnconnectedStore::new(unconnected_root.clone(), &problem));
                    (
                        store,
                        StoreHandle::unconnected(lib, unconnected_root, problem),
                    )
                }
            }
        }
        Plan::Folder { id, path, account } => {
            let (root, rc) = open_remote(&id);
            folder::ensure_stub(&cloud, &id, &account);
            let cfg = bunko_remote::folder::FolderConfig {
                path,
                root_name: lib.folder.clone(),
                state_dir: rc.dir.clone(),
                watch: true,
            };
            match connect_on_own_runtime(bunko_remote::folder::FolderBackend::connect(cfg)) {
                Ok((backend, rt)) => {
                    let store = RemoteStore::open(rc, backend)?;
                    let mut h = handle_of(id, root, Some(account));
                    h.store = Some(store.clone());
                    #[cfg(feature = "testing")]
                    {
                        h.folder_store = Some(store.clone());
                    }
                    h._connect_rt = Some(rt);
                    (store, h)
                }
                Err(e) => {
                    let problem = format!("could not open the library folder: {e}");
                    let store = Arc::new(UnconnectedStore::new(unconnected_root.clone(), &problem));
                    (
                        store,
                        StoreHandle::unconnected(lib, unconnected_root, problem),
                    )
                }
            }
        }
        #[cfg(feature = "testing")]
        Plan::Fake { id, fake, tune } => {
            let (root, mut rc) = open_remote(&id);
            // No test depends on the real disk: a roomy one unless its tune sets one.
            rc.disk = bunko_remote::disk::DiskProbe::roomy();
            if let Some(tune) = tune {
                tune(&mut rc);
            }
            let s = RemoteStore::open_shared(rc, fake)?;
            let mut h = handle_of(id, root, Some("fake".into()));
            h.store = Some(s.clone());
            h.fake = Some(s.clone());
            (s, h)
        }
    };
    let (store, mut handle) = opened;
    handle.cloud_dir = cloud.clone();
    handle.pairing_change = pairing_change(lib, &cloud);
    if let Some(id) = &handle.store_id {
        match &handle.path {
            Some(path) => tracing::info!(
                "[STORAGE] Library: the folder {} (store {id}) mounted at {}",
                path.display(),
                handle.root.display()
            ),
            None => tracing::info!(
                "[STORAGE] Library: {} folder {:?} (store {id}) mounted at {}",
                handle.backend.as_str(),
                handle.folder,
                handle.root.display()
            ),
        }
    }
    let guard = bunko_store::mount(store.clone());
    Ok(Some((store, guard, Arc::new(handle))))
}

/// What `config` says about the library's storage without opening anything (no
/// network): `mokuro-bunko library status` when no server answers. The same keys as
/// [`StoreHandle::status_json`] where they can be known offline, plus `store_dir` and
/// `indexed` (whether a first sync left an index there).
// unmounted: the store's own local directory.
#[allow(clippy::disallowed_methods)]
pub fn describe_offline(config: &Config) -> Value {
    let lib = &config.storage.library;
    if !config.is_cloud_library() {
        return json!({
            "backend": "local",
            "folder": config.storage.layout().library(),
        });
    }
    let layout = config.storage.layout();
    let pairing = (lib.backend == LibraryBackend::GDrive).then(|| pairing_of(lib));
    let (id, account, problem) = match plan_inner(lib, &layout) {
        Ok(Plan::WebDav { id, account, .. }) => (Some(id), Some(account), None),
        Ok(Plan::OAuth { id, account, .. }) => (Some(id), account, None),
        Ok(Plan::Mega { id, account, .. }) => (Some(id), account, None),
        Ok(Plan::Folder { id, account, .. }) => (Some(id), Some(account), None),
        #[cfg(feature = "testing")]
        Ok(Plan::Fake { id, .. }) => (Some(id), None, None),
        Ok(Plan::Unconnected(why)) => (None, None, Some(why)),
        Err(e) => (None, None, Some(e.to_string())),
    };
    let dir = id.as_ref().map(|id| layout.cloud_dir().join(id));
    json!({
        "backend": lib.backend.as_str(),
        "folder": lib.folder,
        "store_id": id,
        "account": account,
        "pairing": pairing,
        "path": folder_path(lib),
        "problem": problem,
        "store_dir": dir,
        "indexed": dir.as_ref().is_some_and(|d| d.join("index.sqlite").is_file()),
    })
}

/// The id and the way to open the configured cloud store.
fn plan(lib: &LibraryConfig, layout: &StorageLayout) -> io::Result<Plan> {
    #[cfg(feature = "testing")]
    if let Some((fake, tune)) = testing::take(&layout.base) {
        return Ok(Plan::Fake {
            id: store_id("fake", "", "fake", &lib.folder),
            fake,
            tune,
        });
    }
    plan_inner(lib, layout)
}

fn plan_inner(lib: &LibraryConfig, layout: &StorageLayout) -> io::Result<Plan> {
    if lib.disconnected {
        return Ok(Plan::Unconnected(
            "Choose a library in the setup wizard.".into(),
        ));
    }
    let cloud = layout.cloud_dir();
    match lib.backend {
        LibraryBackend::Local => Err(io::Error::other("not a cloud library")),
        LibraryBackend::Mega => signed_in_plan(lib, &cloud),
        LibraryBackend::WebDav => {
            let (Some(url), Some(user)) = (
                lib.webdav.url.clone().filter(|u| !u.trim().is_empty()),
                lib.webdav.username.clone().filter(|u| !u.is_empty()),
            ) else {
                return Ok(Plan::Unconnected(
                    "storage.library.webdav.url and .username must be set".into(),
                ));
            };
            let account = format!("{user}@{url}");
            let id = store_id("webdav", "", &account, &lib.folder);
            let Some(password) = webdav_password(&cloud, &id)? else {
                return Ok(Plan::Unconnected(format!(
                    "no WebDAV password: set {WEBDAV_PASSWORD_FILE_ENV} or run `mokuro-bunko library connect webdav`"
                )));
            };
            Ok(Plan::WebDav {
                id,
                cfg: Box::new(bunko_remote::webdav::WebDavConfig {
                    url,
                    username: user,
                    password,
                    folder: lib.folder.clone(),
                    allow_http: lib.webdav.allow_http,
                    allow_bunko_backend_for_tests: false,
                    state_dir: PathBuf::new(),
                    disable_cas: false,
                    probe_timeout: None,
                }),
                account,
            })
        }
        LibraryBackend::GDrive | LibraryBackend::OneDrive => signed_in_plan(lib, &cloud),
        LibraryBackend::Folder => {
            let Some(path) = lib.path.as_deref().filter(|p| !p.as_os_str().is_empty()) else {
                return Ok(Plan::Unconnected("storage.library.path must be set".into()));
            };
            // config.yaml and the environment are the operator's own.
            let path = match folder::check_path(
                path,
                &layout.base,
                &lib.folder_roots,
                folder::Asker::Operator,
            ) {
                Ok(p) => p,
                Err(why) => return Ok(Plan::Unconnected(why)),
            };
            let account = bunko_remote::folder::account_id(&path);
            let id = store_id(folder::PROVIDER, "", &account, &lib.folder);
            Ok(Plan::Folder { id, path, account })
        }
    }
}

/// Find the credentials entry of the configured OAuth store (§5.1, §7).
fn signed_in_plan(lib: &LibraryConfig, cloud: &Path) -> io::Result<Plan> {
    use bunko_remote::auth::{CredentialStore, google_clients, microsoft_client};
    let provider = lib.backend.as_str();
    let pairing = pairing_of(lib);
    let creds = match CredentialStore::open(cloud) {
        Ok(c) => c,
        Err(e) => return Ok(Plan::Unconnected(format!("the credentials file: {e}"))),
    };
    let ids = match creds.store_ids() {
        Ok(ids) => ids,
        Err(e) => return Ok(Plan::Unconnected(format!("the credentials file: {e}"))),
    };
    let mut other_pairing = false;
    for id in ids {
        let Ok(Some(c)) = creds.get(&id) else {
            continue;
        };
        if c.provider != provider {
            continue;
        }
        let Some(account) = c.account_id.as_deref() else {
            continue;
        };
        if store_id(provider, &pairing, account, &lib.folder) != id {
            other_pairing = true;
            continue;
        }
        let label = c.account_label.clone().or(c.account_id.clone());
        if lib.backend == LibraryBackend::Mega {
            let Some(session) = c.mega_session.clone().filter(|s| !s.is_empty()) else {
                continue;
            };
            return Ok(Plan::Mega {
                id,
                account: label,
                session: bunko_remote::mega::SessionBlob::new(session),
            });
        }
        let backend = if lib.backend == LibraryBackend::GDrive {
            let clients = google_clients(lib.google_project, &lib.oauth.google);
            let issued = c.client_id.as_deref();
            let client = [clients.loopback.clone(), clients.device.clone()]
                .into_iter()
                .flatten()
                .find(|cl| Some(cl.client_id.as_str()) == issued)
                .or(clients.loopback)
                .or(clients.device);
            let Some(client) = client else {
                return Ok(Plan::Unconnected(
                    "no Google sign-in client for the configured pairing (storage.library.oauth.google)"
                        .into(),
                ));
            };
            OAuthBackend::GDrive(client)
        } else {
            OAuthBackend::OneDrive(microsoft_client(&lib.oauth.microsoft))
        };
        return Ok(Plan::OAuth {
            id,
            account: label,
            backend,
        });
    }
    let name = match lib.backend {
        LibraryBackend::GDrive => "Google Drive",
        LibraryBackend::Mega => "MEGA",
        LibraryBackend::OneDrive => "OneDrive",
        LibraryBackend::Local | LibraryBackend::WebDav | LibraryBackend::Folder => {
            connect::provider_name(lib.backend)
        }
    };
    Ok(Plan::Unconnected(
        if other_pairing && lib.backend == LibraryBackend::GDrive {
            // D25: never applied silently; held with storage-auth until Disconnect.
            format!(
                "The Google pairing changed: the Google Drive sign-in on file is for another pairing or folder than {}. Disconnect the old library first (admin → Storage → Disconnect, or `mokuro-bunko library disconnect`), then connect again",
                connect::pairing_label(&pairing)
            )
        } else if other_pairing {
            format!(
                "the {name} sign-in on file is for another pairing or folder; disconnect the old library first, then run `mokuro-bunko library connect {provider}`"
            )
        } else {
            format!("not signed in to {name}: run `mokuro-bunko library connect {provider}`")
        },
    ))
}

/// The WebDAV password: `MOKURO_WEBDAV_PASSWORD_FILE`, else the credentials entry.
// unmounted: the password file is a local secret named by the environment.
#[allow(clippy::disallowed_methods)]
fn webdav_password(cloud: &Path, id: &str) -> io::Result<Option<String>> {
    if let Some(file) = std::env::var_os(WEBDAV_PASSWORD_FILE_ENV).filter(|v| !v.is_empty()) {
        let text = std::fs::read_to_string(&file).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "{WEBDAV_PASSWORD_FILE_ENV} ({}): {e}",
                    Path::new(&file).display()
                ),
            )
        })?;
        let pw = text.trim_end_matches(['\r', '\n']).to_string();
        return Ok((!pw.is_empty()).then_some(pw));
    }
    let Ok(creds) = bunko_remote::auth::CredentialStore::open(cloud) else {
        return Ok(None);
    };
    Ok(creds
        .get(id)
        .ok()
        .flatten()
        .and_then(|c| c.webdav_password)
        .filter(|p| !p.is_empty()))
}

/// This machine's name in the lease marker ("Another Bunko (nas) manages this library").
fn instance_name() -> String {
    hostname::get()
        .ok()
        .map(|h| h.to_string_lossy().into_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "bunko".into())
}

/// A provider error by what it means for a client (spec §3.5), for
/// `bunko_store::classify`.
fn classify_berr(
    e: &(dyn std::error::Error + Send + Sync + 'static),
) -> Option<bunko_store::ErrorClass> {
    use bunko_store::ErrorClass;
    Some(match e.downcast_ref::<BErr>()? {
        BErr::Throttled(after) => ErrorClass::Unavailable {
            retry_after: *after,
        },
        BErr::Transient(_) => ErrorClass::Unavailable { retry_after: None },
        BErr::AuthExpired | BErr::AuthRevoked => ErrorClass::NeedsAuth,
        BErr::PreconditionFailed | BErr::NameConflict => ErrorClass::Conflict,
        BErr::StorageFull => ErrorClass::StorageFull,
        BErr::TransferQuota(after) => ErrorClass::TransferQuota {
            retry_after: *after,
        },
        BErr::InvalidName => ErrorClass::InvalidName,
        BErr::NotFound => ErrorClass::NotFound,
        _ => return None,
    })
}

/// How long a start waits for the storage's first answer: the pages open after it.
pub const START_WAIT: Duration = Duration::from_secs(10);

/// The first answer of the storage `name` (`ready`), as far as a start needs it. One that
/// is away is no error: the driver asks again with its next call.
async fn first_answer(
    name: &str,
    ready: impl Future<Output = Result<(), BErr>>,
) -> Result<(), BErr> {
    let why = match tokio::time::timeout(START_WAIT, ready).await {
        Ok(Err(e)) if e.passes() => e.to_string(),
        Ok(answer) => return answer,
        Err(_) => format!("no answer in {} s", START_WAIT.as_secs()),
    };
    tracing::warn!(
        "[STORAGE] {name} cannot be reached ({why}): the library is opened as it was last seen, and Bunko keeps trying"
    );
    Ok(())
}

/// Run a driver's connect step (the WebDAV probe, a MEGA session resume) on a runtime
/// that stays alive with the backend (its pooled connections live there), from a
/// thread of its own so this works inside or outside an async context.
fn connect_on_own_runtime<T: Send + 'static>(
    connect: impl Future<Output = Result<T, BErr>> + Send + 'static,
) -> Result<(T, ConnectRuntime), BErr> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("bunko-store-connect")
        .enable_all()
        .build()
        .map_err(|e| BErr::Fatal(e.to_string()))?;
    let handle = rt.handle().clone();
    let joined = std::thread::Builder::new()
        .name("bunko-store-connect".into())
        .spawn(move || handle.block_on(connect))
        .map_err(|e| BErr::Fatal(e.to_string()))?
        .join();
    match joined {
        Ok(Ok(b)) => Ok((b, ConnectRuntime(Some(rt)))),
        Ok(Err(e)) => {
            rt.shutdown_background();
            Err(e)
        }
        Err(_) => {
            rt.shutdown_background();
            Err(BErr::Fatal("the connect probe panicked".into()))
        }
    }
}

/// A refreshing OAuth token as the drivers' object-safe token seam.
fn token_source(
    client: bunko_remote::auth::OAuthClient,
    store_id: &str,
    creds: Arc<bunko_remote::auth::CredentialStore>,
) -> Arc<dyn bunko_remote::token_dyn::TokenSourceDyn> {
    Arc::new(DynToken(bunko_remote::auth::RefreshingToken::new(
        client, store_id, creds,
    )))
}

struct DynToken(bunko_remote::auth::RefreshingToken);

impl bunko_remote::token_dyn::TokenSourceDyn for DynToken {
    fn access_token(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<String, bunko_remote::BErr>> + Send + '_>>
    {
        use bunko_remote::auth::TokenSource;
        Box::pin(self.0.access_token())
    }
    fn invalidate(&self) {
        use bunko_remote::auth::TokenSource;
        self.0.invalidate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unreadable disk keeps no floor and shows none; the text follows the sizing
    /// in force: as sized at start when the disk could be read then, else the former
    /// defaults.
    #[test]
    fn an_unreadable_disk_says_which_budgets_are_in_force() {
        use bunko_remote::room::{DiskReport, DiskState, Part};
        let part = Part {
            bytes: 0,
            budget: Some(1),
        };
        let report = |sized_to| DiskReport {
            total: None,
            available: None,
            floor: None,
            sized_to,
            state: DiskState::Unknown,
            blobs: part,
            spool: part,
            zipdir: part,
            index_file: part,
            outbox: part,
            outbox_listed: bunko_remote::room::Listed::Full,
            outbox_waiting: 0,
            outbox_hold: 0,
        };
        let later = disk_json(&report(Some(10_000_000_000)));
        assert!(later["floor_bytes"].is_null(), "{later}");
        let detail = later["detail"].as_str().unwrap();
        assert!(
            detail.contains("sized at start (to a 9.3 GiB disk)"),
            "{detail}"
        );
        assert!(!detail.contains("former defaults"), "{detail}");
        let never = disk_json(&report(None));
        assert!(
            never["detail"]
                .as_str()
                .unwrap()
                .contains("former defaults"),
            "{never}"
        );
    }

    /// An outbox folder that cannot be listed has no figure, and one read in part says so:
    /// neither is shown as empty.
    #[test]
    fn an_outbox_that_cannot_be_read_is_not_shown_as_empty() {
        use bunko_remote::room::{DiskReport, DiskState, Listed, Part};
        let part = Part {
            bytes: 7,
            budget: Some(10),
        };
        let report = |listed| DiskReport {
            total: Some(100),
            available: Some(50),
            floor: Some(1),
            sized_to: None,
            state: DiskState::Ok,
            blobs: part,
            spool: part,
            zipdir: part,
            index_file: part,
            outbox: part,
            outbox_listed: listed,
            outbox_waiting: 3,
            outbox_hold: 0,
        };
        let outbox = |listed| disk_json(&report(listed))["parts"]["outbox"].clone();
        assert_eq!(
            outbox(Listed::Full),
            json!({"bytes": 7, "budget_bytes": 10, "listed": "full", "waiting_bytes": 3})
        );
        assert_eq!(outbox(Listed::Partial)["listed"], "partial");
        assert_eq!(outbox(Listed::Partial)["bytes"], 7);
        assert!(outbox(Listed::Unreadable)["bytes"].is_null());
        assert_eq!(outbox(Listed::Unreadable)["waiting_bytes"], 3);
    }

    /// Regression: the Storage panel's Lease showed Epoch and Last seen as "-" while
    /// this Bunko held the lease: they came only from another holder's marker.
    #[test]
    fn held_uploads_say_what_they_wait_for() {
        use bunko_remote::status::LeaseEvent;
        let why = |adopted, lease| super::held_because(adopted, (78, 133), lease);
        assert!(
            why(false, None)
                .unwrap()
                .contains("78 of 133 still to read")
        );
        assert!(why(true, None).unwrap().contains("first sync is done"));
        assert_eq!(
            why(true, Some(LeaseEvent::Claiming)).unwrap(),
            "This Bunko is claiming the library: nothing is written to it until then."
        );
        assert_eq!(why(true, Some(LeaseEvent::Acquired)), None);
    }

    /// A fresh library's uploads wait while Bunko reads and claims it: no "Needs
    /// attention" then. A failed upload, a conflict, or an upload still held once the
    /// library is Bunko's (or another Bunko's) does.
    #[test]
    fn held_uploads_need_attention_only_after_the_first_claim() {
        use bunko_remote::status::LeaseEvent;
        let starting = |adopted, lease| super::held_while_starting(adopted, lease);
        assert!(starting(false, None));
        assert!(starting(true, None));
        assert!(starting(true, Some(LeaseEvent::Claiming)));
        assert!(!starting(true, Some(LeaseEvent::Acquired)));
        assert!(!starting(true, Some(LeaseEvent::Released)));
        let needs = super::outbox_needs_attention;
        // Claiming, uploads held: normal.
        assert!(!needs(0, 3, 0, true));
        assert!(!needs(0, 0, 0, false));
        // Held after the claim, failed, or a conflict: the admin looks.
        assert!(needs(0, 3, 0, false));
        assert!(needs(0, 0, 1, true));
        assert!(needs(1, 0, 0, true));
    }

    #[test]
    fn a_held_lease_shows_our_epoch_and_last_confirmation() {
        use bunko_remote::status::{LeaseEvent, LeaseRecord, LeaseRecordState};
        let record = LeaseRecord {
            lease_epoch: 3,
            lease_state: LeaseRecordState::Holder,
            lease_ok_at: Some(1_792_303_136_123),
            ..LeaseRecord::default()
        };
        let ours = || LeaseOurs {
            instance_id: "me",
            instance_name: "desk",
            left_to: None,
            replaced: None,
        };
        let v = lease_json(Some(LeaseEvent::Acquired), Some(record), ours());
        assert_eq!(v["state"], "held");
        assert_eq!(
            v["holder"],
            json!({"instance_id": "me", "ours": true, "epoch": 3,
                "last_seen": "2026-10-18T05:58:56.123Z"})
        );
        // No record yet: nothing to show, but the panel's fields are there.
        let v = lease_json(Some(LeaseEvent::Acquired), None, ours());
        assert_eq!(v["holder"]["epoch"], Value::Null);
        assert_eq!(v["holder"]["last_seen"], Value::Null);
        assert_eq!(v["took_over_from"], Value::Null);
    }

    fn marker(id: &str, name: &str) -> bunko_remote::status::Marker {
        let mut m = bunko_remote::status::Marker::parse(
            br#"{"kind":"mokuro-bunko","instance_id":"x","epoch":4}"#,
        )
        .unwrap();
        m.instance_id = id.into();
        m.instance_name = name.into();
        m.heartbeat_at = "2026-10-18T05:58:56.123Z".into();
        m
    }

    /// Another Bunko's fresh marker: the card asks which one looks after the library,
    /// worded by who the other one seems to be, until the admin leaves it to that one.
    #[test]
    fn another_bunkos_lease_asks_and_says_who_it_seems_to_be() {
        use bunko_remote::status::LeaseEvent;
        let ours = |left_to| LeaseOurs {
            instance_id: "me",
            instance_name: "desk",
            left_to,
            replaced: None,
        };
        let standby = |m| {
            Some(LeaseEvent::Standby {
                holder: Box::new(m),
            })
        };
        let v = lease_json(standby(marker("them", "laptop")), None, ours(None));
        assert_eq!(v["state"], "standby");
        assert_eq!(v["kind"], "other");
        assert_eq!(v["ask"], true);
        assert_eq!(v["can_take_over"], true);
        assert_eq!(v["holder"]["name"], "laptop");
        assert_eq!(v["holder"]["last_seen"], "2026-10-18T05:58:56.123Z");
        let v = lease_json(standby(marker("old", "desk")), None, ours(None));
        assert_eq!(v["kind"], "earlier-install");
        let v = lease_json(standby(marker("me", "desk")), None, ours(None));
        assert_eq!(v["kind"], "own-copy");
        // Left to that one: no question; another holder is asked about again.
        let v = lease_json(standby(marker("them", "laptop")), None, ours(Some("them")));
        assert_eq!(v["ask"], false);
        let v = lease_json(standby(marker("else", "attic")), None, ours(Some("them")));
        assert_eq!(v["ask"], true);
        // Taken over: the same card, as `lost`.
        let lost = Some(LeaseEvent::Lost {
            holder: Box::new(marker("them", "laptop")),
        });
        let v = lease_json(lost, None, ours(None));
        assert_eq!(
            (v["state"].as_str(), v["ask"].as_bool()),
            (Some("lost"), Some(true))
        );
    }

    /// Another writer's marker text reaches the card cleaned: no control characters,
    /// a short name.
    #[test]
    fn a_hostile_marker_name_reaches_the_card_clean() {
        use bunko_remote::status::LeaseEvent;
        let raw = serde_json::json!({"kind": "mokuro-bunko", "instance_id": "them", "epoch": 2,
            "instance_name": format!("bad\nname\r{}", "y".repeat(10_000)),
            "heartbeat_at": "2026-10-18T05:58:56Z\n[fake log line]"});
        let m = bunko_remote::status::Marker::parse(raw.to_string().as_bytes()).unwrap();
        let ours = LeaseOurs {
            instance_id: "me",
            instance_name: "desk",
            left_to: None,
            replaced: None,
        };
        let v = lease_json(
            Some(LeaseEvent::Standby {
                holder: Box::new(m),
            }),
            None,
            ours,
        );
        let name = v["holder"]["name"].as_str().unwrap();
        assert!(
            name.starts_with("badname") && name.chars().count() <= 64,
            "{name}"
        );
        for s in [name, v["holder"]["last_seen"].as_str().unwrap()] {
            assert!(!s.chars().any(char::is_control), "{s:?}");
        }
    }

    /// A claim over another Bunko's expired marker says whose it was.
    #[test]
    fn a_held_lease_says_whose_expired_marker_it_replaced() {
        use bunko_remote::status::LeaseEvent;
        let m = marker("them", "laptop");
        let ours = LeaseOurs {
            instance_id: "me",
            instance_name: "desk",
            left_to: None,
            replaced: Some(&m),
        };
        let v = lease_json(Some(LeaseEvent::Acquired), None, ours);
        assert_eq!(v["took_over_from"]["name"], "laptop");
        assert_eq!(v["took_over_from"]["last_seen"], "2026-10-18T05:58:56.123Z");
    }

    #[test]
    fn store_ids_separate_every_field() {
        let a = store_id("gdrive", "release", "acct", "mokuro-reader");
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a, store_id("gdrive", "release", "acct", "mokuro-reader"));
        assert_ne!(a, store_id("gdrive", "beta", "acct", "mokuro-reader"));
        assert_ne!(a, store_id("gdrive", "release", "acct", "manga"));
        assert_ne!(a, store_id("onedrive", "release", "acct", "mokuro-reader"));
        // The separator keeps field boundaries apart.
        assert_ne!(store_id("a", "bc", "", ""), store_id("ab", "c", "", ""));
    }

    #[test]
    fn pairing_names_the_reader_project() {
        let mut lib = LibraryConfig {
            backend: LibraryBackend::GDrive,
            ..LibraryConfig::default()
        };
        assert_eq!(pairing_of(&lib), "release");
        lib.google_project = GoogleProject::Beta;
        assert_eq!(pairing_of(&lib), "beta");
        lib.oauth.google.device_client_id = Some("dev-id".into());
        assert_eq!(pairing_of(&lib), "custom:dev-id");
        lib.oauth.google.client_id = Some("desk-id".into());
        assert_eq!(pairing_of(&lib), "custom:desk-id");
        lib.backend = LibraryBackend::OneDrive;
        assert_eq!(pairing_of(&lib), "");
    }

    fn cloud_config(dir: &Path, backend: LibraryBackend) -> Config {
        let mut c = Config::default();
        c.storage.base_path = dir.to_path_buf();
        c.storage.library.backend = backend;
        c
    }

    /// No sign-in yet: an empty unconnected library is mounted, nothing is created
    /// on disk for it, and the handle says why.
    #[test]
    fn missing_credentials_mount_an_unconnected_library() {
        let dir = tempfile::tempdir().unwrap();
        for backend in [
            LibraryBackend::GDrive,
            LibraryBackend::OneDrive,
            LibraryBackend::WebDav,
        ] {
            let c = cloud_config(dir.path(), backend);
            let layout = c.storage.layout();
            let (store, _guard, handle) = open_library_store(&c, &layout).unwrap().unwrap();
            assert!(!handle.connected(), "{backend:?}");
            assert_eq!(handle.health(), Health::NeedsReauth);
            assert!(handle.problem().is_some());
            assert_eq!(store.root(), layout.library());
            let root = layout.library();
            assert!(bunko_store::fs::is_dir(&root));
            assert_eq!(bunko_store::fs::read_dir(&root).unwrap().count(), 0);
            assert!(bunko_store::fs::File::create(root.join("x")).is_err());
            // unmounted check of the real disk.
            #[allow(clippy::disallowed_methods)]
            let on_disk = root.exists();
            assert!(!on_disk, "the synthetic root must not exist on disk");
            let st = handle.status_json();
            assert_eq!(st["connected"], false);
            assert_eq!(st["health"]["state"], "needs-reauth");
            assert_eq!(st["backend"], backend.as_str());
        }
    }

    /// A WebDAV server that cannot be reached at start: its store is opened all the same,
    /// from inside an async context too (the probe runs on its own runtime).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreachable_webdav_server_opens_its_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cloud_config(dir.path(), LibraryBackend::WebDav);
        c.storage.library.webdav.url = Some("https://127.0.0.1:9/dav".into());
        c.storage.library.webdav.username = Some("me".into());
        let layout = c.storage.layout();
        let id = store_id("webdav", "", "me@https://127.0.0.1:9/dav", "mokuro-reader");
        let creds = bunko_remote::auth::CredentialStore::open(&layout.cloud_dir()).unwrap();
        creds
            .put(
                &id,
                bunko_remote::auth::StoredCredential {
                    provider: "webdav".into(),
                    webdav_password: Some("secret".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let offline = describe_offline(&c);
        assert_eq!(offline["store_id"], id.as_str());
        assert_eq!(offline["problem"], Value::Null);
        let (store, _guard, handle) = open_library_store(&c, &layout).unwrap().unwrap();
        assert!(handle.connected(), "{:?}", handle.problem());
        assert_eq!(handle.store_id.as_deref(), Some(id.as_str()));
        assert_eq!(store.root(), layout.cloud_dir().join(&id).join("library"));
        assert_ne!(handle.health(), Health::NeedsReauth);
        let status = bunko_core::mem::block_in_place(|| handle.status_json());
        assert!(!status.to_string().contains("secret"));
    }

    /// What a start makes of the storage's first answer: one that is away, or silent, is
    /// asked again later; a refusal is not.
    #[tokio::test(start_paused = true)]
    async fn a_start_waits_for_the_storage_only_so_long() {
        let answer =
            |r: Result<(), BErr>| async move { first_answer("the storage", async { r }).await };
        assert_eq!(answer(Ok(())).await, Ok(()));
        assert_eq!(answer(Err(BErr::Transient("away".into()))).await, Ok(()));
        assert_eq!(answer(Err(BErr::Throttled(None))).await, Ok(()));
        for refusal in [
            BErr::AuthExpired,
            BErr::AuthRevoked,
            BErr::Fatal("no".into()),
        ] {
            assert_eq!(answer(Err(refusal.clone())).await, Err(refusal));
        }
        let t0 = tokio::time::Instant::now();
        assert_eq!(
            first_answer("the storage", std::future::pending()).await,
            Ok(())
        );
        assert_eq!(t0.elapsed(), START_WAIT);
    }

    /// A Drive sign-in on file opens a RemoteStore with that account's store id; a grant
    /// without tokens reads as revoked (no network): the store reports NeedsReauth.
    #[test]
    fn a_drive_sign_in_on_file_opens_its_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cloud_config(dir.path(), LibraryBackend::GDrive);
        let layout = c.storage.layout();
        let id = store_id("gdrive", "release", "acct-1", "mokuro-reader");
        let creds = bunko_remote::auth::CredentialStore::open(&layout.cloud_dir()).unwrap();
        let cred = bunko_remote::auth::StoredCredential {
            provider: "gdrive".into(),
            account_id: Some("acct-1".into()),
            account_label: Some("me@example.com".into()),
            client_id: Some(bunko_remote::auth::clients::RELEASE_DESKTOP_CLIENT_ID.into()),
            ..Default::default()
        };
        creds.put(&id, cred).unwrap();
        let (store, _guard, handle) = open_library_store(&c, &layout).unwrap().unwrap();
        assert!(handle.connected(), "{:?}", handle.problem());
        assert_eq!(handle.store_id.as_deref(), Some(id.as_str()));
        assert_eq!(handle.account.as_deref(), Some("me@example.com"));
        assert_eq!(
            store.root(),
            layout.cloud_dir().join(&id).join("library").as_path()
        );
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while handle.health() != Health::NeedsReauth {
            assert!(
                std::time::Instant::now() < until,
                "{:?}",
                handle.engine_state()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(handle.status_json()["health"]["state"], "needs-reauth");
        drop((store, _guard, handle));
        // Another pairing does not pick the release sign-in up.
        c.storage.library.google_project = GoogleProject::Beta;
        let (_s, _g, beta) = open_library_store(&c, &c.storage.layout())
            .unwrap()
            .unwrap();
        assert!(!beta.connected());
        assert!(
            beta.problem()
                .is_some_and(|p| p.contains("another pairing")),
            "{:?}",
            beta.problem()
        );
    }

    /// A folder library: the store id names the path; the credentials stub is written
    /// when missing (an env-only setup); the status names the path. Without a path, or
    /// with one inside Bunko's own folder, an unconnected library says why.
    #[test]
    fn a_folder_library_opens_by_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let manga = outside.path().join("manga");
        bunko_store::fs::create_dir_all(&manga).unwrap();
        let mut c = cloud_config(dir.path(), LibraryBackend::Folder);
        let (_s, _g, h) = open_library_store(&c, &c.storage.layout())
            .unwrap()
            .unwrap();
        assert!(!h.connected());
        assert_eq!(h.problem(), Some("storage.library.path must be set"));
        drop((_s, _g, h));
        c.storage.library.path = Some(dir.path().join("cloud"));
        let (_s, _g, h) = open_library_store(&c, &c.storage.layout())
            .unwrap()
            .unwrap();
        assert!(!h.connected());
        assert!(
            h.problem()
                .is_some_and(|p| p.contains("Bunko's own folder")),
            "{:?}",
            h.problem()
        );
        drop((_s, _g, h));

        c.storage.library.path = Some(manga.join("."));
        let account = manga.to_string_lossy().into_owned();
        let id = store_id("folder", "", &account, "mokuro-reader");
        let offline = describe_offline(&c);
        assert_eq!(offline["store_id"], id.as_str());
        assert_eq!(offline["account"], account.as_str());
        assert_eq!(offline["path"], account.as_str());
        let layout = c.storage.layout();
        let (store, _guard, handle) = open_library_store(&c, &layout).unwrap().unwrap();
        assert!(handle.connected(), "{:?}", handle.problem());
        assert_eq!(handle.store_id.as_deref(), Some(id.as_str()));
        assert_eq!(handle.account.as_deref(), Some(account.as_str()));
        assert_eq!(handle.path.as_deref(), Some(manga.as_path()));
        assert_eq!(
            store.root(),
            layout.cloud_dir().join(&id).join("library").as_path()
        );
        let st = handle.status_json();
        assert_eq!(st["backend"], "folder");
        assert_eq!(st["provider"], "the library folder");
        assert_eq!(st["folder"], "mokuro-reader");
        assert_eq!(st["path"], account.as_str());
        let creds = bunko_remote::auth::CredentialStore::open(&layout.cloud_dir()).unwrap();
        let cred = creds.get(&id).unwrap().expect("the stub is written");
        assert_eq!(cred.provider, "folder");
        assert_eq!(cred.account_id.as_deref(), Some(account.as_str()));
        assert_eq!(
            poll_intervals(&c.storage.library).0,
            Duration::from_secs(60)
        );
    }

    #[test]
    fn mega_without_a_session_is_unconnected() {
        let dir = tempfile::tempdir().unwrap();
        let c = cloud_config(dir.path(), LibraryBackend::Mega);
        let (_s, _g, h) = open_library_store(&c, &c.storage.layout())
            .unwrap()
            .unwrap();
        assert!(!h.connected());
        assert!(
            h.problem()
                .is_some_and(|p| p.contains("library connect mega")),
            "{:?}",
            h.problem()
        );
    }

    #[test]
    fn provider_errors_classify_for_clients() {
        use bunko_remote::berr_to_io;
        use bunko_store::{ErrorClass, classify};
        bunko_store::register_classifier(classify_berr);
        assert_eq!(
            classify(&berr_to_io(BErr::AuthRevoked)),
            ErrorClass::NeedsAuth
        );
        assert_eq!(
            classify(&berr_to_io(BErr::Throttled(Some(Duration::from_secs(9))))),
            ErrorClass::Unavailable {
                retry_after: Some(Duration::from_secs(9))
            }
        );
        assert_eq!(
            classify(&berr_to_io(BErr::PreconditionFailed)),
            ErrorClass::Conflict
        );
        assert_eq!(
            classify(&berr_to_io(BErr::StorageFull)),
            ErrorClass::StorageFull
        );
    }

    #[test]
    fn a_local_library_opens_no_store() {
        let dir = tempfile::tempdir().unwrap();
        let c = cloud_config(dir.path(), LibraryBackend::Local);
        assert!(
            open_library_store(&c, &c.storage.layout())
                .unwrap()
                .is_none()
        );
    }
}
