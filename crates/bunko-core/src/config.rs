//! `config.yaml` loading, validation, env overrides and saving — a drop-in for 0.5.2's
//! `config.py`. Unknown sections and keys from newer or older versions are preserved on
//! save rather than silently dropped.

use crate::generations::{self, Generation, ParsedGenerations};
use crate::storage::{self, StorageLayout};
use serde_json::{Map, Value, json};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

mod analytics;
pub use analytics::{
    ANALYTICS_FIELDS, AnalyticsConfig, AnalyticsRetention, CrawlConfig, DEFAULT_GEO_URL, GeoConfig,
    LibraryScanConfig,
};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    UnknownKey(String),
    #[error("could not read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("could not write {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid YAML in {path}: {message}")]
    Yaml { path: PathBuf, message: String },
}

impl From<generations::GenerationError> for ConfigError {
    fn from(e: generations::GenerationError) -> Self {
        ConfigError::Invalid(e.message)
    }
}

fn invalid(msg: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(msg.into())
}

pub const REGISTRATION_MODES: &[&str] = &["disabled", "self", "invite", "approval"];
/// Is `authority` (`host[:port]` of a URL) a loopback host: `localhost`, an address in
/// 127.0.0.0/8, or `::1`? A WebDAV server there is reached without leaving this
/// machine, so plain `http://` exposes no password on a network and needs no
/// `allow_http`. Anything with userinfo, or any other host, is not.
pub fn is_loopback_authority(authority: &str) -> bool {
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, tail))
                if tail.is_empty()
                    || tail
                        .strip_prefix(':')
                        .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit())) =>
            {
                h
            }
            _ => return false,
        }
    } else {
        match authority.split_once(':') {
            Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
            Some(_) => return false,
            None => authority,
        }
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback();
    }
    host.parse::<std::net::Ipv6Addr>()
        .is_ok_and(|v6| v6 == std::net::Ipv6Addr::LOCALHOST)
}

/// Is `url` a plain `http://` URL whose host is loopback ([`is_loopback_authority`])?
pub fn is_loopback_http_url(url: &str) -> bool {
    let url = url.trim();
    let Some(scheme_end) = url.find("://") else {
        return false;
    };
    if !url[..scheme_end].eq_ignore_ascii_case("http") {
        return false;
    }
    let rest = &url[scheme_end + 3..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    is_loopback_authority(&rest[..end])
}

pub const DEFAULT_ROLES: &[&str] = &["registered", "uploader", "inviter", "editor"];
pub const QUEUE_DISPLAY_LEVELS: &[&str] = &["minimal", "normal", "detailed"];
/// `ocr.backend`: which devices local OCR may use and so which backend pack
/// `install-ocr` and the Docker images fetch (`cuda`: NVIDIA, `rocm`: AMD, `cpu`, `auto`:
/// the hardware decides; `vulkan`: any GPU with a Vulkan driver through the Vulkan pack;
/// `skip`: no local OCR). `directml`, `coreml` are the unreleased ONNX Runtime
/// providers. `webgpu` ([`WEBGPU_GONE`]) is still accepted and read as `vulkan`.
pub const OCR_BACKENDS: &[&str] = &[
    "auto", "cuda", "rocm", "vulkan", "webgpu", "directml", "coreml", "cpu", "skip",
];
/// The WebGPU runtime is gone since 0.8.0-beta.3: a configuration that still names it loads, with
/// `ocr.backend: webgpu` read as `vulkan`, and this line logged.
pub const WEBGPU_GONE: &str = "WebGPU is no longer an OCR runtime (removed in 0.8.0-beta.3): reading it as the Vulkan route (ncnn)";
/// `ocr.vulkan_backends` (`MOKURO_OCR_VULKAN_BACKENDS`) is gone since 0.8.0-beta.3: the Vulkan pack
/// has one runtime. A file that still carries it loads, the key ignored and this line
/// logged; setting it says so.
pub const VULKAN_BACKENDS_GONE: &str = "ocr.vulkan_backends is no longer used (since 0.8.0-beta.3 the Vulkan pack runs ncnn only): ignored";

/// `ocr.backend` with the retired `webgpu` read as `vulkan`; true when it was.
pub fn backend_without_webgpu(backend: &str) -> (String, bool) {
    if backend.trim().eq_ignore_ascii_case("webgpu") {
        ("vulkan".into(), true)
    } else {
        (backend.to_string(), false)
    }
}

pub const DYNDNS_PROVIDERS: &[&str] = &["duckdns", "generic"];
pub const MAX_OCR_CONCURRENCY: u32 = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub trusted_proxies: Vec<String>,
    /// New in 0.7: tokio worker threads (0 = min(cores, 4)).
    pub threads: u32,
    /// New in 0.7: byte budget for in-memory caches, in MiB.
    pub cache_mb: u32,
    /// New in 0.8: serve readers (the catalog and the reader WebDAV). Off, only admin,
    /// setup, login, `/_processor/*` and processors' archive GETs are served.
    pub serve_readers: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 8080,
            trusted_proxies: vec![],
            threads: 0,
            cache_mb: 32,
            serve_readers: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StorageConfig {
    pub base_path: PathBuf,
    /// New in 0.8: where the library lives (`storage.library`).
    pub library: LibraryConfig,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            base_path: storage::default_storage_path(),
            library: LibraryConfig::default(),
        }
    }
}

impl StorageConfig {
    pub fn layout(&self) -> StorageLayout {
        StorageLayout::new(self.base_path.clone())
            .with_cloud_library(self.library.backend.is_cloud())
    }
    pub fn library_path(&self) -> PathBuf {
        self.layout().library()
    }
    pub fn inbox_path(&self) -> PathBuf {
        self.layout().inbox()
    }
    pub fn users_path(&self) -> PathBuf {
        self.layout().users()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegistrationConfig {
    pub mode: String,
    pub default_role: String,
    pub allow_anonymous_browse: bool,
    pub allow_anonymous_download: bool,
    pub require_login: bool,
}

impl Default for RegistrationConfig {
    fn default() -> Self {
        Self {
            mode: "self".into(),
            default_role: "registered".into(),
            allow_anonymous_browse: true,
            allow_anonymous_download: true,
            require_login: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CorsConfig {
    pub enabled: bool,
    pub allowed_origins: Vec<String>,
    pub allow_credentials: bool,
}

impl Default for CorsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_origins: vec![
                "https://reader.mokuro.app".into(),
                "https://mokuro-reader-tan.vercel.app".into(),
                "http://localhost:5173".into(),
                "http://localhost:*".into(),
                "http://127.0.0.1:*".into(),
            ],
            allow_credentials: true,
        }
    }
}

impl CorsConfig {
    pub fn is_origin_allowed(&self, origin: &str) -> bool {
        self.enabled
            && self
                .allowed_origins
                .iter()
                .any(|p| Self::matches_pattern(origin, p))
    }

    /// Exact match, or `scheme://host:*` matching any numeric port (0.5.2 semantics).
    pub fn matches_pattern(origin: &str, pattern: &str) -> bool {
        if !pattern.contains('*') {
            return origin == pattern;
        }
        if let Some(prefix) = pattern.strip_suffix(":*")
            && let Some(rest) = origin.strip_prefix(prefix)
            && let Some(port) = rest.strip_prefix(':')
        {
            return !port.is_empty() && port.chars().all(|c| c.is_ascii_digit());
        }
        false
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SslConfig {
    pub enabled: bool,
    pub auto_cert: bool,
    pub cert_file: String,
    pub key_file: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdminConfig {
    pub enabled: bool,
    pub path: String,
    /// New in 0.8: the desktop app shows this server's setup and admin pages in its own
    /// window, through its private control channel, and the network port serves none of
    /// them; while readers are not served (or no admin account exists yet) the server
    /// opens no network port at all. Written by the desktop app when it makes a library
    /// server; no environment variable sets it (a container has no desktop app).
    pub in_app: bool,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: "/_admin".into(),
            in_app: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogConfig {
    pub enabled: bool,
    pub reader_url: String,
    pub use_as_homepage: bool,
    pub enrich_community: bool,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            reader_url: "https://reader.mokuro.app".into(),
            use_as_homepage: false,
            enrich_community: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueueConfig {
    pub show_in_nav: bool,
    pub public_access: bool,
    pub display: String,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            show_in_nav: false,
            public_access: true,
            display: "normal".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DatabaseConfig {
    pub busy_timeout_ms: u32,
    pub lock_retries: u32,
    pub retry_initial_delay_seconds: f64,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            busy_timeout_ms: 5000,
            lock_retries: 5,
            retry_initial_delay_seconds: 0.05,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpgradeConfig {
    /// Replace older primary OCR with the current primary recipe (generation-upgrade.md
    /// §3): the new file replaces the volume's main `.mokuro` outright, with no copy
    /// kept (on a remote store the replaced file goes to the provider's trash). A file
    /// a reader marked EDITED (an `edited` block) is never replaced: its new OCR goes
    /// beside it as `<Vol>.<primary generation name>.mokuro`
    /// (docs/design/sidecar-provenance.md).
    pub enabled: bool,
    /// Recipe families to replace: engine ids or `mokuro-legacy`.
    pub replace: Vec<String>,
}

impl Default for UpgradeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            replace: vec!["mokuro-legacy".into(), "mokuro".into()],
        }
    }
}

/// `ocr.queue_order`: how the OCR queue takes work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueOrder {
    /// Each generation runs across the library in the order of `ocr.generations`, with
    /// one archive download per job.
    Generation,
    /// One machine runs every job of a volume back to back from one download of its
    /// archive; volumes come in the order their first job would by generation.
    Volume,
}

impl QueueOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            QueueOrder::Generation => "generation",
            QueueOrder::Volume => "volume",
        }
    }

    pub fn parse(s: &str) -> Option<QueueOrder> {
        match s.trim() {
            "generation" => Some(QueueOrder::Generation),
            "volume" => Some(QueueOrder::Volume),
            _ => None,
        }
    }
}

/// `ocr.queue_order` as written: unset, empty or `auto` is None (the library backend
/// decides, [`Config::queue_order`]).
pub fn parse_queue_order(value: Option<&str>) -> Result<Option<QueueOrder>, ConfigError> {
    let Some(v) = value
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "auto")
    else {
        return Ok(None);
    };
    QueueOrder::parse(v).map(Some).ok_or_else(|| {
        invalid(format!(
            "Invalid ocr.queue_order: {v} (expected generation, volume or auto)"
        ))
    })
}

/// The least `ocr.worker_memory_mb` may be (but for 0): no OCR runs in less, and a
/// number this small was meant as gigabytes.
pub const WORKER_MEMORY_MIN_MB: u64 = 1024;

/// `ocr.worker_memory_mb` as written: unset, empty or `auto` is None (from the machine's
/// memory), 0 is no limit.
pub fn parse_worker_memory_mb(value: Option<&str>) -> Result<Option<u64>, ConfigError> {
    let Some(v) = value
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "auto")
    else {
        return Ok(None);
    };
    v.parse::<u64>()
        .ok()
        .filter(|mb| *mb == 0 || (WORKER_MEMORY_MIN_MB..=u64::from(u32::MAX)).contains(mb))
        .map(Some)
        .ok_or_else(|| {
            invalid(format!(
                "Invalid ocr.worker_memory_mb: {v} (expected auto, a number of megabytes from {WORKER_MEMORY_MIN_MB}, or 0 for no limit)"
            ))
        })
}

#[derive(Debug, Clone, PartialEq)]
pub struct OcrConfig {
    pub backend: String,
    pub poll_interval: u32,
    pub concurrency: u32,
    pub sessions: bool,
    pub local_processing: bool,
    pub autobench: bool,
    pub generations: Vec<Generation>,
    pub upgrade: UpgradeConfig,
    /// `ocr.queue_order` as configured; None: by volume on a MEGA library, else by
    /// generation ([`Config::queue_order`]).
    pub queue_order: Option<QueueOrder>,
    /// `ocr.preset`: the preset the generations list was made from (a
    /// [`crate::presets::PRESETS`] id), or `custom` for a list edited by hand.
    pub preset: String,
    /// `ocr.install_from` (`MOKURO_OCR_INSTALL_FROM`): a folder every automatic install
    /// takes the backend pack from, as `install-ocr --from` does, instead of the
    /// published release (a host without internet, a build that is not published).
    /// Empty: the release.
    pub install_from: String,
    /// `ocr.worker_memory_mb`: how much memory this server's OCR worker may hold before
    /// a new one replaces it, between two volumes. None: from the machine's memory; 0:
    /// no limit.
    pub worker_memory_mb: Option<u64>,
}

impl Default for OcrConfig {
    fn default() -> Self {
        Self {
            backend: "auto".into(),
            poll_interval: 30,
            concurrency: 1,
            sessions: true,
            local_processing: true,
            autobench: true,
            generations: generations::default_generations(),
            upgrade: UpgradeConfig::default(),
            queue_order: None,
            preset: crate::presets::DEFAULT_PRESET.to_string(),
            install_from: String::new(),
            worker_memory_mb: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DynDnsConfig {
    pub enabled: bool,
    pub provider: String,
    pub token: String,
    pub domain: String,
    pub update_url: String,
    pub interval: u32,
}

impl Default for DynDnsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "duckdns".into(),
            token: String::new(),
            domain: String::new(),
            update_url: String::new(),
            interval: 300,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateConfig {
    /// Check for new releases in the background.
    pub check: bool,
    /// `auto` (follow this build: a pre-release build is on `prerelease`, a stable
    /// build on `stable`), `stable` or `prerelease`.
    pub channel: String,
    /// Release manifest URL (override for mirrors/testing).
    pub manifest_url: String,
    /// Install a newer release on the channel by itself, at a quiet moment, and
    /// restart. On by default; only self-managed installs act on it (Docker images
    /// and package-managed installs update from outside and ignore it).
    pub auto: bool,
    /// The ed25519 key (base64) releases are checked against, for a fork or a test
    /// release; empty: the key compiled into this build. Read from the config FILE only:
    /// no environment variable, `config set`, admin API or app page sets it.
    pub public_key: String,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            check: true,
            channel: "auto".into(),
            manifest_url:
                "https://github.com/Gnathonic/mokuro-bunko/releases/latest/download/release.json"
                    .into(),
            auto: true,
            public_key: String::new(),
        }
    }
}

/// `storage.library.backend`: where the library lives (0.8 remote storage, §1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LibraryBackend {
    /// `<base>/library` on this machine.
    #[default]
    Local,
    GDrive,
    OneDrive,
    Mega,
    WebDav,
    /// A folder chosen by path (`storage.library.path`), kept like a cloud folder: the
    /// folder Mokuro Reader's Local Folder uses.
    Folder,
}

impl LibraryBackend {
    pub const ALL: [LibraryBackend; 6] = [
        LibraryBackend::Local,
        LibraryBackend::GDrive,
        LibraryBackend::OneDrive,
        LibraryBackend::Mega,
        LibraryBackend::WebDav,
        LibraryBackend::Folder,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LibraryBackend::Local => "local",
            LibraryBackend::GDrive => "gdrive",
            LibraryBackend::OneDrive => "onedrive",
            LibraryBackend::Mega => "mega",
            LibraryBackend::WebDav => "webdav",
            LibraryBackend::Folder => "folder",
        }
    }

    pub fn parse(s: &str) -> Option<LibraryBackend> {
        let s = s.trim();
        Self::ALL.into_iter().find(|b| b.as_str() == s)
    }

    /// Every backend but `local` keeps the library in a cloud folder (`folder` counts:
    /// Bunko keeps it exactly as it keeps a cloud folder).
    pub fn is_cloud(self) -> bool {
        self != LibraryBackend::Local
    }
}

