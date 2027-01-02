//! Where the library lives, as the pages change it (0.8 §7, §11; M6): the setup
//! wizard's Connect and Check, the admin Storage panel, the desktop app's and the CLI's
//! `library connect` / `library disconnect` (through the local control API) all go
//! through one [`StorageControl`].
//!
//! A Connect writes the credentials and `storage.library` at once (the admin
//! wizard's preview waits for Save changes). The server opens
//! the new store when it restarts (the running one cannot be swapped under the library
//! services). The setup wizard restarts at its finish, the admin panel and the CLI
//! right after the sign-in. A Disconnect writes `released`, removes the credentials and
//! marks the store directory, then the server restarts onto an unconnected library.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bunko_core::Config;
use bunko_core::config::{LibraryBackend, LibraryConfig};
use bunko_remote::EngineState;
use bunko_remote::auth::CredentialStore;
use bunko_store::{Blocked, Health};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::connect::{
    ConnectRequest, ConnectStatus, Connector, LibraryChoice, RequestOrigin, pairing_label,
    pairing_of_client, provider_name, store_ran,
};
use super::disconnect::{DisconnectError, DisconnectMode, DisconnectReport, remove_store};
use super::{StoreHandle, open_library_store};

/// Reads the configuration the server runs with.
pub type ReadConfig = Arc<dyn Fn() -> Config + Send + Sync>;
/// Changes the configuration and saves it.
pub type WriteConfig = Arc<dyn Fn(&mut dyn FnMut(&mut Config)) -> Result<(), String> + Send + Sync>;
/// Restarts the server (after the answer went out).
pub type RestartFn = Arc<dyn Fn() + Send + Sync>;

/// How long after a Connect or Disconnect answer the server restarts.
pub const RESTART_DELAY: Duration = Duration::from_millis(1500);

/// See the module docs.
pub struct StorageControl {
    cloud_dir: PathBuf,
    handle: Option<Arc<StoreHandle>>,
    connector: Connector,
    read: ReadConfig,
    write: WriteConfig,
    restart: Mutex<Option<RestartFn>>,
    /// A Connect or Disconnect changed what the server should open.
    restart_pending: AtomicBool,
    /// One Disconnect at a time.
    busy: Mutex<()>,
    /// Physical correction files nobody owns, from the startup sweep (D27).
    unowned_corrections: AtomicUsize,
    /// The notices about OCR files Bunko cannot use, from the last look at them.
    ocr_files: Mutex<Vec<Value>>,
    /// The folder field's looks: one at a time per client.
    pub looks: super::folder_look::OneLook,
}

impl std::fmt::Debug for StorageControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageControl")
            .field("cloud_dir", &self.cloud_dir)
            .field("mounted", &self.handle.as_ref().map(|h| &h.store_id))
            .finish_non_exhaustive()
    }
}

impl StorageControl {
    /// `handle`: the cloud store the server mounted (`None`: the library is on this
    /// disk). `connector`: `None` builds one on the live providers.
    pub fn new(
        cloud_dir: PathBuf,
        handle: Option<Arc<StoreHandle>>,
        read: ReadConfig,
        write: WriteConfig,
        connector: Option<Connector>,
    ) -> Arc<StorageControl> {
        let connector = connector.unwrap_or_else(|| {
            let (r, w) = (read.clone(), write.clone());
            Connector::new(
                cloud_dir.clone(),
                Arc::new(move || r().storage.library),
                Arc::new(move |choice: &LibraryChoice| {
                    w(&mut |c: &mut Config| choice.apply_to(&mut c.storage.library))
                }),
            )
        });
        let control = Arc::new(StorageControl {
            cloud_dir,
            handle,
            connector,
            read,
            write,
            restart: Mutex::new(None),
            restart_pending: AtomicBool::new(false),
            busy: Mutex::new(()),
            unowned_corrections: AtomicUsize::new(0),
            ocr_files: Mutex::default(),
            looks: Default::default(),
        });
        // "Use this account's library instead": the old store's Disconnect, drained.
        let weak = Arc::downgrade(&control);
        control.connector.set_release_old(Arc::new(move |id: &str| {
            let Some(c) = weak.upgrade() else {
                return Err("the server is stopping".into());
            };
            c.disconnect_store(id, &DisconnectMode::Drain(super::disconnect::DEFAULT_DRAIN))
                .map(|_| ())
                .map_err(switch_error)
        }));
        control
    }

