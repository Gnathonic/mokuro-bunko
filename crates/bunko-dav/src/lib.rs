//! The mokuro-bunko WebDAV layer (0.5.2 `webdav/`, `middleware/upload.py`,
//! `middleware/propfind_cache.py` and the WsgiDAV 4.3.5 behaviour they inherited; spec
//! `docs/rust-port/spec/http-webdav.md` §8–§10).
//!
//! The server authenticates and authorises a request (spec §4), then hands it to
//! [`Dav::handle`] with a [`DavContext`] naming who is asking. Everything below that is
//! here: the virtual tree (shared library + per-user progress files), every DAV method,
//! conditional requests and ranges, staged/verified/atomic uploads with their JSON
//! verdicts, per-path write locks, the in-memory DAV lock table, and the `Depth:
//! infinity` PROPFIND cache. Side effects the rest of the server cares about (ownership,
//! audit, OCR queue) go out through [`DavHooks`], after each write commits.
//!
//! Unlike the other library crates this one is async (tokio): it streams request and
//! response bodies. Filesystem work runs on the blocking pool through
//! [`bunko_core::mem::spawn_blocking`] (the thread gives its unused heap back afterwards).

mod analytics;
mod cache;
mod conditional;
#[cfg(test)]
mod diff_gen;
mod hooks;
pub mod leftovers;
mod locks;
mod methods;
mod path_case;
mod paths;
mod personal;
mod propfind;
mod resource;
mod response;
mod sidecars;
mod upload;
mod write_locks;
mod xml;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use bunko_core::reader_tree;
use bunko_core::{Role, StorageLayout};
use http::{HeaderMap, Request, Response, StatusCode};

pub use analytics::{
    DavDepth, DavInfo, DavTarget, ListingInfo, Served, canonical_path, dav_target_of,
};
pub use bunko_core::reader_tree::Caller;
pub use cache::{CacheConfig, PropfindCache};
pub use hooks::{AuditEvent, DavHooks, HookGuard, NoHooks, PutFollowUp};
pub use path_case::{LibraryPathCanonicalizer, PathCase, fold_name};
pub use personal::{
    EDITS_DIR, MAX_EDITS_BYTES, MAX_LAYER_BYTES, PersonalOverlays, corrections_without_volume,
};
pub use resource::strong_file_etag;
pub use upload::{DamageMemory, DigestAlgo, parse_content_digest};
pub use write_locks::{AccountWriteGuard, AccountWriteLocks, PathWriteLocks, WriteLockGuard};

use crate::locks::LockManager;
use crate::propfind::DeadProps;
use crate::resource::Roots;

/// Tunables of the DAV layer.
#[derive(Debug, Clone)]
pub struct DavConfig {
    pub propfind_cache: CacheConfig,
    pub history: HistoryLimits,
    /// Every correction overlay of one account together (507 beyond).
    pub max_edits_bytes: u64,
}

impl Default for DavConfig {
    fn default() -> Self {
        Self {
            propfind_cache: CacheConfig::default(),
            history: HistoryLimits::default(),
            max_edits_bytes: personal::MAX_EDITS_BYTES,
        }
    }
}

/// Size limits of an account's reading-history tree (`/mokuro-reader/history`).
#[derive(Debug, Clone, Copy)]
pub struct HistoryLimits {
    /// One file (413 beyond).
    pub max_file_bytes: u64,
    /// The account's whole tree (507 beyond).
    pub max_total_bytes: u64,
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: reader_tree::HISTORY_MAX_FILE_BYTES,
            max_total_bytes: reader_tree::HISTORY_MAX_TOTAL_BYTES,
        }
    }
}

/// A refusal of a write, from the server's auth layer: a 403 with `message` as its text
/// body, and `detail` (when set) as the `detail` of a PUT's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub message: String,
    pub detail: Option<&'static str>,
    /// Set when the decision could not be made now (series folder adoption pending, an
    /// owner lookup failed): a 503 with this `Retry-After` instead, so a client retries
    /// rather than taking it as a final refusal of the file.
    pub retry_after: Option<u64>,
}

/// [`DavContext::ownership_recheck`]: the auth decision made again. Blocking (it lists
/// a folder and reads the database).
pub type OwnershipRecheck = Arc<dyn Fn() -> Result<(), Refusal> + Send + Sync>;

/// A response extension the server's auth layer puts on a refusal it answered itself:
/// the `detail` its PUT verdict carries ([`put_refusal_verdict`]) in place of the
/// generic one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefusalDetail(pub &'static str);

