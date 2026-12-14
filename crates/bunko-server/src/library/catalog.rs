//! The public catalog (0.5.2 `catalog/api.py`, spec metadata-catalog §9,
//! web-frontend-contract §5.6).
//!
//! `/catalog*` sits OUTSIDE the WebDAV auth gate and is read live against
//! `catalog.enabled`: while the catalog is off every such request falls through to the
//! rest of the app, which is why it is a middleware ([`catalog_middleware`]) and not a
//! router. The volume manifest is the exception: it is always served, gated like a
//! `GET` of the volume's `.cbz` ([`router`]).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use bunko_library::compat::normalize_volume_title_key;
use bunko_library::manifest::{build_volume_manifest, damage_by_volume_title, with_ocr_sha256};
use bunko_library::pyjson::{self, DumpOptions, JsonValue};
use bunko_library::pyunicode;
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::{Map, Value, json};

use super::LibraryDeps;
use super::store::to_py;
use super::util::{self, is_within, json, json_bytes, json_error, query_param, resolve, unquote};
use crate::auth;
use crate::core::RequestCtx;

pub const MANIFEST_PATH: &str = "/catalog/api/manifest";

/// `GET /catalog/api/manifest`, served whether or not the catalog page is on.
pub fn router(deps: LibraryDeps) -> Router {
    Router::new()
        .route(MANIFEST_PATH, get(manifest))
        .with_state(deps)
}

/// Everything else under `/catalog`, while `catalog.enabled` (read per request).
pub async fn catalog_middleware(
    State(deps): State<LibraryDeps>,
    req: Request,
    next: Next,
) -> Response {
    let raw_path = req.uri().path();
    // Fast path: non-catalog requests without percent-encoding skip unquote allocation.
    if !raw_path.starts_with("/catalog") && !raw_path.contains('%') {
        return next.run(req).await;
    }
    // PATH_INFO: the percent-decoded path.
    let path = unquote(raw_path);
    let method = req.method().clone();
    if !path.starts_with("/catalog") || (path == MANIFEST_PATH && method == Method::GET) {
        return next.run(req).await;
    }
    if !deps.core.config.read().catalog.enabled {
        return next.run(req).await;
    }
    if path == "/catalog" || path == "/catalog/" {
        return serve_static("index.html", req.headers());
    }
    if let Some(rest) = path.strip_prefix("/catalog/api/") {
        let rest = rest.to_owned();
        return handle_api(
            deps,
            &format!("/catalog/api/{rest}"),
            &method,
            req.uri().query(),
            req.headers(),
        )
        .await;
    }
    if let Some(file) = path.strip_prefix("/catalog/") {
        return serve_static(file, req.headers());
    }
    next.run(req).await
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    bunko_core::mem::spawn_blocking(f).await.ok()
}

fn internal_error() -> Response {
    util::text(500, "Error")
}

async fn handle_api(
    deps: LibraryDeps,
    path: &str,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    if *method != Method::GET {
        return json_error(404, "Not found");
    }
    match path {
        "/catalog/api/library" => serve_library(&deps, headers).await,
        "/catalog/api/config" => {
            let reader_url = deps.core.config.read().catalog.reader_url.clone();
            json(200, &json!({ "reader_url": reader_url }))
        }
        "/catalog/api/ocr-status" => blocking(move || match active_progress(&deps) {
            Some(progress) => json(200, &Value::Object(progress)),
            None => json(200, &json!({ "active": false })),
        })
        .await
        .unwrap_or_else(internal_error),
        "/catalog/api/series" => {
            let name = query_param(query, "name");
            if name.is_empty() {
                return json_error(400, "Missing series name");
            }
            blocking(move || get_series(&deps, &name))
                .await
                .unwrap_or_else(internal_error)
        }
        "/catalog/api/cover" => {
            let cover = query_param(query, "path");
            if cover.is_empty() {
                return util::text(400, "Missing cover path");
            }
            serve_cover(&deps, &cover, headers).await
        }
        _ => {
            if let Some(name) = path.strip_prefix("/catalog/api/series/") {
                // 0.5.2 unquoted the already-decoded PATH_INFO once more.
                let name = unquote(name);
                return blocking(move || get_series(&deps, &name))
                    .await
                    .unwrap_or_else(internal_error);
            }
            if let Some(cover) = path.strip_prefix("/catalog/api/cover/") {
                return serve_cover(&deps, &unquote(cover), headers).await;
            }
            json_error(404, "Not found")
        }
    }
}

// ---------------------------------------------------------------------------
// /catalog/api/library
// ---------------------------------------------------------------------------

struct DisplayExtra {
    titles: Map<String, Value>,
    tag: Option<String>,
}