    /// The live config of a running server (`core`), saved where it came from.
    pub fn for_core(
        core: &crate::core::Core,
        handle: Option<Arc<StoreHandle>>,
    ) -> Arc<StorageControl> {
        let (rc, wc) = (core.clone(), core.clone());
        Self::new(
            core.layout.cloud_dir(),
            handle,
            Arc::new(move || rc.config.read().clone()),
            Arc::new(move |f: &mut dyn FnMut(&mut Config)| {
                {
                    let mut c = wc.config.write();
                    f(&mut c);
                }
                wc.save_config().map_err(|e| e.to_string())
            }),
            None,
        )
    }

    pub fn set_restart(&self, f: RestartFn) {
        *self.restart.lock() = Some(f);
    }

    pub fn connector(&self) -> &Connector {
        &self.connector
    }

    /// The mounted cloud store (`None`: the library is on this disk).
    pub fn handle(&self) -> Option<&Arc<StoreHandle>> {
        self.handle.as_ref()
    }

    pub fn config(&self) -> Config {
        (self.read)()
    }

    /// A Connect or Disconnect is waiting for a restart to take effect.
    pub fn restart_pending(&self) -> bool {
        if self.restart_pending.load(Ordering::SeqCst) {
            return true;
        }
        let s = self.connector.status();
        s.state == "connected"
            && s.store_id.as_deref() != self.handle.as_ref().and_then(|h| h.store_id.as_deref())
    }

    /// Restart the server soon (after this answer goes out); false without a hook.
    pub fn restart_soon(&self) -> bool {
        let Some(f) = self.restart.lock().clone() else {
            return false;
        };
        tracing::info!("[STORAGE] Restarting the server to apply the library change");
        tokio::spawn(async move {
            tokio::time::sleep(RESTART_DELAY).await;
            f();
        });
        true
    }

    /// `library.storage`: the mounted store's block (or a library on this disk), the
    /// sign-in in progress (`connect`), and what the pages need to offer Connect.
    pub fn status_json(&self) -> Value {
        let config = (self.read)();
        let mut v = match &self.handle {
            Some(h) => h.status_json(),
            None => json!({
                "backend": "local",
                "provider": provider_name(LibraryBackend::Local),
                "folder": config.storage.layout().library(),
                "connected": true,
                "health": {"state": "online"},
                "problems": [],
            }),
        };
        let lib = &config.storage.library;
        if let Some(problems) = v["problems"].as_array_mut() {
            problems.extend(self.ocr_files.lock().iter().cloned());
            problems.extend(self.unowned_problem(lib));
        }
        v["connect"] = self.connector.status().as_json();
        v["restart_pending"] = json!(self.restart_pending());
        v["configured"] = configured_json(lib);
        v["disconnected"] = json!(lib.disconnected);
        v["local_folder"] = json!(config.storage.layout().with_cloud_library(false).library());
        v["serve_readers"] = json!(config.server.serve_readers);
        v["progress_user"] = json!(lib.progress_user);
        v
    }

    /// The startup sweep's count of physical correction files nobody owns (D27).
    pub fn set_unowned_corrections(&self, n: usize) {
        self.unowned_corrections.store(n, Ordering::SeqCst);
    }

    /// The notices of a look at the OCR files (`crate::ocr::unusable`).
    pub fn set_ocr_files(&self, problems: Vec<Value>) {
        *self.ocr_files.lock() = problems;
    }