/// Who is asking, as the server's auth layer decided (spec §2.3).
#[derive(Clone)]
pub struct DavContext {
    /// The authenticated username (`None` = anonymous). Per-user files map to
    /// `users/<username>/`.
    pub username: Option<String>,
    pub role: Role,
    /// The account owns a cloud library's root: its per-user files are the root's own
    /// (spec 0.8 §10). Never true for anonymous.
    pub owns_cloud_root: bool,
    /// Auth admitted this write only as the caller's own correction layer (D27), from a
    /// folder listing of its own: the path must still resolve to one when it is
    /// written, else the write is refused. An archive of the layer's dotted name that
    /// lands in between makes the path that archive's shared primary.
    pub personal_only: bool,
    /// Auth admitted this write by a series owner rule (0.8), decided from a folder
    /// listing and the database: asked again just before the write lands (a PUT's
    /// publish, a DELETE's removal), so an archive that arrived meanwhile and governs
    /// the path now refuses it.
    pub ownership_recheck: Option<OwnershipRecheck>,
    /// `MOKURO_NGINX_ACCEL=1`: answer library GET/HEAD with `X-Accel-Redirect` (§8.10).
    pub nginx_accel: bool,
    /// The resolved client IP (logging only).
    pub client_ip: Option<String>,
    pub hooks: Arc<dyn DavHooks>,
}

impl DavContext {
    pub fn anonymous(hooks: Arc<dyn DavHooks>) -> Self {
        Self {
            username: None,
            role: Role::Anonymous,
            owns_cloud_root: false,
            personal_only: false,
            ownership_recheck: None,
            nginx_accel: false,
            client_ip: None,
            hooks,
        }
    }

    pub fn user(username: impl Into<String>, role: Role, hooks: Arc<dyn DavHooks>) -> Self {
        Self {
            username: Some(username.into()),
            role,
            owns_cloud_root: false,
            personal_only: false,
            ownership_recheck: None,
            nginx_accel: false,
            client_ip: None,
            hooks,
        }
    }

    pub(crate) fn principal(&self) -> &str {
        self.username.as_deref().unwrap_or("")
    }

    /// Who per-user paths resolve for (`None`: anonymous, who has no per-user tree).
    pub fn caller(&self) -> Option<Caller<'_>> {
        self.username.as_deref().map(|username| Caller {
            username,
            owns_cloud_root: self.owns_cloud_root,
        })
    }
}

pub(crate) struct Inner {
    pub roots: Roots,
    pub write_locks: PathWriteLocks,
    /// Also held, keyed by its overlay folder, while an account's correction is written.
    pub history_writers: AccountWriteLocks,
    /// One archive publish per library folder at a time, from the last check of its
    /// name against the folder's archives to the publish
    /// ([`methods::archive_name_check`]): two archives the filename fold makes one
    /// volume name never both land. Keyed by the folder's physical path, folded.
    pub archive_publishes: AccountWriteLocks,
    pub locks: LockManager,
    pub dead: DeadProps,
    pub damage: DamageMemory,
    pub cache: Arc<PropfindCache>,
    pub path_case: PathCase,
    /// The uploads and copies being written ([`leftovers::Inventory`]).
    pub inventory: leftovers::Inventory,
}

impl Inner {
    /// Every account's correction overlays (they follow their volume).
    pub(crate) fn overlays(&self) -> PersonalOverlays {
        PersonalOverlays::new(
            self.roots.library.clone(),
            self.roots.users.clone(),
            self.write_locks.clone(),
            self.inventory.clone(),
        )
    }
}

/// The WebDAV handler. Cheap to clone; build one per server.
#[derive(Clone)]
pub struct Dav {
    inner: Arc<Inner>,
}

#[derive(Debug, thiserror::Error)]
pub enum DavInitError {
    #[error("cannot prepare the storage directories: {0}")]
    Storage(#[from] std::io::Error),
}

impl Dav {
    /// Build the handler over `layout` (creates `library/`, `inbox/` and `users/`). Call inside a tokio runtime so the PROPFIND cache
    /// can schedule background refreshes.
    pub fn new(layout: &StorageLayout, config: DavConfig) -> Result<Dav, DavInitError> {
        layout.ensure_directories()?;
        let roots = Roots {
            library: bunko_store::fs::canonicalize(layout.library())?,
            users: bunko_store::fs::canonicalize(layout.users())?,
            history: config.history,
            max_edits_bytes: config.max_edits_bytes,
        };
        let inventory = leftovers::Inventory::new(
            layout.unfinished(),
            roots.library.clone(),
            roots.users.clone(),
        );
        let cache = PropfindCache::new(config.propfind_cache, roots.clone());
        let path_case = PathCase::new(LibraryPathCanonicalizer::new(roots.library.clone()));
        Ok(Dav {
            inner: Arc::new(Inner {
                roots,
                write_locks: PathWriteLocks::new(),
                history_writers: AccountWriteLocks::default(),
                archive_publishes: AccountWriteLocks::default(),
                locks: LockManager::new(),
                dead: DeadProps::default(),
                damage: DamageMemory::default(),
                cache,
                path_case,
                inventory,
            }),
        })
    }