/// `storage.library.google_project`: which Mokuro Reader's Google project Bunko signs
/// in with, so it sees that reader's Drive files (D25).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GoogleProject {
    /// reader.mokuro.app.
    #[default]
    Release,
    /// The beta reader.
    Beta,
    /// `storage.library.oauth.google` overrides; set automatically when they are present.
    Custom,
}

impl GoogleProject {
    pub fn as_str(self) -> &'static str {
        match self {
            GoogleProject::Release => "release",
            GoogleProject::Beta => "beta",
            GoogleProject::Custom => "custom",
        }
    }

    pub fn parse(s: &str) -> Option<GoogleProject> {
        match s.trim() {
            "release" => Some(GoogleProject::Release),
            "beta" => Some(GoogleProject::Beta),
            "custom" => Some(GoogleProject::Custom),
            _ => None,
        }
    }
}

/// `storage.library.webdav`. The password is never kept here: it lives in the
/// credentials file or comes from `MOKURO_WEBDAV_PASSWORD_FILE`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebDavLibraryConfig {
    pub url: Option<String>,
    pub username: Option<String>,
    /// Allow an `http://` URL (refused otherwise).
    pub allow_http: bool,
}

/// `storage.library.poll`: change-feed intervals; `None` = the provider's default.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PollConfig {
    pub active_s: Option<u32>,
    pub idle_s: Option<u32>,
}

/// `storage.library.oauth.google`: clients replacing both embedded Google clients
/// (local development, forks). Each sign-in flow needs its own id and secret.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GoogleOAuthOverrides {
    /// The Desktop client (loopback flow).
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// The "TVs and Limited Input" client (device flow).
    pub device_client_id: Option<String>,
    pub device_client_secret: Option<String>,
}

impl GoogleOAuthOverrides {
    pub fn any(&self) -> bool {
        self.client_id.is_some()
            || self.client_secret.is_some()
            || self.device_client_id.is_some()
            || self.device_client_secret.is_some()
    }
    pub fn loopback(&self) -> bool {
        self.client_id.is_some() && self.client_secret.is_some()
    }
    pub fn device(&self) -> bool {
        self.device_client_id.is_some() && self.device_client_secret.is_some()
    }
}

/// `storage.library.oauth.microsoft`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MicrosoftOAuthOverrides {
    pub client_id: Option<String>,
}

/// `storage.library.oauth`: overrides of the clients embedded in every build.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OAuthOverrides {
    pub google: GoogleOAuthOverrides,
    pub microsoft: MicrosoftOAuthOverrides,
}

/// `storage.library` (0.8 remote storage, spec §11).
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryConfig {
    pub backend: LibraryBackend,
    /// The wizard signed out. Do not remount a saved path or external account
    /// until the administrator explicitly connects a library.
    pub disconnected: bool,
    /// The library folder in the cloud account.
    pub folder: String,
    pub webdav: WebDavLibraryConfig,
    /// `backend: folder`: the library folder, as written (`~` is expanded where it is
    /// used). Kept, and ignored, while another backend is set.
    pub path: Option<PathBuf>,
    /// The folders a browser on another computer (the setup wizard, the admin panel)
    /// may connect a folder library in: at or under one of these only. Empty (the
    /// default): none. Set in `config.yaml` or `MOKURO_LIBRARY_FOLDER_ROOTS` only;
    /// no HTTP call changes it. The CLI, the desktop app and a browser on the server
    /// itself are not held to it.
    pub folder_roots: Vec<PathBuf>,
    /// The disk budgets of a cloud library's store (`None`: not set, sized to the
    /// disk by the store: the smaller of the former default and a share of the
    /// filesystem). A value equal to the former default ([`FORMER_DEFAULTS`]) reads
    /// as not set: 0.8 betas wrote all four into every cloud library's file.
    pub cache_mb: Option<u32>,
    pub spool_gb: Option<u32>,
    pub outbox_hold_mb: Option<u32>,
    pub outbox_max_gb: Option<u32>,
    pub quiet_s: u32,
    pub poll: PollConfig,
    pub drive_background_units_per_min: u32,
    pub status_files: bool,
    /// Merge same-named folders on Google Drive and MEGA, as Mokuro Reader does.
    pub dedup: bool,
    /// Bridge mode: the Bunko user whose progress files are the cloud root's.
    pub progress_user: Option<String>,
    pub google_project: GoogleProject,
    pub oauth: OAuthOverrides,
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            backend: LibraryBackend::Local,
            disconnected: false,
            folder: "mokuro-reader".into(),
            webdav: WebDavLibraryConfig::default(),
            path: None,
            folder_roots: Vec::new(),
            cache_mb: None,
            spool_gb: None,
            outbox_hold_mb: None,
            outbox_max_gb: None,
            quiet_s: 120,
            poll: PollConfig::default(),
            drive_background_units_per_min: 20000,
            status_files: true,
            dedup: true,
            progress_user: None,
            google_project: GoogleProject::Release,
            oauth: OAuthOverrides::default(),
        }
    }
}

/// The budgets' defaults before they were sized to the disk: `(key, value)`. Every
/// 0.8 beta wrote these into a cloud library's `config.yaml`, chosen or not, so a
/// value equal to one reads as not set (write any other number to pin it).
pub const FORMER_DEFAULTS: [(&str, u32); 4] = [
    ("cache_mb", 1024),
    ("spool_gb", 4),
    ("outbox_hold_mb", 2048),
    ("outbox_max_gb", 8),
];

/// `v` unless it is `key`'s former default ([`FORMER_DEFAULTS`]).
fn unless_former_default(key: &str, v: Option<u32>) -> Option<u32> {
    v.filter(|v| !is_former_default(key, *v))
}

/// Whether `v` is `key`'s former default (`key`: `cache_mb`, `spool_gb`, ... or its
/// dotted `storage.library.` form): setting it means "sized to the disk".
pub fn is_former_default(key: &str, v: u32) -> bool {
    let key = key.strip_prefix("storage.library.").unwrap_or(key);
    FORMER_DEFAULTS.contains(&(key, v))
}

/// The value to recommend for `key` when at least `v` is needed: `v`, or the next
/// whole step up when `v` is the former default (which would read as not set).
pub fn settable(key: &str, v: u32) -> u32 {
    if is_former_default(key, v) { v + 1 } else { v }
}

/// The `storage.library` variables, beside the dotted keys they set.
const LIBRARY_ENV: &[(&str, &str)] = &[
    ("MOKURO_LIBRARY_BACKEND", "storage.library.backend"),
    ("MOKURO_LIBRARY_FOLDER", "storage.library.folder"),
    ("MOKURO_LIBRARY_PATH", "storage.library.path"),
    (
        "MOKURO_LIBRARY_FOLDER_ROOTS",
        "storage.library.folder_roots",
    ),
    ("MOKURO_WEBDAV_URL", "storage.library.webdav.url"),
    ("MOKURO_WEBDAV_USERNAME", "storage.library.webdav.username"),
    (
        "MOKURO_WEBDAV_ALLOW_HTTP",
        "storage.library.webdav.allow_http",
    ),
    ("MOKURO_GOOGLE_PROJECT", "storage.library.google_project"),
];

const WEBDAV_PASSWORD_REFUSED: &str = "storage.library.webdav.password: passwords are never kept in config.yaml; \
     use MOKURO_WEBDAV_PASSWORD_FILE or `mokuro-bunko library connect webdav`";

impl LibraryConfig {
    /// Which Google sign-in flows have a client: `(loopback, device)`. Both, with the
    /// embedded clients; with overrides (`custom`), those whose id and secret are set.
    pub fn google_flows(&self) -> (bool, bool) {
        match self.google_project {
            GoogleProject::Custom => (self.oauth.google.loopback(), self.oauth.google.device()),
            _ => (true, true),
        }
    }

    fn from_map(m: Map<String, Value>) -> Result<(LibraryConfig, Map<String, Value>), ConfigError> {
        const SEC: &str = "storage.library";
        let mut l = LibraryConfig::default();
        let d = LibraryConfig::default();
        if let Some(raw) = m.get("backend").filter(|v| !v.is_null()) {
            l.backend = parse_backend(&value_text(raw))?;
        }
        l.folder = get_str(&m, "folder", &d.folder);
        l.disconnected = get_bool(&m, SEC, "disconnected", false)?;
        let webdav = section(&m, "webdav")?;
        if webdav.contains_key("password") {
            return Err(invalid(WEBDAV_PASSWORD_REFUSED));
        }
        l.webdav.url = get_opt_str(&webdav, "url");
        l.webdav.username = get_opt_str(&webdav, "username");
        l.webdav.allow_http = get_bool(&webdav, "storage.library.webdav", "allow_http", false)?;
        l.path = get_opt_str(&m, "path").map(PathBuf::from);
        l.folder_roots = match m.get("folder_roots") {
            // One path as a string is one root (a path may hold a comma).
            Some(Value::String(s)) => split_roots(s),
            _ => get_list(&m, SEC, "folder_roots", &[])?
                .into_iter()
                .filter(|r| !r.trim().is_empty())
                .map(PathBuf::from)
                .collect(),
        };
        let budget = |key: &str| -> Result<Option<u32>, ConfigError> {
            Ok(unless_former_default(key, get_opt_positive(&m, SEC, key)?))
        };
        l.cache_mb = budget("cache_mb")?;
        l.spool_gb = budget("spool_gb")?;
        l.outbox_hold_mb = budget("outbox_hold_mb")?;
        l.outbox_max_gb = budget("outbox_max_gb")?;
        l.quiet_s = get_positive(&m, SEC, "quiet_s", d.quiet_s)?;
        let poll = section(&m, "poll")?;
        l.poll.active_s = get_opt_positive(&poll, "storage.library.poll", "active_s")?;
        l.poll.idle_s = get_opt_positive(&poll, "storage.library.poll", "idle_s")?;
        l.drive_background_units_per_min = get_positive(
            &m,
            SEC,
            "drive_background_units_per_min",
            d.drive_background_units_per_min,
        )?;
        l.status_files = get_bool(&m, SEC, "status_files", true)?;
        l.dedup = get_bool(&m, SEC, "dedup", true)?;
        l.progress_user = get_opt_str(&m, "progress_user");
        if let Some(raw) = m.get("google_project").filter(|v| !v.is_null()) {
            l.google_project = parse_google_project(&value_text(raw))?;
        }
        let oauth = section(&m, "oauth")?;
        let google = section(&oauth, "google")?;
        l.oauth.google = GoogleOAuthOverrides {
            client_id: get_opt_str(&google, "client_id"),
            client_secret: get_opt_str(&google, "client_secret"),
            device_client_id: get_opt_str(&google, "device_client_id"),
            device_client_secret: get_opt_str(&google, "device_client_secret"),
        };
        let microsoft = section(&oauth, "microsoft")?;
        l.oauth.microsoft.client_id = get_opt_str(&microsoft, "client_id");
        l.validate()?;

        // Whatever is left, at every level, is preserved.
        let mut extra = leftovers(
            m,
            &[
                "backend",
                "disconnected",
                "folder",
                "webdav",
                "path",
                "folder_roots",
                "cache_mb",
                "spool_gb",
                "outbox_hold_mb",
                "outbox_max_gb",
                "quiet_s",
                "poll",
                "drive_background_units_per_min",
                "status_files",
                "dedup",
                "progress_user",
                "google_project",
                "oauth",
            ],
        );
        let nest = |into: &mut Map<String, Value>, name: &str, rest: Map<String, Value>| {
            if !rest.is_empty() {
                into.insert(name.to_string(), Value::Object(rest));
            }
        };
        nest(
            &mut extra,
            "webdav",
            leftovers(webdav, &["url", "username", "allow_http"]),
        );
        nest(&mut extra, "poll", leftovers(poll, &["active_s", "idle_s"]));
        let mut oauth_extra = leftovers(oauth, &["google", "microsoft"]);
        nest(
            &mut oauth_extra,
            "google",
            leftovers(
                google,
                &[
                    "client_id",
                    "client_secret",
                    "device_client_id",
                    "device_client_secret",
                ],
            ),
        );
        nest(
            &mut oauth_extra,
            "microsoft",
            leftovers(microsoft, &["client_id"]),
        );
        nest(&mut extra, "oauth", oauth_extra);
        Ok((l, extra))
    }

    /// The checks across keys, run after the file and after the environment; also sets
    /// `google_project: custom` when Google overrides are present.
    fn validate(&mut self) -> Result<(), ConfigError> {
        if self.folder.trim().trim_matches('/').is_empty() {
            return Err(invalid("storage.library.folder: name the library folder"));
        }
        if let Some(url) = &self.webdav.url {
            let lower = url.trim().to_ascii_lowercase();
            if lower.starts_with("http://") {
                if !self.webdav.allow_http && !is_loopback_http_url(url) {
                    return Err(invalid(format!(
                        "storage.library.webdav.url: {url} is plain http://; use https://, or set \
                         storage.library.webdav.allow_http: true (MOKURO_WEBDAV_ALLOW_HTTP) to send the \
                         password unencrypted (a server on this machine, localhost or 127.0.0.1, \
                         needs neither)"
                    )));
                }
            } else if !lower.starts_with("https://") {
                return Err(invalid(format!(
                    "storage.library.webdav.url: {url} is not an http:// or https:// URL"
                )));
            }
        }
        if let Some(path) = &self.path {
            let full = storage::expand_user(path);
            if !full.is_absolute() {
                return Err(invalid(format!(
                    "storage.library.path: {} is not a full path",
                    path.display()
                )));
            }
        }
        for root in &self.folder_roots {
            if !storage::expand_user(root).is_absolute() {
                return Err(invalid(format!(
                    "storage.library.folder_roots: {} is not a full path",
                    root.display()
                )));
            }
        }
        if self.backend == LibraryBackend::Folder && self.path.is_none() {
            return Err(invalid(
                "storage.library.backend: folder needs storage.library.path (MOKURO_LIBRARY_PATH)",
            ));
        }
        if self.backend == LibraryBackend::WebDav && self.webdav.url.is_none() {
            return Err(invalid(
                "storage.library.backend: webdav needs storage.library.webdav.url (MOKURO_WEBDAV_URL)",
            ));
        }
        if let (Some(hold), Some(max)) = (self.outbox_hold_mb, self.outbox_max_gb)
            && u64::from(hold) > u64::from(max) * 1024
        {
            return Err(invalid(format!(
                "storage.library.outbox_hold_mb ({hold} MB) must not exceed storage.library.outbox_max_gb ({max} GB)"
            )));
        }
        let g = &self.oauth.google;
        for (id, id_key, secret, secret_key) in [
            (&g.client_id, "client_id", &g.client_secret, "client_secret"),
            (
                &g.device_client_id,
                "device_client_id",
                &g.device_client_secret,
                "device_client_secret",
            ),
        ] {
            match (id.is_some(), secret.is_some()) {
                (true, false) => {
                    return Err(invalid(format!(
                        "storage.library.oauth.google.{id_key} is set without its {secret_key}"
                    )));
                }
                (false, true) => {
                    return Err(invalid(format!(
                        "storage.library.oauth.google.{secret_key} is set without its {id_key}"
                    )));
                }
                _ => {}
            }
        }
        if g.any() {
            self.google_project = GoogleProject::Custom;
        } else if self.google_project == GoogleProject::Custom {
            return Err(invalid(
                "storage.library.google_project: custom needs storage.library.oauth.google overrides \
                 (client_id + client_secret, device_client_id + device_client_secret, or both); \
                 use release or beta for the embedded clients",
            ));
        }
        Ok(())
    }