/// `_display_facts_by_series_key`: `titles` (non-empty object) and `tag` (non-blank)
/// per series key.
fn display_facts(deps: &LibraryDeps) -> std::collections::HashMap<String, DisplayExtra> {
    let rows = match deps.db.list_series_display_facts() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "catalog: series facts unavailable");
            return Default::default();
        }
    };
    let mut out = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        let tag = row.tag.filter(|t| !bunko_db::pyfmt::strip(t).is_empty());
        if !row.titles.is_empty() || tag.is_some() {
            out.insert(
                row.series_key,
                DisplayExtra {
                    titles: row.titles,
                    tag,
                },
            );
        }
    }
    out
}

fn community_by_key(
    deps: &LibraryDeps,
) -> std::collections::HashMap<String, bunko_db::CommunityDetails> {
    match deps.db.list_community_details() {
        Ok(rows) => rows
            .into_iter()
            .map(|row| (row.series_key.clone(), row))
            .collect(),
        Err(_) => Default::default(),
    }
}

/// Each listed series' place in the "Popular" order (`None`: no downloads in the last
/// 30 days), from the in-memory ranking, or nothing at all while analytics is off or
/// there is no ranking. Only the order leaves the server, never a count.
fn popular_ranks(deps: &LibraryDeps, names: &[&str]) -> Option<Vec<Option<u32>>> {
    let popular = deps.popular.as_ref()?;
    if !deps.core.config.read().analytics.enabled {
        return None;
    }
    Some(crate::analytics::popular::ranks(&popular.counts(), names))
}

fn write_json_opt_str(out: &mut String, value: Option<&str>) {
    match value {
        Some(s) => bunko_db::pyfmt::write_str(out, s, true),
        None => out.push_str("null"),
    }
}

fn write_json_f64(out: &mut String, value: f64) {
    if value.is_finite() {
        bunko_db::pyfmt::write_float(out, value);
    } else {
        out.push_str("null");
    }
}

fn write_json_map(out: &mut String, map: &Map<String, Value>) {
    let style = bunko_db::pyfmt::JsonStyle::DEFAULT_ASCII;
    out.push('{');
    for (i, (key, item)) in map.iter().enumerate() {
        if i > 0 {
            out.push_str(style.item_separator);
        }
        bunko_db::pyfmt::write_str(out, key, style.ensure_ascii);
        out.push_str(style.key_separator);
        bunko_db::pyfmt::write_value(out, item, style);
    }
    out.push('}');
}

fn write_json_array(out: &mut String, items: &[Value]) {
    let style = bunko_db::pyfmt::JsonStyle::DEFAULT_ASCII;
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(style.item_separator);
        }
        bunko_db::pyfmt::write_value(out, item, style);
    }
    out.push(']');
}

fn write_display_extra(out: &mut String, extra: &DisplayExtra) {
    if !extra.titles.is_empty() {
        out.push_str(", \"titles\": ");
        write_json_map(out, &extra.titles);
    }
    if let Some(tag) = &extra.tag {
        out.push_str(", \"tag\": ");
        bunko_db::pyfmt::write_str(out, tag, true);
    }
}

fn write_community(out: &mut String, details: &bunko_db::CommunityDetails) {
    out.push_str(", \"community\": {\"score\": ");
    match details.score {
        Some(score) => write_json_f64(out, score),
        None => out.push_str("null"),
    }
    out.push_str(", \"tags\": ");
    write_json_array(out, &details.tags);
    out.push_str(", \"genres\": ");
    write_json_array(out, &details.genres);
    out.push_str(", \"source\": ");
    bunko_db::pyfmt::write_str(out, &details.source, true);
    out.push('}');
}

/// Cached serialized + pre-gzipped `/catalog/api/library` response.
pub(crate) struct CachedLibrary {
    key: LibraryCacheKey,
    json: bytes::Bytes,
    gzip: Option<bytes::Bytes>,
}

/// What the library answer was built from. The popularity counts are held, not just
/// their address: a freed `Arc`'s address can be reused by the next counts.
#[derive(Clone)]
struct LibraryCacheKey {
    catalog_ver: u64,
    scan_gen: u64,
    popular: Option<Arc<std::collections::HashMap<String, u64>>>,
    analytics_on: bool,
}

impl PartialEq for LibraryCacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.catalog_ver == other.catalog_ver
            && self.scan_gen == other.scan_gen
            && self.analytics_on == other.analytics_on
            && match (&self.popular, &other.popular) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

fn library_cache_key(deps: &LibraryDeps) -> LibraryCacheKey {
    let analytics_on = deps.core.config.read().analytics.enabled;
    let popular = if analytics_on {
        deps.popular.as_ref().map(|p| p.counts())
    } else {
        None
    };
    LibraryCacheKey {
        catalog_ver: deps.db.catalog_version(),
        scan_gen: deps.runtime.index().scan_generation(),
        popular,
        analytics_on,
    }
}