    /// The `unowned-corrections` problem: physical correction files nobody sees. In a
    /// cloud library they are the progress user's once one is chosen (live).
    fn unowned_problem(&self, lib: &LibraryConfig) -> Option<Value> {
        let n = self.unowned_corrections.load(Ordering::SeqCst);
        let cloud = self.handle.is_some();
        let owned = cloud && lib.progress_user.as_deref().is_some_and(|u| !u.is_empty());
        if n == 0 || owned {
            return None;
        }
        let text = match n {
            1 => "1 correction file has no owner".to_string(),
            n => format!("{n} correction files have no owner"),
        };
        let hint = if cloud {
            if (self.read)().server.serve_readers {
                "These corrections stay in the library folder. Readers who connect through Bunko save their own corrections separately."
            } else {
                "Mokuro Reader can use these corrections directly from the library folder."
            }
        } else {
            "They are <volume>.edit.mokuro files in the library that no account wrote through this Bunko, so nobody sees them. To give one to an account, move it to users/<account>/edits/<the same library path>. This count is taken at start."
        };
        Some(json!({"kind": "unowned-corrections", "severity": "warn", "text": text, "hint": hint}))
    }

    /// The library folder field (`GET /setup/api/storage/folder`, `GET
    /// /_admin/api/storage/folder`). Blocking (it reads the disk).
    ///
    /// With `path`: what Bunko finds there for this caller ([`super::folder_look::look`]).
    /// Without: what the field offers this caller: `browse` (a browser on this
    /// computer: the folder browser answers it), the operator's `roots` (only to a
    /// caller elsewhere, the folders it may name), and a `suggestion` (this computer
    /// only, [`super::folder_look::suggestion`]).
    /// `ocr_only`: the setup that only adds OCR (purpose `simple`), where a folder
    /// Bunko cannot write is refused.
    pub fn folder_field(&self, path: Option<&str>, origin: RequestOrigin, ocr_only: bool) -> Value {
        use super::folder_look::{Asking, look, suggestion};
        let config = (self.read)();
        let lib = &config.storage.library;
        let base = self
            .cloud_dir
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default();
        let asker = origin.asker();
        let asking = Asking {
            base: &base,
            roots: &lib.folder_roots,
            asker,
            cloud_dir: &self.cloud_dir,
            ocr_only,
        };
        if let Some(p) = path.filter(|p| !p.trim().is_empty()) {
            return json!(look(p, &asking));
        }
        let here = asker.anywhere();
        let roots: Vec<String> = if here {
            Vec::new()
        } else {
            lib.folder_roots
                .iter()
                .map(|r| r.display().to_string())
                .collect()
        };
        json!({
            "browse": here,
            "roots": roots,
            "suggestion": suggestion(&bunko_core::storage::home_dir(), &asking),
        })
    }

    /// Start a sign-in. `restart_after`: restart the server once it connected (admin,
    /// CLI); the setup wizard restarts at its finish instead.
    pub fn connect(
        self: &Arc<Self>,
        req: ConnectRequest,
        origin: RequestOrigin,
        restart_after: bool,
    ) -> Result<ConnectStatus, String> {
        let status = self.connector.start(req, origin)?;
        if restart_after {
            self.restart_when_connected(status.session);
        }
        Ok(status)
    }

    pub async fn apply_preview(&self, session: u64) -> Result<ConnectStatus, String> {
        let status = self.connector.apply_preview(session).await?;
        self.restart_pending.store(true, Ordering::SeqCst);
        self.restart_soon();
        Ok(status)
    }

    /// The account choice of `account-mismatch` (§7).
    pub async fn decide_account(
        self: &Arc<Self>,
        use_this_account: bool,
        restart_after: bool,
    ) -> Result<ConnectStatus, String> {
        let s = self.connector.decide_account(use_this_account).await?;
        if restart_after && s.state == "connected" {
            self.restart_pending.store(true, Ordering::SeqCst);
            self.restart_soon();
        }
        Ok(s)
    }

    fn restart_when_connected(self: &Arc<Self>, session: u64) {
        let me = self.clone();
        tokio::spawn(async move {
            let s = me
                .connector
                .wait_for(
                    |s| s.session != session || !(s.in_progress() || s.state == "starting"),
                    Duration::from_secs(3 * 3600),
                )
                .await;
            if s.session == session && s.state == "connected" {
                me.restart_pending.store(true, Ordering::SeqCst);
                me.restart_soon();
            }
        });
    }