    fn to_value(&self) -> Value {
        let mut value = json!({
            "backend": self.backend.as_str(),
            "folder": self.folder,
            "webdav": {
                "url": self.webdav.url,
                "username": self.webdav.username,
                "allow_http": self.webdav.allow_http,
            },
            "path": self.path.as_ref().map(|p| p.to_string_lossy()),
            "folder_roots": self
                .folder_roots
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>(),
            "cache_mb": self.cache_mb,
            "spool_gb": self.spool_gb,
            "outbox_hold_mb": self.outbox_hold_mb,
            "outbox_max_gb": self.outbox_max_gb,
            "quiet_s": self.quiet_s,
            "poll": {"active_s": self.poll.active_s, "idle_s": self.poll.idle_s},
            "drive_background_units_per_min": self.drive_background_units_per_min,
            "status_files": self.status_files,
            "dedup": self.dedup,
            "progress_user": self.progress_user,
            "google_project": self.google_project.as_str(),
            "oauth": {
                "google": {
                    "client_id": self.oauth.google.client_id,
                    "client_secret": self.oauth.google.client_secret,
                    "device_client_id": self.oauth.google.device_client_id,
                    "device_client_secret": self.oauth.google.device_client_secret,
                },
                "microsoft": {"client_id": self.oauth.microsoft.client_id},
            },
        });
        if self.disconnected {
            value["disconnected"] = json!(true);
        }
        // A budget that is not set is not written: the store sizes it to the disk.
        if let Some(obj) = value.as_object_mut() {
            for (key, _) in FORMER_DEFAULTS {
                if obj.get(key).is_some_and(Value::is_null) {
                    obj.remove(key);
                }
            }
        }
        value
    }

    /// One `storage.library.<field>` from its string form (`null` or empty clears an
    /// optional value). Checks the value alone; [`Self::validate`] checks the whole.
    fn set_field(&mut self, field: &str, value: &str) -> Result<(), ConfigError> {
        let key = format!("storage.library.{field}");
        let opt = || {
            let v = value.trim();
            (!v.is_empty() && v != "null").then(|| v.to_string())
        };
        let b =
            || parse_bool(value).ok_or_else(|| invalid(format!("Invalid boolean value: {value}")));
        let pos = || {
            positive(
                &key,
                value.trim().parse::<i64>().map_err(|_| {
                    invalid(format!("{key}: expected a whole number, got '{value}'"))
                })?,
            )
        };
        let opt_pos = || match opt() {
            None => Ok(None),
            Some(_) => pos().map(Some),
        };
        match field {
            "backend" => self.backend = parse_backend(value)?,
            "folder" => self.folder = value.to_string(),
            "webdav.url" => self.webdav.url = opt(),
            "webdav.username" => self.webdav.username = opt(),
            "webdav.allow_http" => self.webdav.allow_http = b()?,
            "webdav.password" => return Err(invalid(WEBDAV_PASSWORD_REFUSED)),
            "path" => self.path = opt().map(PathBuf::from),
            "folder_roots" => self.folder_roots = split_roots(value),
            "cache_mb" => self.cache_mb = unless_former_default(field, opt_pos()?),
            "spool_gb" => self.spool_gb = unless_former_default(field, opt_pos()?),
            "outbox_hold_mb" => self.outbox_hold_mb = unless_former_default(field, opt_pos()?),
            "outbox_max_gb" => self.outbox_max_gb = unless_former_default(field, opt_pos()?),
            "quiet_s" => self.quiet_s = pos()?,
            "poll.active_s" => self.poll.active_s = opt_pos()?,
            "poll.idle_s" => self.poll.idle_s = opt_pos()?,
            "drive_background_units_per_min" => self.drive_background_units_per_min = pos()?,
            "status_files" => self.status_files = b()?,
            "dedup" => self.dedup = b()?,
            "progress_user" => self.progress_user = opt(),
            "google_project" => self.google_project = parse_google_project(value)?,
            "oauth.google.client_id" => self.oauth.google.client_id = opt(),
            "oauth.google.client_secret" => self.oauth.google.client_secret = opt(),
            "oauth.google.device_client_id" => self.oauth.google.device_client_id = opt(),
            "oauth.google.device_client_secret" => self.oauth.google.device_client_secret = opt(),
            "oauth.microsoft.client_id" => self.oauth.microsoft.client_id = opt(),
            _ => {
                return Err(ConfigError::UnknownKey(format!(
                    "Unknown field '{field}' in section 'storage.library'"
                )));
            }
        }
        Ok(())
    }

    /// Every field [`Self::set_field`] takes, for `config set storage.library.<field>`.
    pub const KEYS: &'static [&'static str] = &[
        "backend",
        "folder",
        "webdav.url",
        "webdav.username",
        "webdav.allow_http",
        "path",
        "folder_roots",
        "cache_mb",
        "spool_gb",
        "outbox_hold_mb",
        "outbox_max_gb",
        "quiet_s",
        "poll.active_s",
        "poll.idle_s",
        "drive_background_units_per_min",
        "status_files",
        "dedup",
        "progress_user",
        "google_project",
        "oauth.google.client_id",
        "oauth.google.client_secret",
        "oauth.google.device_client_id",
        "oauth.google.device_client_secret",
        "oauth.microsoft.client_id",
    ];
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse_backend(s: &str) -> Result<LibraryBackend, ConfigError> {
    LibraryBackend::parse(s).ok_or_else(|| {
        invalid(format!(
            "storage.library.backend: unknown backend '{s}' (expected one of: {})",
            LibraryBackend::ALL.map(LibraryBackend::as_str).join(", ")
        ))
    })
}

fn parse_google_project(s: &str) -> Result<GoogleProject, ConfigError> {
    GoogleProject::parse(s).ok_or_else(|| {
        invalid(format!(
            "storage.library.google_project: '{s}' is not one of release, beta, custom"
        ))
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub registration: RegistrationConfig,
    pub cors: CorsConfig,
    pub ssl: SslConfig,
    pub admin: AdminConfig,
    pub catalog: CatalogConfig,
    pub queue: QueueConfig,
    pub database: DatabaseConfig,
    pub ocr: OcrConfig,
    pub dyndns: DynDnsConfig,
    pub update: UpdateConfig,
    /// New in 0.8: server-side usage analytics (`analytics.sqlite`).
    pub analytics: AnalyticsConfig,
    /// Notes about migrated settings (removed engines/detectors), for logs and admin UI.
    pub warnings: Vec<String>,
    /// Sections/keys this version does not know, preserved verbatim on save.
    pub extra: Map<String, Value>,
}

// --- value helpers ----------------------------------------------------------------------

fn section(data: &Map<String, Value>, name: &str) -> Result<Map<String, Value>, ConfigError> {
    match data.get(name) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(invalid(format!(
            "config section '{name}' must be a mapping"
        ))),
    }
}

fn get_bool(
    m: &Map<String, Value>,
    sec: &str,
    key: &str,
    default: bool,
) -> Result<bool, ConfigError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0) != 0.0),
        Some(Value::String(s)) => {
            parse_bool(s).ok_or_else(|| invalid(format!("{sec}.{key}: Invalid boolean value: {s}")))
        }
        Some(other) => Err(invalid(format!(
            "{sec}.{key}: expected a boolean, got {other}"
        ))),
    }
}

fn get_int(m: &Map<String, Value>, sec: &str, key: &str, default: i64) -> Result<i64, ConfigError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
            .ok_or_else(|| invalid(format!("{sec}.{key}: expected a whole number, got {n}"))),
        Some(Value::String(s)) => s
            .trim()
            .parse()
            .map_err(|_| invalid(format!("{sec}.{key}: expected a whole number, got '{s}'"))),
        Some(Value::Bool(b)) => Ok(*b as i64),
        Some(other) => Err(invalid(format!(
            "{sec}.{key}: expected a whole number, got {other}"
        ))),
    }
}

fn get_float(
    m: &Map<String, Value>,
    sec: &str,
    key: &str,
    default: f64,
) -> Result<f64, ConfigError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(default)),
        Some(Value::String(s)) => s
            .trim()
            .parse()
            .map_err(|_| invalid(format!("{sec}.{key}: expected a number, got '{s}'"))),
        Some(other) => Err(invalid(format!(
            "{sec}.{key}: expected a number, got {other}"
        ))),
    }
}

fn get_str(m: &Map<String, Value>, key: &str, default: &str) -> String {
    match m.get(key) {
        None | Some(Value::Null) => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// An optional string: missing, `null` or empty is `None`.
fn get_opt_str(m: &Map<String, Value>, key: &str) -> Option<String> {
    match m.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(v) => Some(value_text(v)),
    }
}

fn positive(key: &str, v: i64) -> Result<u32, ConfigError> {
    if v < 1 || v > i64::from(u32::MAX) {
        return Err(invalid(format!(
            "{key}: must be a whole number above 0, got {v}"
        )));
    }
    Ok(v as u32)
}

fn get_positive(
    m: &Map<String, Value>,
    sec: &str,
    key: &str,
    default: u32,
) -> Result<u32, ConfigError> {
    positive(
        &format!("{sec}.{key}"),
        get_int(m, sec, key, i64::from(default))?,
    )
}

/// An optional count above 0: missing or `null` is `None`.
fn get_opt_positive(
    m: &Map<String, Value>,
    sec: &str,
    key: &str,
) -> Result<Option<u32>, ConfigError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => get_positive(m, sec, key, 1).map(Some),
    }
}

fn get_list(
    m: &Map<String, Value>,
    sec: &str,
    key: &str,
    default: &[String],
) -> Result<Vec<String>, ConfigError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(default.to_vec()),
        Some(Value::Array(a)) => Ok(a
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect()),
        Some(Value::String(s)) => Ok(split_list(s)),
        Some(other) => Err(invalid(format!(
            "{sec}.{key}: expected a list, got {other}"
        ))),
    }
}

/// `storage.library.folder_roots` from one string (`MOKURO_LIBRARY_FOLDER_ROOTS`,
/// `config set`): the paths split as `PATH` is, on `:` (`;` on Windows), since a path
/// may hold a comma; `null` or empty is none.
fn split_roots(s: &str) -> Vec<PathBuf> {
    let s = s.trim();
    if s.is_empty() || s == "null" {
        return Vec::new();
    }
    std::env::split_paths(s)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect()
}

pub fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Take the known keys out of a section map; whatever is left is preserved as extra.
fn leftovers(mut m: Map<String, Value>, known: &[&str]) -> Map<String, Value> {
    for k in known {
        m.remove(*k);
    }
    m
}

const RETIRED_OCR_KEYS: &[(&str, &str)] = &[
    (
        "engines",
        "each engine becomes a generation row with its own name",
    ),
    ("detector", "the detector is now per generation"),
    ("patch_budget", "the patch budget is now per generation"),
];
const REMOVED_OCR_KEYS: &[(&str, &str)] = &[(
    "char_map",
    "the character-map system was removed (no per-character placement mode produced output worth using; \
     readers lay characters on a uniform grid) — delete the key",
)];

fn reject_retired_ocr_keys(ocr: &Map<String, Value>) -> Result<(), ConfigError> {
    let gone: Vec<String> = REMOVED_OCR_KEYS
        .iter()
        .filter(|(k, _)| ocr.contains_key(*k))
        .map(|(k, why)| format!("ocr.{k}: {why}"))
        .collect();
    if !gone.is_empty() {
        return Err(invalid(gone.join("; ")));
    }
    let present: Vec<&(&str, &str)> = RETIRED_OCR_KEYS
        .iter()
        .filter(|(k, _)| ocr.contains_key(*k))
        .collect();
    if present.is_empty() {
        return Ok(());
    }
    let named: Vec<String> = present.iter().map(|(k, _)| format!("ocr.{k}")).collect();
    let reasons: Vec<String> = present
        .iter()
        .map(|(k, why)| format!("ocr.{k}: {why}"))
        .collect();
    Err(invalid(format!(
        "{} was replaced by ocr.generations, a list of named OCR recipes ({}) — rewrite the ocr section as \
         generations, e.g. generations: [{{name: hayai-nova, engine: hayai-nova, primary: true}}]",
        named.join(", "),
        reasons.join("; ")
    )))
}

// --- Config ------------------------------------------------------------------------------

