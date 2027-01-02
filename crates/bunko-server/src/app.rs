//! Application assembly: startup validation, services, the router in 0.5.2's
//! precedence order (spec http-webdav §2.1), and ordered shutdown.

use crate::auth::{self};
use crate::backend::DbAuthBackend;
use crate::core::{Core, RequestCtx};
use crate::http::{base_href, cors, headers, static_files};
use crate::ops::dyndns::DynDnsService;
use crate::ops::tunnel::TunnelService;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bunko_core::{Config, StorageLayout};
use bunko_db::{Database, DbOptions};
use http::StatusCode;
use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::info;

/// What the binary tells the server about itself.
#[derive(Clone, Default)]
pub struct ServeOptions {
    pub verbose: bool,
    /// `full`, `full-cuda`, ... or `lite`.
    pub flavor: &'static str,
    /// Local OCR (full build): starts an in-process processor over the real engines.
    pub local: Option<Arc<dyn crate::ocr::LocalProcessorFactory>>,
    /// The machine this server runs on (the admin panel's "This server", the setup's
    /// OCR step); the binary supplies it.
    pub machine: Option<Arc<dyn crate::machine::Machine>>,
    /// The password hash cost; None is the production cost (12). Tests lower it.
    pub bcrypt_cost: Option<u32>,
    /// The library's pass timings; None is the production policy. Tests shorten them.
    pub library_policy: Option<bunko_library::DebouncePolicy>,
}

/// The database's options: the config's, with the hash cost a test set.
fn db_options(config: &Config, opts: &ServeOptions) -> DbOptions {
    let mut options = DbOptions::from(&config.database);
    if let Some(cost) = opts.bcrypt_cost {
        options.bcrypt_cost = cost;
    }
    options
}

/// The library's pass timings: the production policy, or the shorter one a test set.
fn library_policy(opts: &ServeOptions) -> bunko_library::DebouncePolicy {
    opts.library_policy.unwrap_or_default()
}

/// 0.5.2 `_validate_startup_environment`: directories exist and are writable; TLS
/// material is present and valid. The message is printed as
/// `Startup validation failed: <msg>` and the process exits 2. `Some`: a warning for the
/// log (which may not be up yet), when the start goes on without room on the disk.
pub fn validate_startup(config: &Config) -> Result<Option<String>, String> {
    validate_startup_by(config, &bunko_core::storage::probe_room)
}