fn cached_library_response(cached: &CachedLibrary, headers: &HeaderMap) -> Response {
    // The same headers `json_bytes` gives an uncached answer.
    let (body, is_gz) = match (util::accepts_gzip(headers), &cached.gzip) {
        (true, Some(gz)) => (gz.clone(), true),
        _ => (cached.json.clone(), false),
    };
    let len = body.len();
    let mut resp = Response::new(Body::from(body));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if is_gz {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    resp
}

async fn serve_library(deps: &LibraryDeps, headers: &HeaderMap) -> Response {
    let key = library_cache_key(deps);
    if let Some(hit) = deps
        .library_cache
        .lock()
        .as_ref()
        .filter(|c| c.key == key)
        .cloned()
    {
        return cached_library_response(&hit, headers);
    }
    let deps2 = deps.clone();
    let built = blocking(move || {
        let key_now = library_cache_key(&deps2);
        let body = list_library(&deps2);
        let raw = body.into_bytes();
        let gzip = if raw.len() >= util::GZIP_MIN_BYTES {
            util::gzip(&raw).map(bytes::Bytes::from)
        } else {
            None
        };
        let entry = Arc::new(CachedLibrary {
            key: key_now,
            json: bytes::Bytes::from(raw),
            gzip,
        });
        *deps2.library_cache.lock() = Some(Arc::clone(&entry));
        entry
    })
    .await;
    match built {
        Some(entry) => cached_library_response(&entry, headers),
        None => internal_error(),
    }
}

/// `_list_library`: the root view's one slim payload (Python `json.dumps` text), with
/// each series' `popular_rank` (1 = the most downloaded over the last 30 days) when
/// analytics has one for it.
///
/// Written directly into one pre-sized buffer rather than through a `Vec<serde_json::Value>`
/// of `Map`s: for a 1,100-series library that cuts per-request transient allocations from
/// several MiB down to the rows and the output string itself, byte-identical to
/// `pyfmt::dumps(..., JsonStyle::DEFAULT_ASCII)`.
fn list_library(deps: &LibraryDeps) -> String {
    let facts = display_facts(deps);
    let rows = deps.db.list_catalog_series().unwrap_or_else(|error| {
        tracing::warn!(%error, "catalog: catalog_folders unavailable; listing from the index");
        Vec::new()
    });
    if !rows.is_empty() {
        let community = community_by_key(deps);
        let ranks = {
            let names: Vec<&str> = rows.iter().map(|r| r.folder_name.as_str()).collect();
            popular_ranks(deps, &names)
        };
        format_catalog_rows(&rows, &facts, &community, ranks.as_deref())
    } else {
        // First boot, before the startup pass filled the table: never blank.
        let snapshot = deps.runtime.index().get_snapshot();
        let names: Vec<&str> = snapshot.series.iter().map(|e| e.name.as_str()).collect();
        let ranks = popular_ranks(deps, &names);
        let mut out = String::with_capacity(snapshot.series.len() * 128 + 32);
        out.push_str("{\"series\": [");
        for (i, entry) in snapshot.series.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str("{\"name\": ");
            bunko_db::pyfmt::write_str(&mut out, &entry.name, true);
            out.push_str(", \"path\": ");
            bunko_db::pyfmt::write_str(&mut out, &entry.name, true);
            out.push_str(", \"cover\": ");
            write_json_opt_str(&mut out, entry.cover.as_deref());
            let _ = write!(out, ", \"volume_count\": {}", entry.volumes.len());
            if let Some(extra) = facts.get(&normalize_volume_title_key(&entry.name)) {
                write_display_extra(&mut out, extra);
            }
            if let Some(rank) = ranks.as_ref().and_then(|r| r.get(i).copied().flatten()) {
                let _ = write!(out, ", \"popular_rank\": {rank}");
            }
            out.push('}');
        }
        out.push_str("]}");
        out
    }
}