    /// Answer one DAV request. The caller has already authenticated and authorised it.
    pub async fn handle(&self, req: Request<Body>, ctx: DavContext) -> Response<Body> {
        methods::dispatch(self.inner.clone(), req, ctx).await
    }

    /// The PROPFIND cache (`schedule_refresh` for the filesystem watcher and the metadata
    /// publisher, `warm` at start-up, `stop` at shutdown).
    pub fn propfind_cache(&self) -> &Arc<PropfindCache> {
        &self.inner.cache
    }

    /// Every account's correction overlays, for the hooks of changes made outside DAV
    /// (a rename, merge or delete in the cloud folder): they follow their volume.
    pub fn overlays(&self) -> PersonalOverlays {
        self.inner.overlays()
    }

    /// The per-path write-lock registry shared with non-DAV writers (the metadata compiler
    /// takes it around `series.json`/`catalog.json` writes, spec §8.7).
    pub fn write_locks(&self) -> &PathWriteLocks {
        &self.inner.write_locks
    }

    /// The physical file a virtual path names for `caller` (existing or not), or
    /// `None` for virtual/unmapped paths and traversal. For the auth layer's "does this PUT
    /// replace an existing file" check (spec §4.4). Blocking (resolves symlinks).
    pub fn physical_path(&self, virtual_path: &str, caller: Option<Caller<'_>>) -> Option<PathBuf> {
        match paths::classify(virtual_path) {
            paths::Target::Progress(rel) => self.inner.roots.user_path(caller?, &rel),
            paths::Target::Library(rel) => {
                let roots = &self.inner.roots;
                match roots.personal(&rel) {
                    Some(file) => roots.personal_path(&file.rel, caller?),
                    None => roots.library_member(&roots.library, &rel),
                }
            }
            _ => None,
        }
    }

    /// Library paths resolve as on NTFS (0.5.3): the request-edge rewrite of a library
    /// path (and a MOVE/COPY `Destination`) to the spelling already on disk. The server
    /// applies it to every request before authorising it; [`Dav::handle`] does not.
    pub fn path_case(&self) -> &PathCase {
        &self.inner.path_case
    }

    /// Where a MOVE/COPY to the library path `virtual_path` puts what it moves (0.5.3
    /// `PathMapper.destination_to_physical`): the parent resolved, the last segment as
    /// written (on a case-insensitive filesystem resolving it could hand back the source's
    /// own spelling), and where it leads still inside the library. `None` for anything else
    /// or a destination leading outside. Blocking.
    pub fn destination_physical(&self, virtual_path: &str) -> Option<PathBuf> {
        let paths::Target::Library(_) = paths::classify(virtual_path) else {
            return None;
        };
        let parent = paths::uri_parent(&paths::normalize(virtual_path))?;
        let parent = self.inner.roots.lookup(&parent, None)?;
        self.inner
            .roots
            .destination_path(&parent, paths::uri_name(virtual_path), None)
            .map(|(p, _)| p)
    }

    /// Stop background work (shutdown).
    pub fn shutdown(&self) {
        self.inner.cache.stop();
    }

    /// Drop cached listings touching these virtual paths (for writers outside DAV).
    pub fn invalidate_listing(&self, virtual_paths: &[String]) {
        self.inner.cache.invalidate_paths(virtual_paths);
    }

