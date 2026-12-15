//! Turn a series folder on disk into the reader's volume index
//! (`metadata/compiler.py`).
//!
//! One entry per `.cbz` (a sidecar without an archive is not a volume). The
//! series title is the FOLDER name, the volume title the archive's stem. Each
//! compiled entry is cached against the stat of the files it came from, so a
//! regeneration that changes nothing is a stat walk; a miss parses the
//! sidecar and reads only the archive's central directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bunko_core::sidecar_names::Folder;
use bunko_store::Meta;

use crate::archive;
#[cfg(test)]
use crate::compat::count_page_chars;
use crate::compat::{
    count_matched_pages, deterministic_uuid, natural_sort_key, normalize_volume_title_key,
};
use crate::fsutil::{self, py_mtime, py_mtime_int, size_of};
use crate::paths::SERIES_FILE_NAME;
use crate::pyjson::{self, DumpOptions, JsonNum, JsonObject, JsonValue};
use crate::pyunicode;
use crate::schema::{VolumeEntry, missing_page_count};
use crate::sidecar::{self, py_stem};
use crate::store::{CachedEntryWrite, MetadataStore, StoreResult, identity_from_entry};

/// A top-level library folder that holds at least one archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesFolder {
    pub title: String,
    pub path: PathBuf,
}

/// Library-relative key of a volume's archive — the entry cache's key.
pub fn volume_key_for(series_title: &str, volume_title: &str) -> String {
    format!("{series_title}/{volume_title}.cbz")
}

fn is_cbz_name(name: &str) -> bool {
    pyunicode::lower(name).ends_with(".cbz")
}

/// `iter_series_folders`: top-level, non-hidden directories (symlinks
/// followed) directly holding at least one `.cbz` file, sorted by name. A
/// missing/unreadable library is empty. The per-user `history/` (0.8, a cloud
/// root's reading history), in any spelling, is never a series, whatever it holds,
/// nor is a folder another spelling of a listed folder shadows
/// ([`fsutil::case_losers`]).
pub fn iter_series_folders(library_path: &Path) -> Vec<SeriesFolder> {
    let Ok(mut entries) = fsutil::list_dir_reachable(library_path) else {
        return Vec::new();
    };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .filter(|(name, path)| {
            !name.starts_with('.')
                && !bunko_core::reader_tree::is_per_user_root_name(name)
                && fsutil::is_dir(path)
                && has_archive(path)
        })
        .map(|(title, path)| SeriesFolder { title, path })
        .collect()
}

fn has_archive(folder: &Path) -> bool {
    fsutil::list_dir(folder)
        .map(|entries| {
            entries
                .iter()
                .any(|(name, path)| is_cbz_name(name) && fsutil::is_file(path))
        })
        .unwrap_or(false)
}

/// Top-level, non-hidden directories that hold a `series.json` but no `.cbz`
/// any more, as `(folder title, series.json path)`, sorted by name. A folder
/// whose listing fails is skipped: an unreadable folder is not an empty one.
/// The per-user `history/` is never a series, so never one of these either.
pub fn iter_orphan_series_files(library_path: &Path) -> Vec<(String, PathBuf)> {
    orphan_series_files_where(library_path, |_| true)
}

/// [`iter_orphan_series_files`] over the folders whose series key passes
/// `wanted`; the others are never listed.
pub fn orphan_series_files_where(
    library_path: &Path,
    wanted: impl Fn(&str) -> bool,
) -> Vec<(String, PathBuf)> {
    let Ok(mut entries) = fsutil::list_dir_reachable(library_path) else {
        return Vec::new();
    };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .filter(|(name, path)| {
            !name.starts_with('.')
                && !bunko_core::reader_tree::is_per_user_root_name(name)
                && wanted(&normalize_volume_title_key(name))
                && fsutil::is_dir(path)
        })
        .filter_map(|(title, path)| {
            let children = fsutil::list_dir_reachable(&path).ok()?;
            let archive = children
                .iter()
                .any(|(name, child)| is_cbz_name(name) && fsutil::is_file(child));
            let series_file = children.into_iter().find(|(name, child)| {
                bunko_core::sidecar_names::fold(name) == SERIES_FILE_NAME && fsutil::is_file(child)
            })?;
            (!archive).then_some((title, series_file.1))
        })
        .collect()
}

/// Filter a complete directory listing to the reachable `.cbz` archive names, sorted:
/// all entries (files and directories) compete in `case_losers`, and surviving `.cbz`
/// names must resolve to a file (following symlinks; regular non-symlink files from a
/// stable listing are already proven).
fn reachable_archive_names(folder: &Path, entries: Vec<sidecar::RawEntry>) -> Vec<String> {
    let losers = fsutil::case_losers(folder, entries.iter().map(|e| e.name.as_str()));
    let mut names: Vec<String> = entries
        .into_iter()
        .filter(|e| {
            !losers.contains(&e.name)
                && is_cbz_name(&e.name)
                && (e.is_regular_file || fsutil::is_file(&e.path))
        })
        .map(|e| e.name)
        .collect();
    names.sort();
    names
}