    /// Change provider signs out immediately. Give active uploads a short head
    /// start, then keep the durable outbox under its original store ID. Normal
    /// Disconnect would mark the directory for deletion at the next startup.
    pub fn change_provider(&self, expected: Option<&str>) -> Result<usize, String> {
        let _one = self.busy.lock();
        let active = self.handle.as_ref().and_then(|h| h.store_id.as_deref());
        if expected != active
            || self.restart_pending()
            || self.connector.status().state == "applying"
        {
            return Err("The active library changed. Reopen setup to continue.".into());
        }
        self.connector.cancel();
        let Some(handle) = &self.handle else {
            return Ok(0);
        };
        let creds = CredentialStore::open(&self.cloud_dir).map_err(|e| e.to_string())?;
        // A library that could not be opened can have a saved sign-in but no mount.
        let mut id = active.map(str::to_owned);
        if id.is_none() {
            for key in creds.store_ids().map_err(|e| e.to_string())? {
                let entry = creds.get(&key).map_err(|e| e.to_string())?;
                if entry.is_some_and(|c| c.provider == handle.backend.as_str()) {
                    if id.is_some() {
                        return Err("Bunko couldn’t identify which account to disconnect.".into());
                    }
                    id = Some(key);
                }
            }
        }
        // Persist the signed-out state first. A folder would otherwise mount
        // itself again from its path after restart, even without a saved login.
        (self.write)(&mut |c| c.storage.library.disconnected = true)?;
        if let Some(store) = &handle.store {
            store.wait_outbox_idle(Duration::from_secs(3));
            if let Err(e) = store.release_lease(Duration::from_secs(3)) {
                tracing::warn!("Provider unavailable during sign-out, the lease will expire: {e}");
            }
        }
        if let Some(id) = id {
            creds.remove(&id).map_err(|e| e.to_string())?;
        }
        self.restart_pending.store(true, Ordering::SeqCst);
        Ok(handle.owed().total())
    }