/// [`validate_startup`] by the write test `probe`.
fn validate_startup_by(
    config: &Config,
    probe: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Result<Option<String>, String> {
    let layout = config.storage.layout();
    layout.ensure_directories().map_err(|e| {
        format!(
            "Could not create storage directories under {}: {e}",
            layout.base.display()
        )
    })?;
    let mut full = Vec::new();
    let mut writable = |path: &Path, label: &str| -> Result<(), String> {
        if !StorageLayout::assert_writable_dir(path, label, probe)? {
            full.push(format!("{} ({label})", path.display()));
        }
        Ok(())
    };
    writable(&layout.base, "storage.base_path")?;
    // A cloud library's root is a mount point, never a folder on this disk.
    if !layout.cloud_library() {
        writable(&layout.library(), "storage.library_path")?;
    }
    writable(&layout.inbox(), "storage.inbox_path")?;
    writable(&layout.users(), "storage.users_path")?;
    if config.ssl.enabled {
        validate_tls(&config.ssl, &mut writable)?;
    }
    Ok((!full.is_empty())
        .then(|| crate::full_disk::words::LOG_START.replace("{folders}", &full.join(", "))))
}

// unmounted: the std calls here touch only the TLS certificate and key paths (config).
#[allow(clippy::disallowed_methods)]
fn validate_tls(
    ssl: &bunko_core::config::SslConfig,
    writable: &mut dyn FnMut(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    if ssl.auto_cert {
        let (cert, key) = crate::tls::default_cert_paths();
        for (p, label) in [
            (&cert, "ssl auto-cert directory"),
            (&key, "ssl auto-key directory"),
        ] {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
                writable(parent, label)?;
            }
        }
        return Ok(());
    }
    let cert = bunko_core::storage::expand_user(Path::new(&ssl.cert_file));
    let key = bunko_core::storage::expand_user(Path::new(&ssl.key_file));
    if !cert.is_file() {
        return Err(format!(
            "SSL certificate file not found: {}",
            cert.display()
        ));
    }
    if !key.is_file() {
        return Err(format!("SSL private key file not found: {}", key.display()));
    }
    let (errors, _warnings) = crate::tls::validate_pair(&cert, &key);
    match errors.into_iter().next() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The long-lived services, kept for shutdown and for wiring into modules.
pub struct Services {
    pub core: Core,
    pub db: Arc<Database>,
    pub dyndns: DynDnsService,
    pub tunnel: TunnelService,
    pub updates: crate::admin::UpdateService,
    pub dav: bunko_dav::Dav,
    pub dav_hooks: Arc<crate::davhooks::ServerDavHooks>,
    pub library: Arc<crate::library::LibraryRuntime>,
    pub ocr: crate::ocr::OcrControl,
    /// Cover thumbnails for library volumes (started by `serve_router`).
    pub thumbs: Arc<crate::thumbs::Thumbnails>,
    /// Usage analytics (`analytics.sqlite`; the accounting layer and the admin API).
    pub analytics: crate::analytics::Analytics,
    pub stop: CancellationToken,
    /// Set by the admin "Update and restart" action: the binary re-execs after shutdown.
    pub restart_requested: Arc<std::sync::atomic::AtomicBool>,
    /// Set by an explicit Quit (the tray's menu, `POST /control/stop` with
    /// `release`) before `stop` is cancelled: a cloud library's marker says
    /// `released` on the way out, so another Bunko takes the library at once. Never
    /// set by a restart or a signal.
    pub release_on_quit: Arc<std::sync::atomic::AtomicBool>,
    /// Requests that write (uploads, moves, deletes, processor results) being served
    /// now: an automatic update restarts only when there are none.
    pub writes: WritesInFlight,
    /// First-run state: the setup code and its sessions (shared with the accounts
    /// routes; [`announce_setup`] issues the code).
    pub setup: crate::accounts::SetupFlag,
    /// A cloud library's store (`storage.library.backend` is not `local`): status for
    /// the admin panel, the first-sync wait; `None` for a library on this disk.
    pub storage: Option<Arc<crate::storage::StoreHandle>>,
    /// Connect / Disconnect a cloud library (setup wizard, admin Storage panel, the
    /// local control API).
    pub storage_control: Arc<crate::storage::StorageControl>,
    /// The time between two looks for OCR files Bunko cannot use ([`SidecarWatch`]).
    /// Tests shorten it before [`start_library_services`].
    pub sidecar_look_every: Duration,
    /// Stops the auth backend holding additions for series folder adoption
    /// ([`DbAuthBackend::adoption_waiver`]).
    adoption_waiver: Arc<std::sync::atomic::AtomicBool>,
    /// A cloud library: the store's change events drop the PROPFIND listings they
    /// touch at once (spec §10).
    _listing_watch: Option<bunko_store::WatchGuard>,
    /// The library root mounted (a `LocalStore`, or the cloud store) for as long as the
    /// services live (last, so it is unmounted after everything else has been dropped).
    _library_mount: bunko_store::MountGuard,
}

/// Counts the writing requests in flight ([`Services::writes`]).
#[derive(Clone, Default, Debug)]
pub struct WritesInFlight(Arc<std::sync::atomic::AtomicUsize>);

impl WritesInFlight {
    pub fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

struct WriteGuard(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for WriteGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn count_writes(
    axum::extract::State(w): axum::extract::State<WritesInFlight>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let writes = !matches!(
        req.method().as_str(),
        "GET" | "HEAD" | "OPTIONS" | "PROPFIND"
    );
    let _guard = writes.then(|| {
        w.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        WriteGuard(w.0.clone())
    });
    next.run(req).await
}

/// Library paths resolve as on NTFS (0.5.3 `PathCaseMiddleware`): a request spelled
/// `kingdom/` reaches the `Kingdom/` already on disk, so no layer above the filesystem
/// ever sees -- or creates -- a second spelling of one folder. Rewrites the path of a
/// `/mokuro-reader/<library path>` request and a MOVE/COPY `Destination`; segments naming
/// nothing on disk keep the client's spelling.
pub async fn path_case_middleware(
    State(path_case): State<bunko_dav::PathCase>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let (parts, body) = req.into_parts();
    if !bunko_dav::PathCase::may_rewrite(&parts) {
        return next.run(Request::from_parts(parts, body)).await;
    }
    let rewritten = bunko_core::mem::spawn_blocking(move || {
        let mut parts = parts;
        path_case.rewrite_request(&mut parts);
        parts
    })
    .await;
    match rewritten {
        Ok(parts) => next.run(Request::from_parts(parts, body)).await,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The automatic update's view of this server: OCR claims and writing requests.
struct ServerQuiet {
    ocr: crate::ocr::OcrControl,
    writes: WritesInFlight,
}

impl crate::admin::Quiet for ServerQuiet {
    fn drain(&self, on: bool) -> futures_util::future::BoxFuture<'_, ()> {
        Box::pin(self.ocr.set_update_drain(on))
    }

    fn busy(&self) -> futures_util::future::BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            let mut parts: Vec<String> = self.ocr.in_flight().await.into_iter().collect();
            let w = self.writes.count();
            if w > 0 {
                parts.push(format!("{w} upload(s) or other write(s)"));
            }
            (!parts.is_empty()).then(|| parts.join(", "))
        })
    }
}

impl Services {
    pub fn new(
        config: Config,
        config_path: Option<PathBuf>,
        opts: &ServeOptions,
    ) -> anyhow::Result<Self> {
        // A test-cloud setting in a build without test hooks: refuse rather than ignore.
        crate::storage::test_cloud::refuse_if_set().map_err(anyhow::Error::msg)?;
        // Everything built here that keeps a runtime handle (the library's timers, the
        // PROPFIND cache's refreshes, the OCR control) belongs to the background runtime.
        let _background = crate::rt::enter();
        let flavor = opts.flavor;
        let db_options = db_options(&config, opts);
        let layout = config.storage.layout();
        // Before anything below touches the library: the cloud store (mounted at its
        // synthetic root, which every `layout.library()` below names), or the disk.
        let (library_mount, storage, layout) =
            match crate::storage::open_library_store(&config, &layout)? {
                Some((store, guard, handle)) => {
                    let layout = layout.with_library_root(store.root());
                    (guard, Some(handle), layout)
                }
                None => {
                    for r in crate::storage::doctor::reserved_series_rows(&layout.library(), None) {
                        tracing::warn!("[STORAGE] {}. {}", r.detail, r.hint.unwrap_or_default());
                    }
                    // Names held in two spellings (a case-sensitive disk): one folder walk,
                    // off the startup path.
                    let library = layout.library();
                    std::thread::spawn(move || {
                        for r in crate::storage::doctor::case_variant_rows(&library) {
                            tracing::warn!(
                                "[STORAGE] {}: {}. {}",
                                r.label,
                                r.detail,
                                r.hint.unwrap_or_default()
                            );
                        }
                    });
                    (crate::library::mount_local(&layout.library()), None, layout)
                }
            };
        let db = Database::open_with(layout.database(), &db_options).map_err(|e| {
            // Where not even an empty file can be made, SQLite only says "unable to open".
            let no_room = || {
                bunko_core::storage::probe_room(&layout.base)
                    .is_err_and(|e| bunko_remote::disk::no_space(&e))
            };
            if e.is_disk_full() || no_room() {
                let disk = crate::full_disk::FullDisk::new(layout.base.clone());
                anyhow::anyhow!("{} ({e})", disk.no_start())
            } else {
                e.into()
            }
        })?;
        let db = Arc::new(db);
        // The first 0.8 start of a 0.7 library (its series folders not adopted yet): the
        // volume files released readers read otherwise than rule 2, and those spelled
        // unlike their archive, are logged once (doctor lists them any time). A cloud
        // library's are read from its index once it is in sync: doctor cannot see them.
        if storage.is_none() && db.series_folder_adoption_pending().unwrap_or(false) {
            let library = layout.library();
            std::thread::spawn(move || {
                for r in crate::storage::doctor::name_reading_rows(&library) {
                    tracing::info!(
                        "[STORAGE] {}: {}. {}",
                        r.label,
                        r.detail,
                        r.hint.unwrap_or_default()
                    );
                }
            });
        }
        let dyndns = DynDnsService::new(config.dyndns.clone());
        let config = Arc::new(RwLock::new(config));
        let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
        let adoption_waiver = backend.adoption_waiver();
        let updates = crate::admin::UpdateService::from_config(config.clone(), flavor);
        // The PROPFIND cache takes half of the cache budget (server.cache_mb).
        let cache_mb = config.read().server.cache_mb.max(2) as usize;
        let dav_config = bunko_dav::DavConfig {
            propfind_cache: bunko_dav::CacheConfig {
                budget_bytes: cache_mb * 1024 * 1024 / 2,
                ..Default::default()
            },
            ..Default::default()
        };
        let dav = bunko_dav::Dav::new(&layout, dav_config)?;
        let dav_hooks = Arc::new(crate::davhooks::ServerDavHooks::new(
            db.clone(),
            layout.library(),
        ));
        let core = Core::with_layout(config, config_path, backend, layout.clone());
        core.full_disk.look();
        // The desktop app's pages (`admin.in_app`): no network port while readers are not
        // served or no admin account with a password exists; without readers the app's
        // owner is the admin, so no setup is owed (crate::accounts::local).
        let setup = crate::accounts::SetupFlag::default();
        {
            let has_admin = crate::accounts::local::admin_with_password(&db)?;
            let c = core.config.read();
            let app = crate::accounts::local::app_interface(&c, has_admin);
            core.app_interface
                .store(app, std::sync::atomic::Ordering::SeqCst);
            if c.admin.in_app && !c.server.serve_readers {
                setup.mark_complete();
            }
        }
        let storage_control = crate::storage::StorageControl::for_core(&core, storage.clone());
        let late_ocr: Arc<std::sync::OnceLock<crate::ocr::OcrControl>> =
            Arc::new(std::sync::OnceLock::new());
        let library = {
            let mut deps = crate::library::RuntimeDeps::new(core.clone(), db.clone());
            deps.hooks.archive_events = Some(Arc::new(LateArchiveEvents(late_ocr.clone())));
            deps.locks = Arc::new(DavPathLocks(dav.write_locks().clone()));
            deps.hold_until_start = storage.is_some();
            deps.policy = library_policy(opts);
            let cache = dav.propfind_cache().clone();
            deps.hooks.propfind_refresh = Some(Arc::new(move || {
                cache.schedule_refresh(Duration::from_secs(5))
            }));
            crate::library::LibraryRuntime::new(deps)
        };
        dav_hooks.add_listener(library.clone());
        let thumbs = Arc::new(crate::thumbs::Thumbnails::default());
        thumbs.set_locks(Arc::new(DavPathLocks(dav.write_locks().clone())));
        dav_hooks.add_listener(thumbs.clone());
        let ocr = {
            let store: Arc<dyn bunko_library::MetadataStore> = library.store().clone();
            let lib = library.clone();
            let facts = crate::ocr::types::StoreFacts {
                store,
                library: layout.library(),
                installed: Some(Arc::new(move |cbz: &Path| lib.on_library_write(cbz))),
                thumbnails: Some({
                    let t = thumbs.clone();
                    Arc::new(move || t.pending())
                }),
            };
            crate::ocr::OcrControl::new(crate::ocr::OcrDeps {
                core: core.clone(),
                db: Some(db.clone()),
                facts: Arc::new(facts),
                locks: Arc::new(DavPathLocks(dav.write_locks().clone())),
                local: opts.local.clone(),
                clock: None,
            })
        };
        let _ = late_ocr.set(ocr.clone());
        {
            // The queue file v2 over HTTP: a finished job leaves its series' file once
            // the series' metadata has no recompile pending (§5.4); a connected store's
            // instance id is the one its files carry.
            let lib = Arc::downgrade(&library);
            ocr.series_queue_state()
                .set_settled(Arc::new(move |folder: &str| {
                    lib.upgrade()
                        .is_none_or(|l| !l.series_regeneration_pending(folder))
                }));
            if let Some(id) = storage.as_ref().and_then(|s| s.instance_id()) {
                ocr.series_queue_state().set_instance_id(&id);
            }
            // The store's copy: the lease holder writes each series' file (§6), from
            // the same queue.
            if let Some(s) = &storage {
                s.set_series_queue_source(Arc::new(
                    crate::ocr::series_queue::StoreQueueSource::new(
                        ocr.clone(),
                        Arc::downgrade(&library),
                    ),
                ));
            }
        }
        dav_hooks.add_listener(Arc::new(ocr.clone()));
        let analytics = crate::analytics::Analytics::open(crate::analytics::AnalyticsDeps {
            core: core.clone(),
            db: db.clone(),
            library: Some(library.clone()),
        })?;
        let listing_watch = storage
            .as_ref()
            .and_then(|_| watch_listings(&dav, &layout.library()));
        if let Some(handle) = &storage {
            // Changes made directly in the cloud run the hooks a DAV write runs (D20).
            handle.set_hooks(Arc::new(
                crate::storage::ServerCloudHooks::new(
                    layout.library(),
                    dav_hooks.clone(),
                    library.clone(),
                    db.clone(),
                )
                .with_thumbnails(thumbs.clone())
                .with_overlays(dav.overlays()),
            ));
            // Case variants merge into the oldest spelling (§5.9).
            handle.set_case_merge_policy(Arc::new(crate::storage::ServerCaseMergePolicy::new(
                layout.library(),
                core.clone(),
                db.clone(),
            )));
        }
        Ok(Services {
            storage,
            storage_control,
            sidecar_look_every: crate::ocr::unusable::LOOK_EVERY,
            adoption_waiver,
            _listing_watch: listing_watch,
            core,
            db,
            dyndns,
            tunnel: TunnelService::default(),
            updates,
            dav,
            dav_hooks,
            library,
            ocr,
            thumbs,
            analytics,
            stop: CancellationToken::new(),
            restart_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            release_on_quit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            writes: WritesInFlight::default(),
            setup,
            _library_mount: library_mount,
        })
    }
}

/// Drop the cached PROPFIND listings a store change touches (the path's own, its
/// ancestors' and its descendants'), as a DAV write does for its own changes; a
/// `Rescan` drops them all (spec §10). The progress user's per-user tree is in no
/// shared listing (each caller's own is appended per request), so its changes drop
/// nothing, as its DAV writes do not; nor do a series' OCR queue file's (queue file
/// v2), which no listing shows and the lease holder rewrites as jobs start and end.
fn watch_listings(dav: &bunko_dav::Dav, library: &Path) -> Option<bunko_store::WatchGuard> {
    let store = bunko_store::store_for(library)?;
    let (dav, root) = (dav.clone(), library.to_path_buf());
    let sink: bunko_store::WatchSink = Arc::new(move |ev: bunko_store::WatchEvent| {
        match ev.path().and_then(|p| crate::ocr::types::rel_of(&root, p)) {
            Some(rel) if bunko_core::reader_tree::is_per_user_rel(&rel) => {}
            Some(rel)
                if rel.split('/').count() >= 2
                    && rel.rsplit('/').next().is_some_and(|n| {
                        bunko_core::names::is_fixed_name(n, bunko_core::names::SERIES_QUEUE_FILE)
                    }) => {}
            Some(rel) => dav.invalidate_listing(&[format!("/{}/{rel}", auth::paths::READER_ROOT)]),
            None => dav.propfind_cache().invalidate(),
        }
    });
    match store.watch(sink) {
        Ok(guard) => Some(guard),
        Err(e) => {
            tracing::warn!("[STORAGE] PROPFIND listings refresh on a timer only: {e}");
            None
        }
    }
}

/// Library watcher → OCR queue, bound once the OCR control exists.
struct LateArchiveEvents(Arc<std::sync::OnceLock<crate::ocr::OcrControl>>);

impl crate::library::ArchiveEvents for LateArchiveEvents {
    fn archive_added(&self, cbz: &Path) {
        if let Some(o) = self.0.get() {
            o.archive_arrived(cbz);
        }
    }
    fn archive_removed(&self, cbz: &Path) {
        if let Some(o) = self.0.get() {
            o.archives_removed(&[cbz.to_path_buf()]);
        }
    }
}

/// The metadata compiler takes the same per-path write locks as WebDAV writes.
struct DavPathLocks(bunko_dav::PathWriteLocks);

impl bunko_library::service::PathWriteLocks for DavPathLocks {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
        self.0.try_lock(path).map(|g| Box::new(g) as Box<dyn Send>)
    }
}

/// The handler WebDAV requests fall through to, after authentication and authorisation.
pub type DavFallback = Arc<
    dyn Fn(Request, RequestCtx) -> futures_util::future::BoxFuture<'static, Response> + Send + Sync,
>;

#[derive(Clone)]
struct FallbackState {
    core: Core,
    dav: DavFallback,
    library: Option<crate::library::LibraryDeps>,
}

impl axum::extract::FromRef<FallbackState> for Core {
    fn from_ref(s: &FallbackState) -> Core {
        s.core.clone()
    }
}

/// Authenticate + authorise (spec §4.3) then hand the request to WebDAV.
async fn dav_fallback(
    State(st): State<FallbackState>,
    ctx: RequestCtx,
    mut req: Request,
) -> Response {
    let path = percent_encoding::percent_decode_str(req.uri().path())
        .decode_utf8_lossy()
        .into_owned();
    let destination = req
        .headers()
        .get("destination")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let anon = st.core.anonymous_access();
    let backend = st.core.backend.clone();
    let grant = match auth::authorize_grant(
        req.method(),
        &path,
        destination.as_deref(),
        &ctx.identity,
        anon,
        backend.as_ref(),
    ) {
        Ok(grant) => grant,
        Err(denied) => {
            let resp = denied.into_response();
            // A refused PUT still answers with the upload verdict JSON (spec http-webdav §9).
            return if req.method() == http::Method::PUT {
                bunko_dav::put_refusal_verdict(&path, resp)
            } else {
                resp
            };
        }
    };
    // Without readers WebDAV only serves processors' archive fetches (also checked in
    // `readers_gate`); the rest (`/`, `/inbox`, ...) is not mounted.
    if !st.core.config.read().server.serve_readers {
        if !is_reader_path(&path) {
            return text_status(StatusCode::NOT_FOUND, "Not found");
        }
        if let Some(refused) = refuse_reader(req.method(), &path, &ctx.identity) {
            return refused;
        }
    }
    if let Some(lib) = &st.library
        && crate::library::is_series_put(req.method(), &path)
    {
        return crate::library::series_put(lib, req, ctx).await;
    }
    req.extensions_mut().insert(grant);
    (st.dav)(req, ctx).await
}

/// The WebDAV handler over `bunko-dav`, with the server's hooks. `core` carries the
/// live config: who owns the cloud root's per-user files is decided from it on every
/// request ([`Core::owns_cloud_root`]), so an admin's change needs no restart.
pub fn dav_handler(
    dav: bunko_dav::Dav,
    hooks: Arc<crate::davhooks::ServerDavHooks>,
    core: Core,
) -> DavFallback {
    let nginx_accel = std::env::var("MOKURO_NGINX_ACCEL").is_ok_and(|v| v.trim() == "1");
    Arc::new(move |req, ctx| {
        let dav = dav.clone();
        let hooks: Arc<dyn bunko_dav::DavHooks> = hooks.clone();
        let owns_cloud_root = core.owns_cloud_root(ctx.identity.username());
        let grant = req.extensions().get::<auth::Grant>().copied();
        let personal_only = grant == Some(auth::Grant::Personal);
        let ownership_recheck =
            (grant == Some(auth::Grant::Owner)).then(|| ownership_recheck(&core, &req, &ctx));
        Box::pin(async move {
            let dctx = bunko_dav::DavContext {
                username: ctx.identity.username().map(str::to_string),
                role: ctx.identity.role(),
                owns_cloud_root,
                personal_only,
                ownership_recheck,
                nginx_accel,
                client_ip: Some(ctx.client_ip.clone()),
                hooks,
            };
            dav.handle(req, dctx).await
        })
    })
}

/// The same auth decision made again (series owners, 0.8): the request a grant of
/// [`auth::Grant::Owner`] admitted, asked just before DAV writes. A name that is one of the
/// account's own corrections by now gives no right to the library's file. Blocking.
fn ownership_recheck(core: &Core, req: &Request, ctx: &RequestCtx) -> bunko_dav::OwnershipRecheck {
    let method = req.method().clone();
    let path = percent_encoding::percent_decode_str(req.uri().path())
        .decode_utf8_lossy()
        .into_owned();
    let destination = req
        .headers()
        .get("destination")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let identity = ctx.identity.clone();
    let anon = core.anonymous_access();
    let backend = core.backend.clone();
    Arc::new(move || {
        auth::authorize_grant(
            &method,
            &path,
            destination.as_deref(),
            &identity,
            anon,
            backend.as_ref(),
        )
        .and_then(|grant| match grant {
            auth::Grant::Personal => Err(auth::own_correction_now()),
            _ => Ok(()),
        })
        .map_err(auth::Denied::into_refusal)
    })
}

/// 0.5.2 put `AuthMiddleware` in front of the admin and processor APIs: anonymous or
/// wrongly-roled requests get its 401/403 text answers before the module runs.
async fn auth_gate(
    State(core): State<Core>,
    ctx: RequestCtx,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let path = percent_encoding::percent_decode_str(req.uri().path())
        .decode_utf8_lossy()
        .into_owned();
    if auth::paths::is_admin_path(&path) || auth::paths::is_processor_path(&path) {
        let anon = core.anonymous_access();
        if let Err(denied) = auth::authorize(
            req.method(),
            &path,
            None,
            &ctx.identity,
            anon,
            core.backend.as_ref(),
        ) {
            if auth::paths::is_processor_path(&path)
                && matches!(denied.status.as_u16(), 401 | 429)
                && let (Some(user), Some(cb)) =
                    (&ctx.identity.attempted_username, PROCESSOR_REFUSALS.get())
            {
                cb(user, &format!("invalid credentials from {}", ctx.client_ip));
            }
            return denied.into_response();
        }
    }
    next.run(req).await
}

/// `/mokuro-reader` and everything under it (percent-decoded).
pub(crate) fn is_reader_path(path: &str) -> bool {
    path.strip_prefix('/')
        .and_then(|p| p.strip_prefix(auth::paths::READER_ROOT))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Without readers, a `/mokuro-reader/` request passes only as a processor's `GET` or
/// `HEAD` of a library file (the archive fetch, PROTOCOL.md step 5): `None`. Anything
/// else is refused, 401 anonymous (or the credential's own 401/429), 403 signed in.
fn refuse_reader(method: &http::Method, path: &str, identity: &auth::Identity) -> Option<Response> {
    let fetch = matches!(method.as_str(), "GET" | "HEAD")
        && auth::paths::is_library_path(path)
        && identity.role() == bunko_core::Role::Processor;
    if fetch {
        return None;
    }
    if !identity.authenticated() {
        let message = identity
            .error
            .clone()
            .unwrap_or_else(|| "Authentication required".into());
        let status = if message.contains("Too many failed attempts") {
            StatusCode::TOO_MANY_REQUESTS
        } else {
            StatusCode::UNAUTHORIZED
        };
        return Some(
            auth::Denied {
                status,
                message,
                bearer: identity.bearer_failed,
                detail: None,
                retry_after: None,
            }
            .into_response(),
        );
    }
    Some(text_status(
        StatusCode::FORBIDDEN,
        "This server does not serve readers (server.serve_readers is off)",
    ))
}

fn text_status(status: StatusCode, message: &str) -> Response {
    auth::Denied {
        status,
        message: message.to_string(),
        bearer: false,
        detail: None,
        retry_after: None,
    }
    .into_response()
}

/// `server.serve_readers: false` (read per request): the catalog (`/catalog*`, its
/// manifest included) answers 404, and `/mokuro-reader/` is limited to processors'
/// archive fetches ([`refuse_reader`]) before the queue file or WebDAV see it. The rest
/// of WebDAV is cut off in [`dav_fallback`].
async fn readers_gate(
    State(core): State<Core>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    if core.config.read().server.serve_readers || req.method() == http::Method::OPTIONS {
        return next.run(req).await;
    }
    let path = percent_encoding::percent_decode_str(req.uri().path())
        .decode_utf8_lossy()
        .into_owned();
    if path == "/catalog" || path.starts_with("/catalog/") {
        return text_status(StatusCode::NOT_FOUND, "Not found");
    }
    if !is_reader_path(&path) {
        return next.run(req).await;
    }
    let (mut parts, body) = req.into_parts();
    let Ok(ctx) = <RequestCtx as axum::extract::FromRequestParts<Core>>::from_request_parts(
        &mut parts, &core,
    )
    .await;
    match refuse_reader(&parts.method, &path, &ctx.identity) {
        Some(refused) => refused,
        None => next.run(Request::from_parts(parts, body)).await,
    }
}

type RefusalHook = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// Where refused processor logins are reported (the registry's admin-panel list).
static PROCESSOR_REFUSALS: std::sync::OnceLock<RefusalHook> = std::sync::OnceLock::new();

/// Assemble the router: module routers (each with its own state) in 0.5.2 precedence,
/// then the authenticated WebDAV fallback, wrapped by CORS and security headers.
pub fn build_router(core: Core, modules: Vec<Router>, dav: DavFallback) -> Router {
    build_router_with(core, modules, dav, None, None, |r| r)
}

/// [`build_router`] with `inner` applied inside CORS and the security headers (for
/// gates that must see every request, like the `/` home/setup redirect), and the
/// request accounting (`analytics`) as the second-outermost layer, just inside the
/// request log: it sees every request, including those answered early.
pub fn build_router_with(
    core: Core,
    modules: Vec<Router>,
    dav: DavFallback,
    library: Option<crate::library::LibraryDeps>,
    analytics: Option<crate::analytics::Analytics>,
    inner: impl FnOnce(Router) -> Router,
) -> Router {
    let mut app: Router = Router::new()
        .route("/robots.txt", get(static_files::robots))
        .route("/_static/{*file}", get(static_files::shared_static));
    for m in modules {
        app = app.merge(m);
    }
    let fallback_state = FallbackState {
        core: core.clone(),
        dav,
        library,
    };
    let dav_router: Router = Router::new()
        .fallback(dav_fallback)
        .with_state(fallback_state);
    // A method a module route does not take (PUT /login/x, HEAD /) goes to WebDAV, as 0.5.2.
    let mna = dav_router.clone();
    let app = app
        .method_not_allowed_fallback(move |req: Request| {
            let svc = mna.clone();
            async move {
                tower::ServiceExt::oneshot(svc, req)
                    .await
                    .unwrap_or_else(|e| match e {})
            }
        })
        .fallback_service(dav_router);
    let app = inner(app.layer(axum::middleware::from_fn_with_state(
        core.clone(),
        auth_gate,
    )))
    .layer(axum::middleware::from_fn_with_state(
        core.clone(),
        readers_gate,
    ))
    // Outside the `/` gate (the home page) and every module's pages.
    .layer(axum::middleware::from_fn(base_href::inject))
    // Inside CORS: a reader on another site reads the answer too.
    .layer(axum::middleware::from_fn_with_state(
        core.clone(),
        crate::full_disk::middleware,
    ))
    .layer(axum::middleware::from_fn_with_state(
        core.clone(),
        cors::cors,
    ))
    .layer(axum::middleware::from_fn(headers::path_guard))
    .layer(axum::middleware::from_fn(headers::security_headers));
    let app = match analytics {
        Some(a) => app.layer(axum::middleware::from_fn_with_state(
            a,
            crate::analytics::layer,
        )),
        None => app,
    };
    app.layer(axum::middleware::from_fn(
        |req: Request, next: axum::middleware::Next| async move {
            if headers::request_log_enabled() {
                headers::request_log(req, next).await
            } else {
                next.run(req).await
            }
        },
    ))
}

/// Bind, serve until SIGINT/SIGTERM, shut down in order.
pub async fn serve_router(services: &Services, app: Router) -> anyhow::Result<()> {
    serve_router_with(services, app, None).await
}

/// [`serve_router`] with the automatic update's installer (`update.auto`; the binary
/// supplies it).
pub async fn serve_router_with(
    services: &Services,
    app: Router,
    installer: Option<Arc<dyn bunko_update::auto::ReleaseInstaller>>,
) -> anyhow::Result<()> {
    let (host, port, ssl) = {
        let c = services.core.config.read();
        (c.server.host.clone(), c.server.port, c.ssl.clone())
    };
    let tls = crate::tls::server_config(&ssl)?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    // The network port: now, or for the desktop app's pages (`admin.in_app`) only once
    // readers connect with an admin account (`Core::open_network`).
    let listener = if services.core.app_interface() {
        info!(
            "The setup and admin pages are in the desktop app (admin.in_app): no network port is open until readers connect"
        );
        None
    } else {
        Some(tokio::net::TcpListener::bind((host.as_str(), port)).await?)
    };
    let waiting = listener.is_none().then(|| services.core.network.wait());
    let started = |listener: &tokio::net::TcpListener| -> std::io::Result<()> {
        let bound = listener.local_addr()?;
        *services.core.listener.write() = Some(bound.ip());
        info!(
            "Starting mokuro-bunko server on {scheme}://{}:{}",
            bound.ip(),
            bound.port()
        );
        if ssl.enabled {
            info!("SSL: {}", crate::tls::describe(&ssl));
        }
        Ok(())
    };
    if let Some(l) = &listener {
        started(l)?;
    }
    // An admin without a password signs in only while Bunko is closed to others: a
    // start that finds it open (a changed listen address, readers, registration,
    // Dynamic DNS) ends that admin's sign-ins (crate::accounts::local).
    {
        let tunnel = services.tunnel.clone();
        *services.core.tunnel_up.write() = Some(Arc::new(move || tunnel.running()));
    }
    crate::accounts::local::revoke_passwordless_tokens_if_open(&services.core, &services.db);
    let stop = services.stop.clone();
    tokio::spawn({
        let stop = stop.clone();
        async move {
            crate::serve::shutdown_signal().await;
            stop.cancel();
        }
    });
    // The background services start on the background runtime (crate::rt): nothing
    // they spawn competes with requests for the serving runtime's threads.
    let thumbs = {
        let _background = crate::rt::enter();
        if services.core.config.read().dyndns.enabled {
            services.dyndns.start();
        }
        if let Some(installer) = installer {
            let (flag, stop2) = (services.restart_requested.clone(), stop.clone());
            services.updates.set_auto(crate::admin::AutoDeps {
                installer,
                quiet: Arc::new(ServerQuiet {
                    ocr: services.ocr.clone(),
                    writes: services.writes.clone(),
                }),
                restart: Arc::new(move || {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    stop2.cancel();
                }),
                storage: services.core.layout.base.clone(),
            });
        }
        services.updates.start(stop.clone());
        services.analytics.start(stop.clone());
        tokio::spawn(crate::full_disk::watch(services.core.clone(), stop.clone()));
        start_library_services(services, stop.clone())
    };
    let gauges = Some(services.analytics.gauges().clone());
    let listener = match (listener, waiting) {
        (Some(l), _) => Some(l),
        (None, Some(rx)) => {
            let opened = tokio::select! {
                got = rx => got.ok(),
                _ = stop.cancelled() => None,
            };
            if let Some(l) = &opened {
                started(l)?;
            }
            opened
        }
        (None, None) => None,
    };
    match listener {
        Some(l) => {
            crate::serve::serve_with(l, app, tls, stop, Duration::from_secs(5), gauges).await?;
        }
        // Stopped before the network port ever opened.
        None => stop.cancelled().await,
    }
    // A Quit hands a cloud library over first, before the slow stops below (the tray
    // kills a process that takes too long): the fence shuts, so OCR results that land
    // while OCR stops wait in the outbox for the next run.
    release_on_quit(services).await;
    // Ordered shutdown (0.5.2 shutdown_app order, plus the new services). Analytics
    // first: every response has recorded by now, and its last window is written
    // before the library and the databases go.
    services.analytics.stop().await;
    let _ = thumbs.await;
    services.ocr.stop().await;
    services.library.stop().await;
    services.dyndns.stop();
    services.dav.shutdown();
    services.updates.stop().await;
    services.tunnel.stop().await;
    Ok(())
}

/// How long a Quit waits for the `released` marker write before it goes anyway (the
/// marker then runs out after its ttl).
pub const RELEASE_ON_QUIT_WAIT: Duration = Duration::from_secs(5);

/// An explicit Quit ([`Services::release_on_quit`], never a restart): write
/// `released` into a cloud library's marker, so another Bunko takes it at once. At
/// most [`RELEASE_ON_QUIT_WAIT`].
async fn release_on_quit(services: &Services) {
    use std::sync::atomic::Ordering;
    if !services.release_on_quit.load(Ordering::SeqCst)
        || services.restart_requested.load(Ordering::SeqCst)
    {
        return;
    }
    let control = services.storage_control.clone();
    let done =
        bunko_core::mem::spawn_blocking(move || control.release_on_quit(RELEASE_ON_QUIT_WAIT))
            .await;
    match done {
        Ok(Ok(true)) => {
            info!("Quit: the cloud library is handed over (its marker says \"released\")")
        }
        Ok(Ok(false)) => {}
        Ok(Err(e)) => tracing::warn!(
            "Quit: could not write \"released\" into the library's marker ({e}); another \
             Bunko takes the library once the marker runs out"
        ),
        Err(e) => tracing::warn!("Quit: releasing the library: {e}"),
    }
}

/// How long the library services wait for a cloud store's first sync before they start
/// on what the index holds so far.
pub const CLOUD_STEADY_WAIT: Duration = Duration::from_secs(15 * 60);
/// How often that wait logs its progress.
const CLOUD_STEADY_LOG_EVERY: Duration = Duration::from_secs(30);
/// How often a series folder owner adoption that could not be done is tried again.
const ADOPTION_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the metadata passes wait for a cloud store's first adoption (§9.4) before
/// they start anyway.
pub const CLOUD_ADOPTION_WAIT: Duration = Duration::from_secs(60 * 60);

/// Start the library runtime (watcher, metadata timers), the cover loop and the OCR
/// scheduler. The returned task ends with the cover loop (at `stop`).
///
/// On a library on this disk they start at once. On a cloud library the queue answers
/// immediately, and its first scan waits for the complete listing. The covers can start
/// after [`CLOUD_STEADY_WAIT`] even with a partial listing, and are made as archives
/// arrive, not by a periodic walk. The OCR files Bunko cannot use are looked for on both
/// ([`SidecarWatch`]; D13: report-only on remote).
pub fn start_library_services(
    services: &Services,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let config = services.core.config.clone();
    let library_dir = services.core.layout.library();
    let Some(storage) = services.storage.clone() else {
        services.library.start();
        {
            // The series folders that existed before 0.8 get their owners first: until
            // then uploaders' additions wait (auth answers 503). Then the first look for
            // OCR files Bunko cannot use, off the request path, and the corrections
            // written into the shared folder before 0.8 go to their writers (after: the
            // two sweeps would race for the same files). The same pass lets JPEG XL
            // volumes an older server marked `.nocover` get their cover.
            let (lib, db) = (library_dir.clone(), services.db.clone());
            let corrections = CorrectionSweeper::of(services);
            let mut sidecars = SidecarWatch::of(services);
            let first = bunko_core::mem::spawn_blocking(move || {
                crate::library::adopt_series_folder_owners(&db, &lib);
                sidecars.look(true);
                crate::thumbs::clear_jxl_nocovers(&lib);
                corrections.run(true);
                sidecars
            });
            // A first try that could not adopt is tried again (F4).
            let (lib, db, stop) = (library_dir.clone(), services.db.clone(), stop.clone());
            tokio::spawn(async move {
                if let Ok(sidecars) = first.await {
                    tokio::spawn(sidecars.run(stop.clone()));
                }
                crate::library::adopt_series_folder_owners_until_done(
                    db,
                    lib,
                    ADOPTION_RETRY,
                    stop,
                )
                .await;
            });
        }
        let thumbs = services
            .thumbs
            .spawn(config, library_dir, stop.child_token());
        services.ocr.start(stop.child_token());
        return thumbs;
    };
    let (library, thumbs, ocr) = (
        services.library.clone(),
        services.thumbs.clone(),
        services.ocr.clone(),
    );
    let corrections = CorrectionSweeper::of(services);
    let mut sidecars = SidecarWatch::of(services);
    ocr.start_waiting_for_library(stop.child_token());
    let (db, owners_root) = (services.db.clone(), library_dir.clone());
    let adoption_waiver = services.adoption_waiver.clone();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let steady = loop {
            let h = storage.clone();
            let wait =
                bunko_core::mem::spawn_blocking(move || h.wait_synced(CLOUD_STEADY_LOG_EVERY));
            let steady = tokio::select! {
                _ = stop.cancelled() => return,
                r = wait => r.unwrap_or(false),
            };
            if steady {
                if storage.connected() {
                    info!(
                        "[STORAGE] The {} library is in sync: starting the library services",
                        storage.backend.as_str()
                    );
                } else {
                    info!(
                        "[STORAGE] The {} library is not connected: starting the library services on an empty library",
                        storage.backend.as_str()
                    );
                }
                break true;
            }
            if started.elapsed() >= CLOUD_STEADY_WAIT {
                tracing::warn!(
                    "[STORAGE] The {} library is still not in sync after {} min ({:?}): starting the library services on what is indexed so far",
                    storage.backend.as_str(),
                    CLOUD_STEADY_WAIT.as_secs() / 60,
                    storage.engine_state()
                );
                break false;
            }
            info!(
                "[STORAGE] Waiting for the first sync of the {} library: {:?}",
                storage.backend.as_str(),
                storage.engine_state()
            );
        };
        if steady {
            ocr.send(crate::ocr::sched::Msg::LibraryReady);
        }
        // Series folder owners are adopted from the whole listing only: on a store that
        // is not in sync yet, once it is (uploaders' additions wait until then). A
        // library that is not connected has nothing listed to adopt from, and no
        // addition reaches its folders: additions are not held, and a later start
        // adopts (F4).
        if !storage.connected() {
            adoption_waiver.store(true, std::sync::atomic::Ordering::Relaxed);
            if db.series_folder_adoption_pending().unwrap_or(false) {
                tracing::warn!(
                    "[LIBRARY] The library is not connected: its series folders get their owners at a later start"
                );
            }
        } else {
            let (h, stop) = (storage.clone(), stop.clone());
            tokio::spawn(async move {
                if !steady {
                    loop {
                        let h = h.clone();
                        let wait = bunko_core::mem::spawn_blocking(move || {
                            h.wait_synced(CLOUD_STEADY_LOG_EVERY)
                        });
                        tokio::select! {
                            _ = stop.cancelled() => return,
                            r = wait => if r.unwrap_or(false) { break },
                        }
                    }
                    ocr.send(crate::ocr::sched::Msg::LibraryReady);
                }
                if db.series_folder_adoption_pending().unwrap_or(false) {
                    let library = owners_root.clone();
                    bunko_core::mem::spawn_blocking(move || {
                        for r in crate::storage::doctor::name_reading_rows(&library) {
                            tracing::info!(
                                "[STORAGE] {}: {}. {}",
                                r.label,
                                r.detail,
                                r.hint.unwrap_or_default()
                            );
                        }
                    });
                }
                crate::library::adopt_series_folder_owners_until_done(
                    db,
                    owners_root,
                    ADOPTION_RETRY,
                    stop,
                )
                .await;
            });
        }
        // The cloud folder's corrections are the progress user's: with none chosen they
        // are only counted, never moved out of the folder.
        let owned = config
            .read()
            .storage
            .library
            .progress_user
            .as_deref()
            .is_some_and(|u| !u.is_empty());
        if !owned {
            bunko_core::mem::spawn_blocking(move || corrections.run(false));
        }
        {
            // doctor cannot see the cloud folder: the reserved-name finding is logged here.
            let (lib, folder) = (library_dir.clone(), storage.folder.clone());
            bunko_core::mem::spawn_blocking(move || {
                for r in crate::storage::doctor::reserved_series_rows(&lib, Some(&folder)) {
                    tracing::warn!("[STORAGE] {}. {}", r.detail, r.hint.unwrap_or_default());
                }
            });
        }
        let covers = thumbs.spawn_remote(library_dir, stop.child_token());
        // A metadata pass before first adoption would compile series whose series.json
        // is not read yet (each waits for its submission and is compiled again when it
        // is answered): adoption compiles every series it ingests, the startup pass
        // then the rest.
        let adopting = std::time::Instant::now();
        let mut told = false;
        while !storage.adopted() {
            if adopting.elapsed() >= CLOUD_ADOPTION_WAIT {
                tracing::warn!(
                    "[STORAGE] The {} library's series.json files are still being read after {} min: starting the metadata passes anyway",
                    storage.backend.as_str(),
                    CLOUD_ADOPTION_WAIT.as_secs() / 60
                );
                break;
            }
            if !told {
                info!(
                    "[STORAGE] Reading the {} library's series.json files before the first metadata pass",
                    storage.backend.as_str()
                );
                told = true;
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
        library.start();
        let first = bunko_core::mem::spawn_blocking(move || {
            sidecars.look(true);
            sidecars
        });
        if let Ok(sidecars) = first.await {
            tokio::spawn(sidecars.run(stop));
        }
        let _ = covers.await;
    })
}

/// The startup sweep of physical correction files (D27): `adopt` gives each to its
/// last writer (a library on this disk), else they are only counted. Off the request
/// path; the count goes to the storage status.
struct CorrectionSweeper {
    db: Arc<Database>,
    overlays: bunko_dav::PersonalOverlays,
    control: Arc<crate::storage::StorageControl>,
}

impl CorrectionSweeper {
    fn of(services: &Services) -> Self {
        Self {
            db: services.db.clone(),
            overlays: services.dav.overlays(),
            control: services.storage_control.clone(),
        }
    }

    /// Blocking.
    fn run(&self, adopt: bool) {
        let sweep = crate::library::adopt_unowned_corrections(&self.db, &self.overlays, adopt);
        self.control.set_unowned_corrections(sweep.unowned);
    }
}

/// The looks for OCR files Bunko cannot use ([`crate::ocr::unusable`]). What they find
/// goes to the storage status.
pub struct SidecarWatch {
    core: Core,
    db: Arc<Database>,
    library: Arc<crate::library::LibraryRuntime>,
    locks: crate::ocr::types::PathLocks,
    control: Arc<crate::storage::StorageControl>,
    ocr: crate::ocr::OcrControl,
    looks: crate::ocr::unusable::Looks,
    every: Duration,
}

impl SidecarWatch {
    pub fn of(services: &Services) -> Self {
        Self {
            core: services.core.clone(),
            db: services.db.clone(),
            library: services.library.clone(),
            locks: Arc::new(DavPathLocks(services.dav.write_locks().clone())),
            control: services.storage_control.clone(),
            ocr: services.ocr.clone(),
            looks: Default::default(),
            every: services.sidecar_look_every,
        }
    }

    /// One look. In a connected folder or cloud library only while its store is online:
    /// what cannot be read while it is away says nothing about the file. Blocking.
    pub fn look(&mut self, start: bool) {
        let rows = self.core.config.read().ocr.generations.clone();
        let at = crate::ocr::unusable::At {
            library: &self.core.layout.library(),
            db: Some(&self.db),
            locks: &self.locks,
            rows: &rows,
            changed: &|path| self.library.on_library_change(path),
            ocr: &|| self.ocr.can_run(),
            check: &crate::ocr::unusable::read,
        };
        let online = |s: &crate::storage::StoreHandle| s.health() == bunko_store::Health::Online;
        match self.control.handle() {
            None => {
                self.looks.look(&at, start);
            }
            Some(store) => {
                if !online(store) {
                    return;
                }
                self.looks.report(&at);
                if !online(store) {
                    return;
                }
            }
        }
        self.control.set_ocr_files(self.looks.problems());
    }

    /// A look every [`Services::sidecar_look_every`], until `stop`.
    /// The second comes as soon as OCR can run when a file waits for that: this server's own
    /// is not up yet at the first.
    async fn run(mut self, stop: CancellationToken) {
        let mut first = true;
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(self.every) => {}
                _ = self.ocr.until_it_can_run(), if first && self.looks.wait_for_ocr() => {}
            }
            first = false;
            let look = bunko_core::mem::spawn_blocking(move || {
                self.look(false);
                self
            });
            match look.await {
                Ok(looked) => self = looked,
                Err(e) => return tracing::warn!("Looking for unusable sidecars: {e}"),
            }
        }
    }
}