/// The `.cbz` file names directly in `folder`, sorted.
pub fn archive_names(folder: &Path) -> Vec<String> {
    let Ok(entries) = fsutil::list_dir_reachable(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .into_iter()
        .filter(|(name, path)| is_cbz_name(name) && fsutil::is_file(path))
        .map(|(n, _)| n)
        .collect();
    names.sort();
    names
}

/// `_stat_key`: `"<sidecar name>:<st_size>:<repr(st_mtime)>"`, `""` for none.
pub fn sidecar_stat_key(sidecar: Option<&Path>, meta: Option<&Meta>) -> String {
    match (sidecar, meta) {
        (Some(path), Some(meta)) => {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!(
                "{name}:{}:{}",
                meta.len(),
                pyjson::float_repr(py_mtime(meta))
            )
        }
        _ => String::new(),
    }
}

/// `_page_paths`: each page's `img_path`, or `None` when no page names one.
#[cfg(test)]
fn page_paths(pages: Option<&JsonValue>) -> Option<Vec<Option<String>>> {
    let JsonValue::Array(pages) = pages? else {
        return None;
    };
    let mut any = false;
    let paths: Vec<Option<String>> = pages
        .iter()
        .map(
            |page| match page.as_object().and_then(|p| p.get("img_path")) {
                Some(JsonValue::Str(path)) if !path.is_empty() => {
                    any = true;
                    Some(path.clone())
                }
                _ => None,
            },
        )
        .collect();
    any.then_some(paths)
}

/// `_compile_volume`: one compiled entry, and whether it is safe to cache
/// (not when the archive could not be opened this time).
///
/// Streams the sidecar ([`sidecar::compile_sidecar`]) so a dense volume never
/// materialises its page/block JSON tree in memory.
pub fn compile_volume(
    series_title: &str,
    cbz_path: &Path,
    sidecar: Option<&Path>,
    sidecar_meta: Option<&Meta>,
) -> (VolumeEntry, bool) {
    let volume_title = cbz_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(py_stem)
        .unwrap_or_default()
        .to_owned();
    let compiled = sidecar.and_then(sidecar::compile_sidecar);
    let archive_size = fsutil::stat(cbz_path).map_or(0, |meta| size_of(&meta));
    let archive_size = (archive_size != 0).then_some(JsonNum::Int(archive_size));
    let mokuro_size = sidecar_meta.map(|meta| JsonValue::from(size_of(meta)));
    let mokuro_modified = sidecar_meta.map(|meta| JsonValue::from(py_mtime_int(meta)));

    let image_names = archive::reader_image_names(cbz_path);
    let cacheable = image_names.is_some();
    let archive_pages = image_names.as_ref().map_or(0, Vec::len) as i64;

    let Some(compiled) = compiled else {
        return (
            VolumeEntry {
                volume_uuid: deterministic_uuid(&format!("{series_title}/{volume_title}")),
                volume_title,
                page_count: archive_pages,
                matched_page_count: cacheable.then_some(archive_pages),
                character_count: JsonNum::Int(0),
                mokuro_version: String::new(),
                spine_width: None,
                archive_size,
                mokuro_size,
                mokuro_modified,
                mokuro_sha256: None,
                cover_size: None,
                cover_modified: None,
            },
            cacheable,
        );
    };

    let volume_uuid = compiled
        .volume_uuid
        .unwrap_or_else(|| deterministic_uuid(&format!("{series_title}/{volume_title}")));
    let mokuro_version = compiled.mokuro_version;
    let page_chars = compiled.pages.as_ref().map_or(0, |p| p.char_count);
    let character_count = compiled
        .chars
        .unwrap_or_else(|| JsonNum::Int(i64::try_from(page_chars).unwrap_or(i64::MAX)));
    let (page_count, matched_page_count) = match compiled.pages {
        None => (archive_pages, None),
        Some(sidecar::CompiledPages {
            count, paths: None, ..
        }) => (count as i64, None),
        Some(sidecar::CompiledPages {
            paths: Some(paths), ..
        }) => {
            let matched = image_names
                .as_ref()
                .map(|names| i64::try_from(count_matched_pages(&paths, names)).unwrap_or(i64::MAX));
            (paths.len() as i64, matched)
        }
    };
    let spine_width = compiled.spine_width;
    (
        VolumeEntry {
            volume_uuid,
            volume_title,
            page_count,
            matched_page_count,
            character_count,
            mokuro_version,
            spine_width,
            archive_size,
            mokuro_size,
            mokuro_modified,
            mokuro_sha256: Some(compiled.sha256),
            cover_size: None,
            cover_modified: None,
        },
        cacheable,
    )
}

/// Reference tree-based `compile_volume` (via [`sidecar::load_sidecar`]), kept for tests
/// to prove equivalence with the streaming path.
#[cfg(test)]
fn compile_volume_from_tree(
    series_title: &str,
    cbz_path: &Path,
    sidecar: Option<&Path>,
    sidecar_meta: Option<&Meta>,
) -> (VolumeEntry, bool) {
    let volume_title = cbz_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(py_stem)
        .unwrap_or_default()
        .to_owned();
    let loaded = sidecar.map(sidecar::load_sidecar);
    let archive_size = fsutil::stat(cbz_path).map_or(0, |meta| size_of(&meta));
    let archive_size = (archive_size != 0).then_some(JsonNum::Int(archive_size));
    let mokuro_size = sidecar_meta.map(|meta| JsonValue::from(size_of(meta)));
    let mokuro_modified = sidecar_meta.map(|meta| JsonValue::from(py_mtime_int(meta)));

    let image_names = archive::reader_image_names(cbz_path);
    let cacheable = image_names.is_some();
    let archive_pages = image_names.as_ref().map_or(0, Vec::len) as i64;

    let (data, sha256) = match loaded {
        Some(loaded) => (loaded.data, loaded.sha256),
        None => (None, None),
    };
    let Some(data) = data else {
        return (
            VolumeEntry {
                volume_uuid: deterministic_uuid(&format!("{series_title}/{volume_title}")),
                volume_title,
                page_count: archive_pages,
                matched_page_count: cacheable.then_some(archive_pages),
                character_count: JsonNum::Int(0),
                mokuro_version: String::new(),
                spine_width: None,
                archive_size,
                mokuro_size,
                mokuro_modified,
                mokuro_sha256: None,
                cover_size: None,
                cover_modified: None,
            },
            cacheable,
        );
    };

    let pages = data.get("pages");
    let volume_uuid = match data.get("volume_uuid") {
        Some(JsonValue::Str(uuid)) if !pyunicode::strip(uuid).is_empty() => uuid.clone(),
        _ => deterministic_uuid(&format!("{series_title}/{volume_title}")),
    };
    let mokuro_version = data
        .get("version")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    let character_count = match data.get("chars") {
        Some(JsonValue::Num(num)) if num.is_int() && num.is_positive() => num.clone(),
        _ => JsonNum::Int(i64::try_from(count_page_chars(pages)).unwrap_or(i64::MAX)),
    };
    let (page_count, matched_page_count) = match page_paths(pages) {
        None => {
            let count = match pages {
                Some(JsonValue::Array(items)) => items.len() as i64,
                _ => archive_pages,
            };
            (count, None)
        }
        Some(paths) => {
            let matched = image_names
                .as_ref()
                .map(|names| i64::try_from(count_matched_pages(&paths, names)).unwrap_or(i64::MAX));
            (paths.len() as i64, matched)
        }
    };
    let spine_width = match data.get("spine_width") {
        Some(JsonValue::Num(num)) if num.is_positive() => Some(num.clone()),
        _ => None,
    };
    (
        VolumeEntry {
            volume_uuid,
            volume_title,
            page_count,
            matched_page_count,
            character_count,
            mokuro_version,
            spine_width,
            archive_size,
            mokuro_size,
            mokuro_modified,
            mokuro_sha256: sha256,
            cover_size: None,
            cover_modified: None,
        },
        cacheable,
    )
}

/// `_entry_to_dict`: the cached JSON object, in 0.5.2's key order.
pub fn entry_to_object(entry: &VolumeEntry) -> JsonObject {
    let mut object = JsonObject::new();
    object.insert("volume_uuid", JsonValue::from(entry.volume_uuid.as_str()));
    object.insert("volume_title", JsonValue::from(entry.volume_title.as_str()));
    object.insert("page_count", JsonValue::from(entry.page_count));
    object.insert(
        "matched_page_count",
        JsonValue::from(entry.matched_page_count),
    );
    object.insert(
        "character_count",
        JsonValue::Num(entry.character_count.clone()),
    );
    object.insert(
        "mokuro_version",
        JsonValue::from(entry.mokuro_version.as_str()),
    );
    object.insert("spine_width", JsonValue::from(entry.spine_width.clone()));
    object.insert("archive_size", JsonValue::from(entry.archive_size.clone()));
    object.insert(
        "mokuro_size",
        entry.mokuro_size.clone().unwrap_or(JsonValue::Null),
    );
    object.insert(
        "mokuro_modified",
        entry.mokuro_modified.clone().unwrap_or(JsonValue::Null),
    );
    object.insert(
        "mokuro_sha256",
        JsonValue::from(entry.mokuro_sha256.clone()),
    );
    object
}

/// `json.dumps(_entry_to_dict(entry), ensure_ascii=False)`.
pub fn entry_json(entry: &VolumeEntry) -> String {
    // allow_nan is on for this format, so this cannot fail.
    pyjson::dumps(
        &JsonValue::Object(entry_to_object(entry)),
        DumpOptions::DEFAULT_UTF8,
    )
    .unwrap_or_default()
}

/// Python `str(value)` for the scalar values a cache row can hold.
fn py_str(value: &JsonValue) -> Option<String> {
    Some(match value {
        JsonValue::Str(text) => text.clone(),
        JsonValue::Null => "None".to_owned(),
        JsonValue::Bool(true) => "True".to_owned(),
        JsonValue::Bool(false) => "False".to_owned(),
        JsonValue::Num(JsonNum::Int(value)) => value.to_string(),
        JsonValue::Num(JsonNum::BigInt(text)) => text.to_string(),
        JsonValue::Num(JsonNum::Float(value)) if value.is_finite() => pyjson::float_repr(*value),
        _ => return None,
    })
}

/// Python `int(value)` for the scalar values a cache row can hold (`None`
/// where Python raises).
fn py_int(value: &JsonValue) -> Option<i64> {
    match value {
        JsonValue::Num(JsonNum::Int(value)) => Some(*value),
        JsonValue::Num(JsonNum::Float(value)) if value.is_finite() => Some(value.trunc() as i64),
        JsonValue::Bool(flag) => Some(i64::from(*flag)),
        JsonValue::Str(text) => {
            let cleaned: String = pyunicode::strip(text)
                .chars()
                .filter(|&c| c != '_')
                .collect();
            let (negative, digits) = match cleaned.strip_prefix('-') {
                Some(rest) => (true, rest.to_owned()),
                None => (
                    false,
                    cleaned.strip_prefix('+').unwrap_or(&cleaned).to_owned(),
                ),
            };
            if digits.is_empty() || !digits.chars().all(pyunicode::is_decimal) {
                return None;
            }
            let value: i64 = pyunicode::decimal_run_value(&digits).parse().ok()?;
            Some(if negative { -value } else { value })
        }
        _ => None,
    }
}

fn non_null(value: &JsonValue) -> Option<JsonValue> {
    (!matches!(value, JsonValue::Null)).then(|| value.clone())
}

/// `_entry_from_dict`: a cached entry, or `None` (a miss) when the row lacks
/// a required key or holds values Python could not convert.
pub fn entry_from_object(raw: &JsonObject) -> Option<VolumeEntry> {
    let matched = raw.get("matched_page_count")?;
    let mokuro_size = raw.get("mokuro_size")?;
    let mokuro_modified = raw.get("mokuro_modified")?;
    let number = |key: &str| raw.get(key).and_then(JsonValue::as_num).cloned();
    Some(VolumeEntry {
        volume_uuid: py_str(raw.get("volume_uuid")?)?,
        volume_title: py_str(raw.get("volume_title")?)?,
        page_count: py_int(raw.get("page_count")?)?,
        matched_page_count: match matched {
            JsonValue::Null => None,
            other => Some(py_int(other)?),
        },
        character_count: match raw.get("character_count")? {
            JsonValue::Num(JsonNum::BigInt(text)) => JsonNum::BigInt(text.clone()),
            other => JsonNum::Int(py_int(other)?),
        },
        mokuro_version: py_str(raw.get("mokuro_version")?)?,
        spine_width: number("spine_width"),
        archive_size: number("archive_size"),
        mokuro_size: non_null(mokuro_size),
        mokuro_modified: non_null(mokuro_modified),
        mokuro_sha256: raw
            .get("mokuro_sha256")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        cover_size: None,
        cover_modified: None,
    })
}

/// The stats a cache lookup is keyed on.
struct VolumeStats {
    cbz_size: i64,
    cbz_mtime: f64,
    sidecar: Option<PathBuf>,
    sidecar_meta: Option<Meta>,
    sidecar_key: String,
}

/// `folder`: the archive's folder, listed once by a pass over the whole series.
fn volume_stats(cbz_path: &Path, folder: Option<&Folder>) -> Option<VolumeStats> {
    let sidecar = match folder {
        Some(folder) => sidecar::primary_sidecar_in(cbz_path, folder),
        None => sidecar::primary_sidecar(cbz_path),
    };
    let sidecar_meta = sidecar.as_deref().and_then(fsutil::stat);
    let sidecar_key = sidecar_stat_key(sidecar.as_deref(), sidecar_meta.as_ref());
    let cbz_meta = fsutil::stat(cbz_path)?;
    Some(VolumeStats {
        cbz_size: size_of(&cbz_meta),
        cbz_mtime: py_mtime(&cbz_meta),
        sidecar,
        sidecar_meta,
        sidecar_key,
    })
}

/// `get_cached_volume_entry`: the cached object when the row's stats match
/// exactly (`int(cbz_size) ==`, `float(cbz_mtime) ==`, `sidecar_key ==`) and
/// it holds a non-empty object.
fn cached_object(
    store: &dyn MetadataStore,
    key: &str,
    stats: &VolumeStats,
) -> StoreResult<Option<JsonObject>> {
    let Some(row) = store.cached_volume_entry(key)? else {
        return Ok(None);
    };
    if row.cbz_size != stats.cbz_size
        || row.cbz_mtime != stats.cbz_mtime
        || row.sidecar_key != stats.sidecar_key
    {
        return Ok(None);
    }
    let object = pyjson::load_json_object(Some(&row.entry_json));
    if object.is_empty() || compiled_before_bom_tolerance(&object, stats) {
        return Ok(None);
    }
    Ok(Some(object))
}

/// The row recorded a BOM sidecar as unreadable (no version, no hash), as every
/// compile before sidecar names rule v1 did: compiled again once, so the sidecar's
/// pages count without its stamp having to change.
fn compiled_before_bom_tolerance(object: &JsonObject, stats: &VolumeStats) -> bool {
    let unread = matches!(object.get("mokuro_version"), Some(JsonValue::Str(v)) if v.is_empty())
        && matches!(object.get("mokuro_sha256"), None | Some(JsonValue::Null));
    unread
        && stats
            .sidecar
            .as_deref()
            .is_some_and(sidecar::starts_with_bom)
}

/// Cache a compiled entry. `frozen`: the volume is in a case-variant group
/// ([`bunko_core::fold_groups`]); its entry is cached (a read), but its recorded
/// identity (`volume_identities`) is not re-keyed from it until the group is merged.
fn put_entry(
    store: &dyn MetadataStore,
    key: &str,
    series_key: &str,
    entry: &VolumeEntry,
    stats: &VolumeStats,
    frozen: bool,
) -> StoreResult<()> {
    let object = entry_to_object(entry);
    let text = pyjson::dumps(
        &JsonValue::Object(object.clone()),
        DumpOptions::DEFAULT_UTF8,
    )
    .unwrap_or_default();
    store.put_cached_volume_entry(&CachedEntryWrite {
        volume_key: key,
        series_key,
        entry_json: &text,
        cbz_size: stats.cbz_size,
        cbz_mtime: stats.cbz_mtime,
        sidecar_key: &stats.sidecar_key,
        identity: if frozen {
            None
        } else {
            identity_from_entry(&object)
        },
    })
}

/// Is the archive `cbz_path` (in a series folder directly under the library root) in a
/// case-variant group, or below one ([`fsutil::frozen`])? From the listings.
fn frozen_volume(cbz_path: &Path) -> bool {
    cbz_path
        .parent()
        .and_then(Path::parent)
        .is_some_and(|root| fsutil::frozen_path(root, cbz_path).is_some())
}

/// The sidecar's SHA-256 as the provider lists it, when that is the hash
/// [`sidecar::load_sidecar`] computes: a plain `.mokuro` (a `.mokuro.gz` is
/// hashed after gunzip, the listing hashes the stored bytes).
fn listed_sidecar_sha256(stats: &VolumeStats) -> Option<String> {
    let name = stats.sidecar.as_deref()?.file_name()?.to_str()?;
    if !name.ends_with(".mokuro") {
        return None;
    }
    let sha = stats.sidecar_meta.as_ref()?.content_sha256()?;
    (sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
}

/// The folder's compiled `series.json` volumes by title (read once per compile;
/// empty when missing or unreadable).
fn load_published(series_dir: &Path) -> HashMap<String, JsonObject> {
    let mut by_title = HashMap::new();
    let Ok(text) = bunko_store::fs::read_to_string(fsutil::spelled(
        series_dir,
        crate::paths::SERIES_FILE_NAME,
    )) else {
        return by_title;
    };
    let Ok(JsonValue::Object(raw)) = pyjson::parse(&text) else {
        return by_title;
    };
    let Some(JsonValue::Array(volumes)) = raw.get("volumes") else {
        return by_title;
    };
    for volume in volumes {
        if let Some(object) = volume.as_object()
            && let Some(JsonValue::Str(title)) = object.get("volume_title")
        {
            by_title
                .entry(title.clone())
                .or_insert_with(|| object.clone());
        }
    }
    by_title
}

/// A volume's entry taken from the folder's `series.json` instead of compiled,
/// when the provider's listing proves the volume is the one that entry was compiled
/// from: the `.mokuro`'s listed SHA-256 is its `mokuro_sha256` and the archive is
/// its `archive_size` bytes. On a cloud library this saves reading the archive's
/// directory and the whole sidecar (two downloads a volume). Local files list no
/// hash, so they always compile.
fn published_entry(
    published: &mut Option<HashMap<String, JsonObject>>,
    series_dir: &Path,
    volume_title: &str,
    stats: &VolumeStats,
) -> Option<VolumeEntry> {
    let listed = listed_sidecar_sha256(stats)?;
    let raw = published
        .get_or_insert_with(|| load_published(series_dir))
        .get(volume_title)?;
    let sha = raw.get("mokuro_sha256").and_then(JsonValue::as_str)?;
    if !sha.eq_ignore_ascii_case(&listed) || py_int(raw.get("archive_size")?)? != stats.cbz_size {
        return None;
    }
    // The page match against the archive was determined when it was compiled.
    raw.get("matched_page_count")?;
    let mut entry = entry_from_object(raw)?;
    let sidecar_meta = stats.sidecar_meta.as_ref()?;
    entry.volume_title = volume_title.to_owned();
    entry.archive_size = Some(JsonNum::Int(stats.cbz_size));
    entry.mokuro_size = Some(JsonValue::from(size_of(sidecar_meta)));
    entry.mokuro_modified = Some(JsonValue::from(py_mtime_int(sidecar_meta)));
    entry.mokuro_sha256 = Some(listed);
    Some(entry)
}

/// `compile_series_volumes`: every volume of one series, in natural title
/// order. `fill_hashes` completes cache rows written before `mokuro_sha256`
/// existed (background passes only; request paths pass `false`).
pub fn compile_series_volumes(
    series: &SeriesFolder,
    store: Option<&dyn MetadataStore>,
    fill_hashes: bool,
) -> StoreResult<Vec<VolumeEntry>> {
    let series_key = normalize_volume_title_key(&series.title);
    let mut entries: Vec<VolumeEntry> = Vec::new();
    let mut published: Option<HashMap<String, JsonObject>> = None;
    let backing_store = bunko_store::store_for(&series.path);
    let gen_before = backing_store
        .as_ref()
        .and_then(|s| s.listing_generation(&series.path));
    let (listing, complete_entries) = if gen_before.is_some() {
        let scan = sidecar::Listed::scan_complete(&series.path);
        (scan.listed, scan.entries)
    } else {
        (sidecar::Listed::of(&series.path).unwrap_or_default(), None)
    };
    let listed_ctx = sidecar::ListedContext::new(&listing);
    let folder = listed_ctx.folder();
    // The freeze: the series folder a member of a group at the root, or the volume of
    // one in the folder.
    let series_frozen = series.path.parent().is_some_and(|root| {
        fsutil::listed_groups(root, true).is_some_and(|(_, groups)| groups.is_frozen(&series.title))
    });
    let groups = fsutil::fold_groups(&series.path, listing.entries());
    // Reuse the complete listing only when the same mounted store certifies that neither
    // its directory entries, staging overlay, nor case winners changed across the scan
    // and live winner/file-type selection (remote indexed stores; plain local folders
    // return None, skip RawEntry allocation, and keep the second scan).
    let archives = match (backing_store.as_ref(), gen_before, complete_entries) {
        (Some(store_before), Some(before), Some(entries)) => {
            let candidates = reachable_archive_names(&series.path, entries);
            let still_stable = bunko_store::store_for(&series.path).is_some_and(|store_after| {
                std::sync::Arc::ptr_eq(store_before, &store_after)
                    && store_after.listing_generation(&series.path) == Some(before)
            });
            if still_stable {
                candidates
            } else {
                archive_names(&series.path)
            }
        }
        _ => archive_names(&series.path),
    };
    for name in archives {
        let cbz_path = series.path.join(&name);
        let frozen = series_frozen || groups.is_frozen(&name);
        let volume_title = py_stem(&name).to_owned();
        let Some(stats) = volume_stats(&cbz_path, Some(folder)) else {
            continue;
        };
        let key = volume_key_for(&series.title, &volume_title);
        let mut entry: Option<VolumeEntry> = None;
        if let Some(store) = store
            && let Some(cached) = cached_object(store, &key, &stats)?
        {
            entry = entry_from_object(&cached);
            if let Some(found) = entry.as_mut()
                && fill_hashes
                && !cached.contains_key("mokuro_sha256")
                && let Some(sidecar) = &stats.sidecar
                && let Some(digest) = sidecar::sidecar_sha256(sidecar)
            {
                found.mokuro_sha256 = Some(digest);
                put_entry(store, &key, &series_key, found, &stats, frozen)?;
            }
        }
        if entry.is_none()
            && let Some(store) = store
            && let Some(found) =
                published_entry(&mut published, &series.path, &volume_title, &stats)
        {
            put_entry(store, &key, &series_key, &found, &stats, frozen)?;
            entry = Some(found);
        }
        let mut entry = match entry {
            Some(entry) => entry,
            None => {
                let (entry, cacheable) = compile_volume(
                    &series.title,
                    &cbz_path,
                    stats.sidecar.as_deref(),
                    stats.sidecar_meta.as_ref(),
                );
                if let Some(store) = store
                    && cacheable
                {
                    put_entry(store, &key, &series_key, &entry, &stats, frozen)?;
                }
                entry
            }
        };
        // The cover stat is never cached: thumbnails appear on their own schedule.
        // Only a cover the folder lists for the volume (never a built name a host
        // might open in another spelling).
        let cover = sidecar::listed_file_in_with(&cbz_path, ".webp", &listing, Some(&listed_ctx))
            .and_then(|path| fsutil::stat(&path));
        entry.cover_size = cover.as_ref().map(size_of);
        entry.cover_modified = cover.as_ref().map(py_mtime_int);
        entries.push(entry);
    }
    let mut keyed: Vec<_> = entries
        .into_iter()
        .map(|entry| (natural_sort_key(&entry.volume_title), entry))
        .collect();
    keyed.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.volume_title.cmp(&b.1.volume_title))
    });
    Ok(keyed.into_iter().map(|(_, entry)| entry).collect())
}