impl Config {
    /// Build from the parsed YAML document (a JSON-model value).
    pub fn from_value(data: &Value) -> Result<Config, ConfigError> {
        let empty = Map::new();
        let data = match data {
            Value::Object(m) => m,
            Value::Null => &empty,
            _ => return Err(invalid("config file must be a mapping of sections")),
        };
        let mut c = Config::default();

        let s = section(data, "server")?;
        c.server.host = get_str(&s, "host", &c.server.host);
        let port = get_int(&s, "server", "port", 8080)?;
        if !(0..65536).contains(&port) {
            return Err(invalid(format!("Invalid port: {port}")));
        }
        c.server.port = port as u16;
        c.server.trusted_proxies = get_list(&s, "server", "trusted_proxies", &[])?;
        validate_trusted_proxies(&c.server.trusted_proxies)?;
        c.server.threads = get_int(&s, "server", "threads", 0)?.clamp(0, 256) as u32;
        c.server.cache_mb = get_int(&s, "server", "cache_mb", 32)?.clamp(1, 65536) as u32;
        c.server.serve_readers = get_bool(&s, "server", "serve_readers", true)?;
        let server_extra = leftovers(
            s,
            &[
                "host",
                "port",
                "trusted_proxies",
                "threads",
                "cache_mb",
                "serve_readers",
            ],
        );

        let s = section(data, "storage")?;
        if let Some(p) = s.get("base_path").filter(|v| !v.is_null()) {
            let raw = match p {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            c.storage.base_path = storage::expand_user(Path::new(&raw));
        }
        let (library, library_extra) = LibraryConfig::from_map(section(&s, "library")?)?;
        c.storage.library = library;
        let mut storage_extra = leftovers(s, &["base_path", "library"]);
        if !library_extra.is_empty() {
            storage_extra.insert("library".into(), Value::Object(library_extra));
        }

        let mut s = section(data, "registration")?;
        if !s.contains_key("allow_anonymous_browse") && !s.contains_key("allow_anonymous_download")
        {
            let require_login = get_bool(&s, "registration", "require_login", false)?;
            s.insert("allow_anonymous_browse".into(), Value::Bool(!require_login));
            s.insert(
                "allow_anonymous_download".into(),
                Value::Bool(!require_login),
            );
        }
        c.registration.mode = get_str(&s, "mode", "self");
        if !REGISTRATION_MODES.contains(&c.registration.mode.as_str()) {
            return Err(invalid(format!(
                "Invalid registration mode: {}",
                c.registration.mode
            )));
        }
        c.registration.default_role = get_str(&s, "default_role", "registered");
        if c.registration.default_role == "writer" {
            c.registration.default_role = "uploader".into();
        }
        if !DEFAULT_ROLES.contains(&c.registration.default_role.as_str()) {
            return Err(invalid(format!(
                "Invalid default role: {}. Must be one of: ('registered', 'uploader', 'inviter', 'editor')",
                c.registration.default_role
            )));
        }
        c.registration.allow_anonymous_browse =
            get_bool(&s, "registration", "allow_anonymous_browse", true)?;
        c.registration.allow_anonymous_download =
            get_bool(&s, "registration", "allow_anonymous_download", true)?;
        c.registration.require_login = get_bool(&s, "registration", "require_login", false)?;
        let registration_extra = leftovers(
            s,
            &[
                "mode",
                "default_role",
                "allow_anonymous_browse",
                "allow_anonymous_download",
                "require_login",
            ],
        );

        let s = section(data, "cors")?;
        c.cors.enabled = get_bool(&s, "cors", "enabled", true)?;
        c.cors.allowed_origins = get_list(
            &s,
            "cors",
            "allowed_origins",
            &CorsConfig::default().allowed_origins,
        )?;
        c.cors.allow_credentials = get_bool(&s, "cors", "allow_credentials", true)?;
        let cors_extra = leftovers(s, &["enabled", "allowed_origins", "allow_credentials"]);

        let s = section(data, "ssl")?;
        c.ssl.enabled = get_bool(&s, "ssl", "enabled", false)?;
        c.ssl.auto_cert = get_bool(&s, "ssl", "auto_cert", false)?;
        c.ssl.cert_file = get_str(&s, "cert_file", "");
        c.ssl.key_file = get_str(&s, "key_file", "");
        if c.ssl.enabled
            && !c.ssl.auto_cert
            && (c.ssl.cert_file.is_empty() || c.ssl.key_file.is_empty())
        {
            return Err(invalid(
                "SSL enabled but cert_file and key_file not provided. Either provide cert paths or set auto_cert: true",
            ));
        }
        let ssl_extra = leftovers(s, &["enabled", "auto_cert", "cert_file", "key_file"]);

        let s = section(data, "admin")?;
        c.admin.enabled = get_bool(&s, "admin", "enabled", true)?;
        c.admin.path = get_str(&s, "path", "/_admin");
        c.admin.in_app = get_bool(&s, "admin", "in_app", false)?;
        let admin_extra = leftovers(s, &["enabled", "path", "in_app"]);

        let s = section(data, "catalog")?;
        c.catalog.enabled = get_bool(&s, "catalog", "enabled", false)?;
        c.catalog.reader_url = get_str(&s, "reader_url", "https://reader.mokuro.app");
        c.catalog.use_as_homepage = get_bool(&s, "catalog", "use_as_homepage", false)?;
        c.catalog.enrich_community = get_bool(&s, "catalog", "enrich_community", true)?;
        let catalog_extra = leftovers(
            s,
            &[
                "enabled",
                "reader_url",
                "use_as_homepage",
                "enrich_community",
            ],
        );

        let s = section(data, "queue")?;
        c.queue.show_in_nav = get_bool(&s, "queue", "show_in_nav", false)?;
        c.queue.public_access = get_bool(&s, "queue", "public_access", true)?;
        c.queue.display = get_str(&s, "display", "normal");
        if !QUEUE_DISPLAY_LEVELS.contains(&c.queue.display.as_str()) {
            c.warnings.push(format!(
                "queue.display '{}' is not one of {}; using 'normal'",
                c.queue.display,
                QUEUE_DISPLAY_LEVELS.join(", ")
            ));
            c.queue.display = "normal".into();
        }
        let queue_extra = leftovers(s, &["show_in_nav", "public_access", "display"]);

        let s = section(data, "database")?;
        c.database.busy_timeout_ms =
            get_int(&s, "database", "busy_timeout_ms", 5000)?.max(0) as u32;
        c.database.lock_retries = get_int(&s, "database", "lock_retries", 5)?.max(0) as u32;
        c.database.retry_initial_delay_seconds =
            get_float(&s, "database", "retry_initial_delay_seconds", 0.05)?;
        c.database.validate()?;
        let database_extra = leftovers(
            s,
            &[
                "busy_timeout_ms",
                "lock_retries",
                "retry_initial_delay_seconds",
            ],
        );

        let s = section(data, "ocr")?;
        reject_retired_ocr_keys(&s)?;
        let (backend, webgpu) = backend_without_webgpu(&get_str(&s, "backend", "auto"));
        c.ocr.backend = backend;
        c.ocr.poll_interval = get_int(&s, "ocr", "poll_interval", 30)?.max(0) as u32;
        c.ocr.concurrency = validate_concurrency(get_int(&s, "ocr", "concurrency", 1)?)?;
        c.ocr.sessions = get_bool(&s, "ocr", "sessions", true)?;
        c.ocr.local_processing = get_bool(&s, "ocr", "local_processing", true)?;
        c.ocr.autobench = get_bool(&s, "ocr", "autobench", true)?;
        let parsed =
            generations::parse_generation_list(s.get("generations").unwrap_or(&Value::Null))?;
        c.apply_parsed_generations(parsed);
        if let Some(up) = s.get("upgrade").and_then(Value::as_object) {
            c.ocr.upgrade.enabled = get_bool(up, "ocr.upgrade", "enabled", false)?;
            c.ocr.upgrade.replace = get_list(
                up,
                "ocr.upgrade",
                "replace",
                &UpgradeConfig::default().replace,
            )?;
        }
        if webgpu {
            c.warnings.push(WEBGPU_GONE.to_string());
        }
        // Read by nothing since 0.8.0-beta.3, whatever it says; never written again.
        if s.contains_key("vulkan_backends") {
            c.warnings.push(VULKAN_BACKENDS_GONE.to_string());
        }
        c.ocr.queue_order = parse_queue_order(get_opt_str(&s, "queue_order").as_deref())?;
        c.ocr.preset = match get_opt_str(&s, "preset").filter(|v| !v.trim().is_empty()) {
            None => crate::presets::infer_preset(&c.ocr.generations).to_string(),
            Some(v) => {
                let id = crate::presets::parse_preset_id(&v).map_err(invalid)?;
                let now = crate::presets::effective_preset(id, &c.ocr.generations);
                if now != id && id != crate::presets::CUSTOM {
                    c.warnings.push(format!(
                        "ocr.preset is {id}, but ocr.generations was edited by hand since: the list is custom now"
                    ));
                }
                if id == crate::presets::CUSTOM {
                    crate::presets::CUSTOM.to_string()
                } else {
                    now.to_string()
                }
            }
        };
        c.ocr.install_from = get_str(&s, "install_from", "").trim().to_string();
        c.ocr.worker_memory_mb =
            parse_worker_memory_mb(get_opt_str(&s, "worker_memory_mb").as_deref())?;
        c.ocr.validate()?;
        let ocr_extra = leftovers(
            s,
            &[
                "backend",
                "poll_interval",
                "concurrency",
                "sessions",
                "local_processing",
                "autobench",
                "generations",
                "upgrade",
                "vulkan_backends",
                "queue_order",
                "preset",
                "install_from",
                "worker_memory_mb",
            ],
        );

        let s = section(data, "dyndns")?;
        c.dyndns.enabled = get_bool(&s, "dyndns", "enabled", false)?;
        c.dyndns.provider = get_str(&s, "provider", "duckdns");
        c.dyndns.token = get_str(&s, "token", "");
        c.dyndns.domain = get_str(&s, "domain", "");
        c.dyndns.update_url = get_str(&s, "update_url", "");
        c.dyndns.interval = get_int(&s, "dyndns", "interval", 300)?.max(0) as u32;
        c.dyndns.validate()?;
        let dyndns_extra = leftovers(
            s,
            &[
                "enabled",
                "provider",
                "token",
                "domain",
                "update_url",
                "interval",
            ],
        );

        let s = section(data, "update")?;
        c.update.check = get_bool(&s, "update", "check", true)?;
        c.update.channel = get_str(&s, "channel", "auto");
        c.update.manifest_url = get_str(&s, "manifest_url", &UpdateConfig::default().manifest_url);
        // On unless the file says off. A file that turns update checks off and says
        // nothing about `auto` stays quiet: it keeps `auto` off too.
        c.update.auto = get_bool(&s, "update", "auto", c.update.check)?;
        c.update.public_key = get_str(&s, "public_key", "");
        let update_extra = leftovers(
            s,
            &["check", "channel", "manifest_url", "auto", "public_key"],
        );

        let (analytics, analytics_extra) = AnalyticsConfig::from_map(section(data, "analytics")?)?;
        c.analytics = analytics;

        // Preserve whatever we did not understand.
        let known_sections = [
            ("server", server_extra),
            ("storage", storage_extra),
            ("registration", registration_extra),
            ("cors", cors_extra),
            ("ssl", ssl_extra),
            ("admin", admin_extra),
            ("catalog", catalog_extra),
            ("queue", queue_extra),
            ("database", database_extra),
            ("ocr", ocr_extra),
            ("dyndns", dyndns_extra),
            ("update", update_extra),
            ("analytics", analytics_extra),
        ];
        for (name, extra) in known_sections {
            if !extra.is_empty() {
                c.extra.insert(name.to_string(), Value::Object(extra));
            }
        }
        for (k, v) in data {
            if !c.extra.contains_key(k)
                && !matches!(
                    k.as_str(),
                    "server"
                        | "storage"
                        | "registration"
                        | "cors"
                        | "ssl"
                        | "admin"
                        | "catalog"
                        | "queue"
                        | "database"
                        | "ocr"
                        | "dyndns"
                        | "update"
                        | "analytics"
                )
            {
                c.extra.insert(k.clone(), v.clone());
            }
        }
        Ok(c)
    }

    /// `ocr.preset` set from the command line or the environment: the generations list
    /// becomes the preset's ([`crate::presets::apply_preset`], starting order; once
    /// every layer is measured the server runs them fastest first without rewriting the
    /// list). A preset that is already in place changes
    /// nothing. One that would move the primary to another row is refused: the admin
    /// panel says what that changes and asks first.
    pub fn set_preset(&mut self, value: &str) -> Result<(), ConfigError> {
        use crate::presets;
        let id = presets::parse_preset_id(value).map_err(invalid)?;
        let Some(p) = presets::preset(id) else {
            self.ocr.preset = presets::CUSTOM.to_string();
            return Ok(());
        };
        if self.ocr.preset == id && presets::list_matches(p, &self.ocr.generations) {
            return Ok(());
        }
        let plan = presets::apply_preset(p, &self.ocr.generations);
        if let Some(change) = &plan.primary_change {
            let from = change
                .from
                .as_deref()
                .and_then(|f| self.ocr.generations.iter().find(|g| g.id == f))
                .map_or_else(|| "none".to_string(), |g| format!("'{}'", g.name));
            let engine = p.layers[0];
            return Err(invalid(format!(
                "ocr.preset {id} makes {engine} the primary generation in place of {from}; choose the preset \
                 in the admin panel (OCR), which says what that changes and asks first"
            )));
        }
        self.ocr.generations = plan.rows;
        self.ocr.preset = id.to_string();
        Ok(())
    }

    fn apply_parsed_generations(&mut self, parsed: ParsedGenerations) {
        self.warnings.extend(parsed.warnings);
        self.ocr.generations = parsed.rows;
    }

    /// The document saved to `config.yaml` (sorted keys, like PyYAML's `safe_dump`).
    pub fn to_value(&self) -> Value {
        let merge = |name: &str, base: Value| -> Value {
            let mut base = base;
            if let Some(extra) = self.extra.get(name) {
                merge_missing(&mut base, extra);
            }
            base
        };
        let mut out = Map::new();
        out.insert(
            "server".into(),
            merge(
                "server",
                json!({
                    "host": self.server.host,
                    "port": self.server.port,
                    "trusted_proxies": self.server.trusted_proxies,
                }),
            ),
        );
        if self.server.threads != 0 {
            out["server"]["threads"] = json!(self.server.threads);
        }
        if self.server.cache_mb != 32 {
            out["server"]["cache_mb"] = json!(self.server.cache_mb);
        }
        if !self.server.serve_readers {
            out["server"]["serve_readers"] = json!(false);
        }
        // The library block is written once it differs from the default (a local
        // library's file stays as 0.7 wrote it); unknown keys inside it merge in below.
        let mut storage = json!({"base_path": self.storage.base_path.to_string_lossy()});
        if self.storage.library != LibraryConfig::default() {
            storage["library"] = self.storage.library.to_value();
        }
        out.insert("storage".into(), merge("storage", storage));
        out.insert(
            "registration".into(),
            merge(
                "registration",
                json!({
                    "mode": self.registration.mode,
                    "default_role": self.registration.default_role,
                    "allow_anonymous_browse": self.registration.allow_anonymous_browse,
                    "allow_anonymous_download": self.registration.allow_anonymous_download,
                    "require_login": !self.registration.allow_anonymous_browse && !self.registration.allow_anonymous_download,
                }),
            ),
        );
        out.insert(
            "cors".into(),
            merge(
                "cors",
                json!({
                    "enabled": self.cors.enabled,
                    "allowed_origins": self.cors.allowed_origins,
                    "allow_credentials": self.cors.allow_credentials,
                }),
            ),
        );
        out.insert(
            "ssl".into(),
            merge(
                "ssl",
                json!({
                    "enabled": self.ssl.enabled,
                    "auto_cert": self.ssl.auto_cert,
                    "cert_file": self.ssl.cert_file,
                    "key_file": self.ssl.key_file,
                }),
            ),
        );
        out.insert(
            "admin".into(),
            merge(
                "admin",
                json!({"enabled": self.admin.enabled, "path": self.admin.path}),
            ),
        );
        if self.admin.in_app {
            out["admin"]["in_app"] = json!(true);
        }
        out.insert(
            "catalog".into(),
            merge(
                "catalog",
                json!({
                    "enabled": self.catalog.enabled,
                    "reader_url": self.catalog.reader_url,
                    "use_as_homepage": self.catalog.use_as_homepage,
                    "enrich_community": self.catalog.enrich_community,
                }),
            ),
        );
        out.insert(
            "queue".into(),
            merge(
                "queue",
                json!({
                    "show_in_nav": self.queue.show_in_nav,
                    "public_access": self.queue.public_access,
                    "display": self.queue.display,
                }),
            ),
        );
        out.insert(
            "database".into(),
            merge(
                "database",
                json!({
                    "busy_timeout_ms": self.database.busy_timeout_ms,
                    "lock_retries": self.database.lock_retries,
                    "retry_initial_delay_seconds": self.database.retry_initial_delay_seconds,
                }),
            ),
        );
        let mut ocr = json!({
            "backend": self.ocr.backend,
            "poll_interval": self.ocr.poll_interval,
            "concurrency": self.ocr.concurrency,
            "sessions": self.ocr.sessions,
            "local_processing": self.ocr.local_processing,
            "autobench": self.ocr.autobench,
            "generations": self.ocr.generations.iter().map(Generation::to_value).collect::<Vec<_>>(),
        });
        if let Some(order) = self.ocr.queue_order {
            ocr["queue_order"] = json!(order.as_str());
        }
        if !self.ocr.install_from.is_empty() {
            ocr["install_from"] = json!(self.ocr.install_from);
        }
        if let Some(mb) = self.ocr.worker_memory_mb {
            ocr["worker_memory_mb"] = json!(mb);
        }
        // Written only when a config without it would not read the same.
        if self.ocr.preset != crate::presets::infer_preset(&self.ocr.generations) {
            ocr["preset"] = json!(self.ocr.preset);
        }
        if self.ocr.upgrade != UpgradeConfig::default() {
            ocr["upgrade"] =
                json!({"enabled": self.ocr.upgrade.enabled, "replace": self.ocr.upgrade.replace});
        }
        out.insert("ocr".into(), merge("ocr", ocr));
        out.insert(
            "dyndns".into(),
            merge(
                "dyndns",
                json!({
                    "enabled": self.dyndns.enabled,
                    "provider": self.dyndns.provider,
                    "token": self.dyndns.token,
                    "domain": self.dyndns.domain,
                    "update_url": self.dyndns.update_url,
                    "interval": self.dyndns.interval,
                }),
            ),
        );
        // Written once it differs from the default, so a file that never set it stays as
        // it was (the admin settings answer shows the section either way).
        if self.analytics != AnalyticsConfig::default() || self.extra.contains_key("analytics") {
            out.insert(
                "analytics".into(),
                merge("analytics", self.analytics.to_value()),
            );
        }
        if self.update != UpdateConfig::default() || self.extra.contains_key("update") {
            out.insert(
                "update".into(),
                merge(
                    "update",
                    {
                        let mut u = json!({"check": self.update.check, "channel": self.update.channel, "manifest_url": self.update.manifest_url, "auto": self.update.auto});
                        if !self.update.public_key.is_empty() {
                            u["public_key"] = json!(self.update.public_key);
                        }
                        u
                    },
                ),
            );
        }
        for (k, v) in &self.extra {
            out.entry(k.clone()).or_insert_with(|| v.clone());
        }
        Value::Object(out)
    }

    pub fn to_yaml(&self) -> String {
        serde_yaml_ng::to_string(&sort_value(&self.to_value())).unwrap_or_default()
    }

    /// Set a value by dotted key (`server.port`) from its string form, as `config set`
    /// and `MOKURO_*` environment variables do.
    pub fn set_by_dotted_key(&mut self, key: &str, value: &str) -> Result<(), ConfigError> {
        if let Some(field) = key.strip_prefix("storage.library.") {
            self.storage.library.set_field(field, value)?;
            return self.storage.library.validate();
        }
        if let Some(field) = key.strip_prefix("analytics.") {
            let mut next = self.analytics.clone();
            next.set_field(field, value)?;
            next.validate()?;
            self.analytics = next;
            return Ok(());
        }
        let parts: Vec<&str> = key.split('.').collect();
        if parts.len() != 2 {
            return Err(ConfigError::UnknownKey(format!(
                "Invalid key: {key}. Expected format: section.field"
            )));
        }
        let b =
            || parse_bool(value).ok_or_else(|| invalid(format!("Invalid boolean value: {value}")));
        let i = || {
            value
                .trim()
                .parse::<i64>()
                .map_err(|_| invalid(format!("invalid literal for int() with base 10: '{value}'")))
        };
        match key {
            "server.port" => {
                let p = i()?;
                if !(0..65536).contains(&p) {
                    return Err(invalid(format!("Invalid port: {p}")));
                }
                self.server.port = p as u16;
            }
            "server.host" => self.server.host = value.to_string(),
            "server.trusted_proxies" => {
                let list = split_list(value);
                validate_trusted_proxies(&list)?;
                self.server.trusted_proxies = list;
            }
            "server.threads" => self.server.threads = i()?.clamp(0, 256) as u32,
            "server.cache_mb" => self.server.cache_mb = i()?.clamp(1, 65536) as u32,
            "server.serve_readers" => self.server.serve_readers = b()?,
            "storage.base_path" => self.storage.base_path = storage::expand_user(Path::new(value)),
            "registration.mode" => {
                if !REGISTRATION_MODES.contains(&value) {
                    return Err(invalid(format!("Invalid registration mode: {value}")));
                }
                self.registration.mode = value.to_string();
            }
            "registration.default_role" => {
                let v = if value == "writer" { "uploader" } else { value };
                if !DEFAULT_ROLES.contains(&v) {
                    return Err(invalid(format!("Invalid default role: {v}")));
                }
                self.registration.default_role = v.to_string();
            }
            "registration.allow_anonymous_browse" => {
                self.registration.allow_anonymous_browse = b()?
            }
            "registration.allow_anonymous_download" => {
                self.registration.allow_anonymous_download = b()?
            }
            "registration.require_login" => self.registration.require_login = b()?,
            "cors.enabled" => self.cors.enabled = b()?,
            "cors.allow_credentials" => self.cors.allow_credentials = b()?,
            "cors.allowed_origins" => self.cors.allowed_origins = split_list(value),
            "ssl.enabled" => self.ssl.enabled = b()?,
            "ssl.auto_cert" => self.ssl.auto_cert = b()?,
            "ssl.cert_file" => self.ssl.cert_file = value.to_string(),
            "ssl.key_file" => self.ssl.key_file = value.to_string(),
            "admin.enabled" => self.admin.enabled = b()?,
            "admin.path" => self.admin.path = value.to_string(),
            "catalog.enabled" => self.catalog.enabled = b()?,
            "catalog.reader_url" => self.catalog.reader_url = value.to_string(),
            "catalog.use_as_homepage" => self.catalog.use_as_homepage = b()?,
            "catalog.enrich_community" => self.catalog.enrich_community = b()?,
            "queue.show_in_nav" => self.queue.show_in_nav = b()?,
            "queue.public_access" => self.queue.public_access = b()?,
            "queue.display" => {
                if !QUEUE_DISPLAY_LEVELS.contains(&value) {
                    return Err(invalid(format!(
                        "Invalid queue display level: '{value}' (expected one of: {})",
                        QUEUE_DISPLAY_LEVELS.join(", ")
                    )));
                }
                self.queue.display = value.to_string();
            }
            "database.busy_timeout_ms" => {
                self.database.busy_timeout_ms = i()?.max(0) as u32;
                self.database.validate()?;
            }
            "database.lock_retries" => {
                self.database.lock_retries = i()?.max(0) as u32;
                self.database.validate()?;
            }
            "database.retry_initial_delay_seconds" => {
                self.database.retry_initial_delay_seconds = value.trim().parse().map_err(|_| {
                    invalid(format!("could not convert string to float: '{value}'"))
                })?;
                self.database.validate()?;
            }
            "ocr.backend" => {
                if !OCR_BACKENDS.contains(&value) {
                    return Err(invalid(format!("Invalid OCR backend: {value}")));
                }
                let (backend, webgpu) = backend_without_webgpu(value);
                if webgpu {
                    self.warnings.push(WEBGPU_GONE.to_string());
                }
                self.ocr.backend = backend;
            }
            "ocr.poll_interval" => {
                let v = i()?;
                if v < 1 {
                    return Err(invalid(format!("Invalid poll interval: {v}")));
                }
                self.ocr.poll_interval = v as u32;
            }
            "ocr.concurrency" => self.ocr.concurrency = validate_concurrency(i()?)?,
            "ocr.sessions" => self.ocr.sessions = b()?,
            "ocr.local_processing" => self.ocr.local_processing = b()?,
            "ocr.autobench" => self.ocr.autobench = b()?,
            "ocr.vulkan_backends" => return Err(invalid(VULKAN_BACKENDS_GONE)),
            "ocr.queue_order" => self.ocr.queue_order = parse_queue_order(Some(value))?,
            "ocr.generations" => {
                let parsed = generations::parse_generation_list(&Value::String(value.to_string()))?;
                self.apply_parsed_generations(parsed);
                self.ocr.preset = crate::presets::infer_preset(&self.ocr.generations).to_string();
            }
            "ocr.preset" => self.set_preset(value)?,
            "ocr.install_from" => self.ocr.install_from = value.trim().to_string(),
            "ocr.worker_memory_mb" => {
                self.ocr.worker_memory_mb = parse_worker_memory_mb(Some(value))?;
            }
            "dyndns.enabled" => self.dyndns.enabled = b()?,
            "dyndns.provider" => {
                self.dyndns.provider = value.to_string();
                self.dyndns.validate()?;
            }
            "dyndns.token" => self.dyndns.token = value.to_string(),
            "dyndns.domain" => self.dyndns.domain = value.to_string(),
            "dyndns.update_url" => self.dyndns.update_url = value.to_string(),
            "dyndns.interval" => {
                self.dyndns.interval = i()?.max(0) as u32;
                self.dyndns.validate()?;
            }
            "update.check" => self.update.check = b()?,
            "update.channel" => self.update.channel = value.to_string(),
            "update.manifest_url" => self.update.manifest_url = value.to_string(),
            "update.auto" => self.update.auto = b()?,
            _ => {
                let section_ok = [
                    "server",
                    "storage",
                    "registration",
                    "cors",
                    "ssl",
                    "admin",
                    "catalog",
                    "queue",
                    "database",
                    "ocr",
                    "dyndns",
                    "update",
                    "analytics",
                ]
                .contains(&parts[0]);
                return Err(ConfigError::UnknownKey(if section_ok {
                    format!("Unknown field '{}' in section '{}'", parts[1], parts[0])
                } else {
                    format!("Unknown config section: {}", parts[0])
                }));
            }
        }
        Ok(())
    }

    /// The dotted keys `set_by_dotted_key` accepts, which are also the `MOKURO_*` env
    /// names; `storage.library.<field>` ([`LibraryConfig::KEYS`]) is accepted as well,
    /// with its own variables (`MOKURO_LIBRARY_BACKEND`, ...).
    pub const KEYS: &'static [&'static str] = &[
        "server.port",
        "server.host",
        "server.trusted_proxies",
        "server.threads",
        "server.cache_mb",
        "server.serve_readers",
        "storage.base_path",
        "registration.mode",
        "registration.default_role",
        "registration.allow_anonymous_browse",
        "registration.allow_anonymous_download",
        "registration.require_login",
        "cors.enabled",
        "cors.allow_credentials",
        "ssl.enabled",
        "ssl.auto_cert",
        "ssl.cert_file",
        "ssl.key_file",
        "admin.enabled",
        "admin.path",
        "catalog.enabled",
        "catalog.reader_url",
        "catalog.use_as_homepage",
        "catalog.enrich_community",
        "queue.show_in_nav",
        "queue.public_access",
        "queue.display",
        "ocr.backend",
        "ocr.poll_interval",
        "ocr.concurrency",
        "ocr.sessions",
        "ocr.local_processing",
        "ocr.autobench",
        "ocr.queue_order",
        "ocr.generations",
        "ocr.preset",
        "ocr.install_from",
        "ocr.worker_memory_mb",
        "dyndns.enabled",
        "dyndns.provider",
        "dyndns.token",
        "dyndns.domain",
        "dyndns.update_url",
        "dyndns.interval",
        "update.check",
        "update.channel",
        "update.manifest_url",
        "update.auto",
        // Not `update.public_key`: a key is trusted only from the config file itself.
        "analytics.enabled",
        "analytics.flush_seconds",
        "analytics.retention.ip_days",
        "analytics.retention.hourly_days",
        "analytics.retention.host_minute_days",
        "analytics.retention.crawl_days",
        "analytics.crawl.window_hours",
        "analytics.crawl.min_series",
        "analytics.crawl.min_coverage",
        "analytics.library_scan.interval_hours",
        "analytics.library_scan.page_formats",
        "analytics.geo.enabled",
        "analytics.geo.url",
    ];