/// Build every module router and the WebDAV fallback for these services. Modules are
/// added here as they land; the order is 0.5.2's precedence (spec http-webdav §2.1).
pub fn assemble(services: &Services, opts: &ServeOptions) -> Router {
    assemble_all(services, opts).main
}

/// The routers of a server: the network port's, and the desktop app's pages.
pub struct Assembled {
    /// What the network port serves ([`assemble`]).
    pub main: Router,
    /// The desktop app's pages ([`app_pages`]), for the binary's control listener.
    pub app: Router,
}

/// [`assemble`], and the desktop app's pages over the same modules ([`app_pages`]).
pub fn assemble_all(services: &Services, opts: &ServeOptions) -> Assembled {
    let ocr = services.ocr.clone();
    let refused: RefusalHook = {
        let ocr = ocr.clone();
        Arc::new(move |u: &str, why: &str| ocr.record_failed_login(u, why))
    };
    let _ = PROCESSOR_REFUSALS.set(refused.clone());
    let drop: crate::admin::DropProcessors = {
        let ocr = ocr.clone();
        Arc::new(move |u: &str, why: &str| ocr.drop_account(u, why))
    };
    let mut accounts =
        crate::accounts::AccountsDeps::new(services.core.clone(), services.db.clone());
    accounts.setup = services.setup.clone();
    accounts.library = Some(services.library.counts());
    accounts.health = Some(Arc::new(ocr.clone()));
    accounts.hooks.on_processor_login_refused = Some(refused);
    accounts.hooks.drop_processor_account = Some(drop.clone());
    let mut library = crate::library::LibraryDeps::new(
        services.core.clone(),
        services.db.clone(),
        services.library.clone(),
    );
    library.popular = Some(services.analytics.popularity().clone());
    let glue = Arc::new(crate::glue::OcrGlue(ocr.clone()));
    library.ocr_status = Some(glue.clone());
    library.outlook = Some(glue);
    let core_for_layers = services.core.clone();
    library.layer_order = Some(Arc::new(move || {
        core_for_layers
            .config
            .read()
            .ocr
            .generations
            .iter()
            .filter(|g| g.runnable() && !g.primary)
            .map(|g| g.name.clone())
            .collect()
    }));
    let restart = {
        let flag = services.restart_requested.clone();
        let stop = services.stop.clone();
        Arc::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            stop.cancel();
        }) as Arc<dyn Fn() + Send + Sync>
    };
    if let Some(m) = &opts.machine {
        let stop = services.stop.clone();
        let release = services.release_on_quit.clone();
        m.attach(crate::machine::MachineHooks {
            restart: restart.clone(),
            // A stop for good (the setup made this machine a processor): a cloud
            // library is handed over, as on Quit.
            stop: Arc::new(move || {
                release.store(true, std::sync::atomic::Ordering::SeqCst);
                stop.cancel();
            }),
            ocr: ocr.clone(),
        });
    }
    accounts.machine = opts.machine.clone();
    accounts.dyndns = Some(services.dyndns.clone());
    accounts.restart = Some(restart.clone());
    accounts.setup_env = crate::accounts::SetupEnv::from_process();
    services.storage_control.set_restart(restart.clone());
    accounts.storage = Some(services.storage_control.clone());
    let admin = crate::admin::AdminDeps {
        dav: services.dav.clone(),
        core: services.core.clone(),
        db: services.db.clone(),
        ocr: Arc::new(ocr.clone()),
        tunnel: Some(services.tunnel.clone()),
        dyndns: Some(services.dyndns.clone()),
        updates: Some(services.updates.clone()),
        drop_processors: Some(drop),
        restart: Some(restart),
        machine: opts.machine.clone(),
        storage: services.storage.clone(),
        storage_control: Some(services.storage_control.clone()),
        analytics: Some(services.analytics.clone()),
    };
    let queue = crate::ocr::queue_router(ocr.clone());
    let mut modules: Vec<Router> = vec![
        crate::accounts::router(accounts.clone()),
        queue.clone(),
        crate::library::router(library.clone()),
        crate::ocr::processor_router(ocr.clone()),
    ];
    // 0.5.2 mounted the admin panel and API only with `admin.enabled` (server.py);
    // off, `/_admin…` still passes the auth gate and then falls through to WebDAV.
    let admin = services.core.config.read().admin.enabled.then(|| {
        crate::admin::router(admin).layer(axum::middleware::from_fn_with_state(
            accounts.clone(),
            admin_page_after_setup,
        ))
    });
    if let Some(a) = &admin {
        modules.push(a.clone());
    }
    let app = app_pages(services.core.clone(), accounts.clone(), admin, queue);
    let queue_file = crate::ocr::queue_file::QueueFileState {
        core: services.core.clone(),
        ocr: Some(ocr.clone()),
    };
    let dav = dav_handler(
        services.dav.clone(),
        services.dav_hooks.clone(),
        services.core.clone(),
    );
    let catalog = library.clone();
    let writes = services.writes.clone();
    let path_case = services.dav.path_case().clone();
    let main = build_router_with(
        services.core.clone(),
        modules,
        dav,
        Some(library),
        Some(services.analytics.clone()),
        move |r| {
            r.layer(axum::middleware::from_fn_with_state(
                queue_file,
                crate::ocr::queue_file::middleware,
            ))
            // 0.5.3 PathCaseMiddleware, in its place: inside the catalog, outside the
            // queue file, the auth gate, the series.json PUT and WebDAV.
            .layer(axum::middleware::from_fn_with_state(
                path_case,
                path_case_middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(writes, count_writes))
            .layer(axum::middleware::from_fn_with_state(
                catalog,
                crate::library::catalog_middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                accounts,
                crate::accounts::root_middleware,
            ))
        },
    )
    // Outermost: while the pages are the desktop app's, the network port serves nothing.
    .layer(axum::middleware::from_fn_with_state(
        services.core.clone(),
        network_port_closed,
    ));
    Assembled { main, app }
}