    /// Schedule a debounced refresh of every cached listing.
    pub fn schedule_listing_refresh(&self, delay: Duration) {
        self.inner.cache.schedule_refresh(delay);
    }
}

/// Is `path` (raw request path) one of the WebDAV paths (0.5.2 `cors.is_dav_path`)?
pub fn is_dav_path(path: &str) -> bool {
    matches!(path, "" | "/" | "/mokuro-reader" | "/inbox")
        || path.starts_with("/mokuro-reader/")
        || path.starts_with("/inbox/")
}

/// 0.5.2's compiled-metadata predicate (`catalog.json` at the library root,
/// `<Series>/series.json`), for the auth gate and the verdict rule.
pub fn is_compiled_metadata_path(path: &str) -> bool {
    paths::is_compiled_metadata_path(path)
}

/// Does a PUT to this (decoded) path end in an upload verdict (spec §9)?
pub fn put_gives_verdict(path: &str) -> bool {
    (path.starts_with("/mokuro-reader/") || path.starts_with("/inbox/"))
        && !paths::is_compiled_metadata_path(path)
}

/// Turn a refusal the server produced itself for a PUT (401/403/429 from auth, 413 from
/// a body limit, ...) into the JSON verdict a reader expects (spec §9; in 0.5.2 the upload
/// middleware wrapped the auth layer). Other headers (`WWW-Authenticate`) are kept. A
/// response for a path without a verdict, or a success, is returned unchanged; a `.cbz`
/// PUT always gets `X-Mokuro-Put: verified`. A 403 carrying a [`RefusalDetail`] says
/// why in its verdict's `detail`.
pub fn put_refusal_verdict(path: &str, resp: Response<Body>) -> Response<Body> {
    methods::put::refusal_verdict(path, resp)
}

/// The kind of library change a filesystem event is (0.5.2 `fs_watcher.classify_change`,
/// spec §12.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryChange {
    /// A top-level entry, the root itself, or a path outside the library.
    Library,
    /// Inside the series folder of this name.
    Series(String),
    /// The cloud-root owner's per-user tree.
    Ignore,
}

pub fn classify_change(library_root: &Path, path: &Path) -> LibraryChange {
    let Ok(rel) = path.strip_prefix(library_root) else {
        return LibraryChange::Library;
    };
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    // The cloud-root owner's per-user tree (0.8) is never a series or a library change.
    if parts
        .first()
        .is_some_and(|n| reader_tree::is_per_user_root_name(n))
    {
        return LibraryChange::Ignore;
    }
    if parts.len() < 2 {
        return LibraryChange::Library;
    }
    LibraryChange::Series(parts[0].clone())
}

/// Whether a watcher event on `path` matters (0.5.2 `_is_relevant`): any directory, or a
/// file with suffix `.cbz`, `.mokuro`, `.gz`, `.webp` (incl. `.mokuro.gz`).
pub fn is_relevant_change(path: &Path, is_dir: bool) -> bool {
    if is_dir {
        return true;
    }
    let name = paths::file_name(path);
    matches!(
        paths::py_suffix(&name),
        ".cbz" | ".mokuro" | ".gz" | ".webp"
    ) || name.ends_with(".mokuro.gz")
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub(crate) const SERVER_ERROR: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_classification() {
        let root = Path::new("/lib");
        assert_eq!(
            classify_change(root, Path::new("/lib")),
            LibraryChange::Library
        );
        assert_eq!(
            classify_change(root, Path::new("/lib/x.cbz")),
            LibraryChange::Library
        );
        assert_eq!(
            classify_change(root, Path::new("/lib/S/v.cbz")),
            LibraryChange::Series("S".into())
        );
        assert_eq!(
            classify_change(root, Path::new("/elsewhere/S/v.cbz")),
            LibraryChange::Library
        );
        assert_eq!(
            classify_change(root, Path::new("/lib/history/dev/x.events")),
            LibraryChange::Ignore
        );
        assert_eq!(
            classify_change(root, Path::new("/lib/history")),
            LibraryChange::Ignore
        );
        // Reserved in any spelling.
        assert_eq!(
            classify_change(root, Path::new("/lib/History/v.cbz")),
            LibraryChange::Ignore
        );
        // `thumbnails` is no reserved name in any spelling (covers live beside their
        // archives; 0.5.2's cover cache folder is gone): a series like any, everywhere.
        for name in ["thumbnails", "Thumbnails"] {
            assert_eq!(
                classify_change(root, &Path::new("/lib").join(name).join("a.webp")),
                LibraryChange::Series(name.into())
            );
        }
        assert!(is_relevant_change(Path::new("/lib/S/v.mokuro.gz"), false));
        assert!(is_relevant_change(Path::new("/lib/S/v.webp"), false));
        assert!(!is_relevant_change(Path::new("/lib/S/series.json"), false));
        assert!(!is_relevant_change(
            Path::new("/lib/S/.v.cbz.upload-1.tmp"),
            false
        ));
        assert!(is_relevant_change(Path::new("/lib/S"), true));
    }

    #[test]
    fn dav_paths() {
        for p in [
            "",
            "/",
            "/mokuro-reader",
            "/mokuro-reader/",
            "/inbox",
            "/inbox/x",
        ] {
            assert!(is_dav_path(p), "{p}");
        }
        assert!(!is_dav_path("/catalog/api/manifest"));
        assert!(put_gives_verdict("/mokuro-reader/S/v.cbz"));
        assert!(!put_gives_verdict("/mokuro-reader/S/series.json"));
    }
}