    /// Apply `MOKURO_<SECTION>_<KEY>` variables plus the `MOKURO_HOST`/`PORT`/`STORAGE` aliases.
    pub fn apply_env_overrides(
        &mut self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), ConfigError> {
        let removed: Vec<String> = REMOVED_OCR_KEYS
            .iter()
            .filter(|(k, _)| env(&format!("MOKURO_OCR_{}", k.to_uppercase())).is_some())
            .map(|(k, why)| format!("MOKURO_OCR_{}: {why}", k.to_uppercase()))
            .collect();
        if !removed.is_empty() {
            return Err(invalid(removed.join("; ")));
        }
        let retired: Vec<String> = RETIRED_OCR_KEYS
            .iter()
            .map(|(k, _)| format!("MOKURO_OCR_{}", k.to_uppercase()))
            .filter(|name| env(name).is_some())
            .collect();
        if !retired.is_empty() {
            return Err(invalid(format!(
                "{} was replaced by MOKURO_OCR_GENERATIONS, the JSON text of a list of named OCR recipes, e.g. \
                 '[{{\"name\": \"hayai-nova\", \"engine\": \"hayai-nova\", \"primary\": true}}]'",
                retired.join(", ")
            )));
        }
        if env("MOKURO_OCR_VULKAN_BACKENDS").is_some() {
            self.warnings.push(format!(
                "MOKURO_OCR_VULKAN_BACKENDS: {VULKAN_BACKENDS_GONE}"
            ));
        }
        for key in Self::KEYS {
            let name = format!("MOKURO_{}", key.replace('.', "_").to_uppercase());
            if let Some(v) = env(&name) {
                self.set_by_dotted_key(key, &v)
                    .map_err(|e| invalid(format!("{name}: {e}")))?;
            }
        }
        // `MOKURO_UPDATE_CHECK=false` stops automatic updates too (they check by
        // themselves) unless `MOKURO_UPDATE_AUTO` says otherwise: what the environment
        // says about a deployment wins over the file's default.
        if env("MOKURO_UPDATE_CHECK").is_some()
            && env("MOKURO_UPDATE_AUTO").is_none()
            && !self.update.check
        {
            self.update.auto = false;
        }
        for (name, key) in [
            ("MOKURO_HOST", "server.host"),
            ("MOKURO_PORT", "server.port"),
            ("MOKURO_STORAGE", "storage.base_path"),
            ("MOKURO_SERVE_READERS", "server.serve_readers"),
        ] {
            if let Some(v) = env(name) {
                self.set_by_dotted_key(key, &v)
                    .map_err(|e| invalid(format!("{name}: {e}")))?;
            }
        }
        // Each library variable is checked alone, then the block as a whole, so the
        // backend and its URL may arrive in any order.
        let mut named = Vec::new();
        for (name, key) in LIBRARY_ENV {
            if let Some(v) = env(name) {
                let field = key.strip_prefix("storage.library.").unwrap_or(key);
                self.storage
                    .library
                    .set_field(field, &v)
                    .map_err(|e| invalid(format!("{name}: {e}")))?;
                named.push(*name);
            }
        }
        if !named.is_empty() {
            self.storage
                .library
                .validate()
                .map_err(|e| invalid(format!("{}: {e}", named.join(", "))))?;
        }
        Ok(())
    }

    /// Where the library lives (`storage.library.backend`).
    pub fn library_backend(&self) -> LibraryBackend {
        self.storage.library.backend
    }

    /// The library is in a cloud folder, not `<base>/library`.
    pub fn is_cloud_library(&self) -> bool {
        self.library_backend().is_cloud()
    }

    /// [`LibraryConfig::google_flows`]: `(loopback, device)`.
    pub fn google_flows(&self) -> (bool, bool) {
        self.storage.library.google_flows()
    }

    /// The server only reads the library over WebDAV when this holds; mirrors
    /// `processes_locally` in 0.5.2 plus the lite build's lack of an OCR runtime.
    pub fn processes_locally(&self, ocr_available: bool) -> bool {
        ocr_available && self.ocr.backend != "skip" && self.ocr.local_processing
    }

    /// How the OCR queue takes work: `ocr.queue_order` when set, else by volume on a
    /// MEGA library (its transfer quota counts every download, and by volume each
    /// archive is downloaded once), else by generation.
    pub fn queue_order(&self) -> QueueOrder {
        self.ocr
            .queue_order
            .unwrap_or(match self.library_backend() {
                LibraryBackend::Mega => QueueOrder::Volume,
                _ => QueueOrder::Generation,
            })
    }
}

impl DatabaseConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.busy_timeout_ms < 100 {
            return Err(invalid("Database busy timeout must be at least 100 ms"));
        }
        if self.lock_retries < 1 {
            return Err(invalid("Database lock retries must be at least 1"));
        }
        if self.retry_initial_delay_seconds <= 0.0 {
            return Err(invalid("Database retry initial delay must be positive"));
        }
        Ok(())
    }
}

impl OcrConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if !OCR_BACKENDS.contains(&self.backend.as_str()) {
            return Err(invalid(format!("Invalid OCR backend: {}", self.backend)));
        }
        if self.poll_interval < 1 {
            return Err(invalid(format!(
                "Invalid poll interval: {}",
                self.poll_interval
            )));
        }
        Ok(())
    }

    /// The backend the engines get: `rocm` is the AMD path again in 0.7 (libtorch's
    /// ROCm build in the `rocm7.1` pack), not an alias of an ONNX Runtime provider as in
    /// the ONNX-only design, which made `ocr.backend: rocm` hide the AMD GPU.
    pub fn effective_backend(&self) -> &str {
        &self.backend
    }
}

impl DynDnsConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if !DYNDNS_PROVIDERS.contains(&self.provider.as_str()) {
            return Err(invalid(format!(
                "Invalid DynDNS provider: {}",
                self.provider
            )));
        }
        if self.interval < 30 {
            return Err(invalid("DynDNS interval must be at least 30 seconds"));
        }
        Ok(())
    }
}

