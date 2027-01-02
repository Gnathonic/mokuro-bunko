//! `Core`: what every HTTP module shares — live config, the auth backend, limiters and
//! client-IP rules. Modules take a `Core` plus their own handles and return a `Router`.

use crate::auth::{self, AnonymousAccess, AuthBackend, Identity};
use crate::http::client_ip::TrustedProxies;
use crate::http::limiter::{AuthLimiter, SignupLimiter};
use axum::extract::{ConnectInfo, FromRequestParts};
use bunko_core::{Config, StorageLayout};
use http::request::Parts;
use parking_lot::RwLock;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct Core(Arc<CoreInner>);

pub struct CoreInner {
    pub config: Arc<RwLock<Config>>,
    /// The file admin edits are saved to; `None` for a server with no file (tests):
    /// see [`Core::save_config`].
    pub config_path: Option<PathBuf>,
    pub layout: StorageLayout,
    pub proxies: RwLock<TrustedProxies>,
    pub backend: Arc<dyn AuthBackend>,
    /// WebDAV / Basic failures (separate from the login page's, as in 0.5.2).
    pub dav_limiter: AuthLimiter,
    pub login_limiter: AuthLimiter,
    /// The accounts open registration makes.
    pub signup_limiter: SignupLimiter,
    pub started_at: std::time::Instant,
    /// The address the HTTP listener is bound to, once it is (`None`: not serving, as
    /// in tests): [`crate::accounts::local::local_only`] goes by the socket, not only by
    /// `server.host`, which a setup may change for the next start.
    pub listener: RwLock<Option<IpAddr>>,
    /// Is a Cloudflare quick tunnel running (the server sets it; `None`: no tunnel can
    /// run, as in tests)?
    pub tunnel_up: RwLock<Option<TunnelProbe>>,
    /// The setup and admin pages are the desktop app's and the network port is closed
    /// ([`crate::accounts::local::app_interface`], decided at the start); cleared when
    /// the port opens ([`Core::open_network`]).
    pub app_interface: std::sync::atomic::AtomicBool,
    /// Where a server started with its network port closed waits for it.
    pub network: NetworkGate,
    /// Whether the disk that holds the storage folder is full.
    pub full_disk: crate::full_disk::FullDisk,
}

/// The network port of a server started with it closed (`admin.in_app`): the server
/// waits ([`NetworkGate::wait`]) until the port is opened for readers
/// ([`Core::open_network`]).
#[derive(Default)]
pub struct NetworkGate {
    waiting: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<tokio::net::TcpListener>>>,
}

impl NetworkGate {
    /// The server waits for its listener here.
    pub fn wait(&self) -> tokio::sync::oneshot::Receiver<tokio::net::TcpListener> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.waiting.lock() = Some(tx);
        rx
    }

    /// A server waits for its listener.
    pub fn waiting(&self) -> bool {
        self.waiting
            .lock()
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    /// Hand `listener` to the waiting server: false when none waits.
    fn hand_over(&self, listener: tokio::net::TcpListener) -> bool {
        match self.waiting.lock().take() {
            Some(tx) => tx.send(listener).is_ok(),
            None => false,
        }
    }
}

/// Answers whether a tunnel forwards outside connections to this server now.
pub type TunnelProbe = Arc<dyn Fn() -> bool + Send + Sync>;

impl std::ops::Deref for Core {
    type Target = CoreInner;
    fn deref(&self) -> &CoreInner {
        &self.0
    }
}

impl Core {
    pub fn new(
        config: Arc<RwLock<Config>>,
        config_path: Option<PathBuf>,
        backend: Arc<dyn AuthBackend>,
    ) -> Self {
        let layout = config.read().storage.layout();
        Self::with_layout(config, config_path, backend, layout)
    }