// --- cache-only lookups (OCR queue, manifest) --------------------------------

fn cached_entry(
    store: &dyn MetadataStore,
    library_path: &Path,
    cbz_path: &Path,
) -> StoreResult<Option<VolumeEntry>> {
    let Ok(relative) = cbz_path.strip_prefix(library_path) else {
        return Ok(None);
    };
    let parts: Vec<_> = relative.components().collect();
    if parts.len() != 2 {
        return Ok(None);
    }
    let Some(series_title) = parts[0].as_os_str().to_str() else {
        return Ok(None);
    };
    let Some(volume_title) = cbz_path.file_name().and_then(|n| n.to_str()).map(py_stem) else {
        return Ok(None);
    };
    let Some(stats) = volume_stats(cbz_path, None) else {
        return Ok(None);
    };
    Ok(
        cached_object(store, &volume_key_for(series_title, volume_title), &stats)?
            .and_then(|o| entry_from_object(&o)),
    )
}

/// `cached_missing_pages`: pages short, from the CACHE only (0 when stale/absent).
pub fn cached_missing_pages(
    store: &dyn MetadataStore,
    library_path: &Path,
    cbz_path: &Path,
) -> StoreResult<i64> {
    Ok(cached_entry(store, library_path, cbz_path)?.map_or(0, |e| {
        missing_page_count(e.page_count, e.matched_page_count)
    }))
}