/// While the setup and admin pages are the desktop app's (`Core::app_interface`), the
/// network port is not even open ([`serve_router_with`]); a request that reaches this
/// router anyway (a test, the moment before the port opens) gets 404, whatever it asks
/// for: no page, no API, no WebDAV.
async fn network_port_closed(
    State(core): State<Core>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    if core.app_interface() {
        return text_status(
            StatusCode::NOT_FOUND,
            "This Bunko's pages are in the desktop app",
        );
    }
    next.run(req).await
}

/// The desktop app's pages (`admin.in_app`): the setup wizard, the admin panel and the
/// OCR queue's status, the same handlers and files as on the network port, for the
/// binary to mount on its control listener (`/app/library/`, prefix stripped) behind
/// the control token. The mount marks every request [`crate::accounts::local::InApp`]
/// (never this router: nothing on the network port reaches it). `/` leads to the wizard
/// while setup is owed, else to the admin panel. While the pages are not the app's
/// (`Core::app_interface` false: a server that hosts readers, or one the desktop app
/// did not make) every path answers where they are instead: 410, with `web_admin` (the
/// network port's admin page, where an admin signs in).
pub fn app_pages(
    core: Core,
    accounts: crate::accounts::AccountsDeps,
    admin: Option<Router>,
    queue: Router,
) -> Router {
    let mut r = Router::new()
        .route("/", get(app_root))
        .with_state(accounts.clone())
        .route("/_static/{*file}", get(static_files::shared_static))
        .merge(crate::accounts::app_router(accounts))
        .merge(queue);
    if let Some(a) = admin {
        r = r.merge(a);
    }
    r.layer(axum::middleware::from_fn(base_href::inject))
        .layer(axum::middleware::from_fn(base_href::mark_in_app))
        .layer(axum::middleware::from_fn_with_state(
            core.clone(),
            crate::full_disk::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(core, app_pages_gate))
        .layer(axum::middleware::from_fn(headers::security_headers))
}

/// `/` of the desktop app's pages: the wizard while setup is owed, else the admin panel
/// (relative: the mount's `/app/library/` stays).
async fn app_root(State(d): State<crate::accounts::AccountsDeps>) -> Response {
    let (flag, db) = (d.setup.clone(), d.db.clone());
    let needs = bunko_core::mem::spawn_blocking(move || flag.needs_setup(&db))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
    let to = if needs { "setup" } else { "_admin" };
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(http::header::LOCATION, to)
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The admin panel's page (`/_admin`, `/_admin/`, `/_admin/index.html`) while setup is
/// owed: the setup wizard instead (relative, so the desktop app's mount stays), as `/`
/// leads there, on the network port and in the desktop app alike. Before setup there is
/// nobody to sign in as and nothing to administer. Its files and API are untouched.
async fn admin_page_after_setup(
    State(d): State<crate::accounts::AccountsDeps>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path();
    let page = matches!(path, "/_admin" | "/_admin/" | "/_admin/index.html")
        && matches!(*req.method(), http::Method::GET | http::Method::HEAD);
    if !page {
        return next.run(req).await;
    }
    let (flag, db) = (d.setup.clone(), d.db.clone());
    let needs = bunko_core::mem::spawn_blocking(move || flag.needs_setup(&db))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
    if !needs {
        return next.run(req).await;
    }
    let to = crate::http::base_href::relative_to_root(path, "setup");
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(http::header::LOCATION, to)
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// [`app_pages`] answer only while they are the app's.
async fn app_pages_gate(
    State(core): State<Core>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    if core.app_interface() {
        return next.run(req).await;
    }
    let web_admin = {
        let c = core.config.read();
        format!("{}{}", crate::admin::web_address(&c), c.admin.path)
    };
    let api = req.uri().path().split('/').any(|seg| seg == "api");
    if api {
        let mut r = Response::new(Body::from(
            serde_json::json!({
                "error": "This Bunko's admin page is on the web now: sign in there with an admin account",
                "web_admin": web_admin,
            })
            .to_string(),
        ));
        *r.status_mut() = StatusCode::GONE;
        r.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        return r;
    }
    let esc = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('"', "&quot;")
    };
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Mokuro Bunko</title>\
         <link rel=\"stylesheet\" href=\"_static/shared.css\"></head>\
         <body style=\"padding:2rem\"><h1>Mokuro Bunko</h1>\
         <p>This Bunko lets readers connect, so its admin page is on the web, where an admin signs in: \
         <a href=\"{0}\" target=\"_blank\" rel=\"noopener\">{0}</a></p></body></html>",
        esc(&web_admin)
    );
    let mut r = Response::new(Body::from(html));
    *r.status_mut() = StatusCode::GONE;
    r.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    r
}

/// When nobody can sign in yet: a new one-time setup code ([`crate::accounts::SetupFlag`]),
/// printed once in a banner with the address to open, so the wizard is reachable from
/// another computer (Docker, a NAS). Also removes the 0.7 betas' `.setup-token` file.
pub fn announce_setup(services: &Services) {
    crate::accounts::remove_legacy_token(&services.core.layout);
    if !services.setup.needs_setup(&services.db).unwrap_or(false) {
        return;
    }
    // The desktop app's pages: no network port, so no setup code either.
    if services.core.app_interface() {
        info!(
            "First run: set up this Bunko in the desktop app (its tray icon: Finish setup…, or run `mokuro-bunko gui`)"
        );
        return;
    }
    let (host, port, ssl) = {
        let c = services.core.config.read();
        (c.server.host.clone(), c.server.port, c.ssl.enabled)
    };
    let code = services.setup.issue_code();
    for line in setup_banner(&host, port, ssl, &code, in_container(), behind_nginx()) {
        info!("{line}");
    }
}

/// The first-run banner's lines (the code appears in exactly one of them).
pub fn setup_banner(
    host: &str,
    port: u16,
    ssl: bool,
    code: &str,
    container: bool,
    nginx: bool,
) -> Vec<String> {
    let scheme = if ssl { "https" } else { "http" };
    let any = matches!(host, "0.0.0.0" | "::" | "[::]" | "");
    let local_only = matches!(host, "127.0.0.1" | "::1" | "localhost");
    // Behind the image's bundled nginx the server listens on an internal port.
    let shown_host = if any || nginx {
        "<this server's address>".to_string()
    } else if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let shown_port = if nginx {
        "<web UI port>".to_string()
    } else {
        port.to_string()
    };
    let rule = "=".repeat(78);
    let mut lines = vec![
        rule.clone(),
        format!(
            "First run: create the admin account at {scheme}://{shown_host}:{shown_port}/setup (setup code: {code})"
        ),
    ];
    if container {
        lines.push(if nginx {
            "  In Docker: the host's address and the host port mapped to the container's web UI port."
                .to_string()
        } else {
            format!(
                "  In Docker: the host's address and the host port mapped to the container's port {port}."
            )
        });
    }
    if local_only {
        lines.push(
            "  The server listens on this computer only: open it here (no code needed).".into(),
        );
    } else {
        lines.push(format!(
            "  On the server itself, {scheme}://localhost:{shown_port}/setup needs no code."
        ));
    }
    lines.push("  The code works until an admin exists; every start makes a new one.".into());
    lines.push(rule);
    lines
}

/// Running in a container (Docker's `/.dockerenv`, Podman's `/run/.containerenv`, or
/// the images' `MOKURO_INSTALL_KIND=docker`).
// unmounted: container marker files at the filesystem root.
#[allow(clippy::disallowed_methods)]
fn in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
        || std::env::var("MOKURO_INSTALL_KIND").is_ok_and(|k| k == "docker")
}