    /// [`Core::new`] over a given layout: a cloud library's carries the root its store
    /// is mounted at (`StorageLayout::with_library_root`).
    pub fn with_layout(
        config: Arc<RwLock<Config>>,
        config_path: Option<PathBuf>,
        backend: Arc<dyn AuthBackend>,
        layout: StorageLayout,
    ) -> Self {
        let proxies = TrustedProxies::new(&config.read().server.trusted_proxies);
        Core(Arc::new(CoreInner {
            config,
            config_path,
            full_disk: crate::full_disk::FullDisk::new(layout.base.clone()),
            layout,
            proxies: RwLock::new(proxies),
            backend,
            dav_limiter: AuthLimiter::default(),
            login_limiter: AuthLimiter::default(),
            signup_limiter: SignupLimiter::default(),
            started_at: std::time::Instant::now(),
            listener: RwLock::new(None),
            tunnel_up: RwLock::new(None),
            app_interface: std::sync::atomic::AtomicBool::new(false),
            network: NetworkGate::default(),
        }))
    }

    /// The setup and admin pages are the desktop app's, and the network port is closed
    /// (`admin.in_app`; see [`crate::accounts::local::app_interface`]).
    pub fn app_interface(&self) -> bool {
        self.app_interface.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Bind the network port (`server.host`, `server.port`) for [`Core::open_network`],
    /// when a server waits for it; `Ok(None)` when none does (the port is open already,
    /// or nothing serves: tests). A port another program holds is the error, before
    /// anything changed.
    pub async fn bind_network(&self) -> std::io::Result<Option<tokio::net::TcpListener>> {
        if !self.network.waiting() {
            return Ok(None);
        }
        let (host, port) = {
            let c = self.config.read();
            (c.server.host.clone(), c.server.port)
        };
        tokio::net::TcpListener::bind((host.as_str(), port))
            .await
            .map(Some)
    }

    /// The network port opens (readers connect, with an admin who has a password): the
    /// waiting server serves on `listener` ([`Core::bind_network`]), and the setup and
    /// admin pages are the network port's from now on.
    pub fn open_network(&self, listener: Option<tokio::net::TcpListener>) {
        self.app_interface
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(l) = listener
            && !self.network.hand_over(l)
        {
            tracing::warn!("the network port was opened, but no server waits for it");
        }
    }

    /// Re-read `server.trusted_proxies` after a config change.
    pub fn refresh_proxies(&self) {
        let list = self.config.read().server.trusted_proxies.clone();
        *self.proxies.write() = TrustedProxies::new(&list);
    }

    pub fn anonymous_access(&self) -> AnonymousAccess {
        let c = self.config.read();
        AnonymousAccess {
            browse: c.registration.allow_anonymous_browse,
            download: c.registration.allow_anonymous_download,
        }
    }

    /// Does `username` own the cloud root's per-user files (0.8 §10): the library this
    /// server mounted is in the cloud, and the live `storage.library.progress_user`
    /// names the account. Read per request, so the admin's change (`PUT
    /// /api/storage/readers`) applies to the next one. The mount, not the configured
    /// backend, decides "cloud": a connect or disconnect waiting for its restart must
    /// not move anyone's files onto (or off) a library that is not the mounted one.
    /// Bound to the name, which is safe because a name is never reused: a deleted
    /// account is only marked deleted and its name refused to a new one (bunko-db
    /// `insert_user`), and usernames cannot be renamed.
    pub fn owns_cloud_root(&self, username: Option<&str>) -> bool {
        self.layout.cloud_library()
            && username.is_some_and(|u| {
                self.config.read().storage.library.progress_user.as_deref() == Some(u)
            })
    }

    /// Persist the live config (admin edits) to this server's config file.
    ///
    /// A server built without one keeps its settings in memory and writes nothing. It
    /// must not fall back to the default path as `bunko_core::config::save_config`
    /// does for the command line: that is the user's own `config.yaml`, and the
    /// servers built without a file are the tests'.
    pub fn save_config(&self) -> Result<(), bunko_core::ConfigError> {
        let Some(path) = self.config_path.as_deref() else {
            return Ok(());
        };
        let snapshot = self.config.read().clone();
        bunko_core::config::save_config(&snapshot, Some(path))
    }
}

/// Per-request facts: peer, resolved client IP, and the authenticated identity using
/// the WebDAV limiter. Login endpoints that need their own limiter call
/// [`auth::authenticate`] with `core.login_limiter` instead.
#[derive(Debug, Clone)]
pub struct RequestCtx {
    pub peer: IpAddr,
    pub client_ip: String,
    pub identity: Identity,
}

impl RequestCtx {
    pub fn peer_of(parts: &Parts) -> IpAddr {
        parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    /// [`resolve`](Self::resolve) when the identity needs no I/O
    /// ([`auth::authenticate_without_io`]); `None` otherwise.
    pub fn resolve_without_io(core: &Core, parts: &Parts) -> Option<Self> {
        let mut identity = auth::authenticate_without_io(&parts.headers, core.backend.as_ref())?;
        identity.owns_cloud_root = core.owns_cloud_root(identity.username());
        let peer = Self::peer_of(parts);
        let client_ip = core.proxies.read().client_ip_text(peer, &parts.headers);
        Some(RequestCtx {
            peer,
            client_ip,
            identity,
        })
    }

    pub fn resolve(core: &Core, parts: &Parts) -> Self {
        let peer = Self::peer_of(parts);
        let client_ip = core.proxies.read().client_ip_text(peer, &parts.headers);
        let mut identity = auth::authenticate(
            &parts.headers,
            &client_ip,
            core.backend.as_ref(),
            &core.dav_limiter,
        );
        // A token of an account without a password works only while Bunko is closed to
        // others, decided now (crate::accounts::local::token_honoured).
        if !crate::accounts::local::token_honoured(core, identity.passwordless, &parts.headers) {
            identity = Identity {
                error: Some(
                    "This sign-in needs a password now: Bunko is reachable by others".into(),
                ),
                bearer_failed: true,
                ..Default::default()
            };
        }
        identity.owns_cloud_root = core.owns_cloud_root(identity.username());
        RequestCtx {
            peer,
            client_ip,
            identity,
        }
    }

    /// The desktop app's owner, through its control channel
    /// ([`crate::accounts::local::InApp`]): an admin with no account, whatever the
    /// request's `Authorization` says.
    pub fn in_app(parts: &Parts) -> Self {
        RequestCtx {
            peer: Self::peer_of(parts),
            client_ip: Self::peer_of(parts).to_string(),
            identity: Identity {
                user: Some(auth::AuthUser {
                    id: 0,
                    username: crate::accounts::local::IN_APP_ACTOR.to_string(),
                    role: bunko_core::Role::Admin,
                }),
                in_app: true,
                ..Default::default()
            },
        }
    }
}

impl<S> FromRequestParts<S> for RequestCtx
where
    S: Send + Sync,
    Core: axum::extract::FromRef<S>,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let core = <Core as axum::extract::FromRef<S>>::from_ref(state);
        if let Some(ctx) = parts.extensions.get::<RequestCtx>() {
            return Ok(ctx.clone());
        }
        if crate::accounts::local::in_app(&parts.extensions) {
            let ctx = RequestCtx::in_app(parts);
            parts.extensions.insert(ctx.clone());
            return Ok(ctx);
        }
        // Anonymous requests and recently verified logins are decided here, with no I/O;
        // only a password check (bcrypt) or a token lookup (the database) goes to a
        // blocking thread, off the async workers.
        let ctx = match RequestCtx::resolve_without_io(&core, parts) {
            Some(ctx) => ctx,
            None => {
                let p = parts.clone();
                bunko_core::mem::spawn_blocking(move || RequestCtx::resolve(&core, &p))
                    .await
                    .unwrap_or_else(|_| RequestCtx {
                        peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        client_ip: String::new(),
                        identity: Identity::default(),
                    })
            }
        };
        // The request accounting's slot (outside every authenticating layer): the
        // identity, once. No behaviour hangs on it.
        if let Some(slot) = parts.extensions.get::<crate::analytics::AnalyticsSlot>() {
            slot.fill(&ctx);
        }
        parts.extensions.insert(ctx.clone());
        Ok(ctx)
    }
}