fn format_catalog_rows(
    rows: &[bunko_db::CatalogSeries],
    facts: &std::collections::HashMap<String, DisplayExtra>,
    community: &std::collections::HashMap<String, bunko_db::CommunityDetails>,
    ranks: Option<&[Option<u32>]>,
) -> String {
    let mut out = String::with_capacity(rows.len() * 256 + 32);
    out.push_str("{\"series\": [");
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str("{\"name\": ");
        bunko_db::pyfmt::write_str(&mut out, &row.folder_name, true);
        out.push_str(", \"path\": ");
        bunko_db::pyfmt::write_str(&mut out, &row.folder_name, true);
        out.push_str(", \"cover\": ");
        write_json_opt_str(&mut out, row.cover_path.as_deref());
        let _ = write!(out, ", \"volume_count\": {}", row.volume_count);
        out.push_str(", \"latest_volume_modified\": ");
        write_json_f64(&mut out, row.latest_volume_modified);
        let _ = write!(
            out,
            ", \"total_pages\": {}, \"total_chars\": {}, \"missing_pages\": {}, \"damaged_volumes\": {}",
            row.total_pages, row.total_chars, row.missing_pages, row.damaged_volumes
        );
        if let Some(extra) = facts.get(&row.series_key) {
            write_display_extra(&mut out, extra);
        }
        if let Some(details) = community.get(&row.series_key) {
            write_community(&mut out, details);
        }
        if let Some(rank) = ranks.and_then(|r| r.get(i).copied().flatten()) {
            let _ = write!(out, ", \"popular_rank\": {rank}");
        }
        out.push('}');
    }
    out.push_str("]}");
    out
}

// ---------------------------------------------------------------------------
// /catalog/api/series, /ocr-status
// ---------------------------------------------------------------------------

/// The OCR progress document when it says `active` (0.5.2 `_read_ocr_progress`).
fn active_progress(deps: &LibraryDeps) -> Option<Map<String, Value>> {
    let progress = deps.ocr_status.as_ref()?.progress()?;
    progress
        .get("active")
        .is_some_and(bunko_db::pyfmt::truthy)
        .then_some(progress)
}

/// Pre-index running jobs by casefolded `relative_cbz` so `get_series` does O(J + V)
/// lookups instead of O(J * V) casefolding per volume.
fn active_jobs_by_rel(
    progress: Option<&Map<String, Value>>,
) -> std::collections::HashMap<String, &Map<String, Value>> {
    let mut map = std::collections::HashMap::new();
    let Some(progress) = progress else {
        return map;
    };
    let iter_jobs: Vec<&Map<String, Value>> = match progress.get("jobs").and_then(Value::as_array) {
        Some(jobs) if !jobs.is_empty() => jobs.iter().filter_map(Value::as_object).collect(),
        _ => vec![progress],
    };
    for entry in iter_jobs {
        if let Some(rel) = entry.get("relative_cbz").and_then(Value::as_str) {
            map.entry(pyunicode::casefold(rel)).or_insert(entry);
        }
    }
    map
}

fn volume_progress(job: &Map<String, Value>) -> Value {
    let field = |name: &str| job.get(name).cloned().unwrap_or(Value::Null);
    json!({
        "percent": field("percent"),
        "eta_seconds": field("eta_seconds"),
        "status": field("status"),
        "processed_pages": field("processed_pages"),
        "total_pages": field("total_pages"),
    })
}

/// `relative` in the library's spelling, whatever case the request spells it in (the
/// DAV paths are canonicalized the same way at the edge), so a catalog request answers
/// the same on every host. Blocking.
fn library_spelling(library: &std::path::Path, relative: &str) -> String {
    bunko_dav::LibraryPathCanonicalizer::new(library).canonicalize(relative, None)
}

/// Is `relative` below a top-level name spelled like a per-user name (`history/`,
/// `HISTORY/`)? Never the library's, in any spelling, on any host: the catalog
/// answers 404 for it, as the DAV tree never resolves it into the library.
fn under_per_user_name(relative: &str) -> bool {
    let first = relative
        .trim_start_matches(['/', '\\'])
        .split(['/', '\\'])
        .next()
        .unwrap_or("");
    bunko_core::reader_tree::is_per_user_root_name(first)
}

/// [`under_per_user_name`] for a resolved path below the resolved library `base`
/// (`S/../history/x` included).
fn resolves_under_per_user_name(path: &std::path::Path, base: &std::path::Path) -> bool {
    path.strip_prefix(base)
        .ok()
        .and_then(|rel| rel.components().next())
        .and_then(|first| first.as_os_str().to_str())
        .is_some_and(bunko_core::reader_tree::is_per_user_root_name)
}