    /// The library on this disk again (`backend: local`). Refused while a cloud store
    /// that ran here still has its credentials: that needs its Disconnect.
    pub fn use_local(&self) -> Result<(), String> {
        if let Some(which) = self.connected_store_on_file() {
            return Err(format!(
                "this Bunko manages {which}: disconnect it first (it is a different library)"
            ));
        }
        let was_cloud = self.handle.is_some();
        (self.write)(&mut |c: &mut Config| {
            c.storage.library.backend = LibraryBackend::Local;
            c.storage.library.disconnected = false;
        })?;
        if was_cloud {
            self.restart_pending.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Which library a store with credentials that ran here is: "a Google Drive
    /// library", "the library in /srv/manga".
    fn connected_store_on_file(&self) -> Option<String> {
        let creds = CredentialStore::open(&self.cloud_dir).ok()?;
        for id in creds.store_ids().ok()? {
            if store_ran(&self.cloud_dir, &id)
                && let Ok(Some(c)) = creds.get(&id)
            {
                if c.provider == super::folder::PROVIDER {
                    return Some(format!(
                        "the library in {}",
                        c.account_label
                            .as_deref()
                            .or(c.account_id.as_deref())
                            .unwrap_or("a folder")
                    ));
                }
                let name = LibraryBackend::parse(&c.provider)
                    .map(provider_name)
                    .unwrap_or("cloud");
                return Some(format!("a {name} library"));
            }
        }
        None
    }

    /// The admin's Take over (§9.2).
    pub fn take_over(&self) -> Result<(), String> {
        match &self.handle {
            Some(h) => h.take_over().map_err(|e| e.to_string()),
            None => Err("the library is on this disk".into()),
        }
    }

    /// An explicit Quit: write `released` into the cloud library's marker (§9.2 step
    /// 5), within `timeout`. `Ok(false)`: no cloud library, or no lease runs. Blocking.
    pub fn release_on_quit(&self, timeout: Duration) -> std::io::Result<bool> {
        match self.handle.as_ref().and_then(|h| h.store.as_ref()) {
            Some(s) => s.release_lease(timeout),
            None => Ok(false),
        }
    }

    /// "Leave it to {name}" (§9.2): the question about that Bunko is not asked again.
    pub fn leave_lease_to(&self, instance_id: &str) -> Result<(), String> {
        match &self.handle {
            Some(h) => h.leave_lease_to(instance_id).map_err(|e| e.to_string()),
            None => Err("the library is on this disk".into()),
        }
    }

    /// "Keep this copy" (`this`) / "Keep that copy" (`that`) of a `case-merge-blocked`
    /// conflict (§5.9). Blocking. Returns the merge group that trashes the other copy.
    pub fn resolve_conflict(&self, id: i64, choice: &str) -> Result<String, String> {
        let Some(choice) = bunko_remote::ResolveChoice::parse(choice) else {
            return Err("choice: \"this\" or \"that\"".into());
        };
        match &self.handle {
            Some(h) => h.resolve_conflict(id, choice).map_err(|e| e.to_string()),
            None => Err("the library is on this disk".into()),
        }
    }

    /// Disconnect the cloud library (§7). Blocking. The mounted store when one runs;
    /// otherwise the store on file (a pairing change, a server that could not open
    /// it), opened here to drain it. Afterwards a restart is pending.
    pub fn disconnect(&self, mode: &DisconnectMode) -> Result<DisconnectReport, DisconnectError> {
        let _one = self.busy.lock();
        let report = match &self.handle {
            Some(h) if h.connected() => h.disconnect(&self.cloud_dir, mode)?,
            _ => self.disconnect_on_file(mode)?,
        };
        self.connector.cancel();
        self.restart_pending.store(true, Ordering::SeqCst);
        Ok(report)
    }

    /// Disconnect one store by id: the mounted one, or one opened here for it.
    fn disconnect_store(
        &self,
        id: &str,
        mode: &DisconnectMode,
    ) -> Result<DisconnectReport, DisconnectError> {
        let _one = self.busy.lock();
        if let Some(h) = &self.handle
            && h.connected()
            && h.store_id.as_deref() == Some(id)
        {
            return h.disconnect(&self.cloud_dir, mode);
        }
        self.disconnect_one_on_file(id, mode)
    }

    /// Every store with credentials here (those that ran first), each disconnected.
    fn disconnect_on_file(
        &self,
        mode: &DisconnectMode,
    ) -> Result<DisconnectReport, DisconnectError> {
        let creds = CredentialStore::open(&self.cloud_dir)
            .map_err(|e| DisconnectError::Failed(e.to_string()))?;
        let ids = creds
            .store_ids()
            .map_err(|e| DisconnectError::Failed(e.to_string()))?;
        let mut last = DisconnectReport::default();
        let (ran, fresh): (Vec<String>, Vec<String>) = ids
            .into_iter()
            .partition(|id| store_ran(&self.cloud_dir, id));
        for id in fresh {
            last.credentials_removed |= remove_store(&self.cloud_dir, &id)
                .map_err(|e| DisconnectError::Failed(e.to_string()))?;
            last.store_id = Some(id);
        }
        for id in ran {
            last = self.disconnect_one_on_file(&id, mode)?;
        }
        Ok(last)
    }

    /// Open the store `id` on file here (its own provider and pairing), then run its
    /// Disconnect. A store that cannot be opened can still be discarded.
    fn disconnect_one_on_file(
        &self,
        id: &str,
        mode: &DisconnectMode,
    ) -> Result<DisconnectReport, DisconnectError> {
        let creds = CredentialStore::open(&self.cloud_dir)
            .map_err(|e| DisconnectError::Failed(e.to_string()))?;
        let Some(cred) = creds
            .get(id)
            .map_err(|e| DisconnectError::Failed(e.to_string()))?
        else {
            return Ok(DisconnectReport {
                store_id: Some(id.to_string()),
                ..DisconnectReport::default()
            });
        };
        let mut config = (self.read)();
        if let Some(b) = LibraryBackend::parse(&cred.provider) {
            config.storage.library.backend = b;
        }
        if let Some(p) = cred.client_id.as_deref().and_then(pairing_of_client) {
            config.storage.library.google_project = p;
        }
        // A folder store's account is its folder: an older folder can still be drained.
        if cred.provider == super::folder::PROVIDER
            && let Some(path) = cred.account_id.as_deref()
        {
            config.storage.library.path = Some(PathBuf::from(path));
        }
        let layout = config.storage.layout();
        let opened = open_library_store(&config, &layout)
            .map_err(|e| DisconnectError::Failed(e.to_string()))?;
        match opened {
            Some((_store, _guard, handle)) if handle.store_id.as_deref() == Some(id) => {
                handle.disconnect(&self.cloud_dir, mode)
            }
            _ if *mode == DisconnectMode::Discard => {
                let removed = remove_store(&self.cloud_dir, id)
                    .map_err(|e| DisconnectError::Failed(e.to_string()))?;
                Ok(DisconnectReport {
                    store_id: Some(id.to_string()),
                    credentials_removed: removed,
                    ..DisconnectReport::default()
                })
            }
            _ => Err(DisconnectError::Failed(format!(
                "the library on file (store {id}) cannot be opened with this configuration to upload what it still owes: choose Discard to drop it, or restore its settings first"
            ))),
        }
    }
}

fn switch_error(error: DisconnectError) -> String {
    match error {
        DisconnectError::Owed(o) => format!(
            "The current library still has {}. Let it finish syncing, then try again.",
            o.describe()
        ),
        DisconnectError::Failed(e) => e,
    }
}

/// What the configuration names (it may differ from the mounted store until the
/// restart), and what a Connect may offer.
fn configured_json(lib: &LibraryConfig) -> Value {
    let custom = lib.oauth.google.any() || lib.google_project.as_str() == "custom";
    let (loopback, device) = lib.google_flows();
    json!({
        "backend": lib.backend.as_str(),
        "folder": lib.folder,
        "google_project": lib.google_project.as_str(),
        "custom_pairing": custom,
        "custom_pairing_label": custom.then(|| pairing_label(&format!(
            "custom:{}",
            lib.oauth.google.client_id.as_deref().or(lib.oauth.google.device_client_id.as_deref()).unwrap_or("")
        ))),
        "google_flows": {"loopback": loopback, "device": device},
        "webdav": {
            "url": lib.webdav.url,
            "username": lib.webdav.username,
            "allow_http": lib.webdav.allow_http,
        },
        "path": lib.path,
        "pinned": {
            "backend": std::env::var("MOKURO_LIBRARY_BACKEND").ok().filter(|v| !v.trim().is_empty()),
            "path": std::env::var("MOKURO_LIBRARY_PATH").ok().filter(|v| !v.trim().is_empty()),
            "google_project": std::env::var("MOKURO_GOOGLE_PROJECT").ok().filter(|v| !v.trim().is_empty()),
            "serve_readers": std::env::var("MOKURO_SERVE_READERS").ok().filter(|v| !v.trim().is_empty()),
        },
    })
}

fn hhmm(t: std::time::SystemTime) -> String {
    let t = time::OffsetDateTime::from(t);
    format!("{:02}:{:02} UTC", t.hour(), t.minute())
}

/// A storage's answer as one line of a hint: the page keeps line breaks, and an answer can be
/// a whole page of HTML or JSON.
fn one_line(answer: &str) -> String {
    answer.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Removals the feed holds back ([`EngineState::Suspect`]): what happened, and what the
/// admin can do. Nothing here applies them: the feed does so once two listings agree, and
/// waits for a changed root to come back (`FeedConfig::suspect_relist`, a fixed 10 minutes).
fn held_removals(folder: bool, engine: Option<EngineState>) -> (&'static str, &'static str) {
    let root_changed = matches!(
        engine,
        Some(EngineState::Suspect {
            root_changed: true,
            ..
        })
    );
    if root_changed {
        return (
            if folder {
                "The library folder was removed or renamed: Bunko holds the removal of its files"
            } else {
                "The cloud folder was removed, renamed or moved: Bunko holds the removal of its files"
            },
            // Not every cloud service finds a folder in a new place or under a new name.
            if folder {
                "Put it back in its place, under its old name. Bunko looks every 10 minutes and then goes on by itself; until then it removes nothing. If you moved it on purpose, disconnect the library in Storage and connect the folder in its new place."
            } else {
                "Put it back in its place, under its old name. Bunko looks every 10 minutes and then goes on by itself; until then it removes nothing."
            },
        );
    }
    if folder {
        (
            "Many files disappeared from the library folder at once: Bunko holds those removals",
            "Bunko lists the folder again every 10 minutes. When two lists in a row miss the same files, it takes them out of the library by itself. If they should not be gone, put them back before that, for example from a backup.",
        )
    } else {
        (
            "Many files disappeared from the cloud folder at once: Bunko holds those removals",
            "Bunko lists the folder again every 10 minutes. When two lists in a row miss the same files, it takes them out of the library by itself. If they should not be gone, put them back before that, for example from the provider's trash.",
        )
    }
}

/// A waiting write that failed this often while the library answered is a problem to show.
const REFUSED_AFTER: u32 = 3;

/// The store's `problems[]` (§11): kinds `storage-auth`, `storage-offline`,
/// `storage-throttled`, `storage-full`, `storage-transfer-quota`, `storage-conflict`,
/// `storage-lease`, `storage-not-writable`, `storage-refused`. Each
/// `{kind, severity, text, hint}`.
pub fn storage_problems(
    h: &StoreHandle,
    health: &Health,
    conflicts: usize,
    disk: Option<&bunko_remote::room::DiskReport>,
) -> Vec<Value> {
    let name = provider_name(h.backend);
    let folder = h.backend == LibraryBackend::Folder;
    let path = h
        .path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut push = |kind: &str, severity: &str, text: String, hint: Option<String>| {
        out.push(json!({"kind": kind, "severity": severity, "text": text, "hint": hint}));
    };
    if let Some((configured, connected)) = &h.pairing_change {
        push(
            "storage-auth",
            "fail",
            "The Google pairing changed; disconnect the old library first".into(),
            Some(format!(
                "Configured: {}. Connected: {}. Disconnect the old library in Storage (or `mokuro-bunko library disconnect`), then connect with the new pairing.",
                pairing_label(configured),
                pairing_label(connected)
            )),
        );
    } else if !h.connected() {
        push(
            "storage-auth",
            "fail",
            if folder {
                "The library folder is not connected".into()
            } else {
                format!("The {name} library is not connected")
            },
            h.problem().map(str::to_string),
        );
    }
    match health {
        Health::NeedsReauth if h.connected() => {
            let hint = (h.backend == LibraryBackend::GDrive).then(|| {
                "Access was removed. Signing out of Google Drive in Mokuro Reader does this, because it removes access for every Mokuro app.".to_string()
            });
            push(
                "storage-auth",
                "fail",
                format!("Sign in to {name} again"),
                hint,
            );
        }
        Health::Offline if folder => push(
            "storage-offline",
            "warn",
            "The library folder cannot be reached: Bunko keeps retrying".into(),
            Some(format!(
                "Is the drive or network share connected? Bunko looks at {path}. If you \
                 emptied that folder on purpose, put any file into it."
            )),
        ),
        Health::Offline => push(
            "storage-offline",
            "warn",
            format!("{name} cannot be reached: Bunko keeps retrying"),
            h.store
                .as_ref()
                .and_then(|s| s.feed_failing())
                .map(|e| format!("The last try: {}", one_line(&e))),
        ),
        Health::Degraded { retry_at } => push(
            "storage-throttled",
            "warn",
            format!(
                "{name} asked Bunko to slow down: retrying at {}",
                hhmm(*retry_at)
            ),
            None,
        ),
        Health::Blocked(Blocked::StorageFull) if folder => push(
            "storage-full",
            "fail",
            "The disk that holds the library folder is full: results wait in the outbox".into(),
            Some("Free some space on that disk.".into()),
        ),
        Health::Blocked(Blocked::StorageFull) => push(
            "storage-full",
            "fail",
            format!("The {name} storage is full: results wait in the outbox"),
            Some("Free some space in the cloud account, or get more.".into()),
        ),
        Health::Blocked(_) => push(
            "storage-transfer-quota",
            "warn",
            format!("Paused: {name} transfer quota"),
            Some("Bunko resumes by itself when the quota resets.".into()),
        ),
        Health::LeaseHeld { by } => push(
            "storage-lease",
            "warn",
            format!("Another Bunko ({by}) is using this library"),
            Some(
                "This Bunko writes nothing to it. To use this one instead: Storage → Use this computer instead."
                    .into(),
            ),
        ),
        Health::Suspect => {
            let (text, hint) = held_removals(folder, h.engine_state());
            push("storage-conflict", "warn", text.into(), Some(hint.into()));
        }
        _ => {}
    }
    // The library answers, and still something of Bunko's cannot go on.
    let answers = matches!(
        health,
        Health::Online | Health::Syncing { .. } | Health::Suspect
    );
    if let Some(store) = h.store.as_ref().filter(|_| answers) {
        if let Some(error) = store.claim_refused() {
            push(
                "storage-not-writable",
                "fail",
                "Bunko cannot write to this library: new OCR work waits".into(),
                Some(format!(
                    "Bunko keeps trying. If this stays, its account needs write access to the library folder. The last answer: {}",
                    one_line(&error)
                )),
            );
        }
        if let Some(error) = store.claim_unread() {
            push(
                "storage-offline",
                "warn",
                "Bunko could not check whether another Bunko uses this library: new OCR work waits"
                    .into(),
                Some(format!(
                    "Bunko tries again by itself. The last answer: {}",
                    one_line(&error)
                )),
            );
        }
        let refused: Vec<_> = store
            .outbox()
            .into_iter()
            .filter(|o| matches!(o.state, "PREFLIGHT" | "UPLOADING") && o.attempts >= REFUSED_AFTER)
            .collect();
        if let Some(first) = refused.first() {
            push(
                "storage-refused",
                "warn",
                format!(
                    "The library does not take {} of Bunko's files ({}): they wait and are tried again",
                    refused.len(),
                    first.dest
                ),
                Some(format!(
                    "Bunko's account needs write access to the folder, and the storage needs room. The last answer: {}",
                    one_line(first.last_error.as_deref().unwrap_or("none"))
                )),
            );
        }
    }
    // The disk under Bunko's own data (its caches, index and outbox), not the
    // provider's storage.
    match disk.map(|d| (d.state, d.floor.unwrap_or_default())) {
        Some((bunko_remote::room::DiskState::Full, _)) => push(
            "storage-disk-full",
            "fail",
            "The server's disk is full or cannot be written: the library is served without caching, uploads are refused".into(),
            Some("Free space on the disk that holds Bunko's data folder. Bunko goes on by itself once there is room.".into()),
        ),
        Some((bunko_remote::room::DiskState::Low, floor)) => push(
            "storage-disk-low",
            "warn",
            format!(
                "The server's disk has less than {} free: before it writes, Bunko deletes cached archives, then cached small files; while that is not enough, new OCR work waits and uploads are refused",
                super::human_bytes(floor)
            ),
            Some("Free space on the disk that holds Bunko's data folder, or lower the library's cache budgets (see docs/configuration.md).".into()),
        ),
        Some((bunko_remote::room::DiskState::Unknown, _)) => push(
            "storage-disk-unknown",
            "warn",
            format!(
                "The size of the server's disk cannot be read: {}",
                super::unknown_disk_text(disk.and_then(|d| d.sized_to))
            ),
            Some("Bunko reads the disk that holds its data folder; a network volume that does not report its size has no free-space floor.".into()),
        ),
        _ => {}
    }
    if conflicts > 0 {
        push(
            "storage-conflict",
            "warn",
            format!(
                "{conflicts} conflict{} in the {} folder",
                if conflicts == 1 { "" } else { "s" },
                if folder { "library" } else { "cloud" }
            ),
            Some("See Storage → Conflicts.".into()),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A library folder is chosen by its path, so a moved one can be connected in its new
    /// place. A cloud service is asked for the folder by name, and not all of it by each:
    /// the page promises nothing there.
    #[test]
    fn only_a_moved_library_folder_can_be_connected_again() {
        let moved = Some(EngineState::Suspect {
            pending_removals: 0,
            root_changed: true,
        });
        let back = "Put it back in its place, under its old name. Bunko looks every 10 minutes and then goes on by itself; until then it removes nothing.";
        assert_eq!(held_removals(false, moved.clone()).1, back);
        let (text, hint) = held_removals(true, moved);
        assert_eq!(
            text,
            "The library folder was removed or renamed: Bunko holds the removal of its files"
        );
        let connect = "If you moved it on purpose, disconnect the library in Storage and connect the folder in its new place.";
        assert_eq!(hint, format!("{back} {connect}"));
    }
}