/// `cached_page_count`: the sidecar's page count from the cache, else `None`.
pub fn cached_page_count(
    store: &dyn MetadataStore,
    library_path: &Path,
    cbz_path: &Path,
) -> StoreResult<Option<i64>> {
    Ok(cached_entry(store, library_path, cbz_path)?
        .map(|e| e.page_count)
        .filter(|&pages| pages > 0))
}

/// `cached_mokuro_sha256`: the primary sidecar's hash from the cache, else `None`.
pub fn cached_mokuro_sha256(
    store: &dyn MetadataStore,
    library_path: &Path,
    cbz_path: &Path,
) -> StoreResult<Option<String>> {
    Ok(cached_entry(store, library_path, cbz_path)?.and_then(|e| e.mokuro_sha256))
}

/// `missing_pages_now`: [`cached_missing_pages`], compiled (and cached) right
/// now when nothing current is cached and the volume has a sidecar.
pub fn missing_pages_now(
    store: &dyn MetadataStore,
    library_path: &Path,
    cbz_path: &Path,
) -> StoreResult<i64> {
    let Ok(relative) = cbz_path.strip_prefix(library_path) else {
        return Ok(0);
    };
    let parts: Vec<_> = relative.components().collect();
    if parts.len() != 2 {
        return Ok(0);
    }
    let Some(sidecar) = sidecar::primary_sidecar(cbz_path) else {
        return Ok(0);
    };
    if let Some(entry) = cached_entry(store, library_path, cbz_path)? {
        return Ok(missing_page_count(
            entry.page_count,
            entry.matched_page_count,
        ));
    }
    let Some(series_title) = parts[0].as_os_str().to_str() else {
        return Ok(0);
    };
    let Some(stats) = volume_stats(cbz_path, None) else {
        return Ok(0);
    };
    let volume_title = cbz_path.file_name().and_then(|n| n.to_str()).map(py_stem);
    if let (Some(dir), Some(title)) = (cbz_path.parent(), volume_title)
        && let Some(entry) = published_entry(&mut None, dir, title, &stats)
    {
        let key = volume_key_for(series_title, title);
        put_entry(
            store,
            &key,
            &normalize_volume_title_key(series_title),
            &entry,
            &stats,
            frozen_volume(cbz_path),
        )?;
        return Ok(missing_page_count(
            entry.page_count,
            entry.matched_page_count,
        ));
    }
    let sidecar_meta = fsutil::stat(&sidecar);
    let (entry, cacheable) = compile_volume(
        series_title,
        cbz_path,
        Some(&sidecar),
        sidecar_meta.as_ref(),
    );
    if cacheable {
        let key = volume_key_for(series_title, &entry.volume_title);
        put_entry(
            store,
            &key,
            &normalize_volume_title_key(series_title),
            &entry,
            &stats,
            frozen_volume(cbz_path),
        )?;
    }
    Ok(missing_page_count(
        entry.page_count,
        entry.matched_page_count,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// A BOM sidecar the reader accepted counts like any other: its pages and
    /// characters reach `series.json`, and it is not taken for unreadable.
    #[test]
    fn a_bom_sidecar_contributes_its_counts() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("V.mokuro");
        let raw = "\u{feff}{\"version\":\"0.2.1\",\"pages\":[{\"blocks\":[{\"lines\":[\"あいう\"]}]},{\"blocks\":[]}]}";
        bunko_store::fs::write(&sidecar, raw).unwrap();
        let (entry, _) = compile_volume("S", &dir.path().join("V.cbz"), Some(&sidecar), None);
        assert_eq!(entry.page_count, 2);
        assert!(entry.character_count.py_eq(&JsonNum::Int(3)));
        assert_eq!(entry.mokuro_version, "0.2.1");
        assert_eq!(
            entry.mokuro_sha256,
            Some(hex::encode(Sha256::digest(raw.as_bytes())))
        );
    }
    /// `history/` at the library root, in any spelling, is the cloud-root owner's
    /// reading history (0.8), never a series, even with an archive in it.
    #[test]
    fn the_reading_history_folder_is_not_a_series() {
        for history in ["history", "History"] {
            let dir = tempfile::tempdir().unwrap();
            for folder in [history, "S"] {
                let path = dir.path().join(folder);
                bunko_store::fs::create_dir(&path).unwrap();
                bunko_store::fs::write(path.join("V.cbz"), "x").unwrap();
            }
            let titles: Vec<String> = iter_series_folders(dir.path())
                .into_iter()
                .map(|f| f.title)
                .collect();
            assert_eq!(titles, ["S"], "{history}");
        }
    }

    /// Nor is a `series.json` in that `history/` (any spelling) an orphan to retire:
    /// the tree is its owner's, whatever it holds.
    #[test]
    fn the_reading_history_folder_has_no_orphan_series_file() {
        for history in ["history", "History"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(history);
            bunko_store::fs::create_dir(&path).unwrap();
            bunko_store::fs::write(path.join(SERIES_FILE_NAME), "{}").unwrap();
            let titles: Vec<String> = iter_orphan_series_files(dir.path())
                .into_iter()
                .map(|(title, _)| title)
                .collect();
            assert!(titles.is_empty(), "{history}: {titles:?}");
        }
    }

    /// A series' OCR queue file (queue file v2) is no volume and no series file: a
    /// folder holding only it is no series, and with `series.json` beside it, no more
    /// than that, the folder is empty (its `series.json` an orphan to retire).
    #[test]
    fn a_series_queue_file_counts_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["Only Queue", "Queue And Series"] {
            let path = dir.path().join(folder);
            bunko_store::fs::create_dir(&path).unwrap();
            bunko_store::fs::write(path.join(bunko_core::names::SERIES_QUEUE_FILE), "{}").unwrap();
        }
        bunko_store::fs::write(
            dir.path().join("Queue And Series").join(SERIES_FILE_NAME),
            "{}",
        )
        .unwrap();
        assert!(iter_series_folders(dir.path()).is_empty());
        let orphans: Vec<String> = iter_orphan_series_files(dir.path())
            .into_iter()
            .map(|(title, _)| title)
            .collect();
        assert_eq!(orphans, ["Queue And Series"]);
        assert!(archive_names(&dir.path().join("Queue And Series")).is_empty());
    }

    /// A folder another listed spelling shadows is no series (a case-sensitive disk can
    /// hold `Kingdom/` and `kingdom/`; the byte-smallest is the one reached). Written
    /// winner first, so every host lists the one folder.
    #[test]
    fn a_shadowed_spelling_is_no_series() {
        let dir = tempfile::tempdir().unwrap();
        bunko_store::fs::create_dir(dir.path().join("Kingdom")).unwrap();
        bunko_store::fs::write(dir.path().join("Kingdom/V1.cbz"), "x").unwrap();
        let _ = bunko_store::fs::create_dir(dir.path().join("kingdom"));
        bunko_store::fs::write(dir.path().join("kingdom/V2.cbz"), "x").unwrap();
        let titles: Vec<String> = iter_series_folders(dir.path())
            .into_iter()
            .map(|f| f.title)
            .collect();
        assert_eq!(titles, ["Kingdom"]);
    }

    /// A series pass lists its folder once and still finds a primary spelled
    /// another way (`V2.MOKURO` on a case-sensitive disk).
    #[test]
    fn a_series_pass_finds_a_primary_in_any_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        let sidecar = "{\"version\":\"0.2.1\",\"pages\":[{\"blocks\":[{\"lines\":[\"あ\"]}]}]}";
        for (name, text) in [
            ("V1.cbz", "x"),
            ("V1.mokuro", sidecar),
            ("V2.cbz", "x"),
            ("V2.MOKURO", sidecar),
            ("V3.cbz", "x"),
        ] {
            bunko_store::fs::write(series.join(name), text).unwrap();
        }
        let folder = SeriesFolder {
            title: "S".into(),
            path: series,
        };
        let versions: Vec<_> = compile_series_volumes(&folder, None, false)
            .unwrap()
            .into_iter()
            .map(|e| (e.volume_title, e.mokuro_version))
            .collect();
        assert_eq!(
            versions,
            [
                ("V1".to_owned(), "0.2.1".to_owned()),
                ("V2".to_owned(), "0.2.1".to_owned()),
                ("V3".to_owned(), String::new()),
            ]
        );
    }

    /// The archives of a series are the ones its listing reaches as files: a system
    /// file's name is still an archive here, and on a disk that holds both spellings a
    /// file loses to a folder that folds like it, as the requests resolve them.
    #[test]
    fn a_series_pass_takes_the_archives_a_listing_reaches() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        for name in ["V1.cbz", "._V1.cbz", "Thumbs.cbz~"] {
            bunko_store::fs::write(series.join(name), "x").unwrap();
        }
        bunko_store::fs::create_dir(series.join("V2.cbz")).unwrap();
        // Only a case-sensitive disk takes the file beside the folder.
        let _ = bunko_store::fs::write(series.join("v2.cbz"), "x");
        let folder = SeriesFolder {
            title: "S".into(),
            path: series,
        };
        let titles: Vec<String> = compile_series_volumes(&folder, None, false)
            .unwrap()
            .into_iter()
            .map(|e| e.volume_title)
            .collect();
        assert_eq!(titles, ["._V1", "V1"]);
    }

    /// S19: `compile_series_volumes` resolves every volume's cover (size, mtime, missing,
    /// directory conflict, case-only rename) identically via the shared `ListedContext`.
    #[test]
    fn series_compile_resolves_covers_with_shared_context() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        let zip = stored_zip(&["001.jpg"]);
        for name in ["V1.cbz", "V2.cbz", "V3.cbz"] {
            bunko_store::fs::write(series.join(name), &zip).unwrap();
        }
        bunko_store::fs::write(series.join("v1.WEBP"), b"cover-one").unwrap();
        bunko_store::fs::create_dir(series.join("v2.WEBP")).unwrap();

        let folder = SeriesFolder {
            title: "S".into(),
            path: series.clone(),
        };
        let compiled = compile_series_volumes(&folder, None, false).unwrap();
        let cover_meta = fsutil::stat(&series.join("v1.WEBP")).unwrap();
        assert_eq!(compiled[0].volume_title, "V1");
        assert_eq!(compiled[0].cover_size, Some(size_of(&cover_meta)));
        assert_eq!(compiled[0].cover_modified, Some(py_mtime_int(&cover_meta)));
        assert_eq!(compiled[1].volume_title, "V2");
        assert_eq!(compiled[1].cover_size, None);
        assert_eq!(compiled[1].cover_modified, None);
        assert_eq!(compiled[2].volume_title, "V3");
        assert_eq!(compiled[2].cover_size, None);

        // Case-only rename of the cover: next pass still finds the renamed cover.
        let tmp = series.join("v1.tmp.webp");
        bunko_store::fs::rename(series.join("v1.WEBP"), &tmp).unwrap();
        bunko_store::fs::rename(&tmp, series.join("V1.webp")).unwrap();
        let recompiled = compile_series_volumes(&folder, None, false).unwrap();
        let renamed_meta = fsutil::stat(&series.join("V1.webp")).unwrap();
        assert_eq!(recompiled[0].cover_size, Some(size_of(&renamed_meta)));
        assert_eq!(
            recompiled[0].cover_modified,
            Some(py_mtime_int(&renamed_meta))
        );
    }

    struct VersionedTestStore {
        inner: bunko_store::LocalStore,
        generation: std::sync::Mutex<Option<u64>>,
        winners: std::sync::Mutex<HashMap<String, String>>,
        series_read_dirs: std::sync::atomic::AtomicUsize,
        series_dir: PathBuf,
        inject_partial_err: std::sync::atomic::AtomicBool,
        bump_on_read_dir: std::sync::atomic::AtomicBool,
    }

    impl bunko_store::LibraryStore for VersionedTestStore {
        fn root(&self) -> &Path {
            self.inner.root()
        }
        fn caps(&self) -> bunko_store::Caps {
            let mut caps = self.inner.caps();
            caps.remote = true;
            caps
        }
        fn metadata(&self, p: &Path) -> std::io::Result<Meta> {
            self.inner.metadata(p)
        }
        fn symlink_metadata(&self, p: &Path) -> std::io::Result<Meta> {
            self.inner.symlink_metadata(p)
        }
        fn read_dir(&self, p: &Path) -> std::io::Result<bunko_store::ReadDir> {
            if p == self.series_dir {
                self.series_read_dirs
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self
                    .bump_on_read_dir
                    .load(std::sync::atomic::Ordering::SeqCst)
                    && let Some(g) = self.generation.lock().unwrap().as_mut()
                {
                    *g += 1;
                }
                if self
                    .inject_partial_err
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    let mut items: Vec<std::io::Result<bunko_store::DirEntry>> =
                        self.inner.read_dir(p)?.collect();
                    items.push(Err(std::io::Error::other("injected partial read failure")));
                    return Ok(bunko_store::ReadDir::Remote(items.into_iter()));
                }
            }
            self.inner.read_dir(p)
        }
        fn canonicalize(&self, p: &Path) -> std::io::Result<PathBuf> {
            self.inner.canonicalize(p)
        }
        fn read_link(&self, p: &Path) -> std::io::Result<PathBuf> {
            self.inner.read_link(p)
        }
        fn open(&self, p: &Path) -> std::io::Result<bunko_store::fs::File> {
            self.inner.open(p)
        }
        fn local_path(
            &self,
            p: &Path,
            expect: Option<&bunko_store::Version>,
        ) -> std::io::Result<bunko_store::LocalPath> {
            self.inner.local_path(p, expect)
        }
        fn open_with(
            &self,
            p: &Path,
            o: &bunko_store::fs::OpenOptions,
        ) -> std::io::Result<bunko_store::fs::File> {
            self.inner.open_with(p, o)
        }
        fn publish(
            &self,
            staged: &Path,
            dest: &Path,
            w: &bunko_store::WriteIntent,
        ) -> std::io::Result<bunko_store::Published> {
            self.inner.publish(staged, dest, w)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.inner.rename(from, to)
        }
        fn copy(&self, from: &Path, to: &Path) -> std::io::Result<u64> {
            self.inner.copy(from, to)
        }
        fn remove_file(&self, p: &Path) -> std::io::Result<()> {
            self.inner.remove_file(p)
        }
        fn remove_dir(&self, p: &Path) -> std::io::Result<()> {
            self.inner.remove_dir(p)
        }
        fn remove_dir_all(&self, p: &Path) -> std::io::Result<()> {
            self.inner.remove_dir_all(p)
        }
        fn create_dir(&self, p: &Path) -> std::io::Result<()> {
            self.inner.create_dir(p)
        }
        fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
            self.inner.create_dir_all(p)
        }
        fn watch(&self, sink: bunko_store::WatchSink) -> std::io::Result<bunko_store::WatchGuard> {
            self.inner.watch(sink)
        }
        fn case_winner(&self, _parent: &Path, fold: &str) -> Option<String> {
            self.winners.lock().unwrap().get(fold).cloned()
        }
        fn listing_generation(&self, _dir: &Path) -> Option<bunko_store::ListingStamp> {
            (*self.generation.lock().unwrap()).map(|own_changes| bunko_store::ListingStamp {
                data_version: 1,
                own_changes,
                staging_gen: 0,
            })
        }
    }

    /// S18: a stable versioned store reuses its single complete directory scan for
    /// archive selection (saving the second `read_dir`) while matching `archive_names`
    /// on system-file names, reverse store winners (dir vs file), symlinks, partial read
    /// failures, mid-pass generation bumps, and unversioned local stores.
    #[test]
    fn stable_versioned_listing_reuses_one_scan_and_matches_archive_names() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        let zip = stored_zip(&["001.jpg"]);
        for name in ["V1.cbz", "._V1.cbz", "Thumbs.cbz~"] {
            bunko_store::fs::write(series.join(name), &zip).unwrap();
        }
        bunko_store::fs::write(series.join("V1.webp"), b"cover").unwrap();
        bunko_store::fs::create_dir(series.join("V2.cbz")).unwrap();
        let case_sensitive = bunko_store::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(series.join("v2.cbz"))
            .is_ok();
        if case_sensitive {
            bunko_store::fs::write(series.join("v2.cbz"), &zip).unwrap();
        }
        #[cfg(unix)]
        {
            let target_dir = dir.path().join("sub");
            bunko_store::fs::create_dir(&target_dir).unwrap();
            let target_file = dir.path().join("linked.cbz");
            bunko_store::fs::write(&target_file, &zip).unwrap();
            std::os::unix::fs::symlink(&target_dir, series.join("DirLink.cbz")).unwrap();
            std::os::unix::fs::symlink(dir.path().join("missing.cbz"), series.join("Broken.cbz"))
                .unwrap();
            std::os::unix::fs::symlink(&target_file, series.join("FileLink.cbz")).unwrap();
        }

        let store = std::sync::Arc::new(VersionedTestStore {
            inner: bunko_store::LocalStore::new(dir.path()),
            generation: std::sync::Mutex::new(Some(1)),
            winners: std::sync::Mutex::new(HashMap::new()),
            series_read_dirs: std::sync::atomic::AtomicUsize::new(0),
            series_dir: series.clone(),
            inject_partial_err: std::sync::atomic::AtomicBool::new(false),
            bump_on_read_dir: std::sync::atomic::AtomicBool::new(false),
        });
        let _mount = bunko_store::mount(store.clone());
        let folder = SeriesFolder {
            title: "S".into(),
            path: series.clone(),
        };

        // 1) Stable generation: only 1 read_dir on the series folder, exact match with archive_names.
        let expected_default = archive_names(&series);
        store.series_read_dirs.store(0, Ordering::SeqCst);
        let compiled = compile_series_volumes(&folder, None, false).unwrap();
        assert_eq!(store.series_read_dirs.load(Ordering::SeqCst), 1);
        let got_titles: Vec<String> = compiled.iter().map(|e| e.volume_title.clone()).collect();
        let mut expected_titles: Vec<String> = expected_default
            .iter()
            .map(|n| py_stem(n).to_owned())
            .collect();
        expected_titles
            .sort_by(|a, b| natural_sort_key(a).cmp(&natural_sort_key(b)).then(a.cmp(b)));
        assert_eq!(got_titles, expected_titles);
        assert!(got_titles.contains(&"._V1".to_string()));
        assert!(!got_titles.contains(&"DirLink".to_string()));
        assert!(!got_titles.contains(&"Broken".to_string()));
        #[cfg(unix)]
        assert!(got_titles.contains(&"FileLink".to_string()));
        assert!(
            !got_titles.contains(&"v2".to_string()),
            "file shadowed by winning dir V2.cbz must stay excluded"
        );
        // Cover still resolved for V1.
        let v1 = compiled.iter().find(|e| e.volume_title == "V1").unwrap();
        assert_eq!(v1.cover_size, Some(5));

        // 2) Reverse store winner: non-minimal `v2.cbz` file beats `V2.cbz` dir!
        if case_sensitive {
            store
                .winners
                .lock()
                .unwrap()
                .insert("v2.cbz".into(), "v2.cbz".into());
            store.series_read_dirs.store(0, Ordering::SeqCst);
            let compiled_rev = compile_series_volumes(&folder, None, false).unwrap();
            assert_eq!(store.series_read_dirs.load(Ordering::SeqCst), 1);
            let rev_titles: Vec<String> = compiled_rev
                .iter()
                .map(|e| e.volume_title.clone())
                .collect();
            assert!(rev_titles.contains(&"v2".to_string()));
            store.winners.lock().unwrap().clear();
        }

        // 3) Partial read_dir error: falls back to archive_names (returns empty, never partial).
        store.inject_partial_err.store(true, Ordering::SeqCst);
        store.series_read_dirs.store(0, Ordering::SeqCst);
        let partial = compile_series_volumes(&folder, None, false).unwrap();
        assert!(partial.is_empty());
        assert_eq!(store.series_read_dirs.load(Ordering::SeqCst), 2);
        store.inject_partial_err.store(false, Ordering::SeqCst);

        // 4) Generation bumps during scan: falls back to second read_dir (archive_names).
        store.bump_on_read_dir.store(true, Ordering::SeqCst);
        store.series_read_dirs.store(0, Ordering::SeqCst);
        let bumped = compile_series_volumes(&folder, None, false).unwrap();
        assert_eq!(store.series_read_dirs.load(Ordering::SeqCst), 2);
        assert_eq!(bumped.len(), compiled.len());
        store.bump_on_read_dir.store(false, Ordering::SeqCst);

        // 5) Unversioned store (None, like LocalStore): retains the second scan.
        *store.generation.lock().unwrap() = None;
        store.series_read_dirs.store(0, Ordering::SeqCst);
        let local_like = compile_series_volumes(&folder, None, false).unwrap();
        assert_eq!(store.series_read_dirs.load(Ordering::SeqCst), 2);
        assert_eq!(local_like.len(), compiled.len());

        // 6) Case-only rename between passes is seen on the next pass.
        *store.generation.lock().unwrap() = Some(10);
        let tmp = series.join("v1.tmp.cbz");
        bunko_store::fs::rename(series.join("V1.cbz"), &tmp).unwrap();
        bunko_store::fs::rename(&tmp, series.join("v1.cbz")).unwrap();
        let renamed = compile_series_volumes(&folder, None, false).unwrap();
        assert!(renamed.iter().any(|e| e.volume_title == "v1"));
        assert!(!renamed.iter().any(|e| e.volume_title == "V1"));
    }

    /// I2 regression test: initially `A.cbz` and `a.cbz` are both files (`A.cbz` wins).
    /// When a concurrent mutation fires during the live `case_winner` lookup — removing
    /// `A.cbz`, replacing `a.cbz` with a directory, and advancing the generation — the
    /// compiler must detect the post-winner generation change, fall back to
    /// `archive_names`, and never compile the directory `a.cbz` as an archive.
    #[test]
    fn post_winner_mutation_never_compiles_directory_from_stale_file_type() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        let zip = stored_zip(&["001.jpg"]);
        bunko_store::fs::write(series.join("A.cbz"), &zip).unwrap();
        if bunko_store::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(series.join("a.cbz"))
            .is_err()
        {
            // Case-insensitive filesystem cannot hold both `A.cbz` and `a.cbz`.
            return;
        }
        bunko_store::fs::write(series.join("a.cbz"), &zip).unwrap();

        struct RacingWinnerStore {
            inner: bunko_store::LocalStore,
            series: PathBuf,
            generation: std::sync::Mutex<u64>,
            armed: AtomicBool,
            winner_calls: std::sync::atomic::AtomicUsize,
        }

        impl bunko_store::LibraryStore for RacingWinnerStore {
            fn root(&self) -> &Path {
                self.inner.root()
            }
            fn caps(&self) -> bunko_store::Caps {
                let mut caps = self.inner.caps();
                caps.remote = true;
                caps
            }
            fn metadata(&self, p: &Path) -> std::io::Result<Meta> {
                self.inner.metadata(p)
            }
            fn symlink_metadata(&self, p: &Path) -> std::io::Result<Meta> {
                self.inner.symlink_metadata(p)
            }
            fn read_dir(&self, p: &Path) -> std::io::Result<bunko_store::ReadDir> {
                self.inner.read_dir(p)
            }
            fn canonicalize(&self, p: &Path) -> std::io::Result<PathBuf> {
                self.inner.canonicalize(p)
            }
            fn read_link(&self, p: &Path) -> std::io::Result<PathBuf> {
                self.inner.read_link(p)
            }
            fn open(&self, p: &Path) -> std::io::Result<bunko_store::fs::File> {
                self.inner.open(p)
            }
            fn local_path(
                &self,
                p: &Path,
                expect: Option<&bunko_store::Version>,
            ) -> std::io::Result<bunko_store::LocalPath> {
                self.inner.local_path(p, expect)
            }
            fn open_with(
                &self,
                p: &Path,
                o: &bunko_store::fs::OpenOptions,
            ) -> std::io::Result<bunko_store::fs::File> {
                self.inner.open_with(p, o)
            }
            fn publish(
                &self,
                staged: &Path,
                dest: &Path,
                w: &bunko_store::WriteIntent,
            ) -> std::io::Result<bunko_store::Published> {
                self.inner.publish(staged, dest, w)
            }
            fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
                self.inner.rename(from, to)
            }
            fn copy(&self, from: &Path, to: &Path) -> std::io::Result<u64> {
                self.inner.copy(from, to)
            }
            fn remove_file(&self, p: &Path) -> std::io::Result<()> {
                self.inner.remove_file(p)
            }
            fn remove_dir(&self, p: &Path) -> std::io::Result<()> {
                self.inner.remove_dir(p)
            }
            fn remove_dir_all(&self, p: &Path) -> std::io::Result<()> {
                self.inner.remove_dir_all(p)
            }
            fn create_dir(&self, p: &Path) -> std::io::Result<()> {
                self.inner.create_dir(p)
            }
            fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
                self.inner.create_dir_all(p)
            }
            fn watch(
                &self,
                sink: bunko_store::WatchSink,
            ) -> std::io::Result<bunko_store::WatchGuard> {
                self.inner.watch(sink)
            }
            fn case_winner(&self, parent: &Path, fold: &str) -> Option<String> {
                if parent == self.series && fold == "a.cbz" {
                    // First call is `fold_groups`; second call is inside `reachable_archive_names`.
                    let n = self.winner_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 1 && self.armed.swap(false, Ordering::SeqCst) {
                        // Simulate a concurrent feed commit removing A.cbz, replacing a.cbz
                        // with a directory, and bumping the generation.
                        let _ = self.inner.remove_file(&self.series.join("A.cbz"));
                        let _ = self.inner.remove_file(&self.series.join("a.cbz"));
                        let _ = self.inner.create_dir(&self.series.join("a.cbz"));
                        *self.generation.lock().unwrap() += 1;
                        return Some("a.cbz".into());
                    }
                }
                None
            }
            fn listing_generation(&self, _dir: &Path) -> Option<bunko_store::ListingStamp> {
                Some(bunko_store::ListingStamp {
                    data_version: 1,
                    own_changes: *self.generation.lock().unwrap(),
                    staging_gen: 0,
                })
            }
        }

        let store = std::sync::Arc::new(RacingWinnerStore {
            inner: bunko_store::LocalStore::new(dir.path()),
            series: series.clone(),
            generation: std::sync::Mutex::new(1),
            armed: AtomicBool::new(true),
            winner_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let _mount = bunko_store::mount(store);
        let folder = SeriesFolder {
            title: "S".into(),
            path: series,
        };
        let compiled = compile_series_volumes(&folder, None, false).unwrap();
        assert!(
            compiled.is_empty(),
            "directory `a.cbz` must never be compiled as an archive, got: {compiled:?}"
        );
    }

    fn stored_zip(entries: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for name in entries {
            let offset = out.len() as u32;
            let n = name.len() as u16;
            out.extend(b"PK\x03\x04");
            for v in [20u16, 0, 0, 0, 0] {
                out.extend(v.to_le_bytes());
            }
            for v in [0u32, 0, 0] {
                out.extend(v.to_le_bytes());
            }
            out.extend(n.to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(name.as_bytes());

            central.extend(b"PK\x01\x02");
            central.extend([20u8, 3, 20, 0]);
            for v in [0u16, 0, 0, 0] {
                central.extend(v.to_le_bytes());
            }
            for v in [0u32, 0, 0] {
                central.extend(v.to_le_bytes());
            }
            for v in [n, 0, 0, 0, 0] {
                central.extend(v.to_le_bytes());
            }
            central.extend(0u32.to_le_bytes());
            central.extend(offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend(central);
        out.extend(b"PK\x05\x06");
        let count = entries.len() as u16;
        for v in [0u16, 0, count, count] {
            out.extend(v.to_le_bytes());
        }
        out.extend(cd_size.to_le_bytes());
        out.extend(cd_offset.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    fn assert_num_eq(label: &str, field: &str, a: &JsonNum, b: &JsonNum) {
        match (a, b) {
            (JsonNum::Int(x), JsonNum::Int(y)) => assert_eq!(x, y, "{label}.{field}"),
            (JsonNum::BigInt(x), JsonNum::BigInt(y)) => assert_eq!(x, y, "{label}.{field}"),
            (JsonNum::Float(x), JsonNum::Float(y)) => {
                assert_eq!(x.to_bits(), y.to_bits(), "{label}.{field}");
            }
            _ => panic!("{label}.{field}: mismatched JsonNum variants: {a:?} vs {b:?}"),
        }
    }

    fn assert_entries_identical(label: &str, streamed: &VolumeEntry, tree: &VolumeEntry) {
        assert_eq!(
            streamed.volume_uuid, tree.volume_uuid,
            "{label}.volume_uuid"
        );
        assert_eq!(
            streamed.volume_title, tree.volume_title,
            "{label}.volume_title"
        );
        assert_eq!(streamed.page_count, tree.page_count, "{label}.page_count");
        assert_eq!(
            streamed.matched_page_count, tree.matched_page_count,
            "{label}.matched_page_count"
        );
        assert_num_eq(
            label,
            "character_count",
            &streamed.character_count,
            &tree.character_count,
        );
        assert_eq!(
            streamed.mokuro_version, tree.mokuro_version,
            "{label}.mokuro_version"
        );
        match (&streamed.spine_width, &tree.spine_width) {
            (None, None) => {}
            (Some(a), Some(b)) => assert_num_eq(label, "spine_width", a, b),
            (a, b) => panic!("{label}.spine_width: {a:?} vs {b:?}"),
        }
        assert_eq!(
            streamed.mokuro_sha256, tree.mokuro_sha256,
            "{label}.mokuro_sha256"
        );
        assert_eq!(entry_json(streamed), entry_json(tree), "{label}.entry_json");
        let dump = |e: &VolumeEntry| {
            crate::schema::dump_series_file(
                "S",
                &crate::schema::SeriesFacts::default(),
                &crate::schema::SeriesIndexData::default(),
                std::slice::from_ref(e),
            )
            .ok()
        };
        assert_eq!(dump(streamed), dump(tree), "{label}.dump_series_file");
    }

    /// Streaming `compile_volume` and `sidecar_sha256` produce identical results to the
    /// tree-based `load_sidecar` path across valid, large, sealed, duplicate-key,
    /// constant, surrogate, malformed, invalid-UTF-8 and gzip edge cases.
    #[test]
    fn streaming_compile_matches_tree_compile_across_all_cases() {
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("Vol 01.cbz");
        bunko_store::fs::write(&cbz, stored_zip(&["p000.jpg", "p001.jpg", "p002.jpg"])).unwrap();
        let bad_cbz = dir.path().join("Broken.cbz");
        bunko_store::fs::write(&bad_cbz, b"not a zip").unwrap();

        // Build a large sidecar (> 200 KiB, crossing multiple 64 KiB read buffers).
        let big_block = format!(
            r#"{{"box":[1,2,3,4],"vertical":true,"font_size":20.5,"lines_coords":[[[10,20],[30,20],[30,40],[10,40]]],"lines":["{}"]}}"#,
            "日本語のテスト".repeat(10)
        );
        let big_pages: Vec<String> = (0..250)
            .map(|i| {
                format!(
                    r#"{{"img_path":"p{i:03}.jpg","img_width":1600,"img_height":2400,"blocks":[{},{},{}]}}"#,
                    big_block, big_block, big_block
                )
            })
            .collect();
        let large_json = format!(
            r#"{{"version":"0.2.2","volume_uuid":"large-uuid","spine_width":14.5,"seal":{{"v":1,"alg":"hmac-sha256","sig":"deadbeef"}},"unknown_nested":{{"a":[1,2,NaN,Infinity,-Infinity,null,true,false]}},"pages":[{}]}}"#,
            big_pages.join(",")
        );
        assert!(large_json.len() > 200 * 1024);

        // Nesting at exact MAX_DEPTH (512) and MAX_DEPTH + 1 (513).
        let depth_512 = format!(
            "{{\"pages\":[],\"x\":{}{}}}",
            "[".repeat(511),
            "]".repeat(511)
        );
        let depth_513 = format!(
            "{{\"pages\":[],\"x\":{}{}}}",
            "[".repeat(512),
            "]".repeat(512)
        );

        let mut cases: Vec<(&str, &str, Vec<u8>)> = vec![
            (
                "small_plain",
                "s.mokuro",
                r#"{"version":"0.2.2","volume_uuid":"u-1","spine_width":12,"pages":[{"img_path":"p000.jpg","blocks":[{"lines":["あいう","abc漢字"]}]},{"img_path":"p001.jpg","blocks":[]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "small_gz",
                "s.mokuro.gz",
                gzip_bytes(
                    r#"{"version":"0.2.2","volume_uuid":"u-gz","pages":[{"img_path":"p000.jpg","blocks":[{"lines":["カタカナ"]}]}]}"#
                        .as_bytes(),
                ),
            ),
            ("large_plain", "large.mokuro", large_json.as_bytes().to_vec()),
            ("large_gz", "large.mokuro.gz", gzip_bytes(large_json.as_bytes())),
            (
                "with_seal_and_unknown_fields",
                "sealed.mokuro",
                r#"{"version":"0.2.2","volume_uuid":"u-seal","ocr_engine":{"id":"hayai-nova","revision":2},"seal":{"v":1,"sha256":"0000"},"extra":[1,{"k":"v"},true,false,null],"pages":[{"img_path":"p000.jpg","unknown":99,"blocks":[{"box":[0,0,1,1],"lines":["一二三"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "without_seal_explicit_chars",
                "chars.mokuro",
                r#"{"version":"0.2.1","chars":4242,"pages":[{"img_path":"p000.jpg","blocks":[{"lines":["あ"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "chars_bigint_and_spine_bigint",
                "bigint.mokuro",
                br#"{"chars":123456789012345678901234567890,"spine_width":999999999999999999999999999999,"pages":[]}"#.to_vec(),
            ),
            (
                "chars_float_and_nonpositive_fallback",
                "chars_fb.mokuro",
                r#"{"chars":12.0,"spine_width":0,"pages":[{"blocks":[{"lines":["あああ"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "chars_negative_and_bool",
                "chars_neg.mokuro",
                r#"{"chars":-5,"spine_width":-1.5,"pages":[{"blocks":[{"lines":["い"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "constants_nan_inf",
                "const.mokuro",
                r#"{"chars":NaN,"spine_width":Infinity,"neg":-Infinity,"pages":[{"img_path":"p000.jpg","blocks":[{"lines":["う"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "spine_nan_and_neg_inf",
                "spine_nan.mokuro",
                br#"{"spine_width":NaN,"other":-Infinity,"pages":[]}"#.to_vec(),
            ),
            (
                "whitespace_uuid_and_padded_uuid",
                "uuid_ws.mokuro",
                "{\"volume_uuid\":\"  \u{3000} \",\"pages\":[]}".as_bytes().to_vec(),
            ),
            (
                "padded_nonempty_uuid",
                "uuid_pad.mokuro",
                br#"{"volume_uuid":" keep-spaces ","pages":[]}"#.to_vec(),
            ),
            (
                "lazy_img_path_only_on_later_page",
                "lazy_path.mokuro",
                r#"{"pages":[null,123,{"img_path":""},{"img_path":42},{"img_path":"p001.jpg","blocks":[{"lines":["漢"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "pages_absent_and_non_array",
                "no_pages.mokuro",
                br#"{"version":"0.2.2"}"#.to_vec(),
            ),
            (
                "pages_null",
                "null_pages.mokuro",
                br#"{"version":"0.2.2","pages":null}"#.to_vec(),
            ),
            (
                "pages_no_img_paths",
                "no_img.mokuro",
                r#"{"pages":[{},{"blocks":[{"lines":["あ",123,null,"い"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "duplicate_keys_every_level_overwrite_to_valid",
                "dup1.mokuro",
                r#"{"volume_uuid":null,"volume_uuid":"win","version":1,"version":"0.3","chars":-1,"chars":77,"spine_width":0,"spine_width":8.5,"pages":"bad","pages":[{"img_path":"","img_path":"p000.jpg","blocks":"bad","blocks":[{"lines":"bad","lines":["あ","い"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "duplicate_keys_every_level_overwrite_to_invalid",
                "dup2.mokuro",
                r#"{"volume_uuid":"lose","volume_uuid":"   ","version":"0.3","version":null,"chars":77,"chars":0,"spine_width":8.5,"spine_width":null,"pages":[{"img_path":"p000.jpg","img_path":null,"blocks":[{"lines":["あああ"],"lines":["い"]}],"blocks":[{"lines":["うう"]}]}]}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "duplicate_pages_replaced_by_non_array",
                "dup_pages.mokuro",
                r#"{"pages":[{"img_path":"p000.jpg","blocks":[{"lines":["あ"]}]}],"pages":42}"#
                    .as_bytes()
                    .to_vec(),
            ),
            (
                "unicode_escapes_and_surrogates",
                "surr.mokuro",
                br#"{"version":"v\u0031","volume_uuid":"id-\ud83d\ude00-\ud800","pages":[{"img_path":"p000.jpg","blocks":[{"lines":["\u3042\u65e5","\ud840\udc00","\ud83d\ude00","\ud800\u3042","\ud800\ud840\udc00","\ud800\n","\ud800\u3044","\udc00","\ud800"]}]}]}"#.to_vec(),
            ),
            (
                "bom_and_trailing_whitespace",
                "bom.mokuro",
                "\u{feff}{\"version\":\"0.2.2\",\"pages\":[]}  \r\n\t".as_bytes().to_vec(),
            ),
            (
                "bom_gz",
                "bom.mokuro.gz",
                gzip_bytes("\u{feff}{\"version\":\"0.2.2\",\"pages\":[{\"img_path\":\"p000.jpg\"}]}".as_bytes()),
            ),
            (
                "double_bom_invalid",
                "bom2.mokuro",
                "\u{feff}\u{feff}{}".as_bytes().to_vec(),
            ),
            ("empty_object", "empty_obj.mokuro", b"{}".to_vec()),
            ("empty_file", "empty.mokuro", b"".to_vec()),
            ("whitespace_only", "ws.mokuro", b"   \n\t ".to_vec()),
            ("root_array", "arr.mokuro", b"[1,2,3]".to_vec()),
            ("root_string", "str.mokuro", b"\"hello\"".to_vec()),
            ("root_null", "null.mokuro", b"null".to_vec()),
            ("trailing_garbage", "extra.mokuro", b"{} extra".to_vec()),
            ("truncated_object", "trunc.mokuro", b"{\"version\":\"0.2".to_vec()),
            ("trailing_comma_arr", "tc_arr.mokuro", b"{\"pages\":[1,]}".to_vec()),
            ("trailing_comma_obj", "tc_obj.mokuro", b"{\"a\":1,}".to_vec()),
            ("bad_escape", "bad_esc.mokuro", br#"{"a":"\x"}"#.to_vec()),
            ("bad_unicode_escape", "bad_u.mokuro", br#"{"a":"\u123g"}"#.to_vec()),
            ("raw_control_char", "ctrl.mokuro", b"{\"a\":\"line1\nline2\"}".to_vec()),
            ("bad_number_dot", "bad_num1.mokuro", b"{\"a\":1.}".to_vec()),
            ("bad_number_exp", "bad_num2.mokuro", b"{\"a\":1e}".to_vec()),
            ("bad_number_leading_zero", "bad_num3.mokuro", b"{\"a\":01}".to_vec()),
            ("non_string_key", "bad_key.mokuro", b"{1:2}".to_vec()),
            ("invalid_utf8_in_ignored", "bad_utf8_1.mokuro", b"{\"x\":\"\xff\"}".to_vec()),
            ("invalid_utf8_in_trailing", "bad_utf8_2.mokuro", b"{} \xff".to_vec()),
            ("depth_512_ok", "d512.mokuro", depth_512.into_bytes()),
            ("depth_513_err", "d513.mokuro", depth_513.into_bytes()),
            (
                "gz_multi_member_with_zero_padding",
                "multi.mokuro.gz",
                {
                    let mut d = gzip_bytes(br#"{"version":"0.2.2","#);
                    d.extend([0, 0]);
                    d.extend(gzip_bytes(
                        r#""pages":[{"img_path":"p000.jpg","blocks":[{"lines":["あ"]}]}]}"#
                            .as_bytes(),
                    ));
                    d.extend([0, 0, 0]);
                    d
                },
            ),
            (
                "gz_trailing_junk_err",
                "gz_junk.mokuro.gz",
                {
                    let mut d = gzip_bytes(b"{}");
                    d.extend([0, 7]);
                    d
                },
            ),
            ("gz_not_gzip_err", "gz_plain.mokuro.gz", b"{}".to_vec()),
            (
                "gz_truncated_err",
                "gz_trunc.mokuro.gz",
                gzip_bytes(br#"{"pages":[]}"#)[..10].to_vec(),
            ),
        ];

        for (idx, (label, filename, bytes)) in cases.drain(..).enumerate() {
            let sidecar_path = dir.path().join(format!("{idx}_{filename}"));
            bunko_store::fs::write(&sidecar_path, &bytes).unwrap();
            let meta = fsutil::stat(&sidecar_path);
            let (streamed, streamed_cache) =
                compile_volume("S", &cbz, Some(&sidecar_path), meta.as_ref());
            let (tree, tree_cache) =
                compile_volume_from_tree("S", &cbz, Some(&sidecar_path), meta.as_ref());
            assert_eq!(streamed_cache, tree_cache, "{label}.cacheable");
            assert_entries_identical(label, &streamed, &tree);

            // `sidecar_sha256` also matches `load_sidecar().sha256`.
            assert_eq!(
                sidecar::sidecar_sha256(&sidecar_path),
                sidecar::load_sidecar(&sidecar_path).sha256,
                "{label}.sidecar_sha256"
            );

            // Unreadable archive (`cacheable == false`) also matches.
            let (s_bad, s_bad_c) =
                compile_volume("S", &bad_cbz, Some(&sidecar_path), meta.as_ref());
            let (t_bad, t_bad_c) =
                compile_volume_from_tree("S", &bad_cbz, Some(&sidecar_path), meta.as_ref());
            assert_eq!(s_bad_c, t_bad_c, "{label}.bad_cbz.cacheable");
            assert_entries_identical(&format!("{label}.bad_cbz"), &s_bad, &t_bad);
        }

        // None sidecar and missing sidecar file.
        let missing = dir.path().join("does_not_exist.mokuro");
        for (label, sc) in [("none", None), ("missing", Some(missing.as_path()))] {
            let (s, sc_ok) = compile_volume("S", &cbz, sc, None);
            let (t, tc_ok) = compile_volume_from_tree("S", &cbz, sc, None);
            assert_eq!(sc_ok, tc_ok, "{label}.cacheable");
            assert_entries_identical(label, &s, &t);
        }
    }
}

#[cfg(test)]
#[path = "compiler_stream_differential.rs"]
mod stream_differential;