/// The image's entrypoint put nginx in front (`MOKURO_NGINX_ACCEL`).
fn behind_nginx() -> bool {
    std::env::var("BUNKO_NGINX_RUNNING").is_ok_and(|v| v == "1")
}

pub fn not_found_json() -> Response {
    let mut r = Response::new(Body::from(r#"{"error": "Not found"}"#));
    *r.status_mut() = StatusCode::NOT_FOUND;
    r.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full disk does not stop the start; it is said once, whatever the number of
    /// folders. A folder that is not writable stops it, on a full disk too.
    #[test]
    fn a_full_disk_passes_the_startup_check_and_is_said_once() {
        use std::io::ErrorKind as K;
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.storage.base_path = dir.path().join("storage");
        let users = config.storage.layout().users();
        let start = |users_fail: K, rest: Option<K>| {
            validate_startup_by(&config, &|p| {
                let e = if p == users { Some(users_fail) } else { rest };
                e.map_or(Ok(()), |k| Err(k.into()))
            })
        };
        assert_eq!(validate_startup(&config), Ok(None));
        for full in [K::StorageFull, K::QuotaExceeded] {
            let said = start(full, Some(full)).unwrap().unwrap();
            assert_eq!(said.lines().count(), 1, "{said}");
            assert!(said.starts_with("The disk is full"), "{said}");
            let base = config.storage.base_path.display().to_string();
            assert!(
                said.contains(&format!("{base} (storage.base_path)")),
                "{said}"
            );
            // Only the folder without room is named.
            let said = start(full, None).unwrap().unwrap();
            assert!(said.contains("(storage.users_path)"), "{said}");
            assert!(!said.contains("(storage.base_path)"), "{said}");
        }
        assert_eq!(
            start(K::PermissionDenied, Some(K::StorageFull)),
            Err(format!(
                "Directory is not writable (storage.users_path): {}",
                users.display()
            ))
        );
    }

    #[test]
    fn the_password_cost_is_the_production_one_unless_a_test_lowers_it() {
        let config = Config::default();
        assert_eq!(
            db_options(&config, &ServeOptions::default()).bcrypt_cost,
            12
        );
        let opts = ServeOptions {
            bcrypt_cost: Some(4),
            ..ServeOptions::default()
        };
        assert_eq!(db_options(&config, &opts).bcrypt_cost, 4);
    }

    #[test]
    fn the_library_timings_are_the_production_ones_unless_a_test_shortens_them() {
        use bunko_library::DebouncePolicy;
        assert_eq!(
            library_policy(&ServeOptions::default()),
            DebouncePolicy::default()
        );
        let short = DebouncePolicy {
            debounce: Duration::from_millis(50),
            startup_delay: Duration::from_millis(10),
            ..DebouncePolicy::default()
        };
        let opts = ServeOptions {
            library_policy: Some(short),
            ..ServeOptions::default()
        };
        assert_eq!(library_policy(&opts), short);
    }
}