fn get_series(deps: &LibraryDeps, name: &str) -> Response {
    let library = deps.runtime.library_path();
    if under_per_user_name(name) {
        return json_error(404, "Series not found");
    }
    // The spelling the library lists. A name the index lists as spelled is that already
    // (the walk leaves out every spelling another shadows; before the first walk, one
    // listing of the root taken for every request); only another spelling, or a nested
    // series before the first walk, reads the listings here, at a cost that grows with
    // the library.
    let name = &if deps.runtime.index().lists_series(name) {
        name.to_owned()
    } else {
        library_spelling(library, name)
    };
    let base = resolve(library).unwrap_or_else(|| library.to_path_buf());
    let Some(series_dir) = resolve(&library.join(name)) else {
        return json_error(403, "Forbidden");
    };
    if !is_within(&series_dir, &base) {
        return json_error(403, "Forbidden");
    }
    if resolves_under_per_user_name(&series_dir, &base) {
        return json_error(404, "Series not found");
    }
    let Some(response) = deps.runtime.index().with_series(name, |series| {
        let progress = active_progress(deps);
        let active_jobs = active_jobs_by_rel(progress.as_ref());
        let series_folded = (!active_jobs.is_empty()).then(|| pyunicode::casefold(name));
        let damage = damage_by_volume_title(&series_dir);
        let mut volumes: Vec<Value> = Vec::with_capacity(series.volumes.len());
        let mut series_cover = Value::Null;
        for volume in &series.volumes {
            let mut info = Map::new();
            let cover = volume.cover.clone().map_or(Value::Null, Value::String);
            if series_cover.is_null() && !cover.is_null() {
                series_cover = cover.clone();
            }
            info.insert("name".into(), Value::String(volume.name.clone()));
            info.insert("cover".into(), cover);
            let active = series_folded.as_deref().and_then(|sf| {
                let mut key = String::with_capacity(sf.len() + 1 + volume.name.len() + 4);
                key.push_str(sf);
                key.push('/');
                key.push_str(&pyunicode::casefold(&volume.name));
                key.push_str(".cbz");
                active_jobs.get(&key).copied()
            });
            let owed = volume.has_cbz && !volume.has_mokuro && !volume.has_mokuro_gz;
            // Owed and failing (a live failure record): "OCR failed", with the failure's
            // public text, instead of pending. The keys appear only then, so every other
            // entry keeps the 0.5.2 shape.
            let failure = (owed && active.is_none())
                .then(|| {
                    deps.ocr_status
                        .as_ref()
                        .and_then(|s| s.volume_failure(name, &volume.name))
                })
                .flatten();
            info.insert("ocr_pending".into(), Value::Bool(owed && failure.is_none()));
            info.insert("ocr_active".into(), Value::Bool(active.is_some()));
            if let Some(text) = failure {
                info.insert("ocr_failed".into(), Value::Bool(true));
                info.insert("ocr_failure".into(), Value::String(text));
            }
            if let Some(job) = active {
                info.insert("ocr_pending".into(), Value::Bool(false));
                info.insert("ocr_progress".into(), volume_progress(job));
            }
            if let Some((pages, missing)) = damage.get(&volume.name) {
                info.insert("page_count".into(), Value::from(*pages));
                info.insert("missing_pages".into(), Value::from(*missing));
            }
            volumes.push(Value::Object(info));
        }
        json(
            200,
            &json!({ "name": name, "cover": series_cover, "volumes": volumes }),
        )
    }) else {
        return json_error(404, "Series not found");
    };
    response
}

// ---------------------------------------------------------------------------
// /catalog/api/cover
// ---------------------------------------------------------------------------

fn image_type(ext: &str) -> Option<&'static str> {
    Some(match ext {
        ".webp" => "image/webp",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".png" => "image/png",
        _ => return None,
    })
}

/// What a cover's response carries: its file, length, type and validators.
struct CoverFile {
    file: PathBuf,
    size: u64,
    content_type: &'static str,
    etag: String,
    last_modified: Option<String>,
}

/// The cover's validators. The tag is DAV's file ETag (`{mtime:.6}-{size}`), so one
/// file has one tag whichever way it is read.
fn cover_validators(meta: &bunko_store::Meta) -> (String, Option<String>) {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let etag = format!(
        "\"{:.6}-{}\"",
        mtime.map_or(0.0, |d| d.as_secs_f64()),
        meta.len()
    );
    let last_modified = mtime.and_then(|d| {
        let at = time::OffsetDateTime::from_unix_timestamp(d.as_secs() as i64).ok()?;
        at.format(time::macros::format_description!(
            "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
        ))
        .ok()
    });
    (etag, last_modified)
}

/// `If-None-Match` names `etag` (weak or strong, or `*`).
fn none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .map(str::trim)
                .any(|t| t == "*" || t.trim_start_matches("W/") == etag)
        })
}