fn validate_concurrency(slots: i64) -> Result<u32, ConfigError> {
    if slots < 1 {
        return Err(invalid(format!(
            "Invalid OCR concurrency: {slots} (must be at least 1)"
        )));
    }
    if slots > MAX_OCR_CONCURRENCY as i64 {
        return Err(invalid(format!(
            "Invalid OCR concurrency: {slots} (at most {MAX_OCR_CONCURRENCY}; one job already needs 2-4 cores)"
        )));
    }
    Ok(slots as u32)
}

pub fn validate_trusted_proxies(list: &[String]) -> Result<(), ConfigError> {
    for network in list {
        let ok = network.parse::<ipnet::IpNet>().is_ok() || network.parse::<IpAddr>().is_ok();
        if !ok {
            return Err(invalid(format!(
                "server.trusted_proxies: '{network}' is not a network or address"
            )));
        }
    }
    Ok(())
}

/// Add the keys of `extra` that `base` lacks, at every level of nested mappings.
fn merge_missing(base: &mut Value, extra: &Value) {
    if let (Value::Object(b), Value::Object(extra)) = (base, extra) {
        for (k, v) in extra {
            match b.get_mut(k) {
                Some(existing) => merge_missing(existing, v),
                None => {
                    b.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

fn sort_value(v: &Value) -> Value {
    // PyYAML's safe_dump sorts keys; serde_json keeps insertion order (preserve_order).
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sort_value(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

/// Load `path` (or the default path). A missing file means defaults. Environment
/// overrides are applied afterwards.
pub fn load_config(path: Option<&Path>) -> Result<Config, ConfigError> {
    let path = path
        .map(Path::to_path_buf)
        .unwrap_or_else(storage::default_config_path);
    let mut config = if path.exists() {
        let text = std::fs::read_to_string(&path).map_err(|source| ConfigError::Io {
            path: path.clone(),
            source,
        })?;
        let value: Value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_yaml_ng::from_str(&text).map_err(|e| ConfigError::Yaml {
                path: path.clone(),
                message: e.to_string(),
            })?
        };
        Config::from_value(&value)?
    } else {
        Config::default()
    };
    config.apply_env_overrides(|k| std::env::var(k).ok())?;
    Ok(config)
}

/// Write `config` as YAML, atomically (temp file + rename).
pub fn save_config(config: &Config, path: Option<&Path>) -> Result<(), ConfigError> {
    let path = path
        .map(Path::to_path_buf)
        .unwrap_or_else(storage::default_config_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, config.to_yaml()).map_err(|source| ConfigError::Write {
        path: tmp.clone(),
        source,
    })?;
    std::fs::rename(&tmp, &path).map_err(|source| ConfigError::Write {
        path: path.clone(),
        source,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(s: &str) -> Value {
        serde_yaml_ng::from_str(s).unwrap()
    }

    /// WebGPU is gone (0.8.0-beta.3): a file that names it still loads, reads it as the Vulkan
    /// route and says so once; `set_by_dotted_key` does the same.
    #[test]
    fn a_config_that_names_webgpu_loads_as_the_vulkan_route() {
        let gone = |c: &Config| c.warnings.iter().filter(|w| *w == WEBGPU_GONE).count();
        let c = Config::from_value(&yaml("ocr: {backend: webgpu}")).unwrap();
        assert_eq!(c.ocr.backend, "vulkan");
        assert_eq!(gone(&c), 1);
        let c = Config::from_value(&Value::Null).unwrap();
        assert_eq!(gone(&c), 0);
        let mut c = Config::from_value(&Value::Null).unwrap();
        c.set_by_dotted_key("ocr.backend", "webgpu").unwrap();
        assert_eq!(c.ocr.backend, "vulkan");
        assert_eq!(gone(&c), 1);
    }

    /// `ocr.vulkan_backends` is gone (0.8.0-beta.3): whatever a file says there, it loads, the key
    /// is ignored with one line and never written back; the environment says the same,
    /// and setting it is refused with that line.
    #[test]
    fn a_config_that_still_has_vulkan_backends_loads_and_ignores_it() {
        let gone = |c: &Config| {
            c.warnings
                .iter()
                .filter(|w| w.contains(VULKAN_BACKENDS_GONE))
                .count()
        };
        for v in [
            "[webgpu, ncnn]",
            "[webgpu]",
            "[ncnn]",
            "[nonsense]",
            "[]",
            "ncnn",
        ] {
            let c = Config::from_value(&yaml(&format!("ocr: {{vulkan_backends: {v}}}")))
                .unwrap_or_else(|e| panic!("{v}: {e}"));
            assert_eq!(gone(&c), 1, "{v}");
            assert!(
                !c.to_value()["ocr"]
                    .as_object()
                    .unwrap()
                    .contains_key("vulkan_backends")
            );
        }
        let c =
            Config::from_value(&yaml("ocr: {backend: webgpu, vulkan_backends: [webgpu]}")).unwrap();
        assert_eq!(c.ocr.backend, "vulkan");
        assert_eq!(gone(&c), 1);
        assert_eq!(gone(&Config::from_value(&Value::Null).unwrap()), 0);
        let mut c = Config::from_value(&Value::Null).unwrap();
        let err = c
            .set_by_dotted_key("ocr.vulkan_backends", "ncnn")
            .unwrap_err();
        assert!(err.to_string().contains("no longer used"), "{err}");
        let mut c = Config::from_value(&Value::Null).unwrap();
        c.apply_env_overrides(|k| (k == "MOKURO_OCR_VULKAN_BACKENDS").then(|| "webgpu".into()))
            .unwrap();
        assert_eq!(gone(&c), 1);
    }

    /// The setup page's default changes no server that is already set up: a mode in the
    /// file or the environment stays, and with neither it is `self` as before.
    #[test]
    fn a_named_registration_mode_is_kept() {
        for in_file in REGISTRATION_MODES {
            let file = yaml(&format!("registration: {{mode: {in_file}}}"));
            let c = Config::from_value(&file).unwrap();
            assert_eq!(c.registration.mode, *in_file);
            for named in REGISTRATION_MODES {
                let mut c = Config::from_value(&file).unwrap();
                c.apply_env_overrides(|k| {
                    (k == "MOKURO_REGISTRATION_MODE").then(|| named.to_string())
                })
                .unwrap();
                assert_eq!(c.registration.mode, *named, "over {in_file}");
            }
        }
        let c = Config::from_value(&yaml("server: {port: 8080}")).unwrap();
        assert_eq!(c.registration.mode, "self");
    }

    /// The sample compose files leave sign-up to the images, which close it, and name
    /// the four values.
    #[test]
    fn the_sample_compose_files_leave_sign_up_closed() {
        const NAME: &str = "MOKURO_REGISTRATION_MODE";
        for (sample, image) in [
            (
                include_str!("../../../deploy/docker-compose.yml"),
                include_str!("../../../deploy/docker/Dockerfile"),
            ),
            (
                include_str!("../../../deploy/docker-compose.lite.yml"),
                include_str!("../../../deploy/docker/Dockerfile.lite"),
            ),
        ] {
            let sample_yaml = yaml(sample);
            let set = sample_yaml["services"]["mokuro-bunko"]["environment"]
                .as_array()
                .expect("a list of variables");
            assert!(!set.is_empty());
            assert!(
                set.iter().all(|v| !v.as_str().unwrap().starts_with(NAME)),
                "{set:?}"
            );
            assert!(image.contains(&format!("{NAME}=\"disabled\"")));
            let comment = sample
                .split_once(&format!("# - {NAME}="))
                .expect("the variable, commented out")
                .0
                .rsplit_once("\n      - ")
                .unwrap()
                .1;
            for mode in REGISTRATION_MODES {
                assert!(comment.contains(&format!("`{mode}`")), "{mode}: {comment}");
            }
            // An older copy set `self`: without its line the image's value applies.
            assert!(
                comment.contains("Upgrading from an older copy")
                    && comment.contains("sign-up closes, even if config.yaml says `self`"),
                "{comment}"
            );
        }
    }

    #[test]
    fn defaults() {
        let c = Config::from_value(&Value::Null).unwrap();
        assert_eq!(c.server.port, 8080);
        assert_eq!(c.registration.mode, "self");
        assert!(c.cors.is_origin_allowed("http://localhost:3000"));
        assert!(!c.cors.is_origin_allowed("http://localhost:abc"));
        assert!(c.cors.is_origin_allowed("https://reader.mokuro.app"));
        assert_eq!(c.ocr.generations[0].engine, "hayai-nova");
        // The update channel follows the build unless the file says otherwise.
        assert_eq!(c.update.channel, "auto");
        assert_eq!(UpdateConfig::default().channel, "auto");
        let pinned = Config::from_value(&yaml("update: {channel: stable}")).unwrap();
        assert_eq!(pinned.update.channel, "stable");
    }

    #[test]
    fn explicit_cors_origins_replace_the_reader_defaults() {
        let c = Config::from_value(&yaml(
            "cors: {allowed_origins: ['https://reader.mokuro.app']}",
        ))
        .unwrap();
        assert!(c.cors.is_origin_allowed("https://reader.mokuro.app"));
        assert!(
            !c.cors
                .is_origin_allowed("https://mokuro-reader-tan.vercel.app")
        );
    }

    /// `MOKURO_UPDATE_CHECK=false` stops automatic updates as the file's `check:
    /// false` does, unless `MOKURO_UPDATE_AUTO` sets them.
    #[test]
    fn the_environment_turning_checks_off_turns_automatic_updates_off() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let mut c = Config::from_value(&Value::Null).unwrap();
        c.apply_env_overrides(env(&[("MOKURO_UPDATE_CHECK", "false")]))
            .unwrap();
        assert!(!c.update.check);
        assert!(!c.update.auto);
        let mut c = Config::from_value(&Value::Null).unwrap();
        c.apply_env_overrides(env(&[
            ("MOKURO_UPDATE_CHECK", "false"),
            ("MOKURO_UPDATE_AUTO", "true"),
        ]))
        .unwrap();
        assert!(c.update.auto);
        let mut c = Config::from_value(&Value::Null).unwrap();
        c.apply_env_overrides(env(&[("MOKURO_UPDATE_CHECK", "true")]))
            .unwrap();
        assert!(c.update.auto);
        let mut c = Config::from_value(&Value::Null).unwrap();
        c.apply_env_overrides(env(&[])).unwrap();
        assert!(c.update.auto);
    }

    #[test]
    fn automatic_updates_are_on_unless_the_file_says_off() {
        // A config with no `update.auto` (written by 0.7 or an earlier 0.8 build) is on.
        assert!(UpdateConfig::default().auto);
        assert!(Config::from_value(&Value::Null).unwrap().update.auto);
        assert!(
            Config::from_value(&yaml("update: {channel: stable}"))
                .unwrap()
                .update
                .auto
        );
        // Update checks turned off, `auto` not mentioned: nothing contacts the release
        // server, so `auto` stays off with it.
        assert!(
            !Config::from_value(&yaml("update: {check: false}"))
                .unwrap()
                .update
                .auto
        );
        assert!(
            Config::from_value(&yaml("update: {check: false, auto: true}"))
                .unwrap()
                .update
                .auto
        );
        // A config that sets it keeps what it says.
        assert!(
            !Config::from_value(&yaml("update: {auto: false}"))
                .unwrap()
                .update
                .auto
        );
        assert!(
            Config::from_value(&yaml("update: {auto: true}"))
                .unwrap()
                .update
                .auto
        );
    }

    #[test]
    fn turning_automatic_updates_off_is_written_and_read_back() {
        // Off differs from the default, so `auto: false` is written and survives a reload.
        let mut c = Config::from_value(&Value::Null).unwrap();
        c.update.auto = false;
        let back = Config::from_value(&c.to_value()).unwrap();
        assert!(!back.update.auto);
        assert_eq!(c.to_value()["update"]["auto"], json!(false));
        // On round-trips as on, whether the section is written or left out.
        c.update.auto = true;
        assert!(Config::from_value(&c.to_value()).unwrap().update.auto);
        // `config set` turns it off and on again.
        c.set_by_dotted_key("update.auto", "false").unwrap();
        assert!(!c.update.auto);
        c.set_by_dotted_key("update.auto", "true").unwrap();
        assert!(c.update.auto);
    }

    #[test]
    fn legacy_require_login() {
        let c = Config::from_value(&yaml("registration: {require_login: true}")).unwrap();
        assert!(!c.registration.allow_anonymous_browse);
        assert!(!c.registration.allow_anonymous_download);
    }

    #[test]
    fn writer_role_migrates() {
        let c = Config::from_value(&yaml("registration: {default_role: writer}")).unwrap();
        assert_eq!(c.registration.default_role, "uploader");
    }

    #[test]
    fn retired_keys_refused() {
        assert!(Config::from_value(&yaml("ocr: {engines: [mokuro]}")).is_err());
        assert!(Config::from_value(&yaml("ocr: {char_map: true}")).is_err());
    }

    #[test]
    fn env_overrides() {
        let mut c = Config::default();
        c.apply_env_overrides(|k| match k {
            "MOKURO_PORT" => Some("9000".into()),
            "MOKURO_SSL_ENABLED" => Some("yes".into()),
            "MOKURO_SERVER_TRUSTED_PROXIES" => Some("10.0.0.0/8, 192.168.1.1".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.server.port, 9000);
        assert!(c.ssl.enabled);
        assert_eq!(c.server.trusted_proxies, vec!["10.0.0.0/8", "192.168.1.1"]);
        assert!(c.apply_env_overrides(|k| (k == "MOKURO_SERVER_TRUSTED_PROXIES").then(|| "nope".into())).is_err());
    }

    #[test]
    fn roundtrip_preserves_unknown() {
        let c = Config::from_value(&yaml(
            "server: {port: 1234, future_knob: 7}\nfuture_section: {a: 1}\n",
        ))
        .unwrap();
        let v = c.to_value();
        assert_eq!(v["server"]["port"], 1234);
        assert_eq!(v["server"]["future_knob"], 7);
        assert_eq!(v["future_section"]["a"], 1);
        let again = Config::from_value(&v).unwrap();
        assert_eq!(again.server.port, 1234);
    }

    #[test]
    fn mokuro_config_from_052_loads() {
        let c = Config::from_value(&yaml(
            "ocr:\n  generations:\n    - {id: g-1, name: mokuro, engine: mokuro, primary: true, enabled: true}\n    - {id: g-2, name: paddle-manga, engine: paddle-manga, detector: ctd, patch_budget: 512}\n",
        ))
        .unwrap();
        assert!(!c.warnings.is_empty());
        let primary = generations::primary_generation(&c.ocr.generations).unwrap();
        assert_eq!(primary.engine, "hayai-nova");
        let paddle = c
            .ocr
            .generations
            .iter()
            .find(|g| g.engine == "paddle-manga")
            .unwrap();
        assert_eq!(paddle.detector.as_deref(), Some("ppocr-manga"));
        assert!(c.to_yaml().contains("engine: mokuro"));
    }

    #[test]
    fn queue_order_follows_the_library_backend_unless_set() {
        let mut c = Config::default();
        assert_eq!(c.queue_order(), QueueOrder::Generation);
        c.storage.library.backend = LibraryBackend::Mega;
        assert_eq!(c.queue_order(), QueueOrder::Volume);
        c.ocr.queue_order = Some(QueueOrder::Generation);
        assert_eq!(
            c.queue_order(),
            QueueOrder::Generation,
            "set beats the default"
        );
        c.storage.library.backend = LibraryBackend::Local;
        c.ocr.queue_order = Some(QueueOrder::Volume);
        assert_eq!(c.queue_order(), QueueOrder::Volume);
        for other in [
            LibraryBackend::GDrive,
            LibraryBackend::OneDrive,
            LibraryBackend::WebDav,
        ] {
            let mut c = Config::default();
            c.storage.library.backend = other;
            assert_eq!(c.queue_order(), QueueOrder::Generation, "{other:?}");
        }
    }

    #[test]
    fn queue_order_is_saved_only_when_set() {
        let c = Config::from_value(&yaml("ocr: {queue_order: volume}")).unwrap();
        assert_eq!(c.ocr.queue_order, Some(QueueOrder::Volume));
        assert_eq!(c.to_value()["ocr"]["queue_order"], "volume");
        let again = Config::from_value(&c.to_value()).unwrap();
        assert_eq!(again.ocr.queue_order, Some(QueueOrder::Volume));
        for unset in [
            "ocr: {queue_order: auto}",
            "ocr: {queue_order: ''}",
            "ocr: {}",
        ] {
            let c = Config::from_value(&yaml(unset)).unwrap();
            assert_eq!(c.ocr.queue_order, None, "{unset}");
            assert!(c.to_value()["ocr"].get("queue_order").is_none(), "{unset}");
        }
    }

    #[test]
    fn queue_order_rejects_an_unknown_value() {
        let e = Config::from_value(&yaml("ocr: {queue_order: series}")).unwrap_err();
        assert!(e.to_string().contains("ocr.queue_order"), "{e}");
        assert!(
            Config::default()
                .set_by_dotted_key("ocr.queue_order", "fastest")
                .is_err()
        );
    }

    /// `ocr.preset`: a fresh config is the Default preset and does not write the key; a
    /// hand-made list is custom; a named preset round-trips; a list edited outside the
    /// panel since its preset was applied is custom again.
    #[test]
    fn ocr_preset_is_inferred_saved_and_checked() {
        let c = Config::default();
        assert_eq!(c.ocr.preset, "default");
        assert!(c.to_value()["ocr"].get("preset").is_none());
        let loaded = Config::from_value(&yaml("ocr: {}")).unwrap();
        assert_eq!(loaded.ocr.preset, "default");
        let hand = Config::from_value(&yaml(
            "ocr:\n  generations:\n    - {name: main, engine: hayai-nova, primary: true}\n    - {name: vl, engine: paddle-manga}\n",
        ))
        .unwrap();
        assert_eq!(hand.ocr.preset, "custom");
        assert!(hand.to_value()["ocr"].get("preset").is_none());
        let mut c = Config::default();
        c.set_by_dotted_key("ocr.preset", "everything").unwrap();
        assert_eq!(c.ocr.preset, "everything");
        assert_eq!(c.ocr.generations.len(), 5);
        assert_eq!(c.to_value()["ocr"]["preset"], "everything");
        let again = Config::from_value(&c.to_value()).unwrap();
        assert_eq!(again.ocr.preset, "everything");
        assert_eq!(again.ocr.generations, c.ocr.generations);
        // Setting it again changes nothing, the order included.
        let mut same = again.clone();
        same.ocr.generations.swap(1, 2);
        let order: Vec<String> = same.ocr.generations.iter().map(|g| g.id.clone()).collect();
        same.set_by_dotted_key("ocr.preset", "everything").unwrap();
        assert_eq!(
            same.ocr
                .generations
                .iter()
                .map(|g| g.id.clone())
                .collect::<Vec<_>>(),
            order
        );
        // Back to Default: the other layers are turned off, not removed.
        c.set_by_dotted_key("ocr.preset", "default").unwrap();
        assert_eq!(c.ocr.generations.len(), 5);
        assert_eq!(c.ocr.generations.iter().filter(|g| g.enabled).count(), 1);
        assert_eq!(c.to_value()["ocr"]["preset"], "default");
        let err = c.set_by_dotted_key("ocr.preset", "cpu-single").unwrap_err();
        assert!(err.to_string().contains("makes ppocr-manga the primary"));
        // Edited outside the panel: custom, with a warning.
        let mut v = c.to_value();
        v["ocr"]["generations"][1]["enabled"] = json!(true);
        let edited = Config::from_value(&v).unwrap();
        assert_eq!(edited.ocr.preset, "custom");
        assert!(
            edited.warnings.iter().any(|w| w.contains("ocr.preset")),
            "{:?}",
            edited.warnings
        );
        // custom keeps the list; a list set by hand is custom.
        c.set_by_dotted_key("ocr.preset", "custom").unwrap();
        assert_eq!(c.ocr.preset, "custom");
        assert_eq!(
            Config::from_value(&c.to_value()).unwrap().ocr.preset,
            "custom"
        );
        c.set_by_dotted_key("ocr.preset", "open-licences").unwrap();
        c.set_by_dotted_key(
            "ocr.generations",
            r#"[{"engine": "hayai-nova", "primary": true}]"#,
        )
        .unwrap();
        assert_eq!(c.ocr.preset, "default");
        // Unknown, and a primary change, are refused.
        let e = c.set_by_dotted_key("ocr.preset", "fastest").unwrap_err();
        assert!(e.to_string().contains("ocr.preset"), "{e}");
        assert!(Config::from_value(&yaml("ocr: {preset: fastest}")).is_err());
        let mut vl = Config::from_value(&yaml(
            "ocr:\n  generations:\n    - {name: vl, engine: paddle-manga, primary: true}\n",
        ))
        .unwrap();
        let e = vl.set_by_dotted_key("ocr.preset", "default").unwrap_err();
        assert!(e.to_string().contains("in place of 'vl'"), "{e}");
        assert_eq!(vl.ocr.generations.len(), 1);
        let mut env = Config::default();
        env.apply_env_overrides(|k| {
            (k == "MOKURO_OCR_PRESET").then(|| "default-then-accurate".into())
        })
        .unwrap();
        assert_eq!(env.ocr.preset, "default-then-accurate");
    }

    #[test]
    fn worker_memory_mb_is_a_size_none_or_no_limit() {
        for (text, mb) in [
            ("ocr: {}", None),
            ("ocr: {worker_memory_mb: auto}", None),
            ("ocr: {worker_memory_mb: 6000}", Some(6000)),
            ("ocr: {worker_memory_mb: '6000'}", Some(6000)),
            ("ocr: {worker_memory_mb: 0}", Some(0)),
        ] {
            let c = Config::from_value(&yaml(text)).unwrap();
            assert_eq!(c.ocr.worker_memory_mb, mb, "{text}");
            // Saved only when set, and as it was.
            let saved = c.to_value();
            assert_eq!(
                saved["ocr"].get("worker_memory_mb"),
                mb.map(|n| json!(n)).as_ref()
            );
            assert!(c.warnings.is_empty(), "{text}: {:?}", c.warnings);
        }
        // Gigabytes by mistake, or no number.
        for bad in ["8", "1023", "-1", "8.5", "8GB", "true"] {
            let text = format!("ocr: {{worker_memory_mb: {bad}}}");
            let e = Config::from_value(&yaml(&text)).unwrap_err();
            assert!(e.to_string().contains("ocr.worker_memory_mb"), "{e}");
        }
        let mut c = Config::default();
        c.set_by_dotted_key("ocr.worker_memory_mb", "4096").unwrap();
        assert_eq!(c.ocr.worker_memory_mb, Some(4096));
        c.set_by_dotted_key("ocr.worker_memory_mb", "auto").unwrap();
        assert_eq!(c.ocr.worker_memory_mb, None);
        assert!(c.set_by_dotted_key("ocr.worker_memory_mb", "8").is_err());
        assert!(Config::KEYS.contains(&"ocr.worker_memory_mb"));
    }

    #[test]
    fn queue_order_dotted_key_and_env() {
        let mut c = Config::default();
        c.set_by_dotted_key("ocr.queue_order", "volume").unwrap();
        assert_eq!(c.ocr.queue_order, Some(QueueOrder::Volume));
        c.set_by_dotted_key("ocr.queue_order", "auto").unwrap();
        assert_eq!(c.ocr.queue_order, None);
        c.apply_env_overrides(|k| (k == "MOKURO_OCR_QUEUE_ORDER").then(|| "generation".into()))
            .unwrap();
        assert_eq!(c.ocr.queue_order, Some(QueueOrder::Generation));
    }

    #[test]
    fn library_defaults_are_local() {
        let c = Config::from_value(&Value::Null).unwrap();
        let l = &c.storage.library;
        assert_eq!(c.library_backend(), LibraryBackend::Local);
        assert!(!c.is_cloud_library());
        assert_eq!(l.folder, "mokuro-reader");
        assert_eq!(l.webdav, WebDavLibraryConfig::default());
        assert!(!l.webdav.allow_http);
        assert_eq!(
            (
                l.cache_mb,
                l.spool_gb,
                l.outbox_hold_mb,
                l.outbox_max_gb,
                l.quiet_s
            ),
            (None, None, None, None, 120)
        );
        assert_eq!(l.poll, PollConfig::default());
        assert_eq!(l.drive_background_units_per_min, 20000);
        assert!(l.status_files);
        assert!(l.dedup);
        assert_eq!(l.progress_user, None);
        assert_eq!(l.google_project, GoogleProject::Release);
        assert_eq!(c.google_flows(), (true, true));
        assert!(c.server.serve_readers);
        // A default config saves no library block and no serve_readers: files written
        // by 0.7 and 0.8 stay the same for a local library.
        let v = c.to_value();
        assert!(v["storage"].get("library").is_none());
        assert!(v["server"].get("serve_readers").is_none());
    }

    #[test]
    fn library_block_parses_and_roundtrips() {
        let c = Config::from_value(&yaml(
            "storage:\n  library:\n    backend: webdav\n    folder: manga\n    webdav: {url: 'https://dav.example/remote.php/dav', username: alice}\n    cache_mb: 512\n    spool_gb: 6\n    outbox_hold_mb: 1024\n    outbox_max_gb: 4\n    quiet_s: 60\n    poll: {active_s: 15, idle_s: null}\n    drive_background_units_per_min: 5000\n    status_files: false\n    dedup: false\n    progress_user: alice\n    future_knob: 1\n    webdav_future: {x: 2}\nserver: {serve_readers: false}\n",
        ))
        .unwrap();
        assert_eq!(c.library_backend(), LibraryBackend::WebDav);
        assert!(c.is_cloud_library());
        assert!(!c.server.serve_readers);
        let l = &c.storage.library;
        assert_eq!(l.folder, "manga");
        assert_eq!(
            l.webdav.url.as_deref(),
            Some("https://dav.example/remote.php/dav")
        );
        assert_eq!(l.webdav.username.as_deref(), Some("alice"));
        assert_eq!(l.poll.active_s, Some(15));
        assert_eq!(l.poll.idle_s, None);
        assert_eq!(
            (l.cache_mb, l.spool_gb, l.quiet_s),
            (Some(512), Some(6), 60)
        );
        assert!(!l.status_files);
        assert!(!l.dedup);
        assert_eq!(l.progress_user.as_deref(), Some("alice"));
        let v = c.to_value();
        assert_eq!(v["storage"]["library"]["backend"], "webdav");
        assert_eq!(v["storage"]["library"]["future_knob"], 1);
        assert_eq!(v["storage"]["library"]["webdav_future"]["x"], 2);
        assert_eq!(v["server"]["serve_readers"], false);
        let again = Config::from_value(&v).unwrap();
        assert_eq!(again.storage, c.storage);
        assert_eq!(again.server, c.server);
        assert_eq!(again.extra, c.extra);
    }

    /// The 0.8 betas wrote the four budgets into every cloud library's file: a value
    /// equal to the former default reads as not set and is not saved again; any other
    /// number is kept as written.
    #[test]
    fn former_default_budgets_read_as_unset_and_are_not_saved() {
        let c = Config::from_value(&yaml(
            "storage:\n  library:\n    backend: gdrive\n    cache_mb: 1024\n    spool_gb: 4\n    outbox_hold_mb: 2048\n    outbox_max_gb: 8\n",
        ))
        .unwrap();
        let l = &c.storage.library;
        assert_eq!(
            (l.cache_mb, l.spool_gb, l.outbox_hold_mb, l.outbox_max_gb),
            (None, None, None, None)
        );
        let v = c.to_value();
        for (key, _) in FORMER_DEFAULTS {
            assert!(v["storage"]["library"].get(key).is_none(), "{key}: {v}");
        }
        assert!(c.to_yaml().contains("backend: gdrive"));
        for (key, _) in FORMER_DEFAULTS {
            assert!(!c.to_yaml().contains(key), "{key}");
        }

        let c = Config::from_value(&yaml(
            "storage:\n  library:\n    backend: gdrive\n    cache_mb: 1023\n    spool_gb: 2\n    outbox_hold_mb: 512\n    outbox_max_gb: 3\n",
        ))
        .unwrap();
        let l = &c.storage.library;
        assert_eq!(
            (l.cache_mb, l.spool_gb, l.outbox_hold_mb, l.outbox_max_gb),
            (Some(1023), Some(2), Some(512), Some(3))
        );
        let again = Config::from_value(&c.to_value()).unwrap();
        assert_eq!(again.storage.library, c.storage.library);
        let v = c.to_value();
        assert_eq!(v["storage"]["library"]["cache_mb"], 1023);
        assert_eq!(v["storage"]["library"]["outbox_max_gb"], 3);

        // `config set` alike: the former default unsets, another number pins.
        let mut c = c;
        c.set_by_dotted_key("storage.library.spool_gb", "4")
            .unwrap();
        assert_eq!(c.storage.library.spool_gb, None);
        c.set_by_dotted_key("storage.library.spool_gb", "5")
            .unwrap();
        assert_eq!(c.storage.library.spool_gb, Some(5));
        c.set_by_dotted_key("storage.library.spool_gb", "null")
            .unwrap();
        assert_eq!(c.storage.library.spool_gb, None);
    }

    #[test]
    fn library_unknown_nested_keys_are_preserved() {
        let c = Config::from_value(&yaml(
            "storage:\n  library:\n    webdav: {url: 'https://h/d', future: 3}\n    poll: {future: 4}\n    oauth: {google: {future: 5}, future_provider: {a: 6}}\n",
        ))
        .unwrap();
        let v = c.to_value();
        let lib = &v["storage"]["library"];
        assert_eq!(lib["webdav"]["future"], 3);
        assert_eq!(lib["webdav"]["url"], "https://h/d");
        assert_eq!(lib["poll"]["future"], 4);
        assert_eq!(lib["oauth"]["google"]["future"], 5);
        assert_eq!(lib["oauth"]["future_provider"]["a"], 6);
        assert_eq!(Config::from_value(&v).unwrap().to_value(), v);
    }

    #[test]
    fn library_validation() {
        let bad = |y: &str| {
            Config::from_value(&yaml(y))
                .err()
                .unwrap_or_else(|| panic!("accepted: {y}"))
                .to_string()
        };
        assert!(bad("storage: {library: {backend: ftp}}").contains("backend"));
        assert!(bad("storage: {library: {backend: webdav}}").contains("webdav.url"));
        assert!(
            bad("storage: {library: {backend: webdav, webdav: {url: 'http://nas/dav'}}}")
                .contains("allow_http")
        );
        assert!(bad("storage: {library: {webdav: {url: 'ftp://nas/dav'}}}").contains("http"));
        assert!(
            bad("storage: {library: {webdav: {url: 'https://h/d', password: hunter2}}}")
                .contains("MOKURO_WEBDAV_PASSWORD_FILE")
        );
        for key in [
            "cache_mb",
            "spool_gb",
            "outbox_hold_mb",
            "outbox_max_gb",
            "quiet_s",
            "drive_background_units_per_min",
        ] {
            assert!(bad(&format!("storage: {{library: {{{key}: 0}}}}")).contains(key));
            assert!(bad(&format!("storage: {{library: {{{key}: -5}}}}")).contains(key));
        }
        assert!(bad("storage: {library: {poll: {active_s: 0}}}").contains("poll.active_s"));
        assert!(
            // (8, the former default, reads as not set: nothing to compare with.)
            bad("storage: {library: {outbox_hold_mb: 9000, outbox_max_gb: 7}}")
                .contains("outbox_hold_mb")
        );
        assert!(bad("storage: {library: {folder: ''}}").contains("folder"));
        assert!(bad("storage: {library: {google_project: alpha}}").contains("google_project"));
        // `custom` names the override clients, so it needs them.
        assert!(bad("storage: {library: {google_project: custom}}").contains("oauth.google"));
        // An override client is an id with its secret.
        assert!(
            bad("storage: {library: {oauth: {google: {client_id: a}}}}").contains("client_secret")
        );
        assert!(
            bad("storage: {library: {oauth: {google: {device_client_secret: s}}}}")
                .contains("device_client_id")
        );
        let ok = Config::from_value(&yaml(
            "storage: {library: {backend: webdav, webdav: {url: 'http://nas/dav', allow_http: true}}}",
        ))
        .unwrap();
        assert!(ok.storage.library.webdav.allow_http);
        // A loopback host needs no allow_http; every other host still does.
        for url in [
            "http://127.0.0.1:8080/dav",
            "http://127.3.4.5/dav",
            "http://localhost:8080/",
            "HTTP://LocalHost/dav",
            "http://[::1]:8080/dav",
        ] {
            let ok = Config::from_value(&yaml(&format!(
                "storage: {{library: {{backend: webdav, webdav: {{url: '{url}'}}}}}}"
            )));
            assert!(ok.is_ok(), "{url}: {:?}", ok.err());
        }
        for url in [
            "http://192.168.1.2/dav",
            "http://localhost.example.com/dav",
            "http://127.0.0.1.example.com/dav",
            "http://128.0.0.1/dav",
            "http://[::2]/dav",
            "http://user@127.0.0.1/dav",
            "http://10.0.0.1:80/dav",
        ] {
            assert!(
                bad(&format!(
                    "storage: {{library: {{backend: webdav, webdav: {{url: '{url}'}}}}}}"
                ))
                .contains("allow_http"),
                "{url}"
            );
        }
    }

    #[test]
    fn loopback_authorities() {
        for a in [
            "localhost",
            "LOCALHOST:1",
            "127.0.0.1",
            "127.255.0.9:80",
            "[::1]",
            "[::1]:8080",
        ] {
            assert!(is_loopback_authority(a), "{a}");
        }
        for a in [
            "",
            "nas",
            "localhost.evil",
            "127.0.0.1.evil",
            "127.1",
            "[::2]",
            "::1",
            "[::1]x",
            "u:p@localhost",
            "localhost:x",
            "0.0.0.0",
        ] {
            assert!(!is_loopback_authority(a), "{a}");
        }
        assert!(is_loopback_http_url("http://localhost"));
        assert!(!is_loopback_http_url("https://localhost"));
        assert!(!is_loopback_http_url("http://nas/?x=localhost"));
    }

    #[test]
    fn google_overrides_set_custom_and_flows() {
        let c = Config::from_value(&yaml(
            "storage: {library: {backend: gdrive, google_project: beta, oauth: {google: {device_client_id: d, device_client_secret: ds}}}}",
        ))
        .unwrap();
        assert_eq!(c.storage.library.google_project, GoogleProject::Custom);
        // Device only: the loopback flow has no client.
        assert_eq!(c.google_flows(), (false, true));
        let c = Config::from_value(&yaml(
            "storage: {library: {oauth: {google: {client_id: a, client_secret: b}}}}",
        ))
        .unwrap();
        assert_eq!(c.google_flows(), (true, false));
        let c = Config::from_value(&yaml(
            "storage: {library: {oauth: {google: {client_id: a, client_secret: b, device_client_id: d, device_client_secret: ds}, microsoft: {client_id: m}}}}",
        ))
        .unwrap();
        assert_eq!(c.google_flows(), (true, true));
        assert_eq!(
            c.storage.library.oauth.microsoft.client_id.as_deref(),
            Some("m")
        );
        // Saved as custom, and it loads again.
        let v = c.to_value();
        assert_eq!(v["storage"]["library"]["google_project"], "custom");
        assert_eq!(Config::from_value(&v).unwrap().storage, c.storage);
        // Microsoft overrides alone leave the Google pairing alone.
        let c = Config::from_value(&yaml(
            "storage: {library: {oauth: {microsoft: {client_id: m}}}}",
        ))
        .unwrap();
        assert_eq!(c.storage.library.google_project, GoogleProject::Release);
        let beta = Config::from_value(&yaml("storage: {library: {google_project: beta}}")).unwrap();
        assert_eq!(beta.storage.library.google_project, GoogleProject::Beta);
        assert_eq!(beta.google_flows(), (true, true));
    }

    /// `admin.in_app`: off by default and then not written; on, it round-trips; no
    /// environment variable sets it (a container has no desktop app).
    #[test]
    fn admin_in_app() {
        let c = Config::default();
        assert!(!c.admin.in_app);
        assert!(c.to_value()["admin"].get("in_app").is_none());
        let c = Config::from_value(&yaml("admin: {in_app: true}")).unwrap();
        assert!(c.admin.in_app);
        let v = c.to_value();
        assert_eq!(v["admin"]["in_app"], true);
        assert!(Config::from_value(&v).unwrap().admin.in_app);
        let mut c = Config::default();
        c.apply_env_overrides(|k| (k == "MOKURO_ADMIN_IN_APP").then(|| "true".to_string()))
            .unwrap();
        assert!(!c.admin.in_app);
    }

    #[test]
    fn library_env_overrides() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let mut c = Config::default();
        // The backend comes before its URL in the loop; the pair is checked as a whole.
        c.apply_env_overrides(env(&[
            ("MOKURO_LIBRARY_BACKEND", "webdav"),
            ("MOKURO_LIBRARY_FOLDER", "manga"),
            ("MOKURO_WEBDAV_URL", "http://nas:8080/dav"),
            ("MOKURO_WEBDAV_USERNAME", "bunko"),
            ("MOKURO_WEBDAV_ALLOW_HTTP", "true"),
            ("MOKURO_SERVE_READERS", "false"),
            ("MOKURO_GOOGLE_PROJECT", "beta"),
        ]))
        .unwrap();
        assert_eq!(c.library_backend(), LibraryBackend::WebDav);
        assert_eq!(c.storage.library.folder, "manga");
        assert_eq!(
            c.storage.library.webdav.url.as_deref(),
            Some("http://nas:8080/dav")
        );
        assert_eq!(c.storage.library.webdav.username.as_deref(), Some("bunko"));
        assert!(c.storage.library.webdav.allow_http);
        assert!(!c.server.serve_readers);
        assert_eq!(c.storage.library.google_project, GoogleProject::Beta);
        assert!(c.storage.layout().cloud_library());
        // The long form of the serve_readers variable works too.
        let mut c = Config::default();
        c.apply_env_overrides(env(&[("MOKURO_SERVER_SERVE_READERS", "0")]))
            .unwrap();
        assert!(!c.server.serve_readers);
        let mut c = Config::default();
        let e = c
            .apply_env_overrides(env(&[("MOKURO_LIBRARY_BACKEND", "webdav")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("webdav.url"), "{e}");
        let mut c = Config::default();
        let e = c
            .apply_env_overrides(env(&[("MOKURO_LIBRARY_BACKEND", "dropbox")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("MOKURO_LIBRARY_BACKEND"), "{e}");
        let mut c = Config::default();
        let e = c
            .apply_env_overrides(env(&[("MOKURO_GOOGLE_PROJECT", "custom")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("oauth.google"), "{e}");
    }

    #[test]
    fn library_dotted_keys() {
        let mut c = Config::default();
        c.set_by_dotted_key("storage.library.webdav.url", "https://h/dav")
            .unwrap();
        c.set_by_dotted_key("storage.library.backend", "webdav")
            .unwrap();
        c.set_by_dotted_key("storage.library.poll.idle_s", "600")
            .unwrap();
        c.set_by_dotted_key("storage.library.progress_user", "alice")
            .unwrap();
        c.set_by_dotted_key("server.serve_readers", "no").unwrap();
        assert!(c.is_cloud_library());
        assert_eq!(c.storage.library.poll.idle_s, Some(600));
        assert_eq!(c.storage.library.progress_user.as_deref(), Some("alice"));
        assert!(!c.server.serve_readers);
        c.set_by_dotted_key("storage.library.poll.idle_s", "null")
            .unwrap();
        assert_eq!(c.storage.library.poll.idle_s, None);
        assert!(
            c.set_by_dotted_key("storage.library.cache_mb", "0")
                .is_err()
        );
        // Without its URL a WebDAV library is refused.
        let mut c = Config::default();
        assert!(
            c.set_by_dotted_key("storage.library.backend", "webdav")
                .is_err()
        );
        assert!(matches!(
            Config::default().set_by_dotted_key("storage.library.nope", "1"),
            Err(ConfigError::UnknownKey(_))
        ));
        assert!(matches!(
            Config::default().set_by_dotted_key("storage.library.webdav.password", "x"),
            Err(ConfigError::Invalid(_))
        ));
    }

    /// `backend: folder` with `storage.library.path`: parsed, kept as written, set by
    /// dotted key and by `MOKURO_LIBRARY_PATH`, and refused without a full path.
    #[test]
    fn library_folder_backend() {
        let full = if cfg!(windows) {
            r"D:\Manga"
        } else {
            "/srv/manga"
        };
        let c = Config::from_value(&yaml(&format!(
            "storage:\n  library:\n    backend: folder\n    path: '{full}'\n"
        )))
        .unwrap();
        assert_eq!(c.library_backend(), LibraryBackend::Folder);
        assert!(c.is_cloud_library());
        assert_eq!(c.storage.library.path.as_deref(), Some(Path::new(full)));
        assert_eq!(c.storage.library.folder, "mokuro-reader");
        let v = c.to_value();
        assert_eq!(v["storage"]["library"]["backend"], "folder");
        assert_eq!(v["storage"]["library"]["path"], full);
        let again = Config::from_value(&v).unwrap();
        assert_eq!(again.storage, c.storage);
        assert_eq!(
            LibraryBackend::parse("folder"),
            Some(LibraryBackend::Folder)
        );

        // `~` is a full path; it stays as written in the file.
        let c = Config::from_value(&yaml(
            "storage: {library: {backend: folder, path: '~/Manga'}}",
        ))
        .unwrap();
        assert_eq!(
            c.storage.library.path.as_deref(),
            Some(Path::new("~/Manga"))
        );

        // A path kept while another backend is set is ignored, not refused.
        let c = Config::from_value(&yaml(&format!(
            "storage: {{library: {{backend: local, path: '{full}'}}}}"
        )))
        .unwrap();
        assert_eq!(c.library_backend(), LibraryBackend::Local);
        assert!(c.storage.library.path.is_some());

        // The two refusals.
        let bad = |y: &str| {
            Config::from_value(&yaml(y))
                .err()
                .unwrap_or_else(|| panic!("accepted: {y}"))
                .to_string()
        };
        let e = bad("storage: {library: {backend: folder}}");
        assert!(
            e.contains("folder needs storage.library.path (MOKURO_LIBRARY_PATH)"),
            "{e}"
        );
        let e = bad("storage: {library: {backend: folder, path: manga}}");
        assert!(
            e.contains("storage.library.path: manga is not a full path"),
            "{e}"
        );

        // Dotted keys: the path first, then the backend; `null` clears the path.
        let mut c = Config::default();
        assert!(
            c.set_by_dotted_key("storage.library.backend", "folder")
                .is_err()
        );
        c.set_by_dotted_key("storage.library.path", full).unwrap();
        c.set_by_dotted_key("storage.library.backend", "folder")
            .unwrap();
        assert_eq!(c.library_backend(), LibraryBackend::Folder);
        assert!(
            c.set_by_dotted_key("storage.library.path", "relative/dir")
                .is_err()
        );
        assert!(LibraryConfig::KEYS.contains(&"path"));
        let mut c = Config::default();
        c.set_by_dotted_key("storage.library.path", full).unwrap();
        c.set_by_dotted_key("storage.library.path", "null").unwrap();
        assert_eq!(c.storage.library.path, None);

        // The environment pins it; the backend may come before its path.
        let env = |k: &str| match k {
            "MOKURO_LIBRARY_BACKEND" => Some("folder".to_string()),
            "MOKURO_LIBRARY_PATH" => Some(full.to_string()),
            _ => None,
        };
        let mut c = Config::default();
        c.apply_env_overrides(env).unwrap();
        assert_eq!(c.library_backend(), LibraryBackend::Folder);
        assert_eq!(c.storage.library.path.as_deref(), Some(Path::new(full)));
        let mut c = Config::default();
        let e = c
            .apply_env_overrides(|k: &str| {
                (k == "MOKURO_LIBRARY_BACKEND").then(|| "folder".to_string())
            })
            .unwrap_err()
            .to_string();
        assert!(e.contains("MOKURO_LIBRARY_PATH"), "{e}");
        let mut c = Config::default();
        let e = c
            .apply_env_overrides(|k: &str| {
                (k == "MOKURO_LIBRARY_PATH").then(|| "relative".to_string())
            })
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("MOKURO_LIBRARY_PATH") && e.contains("full path"),
            "{e}"
        );
    }

    /// `storage.library.folder_roots`: none by default; a list (or one path) in the
    /// file, split as `PATH` from `MOKURO_LIBRARY_FOLDER_ROOTS` and `config set`; every
    /// root a full path; written back as a list.
    #[test]
    fn library_folder_roots() {
        let (a, b, sep) = if cfg!(windows) {
            (r"D:\Manga", r"E:\Comics, Manga", ";")
        } else {
            ("/library", "/srv/comics, manga", ":")
        };
        assert!(Config::default().storage.library.folder_roots.is_empty());
        let c = Config::from_value(&yaml(&format!(
            "storage:\n  library:\n    folder_roots: ['{a}', '{b}']\n"
        )))
        .unwrap();
        assert_eq!(
            c.storage.library.folder_roots,
            vec![PathBuf::from(a), PathBuf::from(b)]
        );
        let v = c.to_value();
        assert_eq!(v["storage"]["library"]["folder_roots"], json!([a, b]));
        assert_eq!(Config::from_value(&v).unwrap().storage, c.storage);
        // One path as a string: one root, its comma kept.
        let c = Config::from_value(&yaml(&format!(
            "storage: {{library: {{folder_roots: '{b}'}}}}"
        )))
        .unwrap();
        assert_eq!(c.storage.library.folder_roots, vec![PathBuf::from(b)]);
        let e = Config::from_value(&yaml("storage: {library: {folder_roots: [manga]}}"))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("storage.library.folder_roots: manga is not a full path"),
            "{e}"
        );
        // The environment and `config set`: split as PATH is.
        let joined = format!("{a}{sep}{b}");
        let mut c = Config::default();
        c.apply_env_overrides(|k: &str| {
            (k == "MOKURO_LIBRARY_FOLDER_ROOTS").then(|| joined.clone())
        })
        .unwrap();
        assert_eq!(
            c.storage.library.folder_roots,
            vec![PathBuf::from(a), PathBuf::from(b)]
        );
        let mut c = Config::default();
        c.set_by_dotted_key("storage.library.folder_roots", a)
            .unwrap();
        assert_eq!(c.storage.library.folder_roots, vec![PathBuf::from(a)]);
        assert!(
            c.set_by_dotted_key("storage.library.folder_roots", "relative")
                .is_err()
        );
        c.set_by_dotted_key("storage.library.folder_roots", "")
            .unwrap();
        assert!(c.storage.library.folder_roots.is_empty());
        assert!(LibraryConfig::KEYS.contains(&"folder_roots"));
    }
}