/// A cover's validators and `no-cache`: its URL names the file, not the version, so a
/// browser asks every time and an unchanged cover costs a `304` (a cover the server
/// remakes for a replaced archive keeps its name).
fn cover_headers(h: &mut HeaderMap, cover: &CoverFile) {
    if let Ok(v) = HeaderValue::from_str(&cover.etag) {
        h.insert(header::ETAG, v);
    }
    if let Some(v) = cover
        .last_modified
        .as_deref()
        .and_then(|d| HeaderValue::from_str(d).ok())
    {
        h.insert(header::LAST_MODIFIED, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
}

/// Fast-check if `cover` (`<series>/<file>`) is an exact reachable cover already listed
/// in the cached `LibrarySnapshot` (no `..`, no backslashes, no leading slash).
fn cover_in_snapshot(deps: &LibraryDeps, cover: &str) -> bool {
    if cover.starts_with('/')
        || cover.contains('\\')
        || cover
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return false;
    }
    let Some((series_name, _)) = cover.rsplit_once('/') else {
        return false;
    };
    let snap = deps.runtime.index().get_snapshot();
    snap.series_by_name(series_name).is_some_and(|s| {
        s.cover.as_deref() == Some(cover)
            || s.volumes.iter().any(|v| v.cover.as_deref() == Some(cover))
    })
}

/// `_serve_cover`: a library image, streamed (never buffered whole).
async fn serve_cover(deps: &LibraryDeps, cover: &str, headers: &HeaderMap) -> Response {
    let library = deps.runtime.library_path().to_path_buf();
    let base = deps.runtime.library_resolved();
    let known_cover = cfg!(target_os = "linux")
        && !under_per_user_name(cover)
        && !bunko_store::mount::has_remote()
        && cover_in_snapshot(deps, cover);
    let cover = cover.to_owned();
    let checked = blocking(move || -> Result<CoverFile, Response> {
        if under_per_user_name(&cover) {
            return Err(util::text(404, "Not found"));
        }
        // Fast path on case-sensitive local Linux when the exact cover path is already
        // present in the cached LibrarySnapshot: verify with a single `lstat` instead of
        // scanning the entire library root directory twice per thumbnail.
        if known_cover {
            let candidate = base.join(&cover);
            if let Ok(meta) = bunko_store::fs::symlink_metadata(&candidate)
                && !meta.file_type().is_symlink()
                && meta.is_file()
            {
                let name = candidate.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let ext = pyunicode::lower(bunko_library::sidecar::py_suffix(name));
                let content_type = image_type(&ext).ok_or_else(|| util::text(403, "Forbidden"))?;
                let (etag, last_modified) = cover_validators(&meta);
                return Ok(CoverFile {
                    size: meta.len(),
                    file: candidate,
                    content_type,
                    etag,
                    last_modified,
                });
            }
        }
        let cover = library_spelling(&library, &cover);
        let file = resolve(&library.join(&cover)).ok_or_else(|| util::text(400, "Invalid path"))?;
        if !is_within(&file, &base) {
            return Err(util::text(403, "Forbidden"));
        }
        if resolves_under_per_user_name(&file, &base) {
            return Err(util::text(404, "Not found"));
        }
        // A name the listings do not reach as spelled (nothing, or a hidden case
        // variant's own file) is not served, on any host.
        let rel = file
            .strip_prefix(&base)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if !bunko_dav::LibraryPathCanonicalizer::new(&base).reaches(&rel) {
            return Err(util::text(404, "Not found"));
        }
        let meta = bunko_store::fs::metadata(&file)
            .ok()
            .filter(|m| m.is_file())
            .ok_or_else(|| util::text(404, "Not found"))?;
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ext = pyunicode::lower(bunko_library::sidecar::py_suffix(name));
        let content_type = image_type(&ext).ok_or_else(|| util::text(403, "Forbidden"))?;
        let (etag, last_modified) = cover_validators(&meta);
        Ok(CoverFile {
            size: meta.len(),
            file,
            content_type,
            etag,
            last_modified,
        })
    })
    .await;
    let found = match checked {
        Some(Ok(found)) => found,
        Some(Err(resp)) => return resp,
        None => return internal_error(),
    };
    if none_match(headers, &found.etag) {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = http::StatusCode::NOT_MODIFIED;
        cover_headers(resp.headers_mut(), &found);
        // For the request accounting: what the 304 did not send.
        resp.extensions_mut().insert(bunko_dav::Served {
            size: found.size,
            len: 0,
            accel: false,
        });
        return resp;
    }
    let (file, mut size, content_type) = (found.file.clone(), found.size, found.content_type);
    let Ok(handle) = bunko_store::afs::File::open(&file).await else {
        return util::text(500, "Error");
    };
    // A remote cover streams from the store; its length is the opened version's.
    let body = match handle {
        bunko_store::afs::File::Tokio(f) => {
            Body::from_stream(tokio_util::io::ReaderStream::with_capacity(f, 64 * 1024))
        }
        remote => {
            let Ok(meta) = remote.metadata().await else {
                return util::text(500, "Error");
            };
            size = meta.len();
            Body::from_stream(remote.into_stream(0, size))
        }
    };
    let mut resp = Response::new(body);
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    cover_headers(h, &found);
    resp.extensions_mut().insert(bunko_dav::Served {
        size,
        len: size,
        accel: false,
    });
    resp
}

// ---------------------------------------------------------------------------
// Static files
// ---------------------------------------------------------------------------

/// `_serve_static`: `web/catalog/<file>`, unknown files fall back to `index.html` (the
/// SPA), a path escaping the directory is 403.
fn serve_static(file: &str, req_headers: &HeaderMap) -> Response {
    let file = if file.is_empty() || file == "/" {
        "index.html"
    } else {
        file
    };
    if file.starts_with('/') {
        return util::text(403, "Forbidden");
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in file.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return util::text(403, "Forbidden");
                }
            }
            other => parts.push(other),
        }
    }
    let wanted = parts.join("/");
    let name = if crate::http::static_files::asset("catalog", &wanted).is_some() {
        wanted.as_str()
    } else {
        "index.html"
    };
    crate::http::static_files::serve_for("catalog", name, Some("no-cache"), Some(req_headers))
        .unwrap_or_else(|| util::text(404, "Not found"))
}

// ---------------------------------------------------------------------------
// /catalog/api/manifest
// ---------------------------------------------------------------------------

/// `_serve_manifest`: answered as `GET /mokuro-reader/<series>/<volume>.cbz` would be
/// (authentication, rate limiter, anonymous-download switch, 401 challenge), then 403
/// for a path escaping the library and 404 for a volume without its archive.
async fn manifest(State(deps): State<LibraryDeps>, req: Request) -> Response {
    let query = req.uri().query().map(str::to_owned);
    let series = query_param(query.as_deref(), "series");
    let volume = query_param(query.as_deref(), "volume");
    if series.is_empty() || volume.is_empty() {
        return json_error(400, "Missing series or volume");
    }
    let (parts, _body) = req.into_parts();
    let headers = parts.headers.clone();
    let ctx = match parts.extensions.get::<RequestCtx>() {
        Some(ctx) => ctx.clone(),
        None => {
            let core = deps.core.clone();
            match blocking(move || RequestCtx::resolve(&core, &parts)).await {
                Some(ctx) => ctx,
                None => return internal_error(),
            }
        }
    };
    let archive_path = format!(
        "/{}/{series}/{volume}.cbz",
        bunko_library::paths::READER_ROOT
    );
    if let Err(denied) = auth::authorize(
        &Method::GET,
        &archive_path,
        None,
        &ctx.identity,
        deps.core.anonymous_access(),
        deps.core.backend.as_ref(),
    ) {
        return denied.into_response();
    }
    blocking(move || build_manifest(&deps, &series, &volume, &headers))
        .await
        .unwrap_or_else(internal_error)
}

fn build_manifest(deps: &LibraryDeps, series: &str, volume: &str, headers: &HeaderMap) -> Response {
    let library = deps.runtime.library_path();
    if under_per_user_name(series) {
        return json_error(404, "Volume not found");
    }
    // The names as the library lists them, whatever case the request spells them in
    // (the DAV paths are canonicalized the same way at the edge).
    let canonical = (!series.contains(['/', '\\']) && !volume.contains(['/', '\\']))
        .then(|| library_spelling(library, &format!("{series}/{volume}.cbz")));
    let (series, volume, archive_file) = match canonical.as_deref().and_then(|c| c.split_once('/'))
    {
        Some((s, v)) => (
            s.to_string(),
            bunko_core::sidecar_names::cbz_stem(v)
                .unwrap_or(volume)
                .to_string(),
            v.to_string(),
        ),
        None => (
            series.to_string(),
            volume.to_string(),
            format!("{volume}.cbz"),
        ),
    };
    let (series, volume) = (series.as_str(), volume.as_str());
    let base = resolve(library).unwrap_or_else(|| library.to_path_buf());
    let resolved = resolve(&library.join(series)).and_then(|dir| {
        let archive = resolve(&dir.join(&archive_file))?;
        Some((dir, archive))
    });
    let Some((series_dir, archive)) = resolved else {
        return json_error(400, "Invalid path");
    };
    if !is_within(&series_dir, &base) || !is_within(&archive, &base) {
        return json_error(403, "Forbidden");
    }
    if resolves_under_per_user_name(&series_dir, &base) {
        return json_error(404, "Volume not found");
    }
    if series_dir == base || volume.contains('/') || volume.contains('\\') {
        return json_error(404, "Volume not found");
    }
    let order = deps.layer_order.as_ref().map(|f| f()).unwrap_or_default();
    let Some(mut manifest) = build_volume_manifest(&series_dir, series, volume, &order) else {
        return json_error(404, "Volume not found");
    };
    if !matches!(manifest.get("ocr"), Some(JsonValue::Null) | None)
        && let Some(digest) = deps.runtime.cached_mokuro_sha256(&base, &archive)
    {
        with_ocr_sha256(&mut manifest, &digest);
    }
    let outlook = deps
        .outlook
        .as_ref()
        .map(|o| o.volume_outlook(&archive, series, volume))
        .unwrap_or_default();
    if outlook.busy {
        return json_bytes(
            503,
            br#"{"error": "The OCR queue did not answer in time; ask again shortly"}"#.to_vec(),
            Some(headers),
            &[("retry-after", "5"), ("cache-control", "no-store")],
        );
    }
    manifest.insert(
        "pending",
        JsonValue::Array(outlook.pending.iter().map(to_py).collect()),
    );
    manifest.insert(
        "recheck_after",
        outlook
            .recheck_after
            .as_ref()
            .map_or(JsonValue::Null, to_py),
    );
    let body =
        pyjson::dumps(&JsonValue::Object(manifest), DumpOptions::DEFAULT).unwrap_or_default();
    json_bytes(
        200,
        body.into_bytes(),
        Some(headers),
        &[("cache-control", "no-store")],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_catalog_library_json_is_byte_identical_to_serde_value_tree() {
        let rows = vec![
            bunko_db::CatalogSeries {
                series_key: "alpha".into(),
                folder_name: "Alpha \"Series\" \\1".into(),
                cover_path: Some("Alpha/v01.webp".into()),
                volume_count: 12,
                latest_volume_modified: 1_790_878_208.5,
                total_pages: 2400,
                total_chars: 180_000,
                missing_pages: 0,
                damaged_volumes: 0,
            },
            bunko_db::CatalogSeries {
                series_key: "jp".into(),
                folder_name: "日本語シリーズ".into(),
                cover_path: None,
                volume_count: 1,
                latest_volume_modified: 0.0,
                total_pages: 100,
                total_chars: 5000,
                missing_pages: 2,
                damaged_volumes: 1,
            },
        ];
        let mut facts = std::collections::HashMap::new();
        let mut titles = Map::new();
        titles.insert("en".into(), Value::String("Japanese Series".into()));
        titles.insert("ja".into(), Value::String("日本語".into()));
        facts.insert(
            "jp".to_string(),
            DisplayExtra {
                titles: titles.clone(),
                tag: Some("manga".into()),
            },
        );
        let mut community = std::collections::HashMap::new();
        community.insert(
            "alpha".to_string(),
            bunko_db::CommunityDetails {
                series_key: "alpha".into(),
                score: Some(8.75),
                tags: vec![Value::String("Action".into())],
                genres: vec![Value::String("Adventure".into())],
                source: "anilist".into(),
                fetched_at: "2026-01-01".into(),
            },
        );
        community.insert(
            "jp".to_string(),
            bunko_db::CommunityDetails {
                series_key: "jp".into(),
                score: None,
                tags: vec![],
                genres: vec![Value::String("Slice of Life".into())],
                source: "mal".into(),
                fetched_at: "2026-01-01".into(),
            },
        );
        let ranks = vec![Some(1u32), None];

        let got = format_catalog_rows(&rows, &facts, &community, Some(&ranks));

        // Reference: the original Value/Map builder + pyfmt::dumps(DEFAULT_ASCII).
        let mut series: Vec<Value> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let mut info = Map::new();
            info.insert("name".into(), Value::String(row.folder_name.clone()));
            info.insert("path".into(), Value::String(row.folder_name.clone()));
            info.insert(
                "cover".into(),
                row.cover_path.clone().map_or(Value::Null, Value::String),
            );
            info.insert("volume_count".into(), Value::from(row.volume_count));
            info.insert(
                "latest_volume_modified".into(),
                Value::from(row.latest_volume_modified),
            );
            info.insert("total_pages".into(), Value::from(row.total_pages));
            info.insert("total_chars".into(), Value::from(row.total_chars));
            info.insert("missing_pages".into(), Value::from(row.missing_pages));
            info.insert("damaged_volumes".into(), Value::from(row.damaged_volumes));
            if let Some(extra) = facts.get(&row.series_key) {
                if !extra.titles.is_empty() {
                    info.insert("titles".into(), Value::Object(extra.titles.clone()));
                }
                if let Some(tag) = &extra.tag {
                    info.insert("tag".into(), Value::String(tag.clone()));
                }
            }
            if let Some(d) = community.get(&row.series_key) {
                let score = d.score.map_or(Value::Null, Value::from);
                info.insert(
                    "community".into(),
                    json!({"score": score, "tags": d.tags, "genres": d.genres, "source": d.source}),
                );
            }
            if let Some(rank) = ranks[i] {
                info.insert("popular_rank".into(), Value::from(rank));
            }
            series.push(Value::Object(info));
        }
        let want = bunko_db::pyfmt::dumps(
            &json!({ "series": series }),
            bunko_db::pyfmt::JsonStyle::DEFAULT_ASCII,
        );
        assert_eq!(got, want);
    }
}
