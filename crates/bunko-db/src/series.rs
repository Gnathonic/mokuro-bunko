//! Series facts, the compiled-entry cache, the materialized catalog and community details
//! (spec §11) — the DB layer of the metadata/catalog subsystems.
//!
//! Reproduced: JSON columns are written exactly as 0.5.2's `json.dumps` writes them
//! (`ensure_ascii=False` with `", "`/`": "` separators for facts and entries; the default
//! ASCII form for community tags/genres), so rows are byte-identical whichever build
//! wrote them; corrupt JSON in facts/entries degrades to the empty value; `spine_offset`
//! (NUMERIC) keeps an integer an integer and refuses bools, out-of-range integers and
//! non-finite floats (stored NULL); cache hits need exact size, mtime (float equality)
//! and sidecar key; storing an entry compiled from a `.mokuro` remembers its
//! `volume_uuid` in the same transaction; prunes scan then delete in one transaction.
//!
//! Choice: `list_community_details` falls back to `[]` for corrupt `tags`/`genres` JSON
//! (0.5.2 raised).

use crate::database::Database;
use crate::error::Result;
use crate::identities::{identity_from_entry, upsert_volume_identity};
use crate::pyfmt::{self, JsonStyle};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::borrow::Cow;
use std::collections::HashSet;

/// One series' shareable facts plus its shelf alignment. `series_key` is the
/// caller-folded series identity (`fold_series_title_key`); nothing here re-folds it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SeriesFacts {
    pub series_key: String,
    pub series_title: String,
    pub external_ids: Map<String, Value>,
    pub titles: Map<String, Value>,
    pub synonyms: Vec<Value>,
    pub tag: Option<String>,
    pub unit: Option<String>,
    /// The facts clock that decides merges (stored as given).
    pub facts_updated_at: String,
    /// NUMERIC: an integer stays an integer.
    pub spine_offset: Option<Number>,
    pub volume_offsets: Map<String, Value>,
    pub updated_by: Option<String>,
    /// Row bookkeeping stamp, set by the database on write (ignored on input).
    pub updated_at: String,
}

/// The display-only subset of [`SeriesFacts`] read by `/catalog/api/library`: avoids
/// decoding `external_ids`, `synonyms` and `volume_offsets` on every catalog load.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeriesDisplayFacts {
    pub series_key: String,
    pub titles: Map<String, Value>,
    pub tag: Option<String>,
}

/// One series folder's render-ready catalog entry (`catalog_folders`; filesystem-derived,
/// rebuilt every pass). Case-variant folders (`Kingdom/`, `kingdom/`) share a `series_key`
/// but each keeps its own row (0.5.3).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogSeries {
    pub series_key: String,
    pub folder_name: String,
    pub cover_path: Option<String>,
    pub volume_count: i64,
    pub latest_volume_modified: f64,
    pub total_pages: i64,
    pub total_chars: i64,
    pub missing_pages: i64,
    pub damaged_volumes: i64,
}

/// Server-fetched community details (AniList/MAL) for one series.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommunityDetails {
    pub series_key: String,
    pub score: Option<f64>,
    pub tags: Vec<Value>,
    pub genres: Vec<Value>,
    pub source: String,
    pub fetched_at: String,
}

/// Read a column leniently as row-scoped text: borrows valid UTF-8 SQLite text/blob
/// buffers directly without copying, decodes invalid UTF-8 with U+FFFD, and stringifies
/// numbers identically to [`opt_text`].
fn opt_text_cow<'a>(row: &'a Row<'_>, idx: usize) -> rusqlite::Result<Option<Cow<'a, str>>> {
    Ok(match row.get_ref(idx)? {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(Cow::Owned(i.to_string())),
        ValueRef::Real(f) => Some(Cow::Owned(pyfmt::float_repr(f))),
        ValueRef::Text(t) | ValueRef::Blob(t) => Some(String::from_utf8_lossy(t)),
    })
}

/// Read a column leniently as text (numbers stringified, blobs lossily decoded).
pub(crate) fn opt_text(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<String>> {
    Ok(opt_text_cow(row, idx)?.map(Cow::into_owned))
}

fn text(row: &Row<'_>, idx: usize) -> rusqlite::Result<String> {
    Ok(opt_text(row, idx)?.unwrap_or_default())
}

/// `_load_json_object(raw, {})`: a JSON object, else (missing, corrupt, other type) `{}`.
pub(crate) fn load_json_object(raw: Option<&str>) -> Map<String, Value> {
    let Some(raw) = raw else {
        return Map::new();
    };
    if raw.is_empty() || raw == "{}" {
        return Map::new();
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// `_bindable_offset`, applied to what JSON can carry.
fn bindable_offset(n: &Option<Number>) -> rusqlite::types::Value {
    use rusqlite::types::Value as Sql;
    match n {
        Some(n) if n.is_i64() => n.as_i64().map_or(Sql::Null, Sql::Integer),
        Some(n) if n.is_u64() => Sql::Null, // beyond i64: SQLite cannot hold it
        Some(n) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map_or(Sql::Null, Sql::Real),
        None => Sql::Null,
    }
}

fn numeric(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<Number>> {
    Ok(match row.get_ref(idx)? {
        ValueRef::Integer(i) => Some(Number::from(i)),
        ValueRef::Real(f) => Number::from_f64(f),
        _ => None,
    })
}

/// `_load_json_object(raw, [])`.
pub(crate) fn load_json_array(raw: Option<&str>) -> Vec<Value> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    if raw.is_empty() || raw == "[]" {
        return Vec::new();
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn facts_from_row(r: &Row<'_>) -> rusqlite::Result<SeriesFacts> {
    Ok(SeriesFacts {
        series_key: text(r, 0)?,
        series_title: text(r, 1)?,
        external_ids: load_json_object(opt_text_cow(r, 2)?.as_deref()),
        titles: load_json_object(opt_text_cow(r, 3)?.as_deref()),
        synonyms: load_json_array(opt_text_cow(r, 4)?.as_deref()),
        tag: opt_text(r, 5)?,
        unit: opt_text(r, 6)?,
        facts_updated_at: text(r, 7)?,
        spine_offset: numeric(r, 8)?,
        volume_offsets: load_json_object(opt_text_cow(r, 9)?.as_deref()),
        updated_by: opt_text(r, 10)?,
        updated_at: text(r, 11)?,
    })
}

const SELECT_SERIES_FACTS_ONE: &str = "SELECT series_key, series_title, external_ids, titles, \
    synonyms, tag, unit, facts_updated_at, spine_offset, volume_offsets, updated_by, updated_at \
    FROM series_facts WHERE series_key = ?";
const SELECT_SERIES_FACTS_ALL: &str = "SELECT series_key, series_title, external_ids, titles, \
    synonyms, tag, unit, facts_updated_at, spine_offset, volume_offsets, updated_by, updated_at \
    FROM series_facts";

fn unicode_json_map(m: &Map<String, Value>) -> String {
    let mut out = String::from("{");
    for (i, (k, v)) in m.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        pyfmt::write_str(&mut out, k, false);
        out.push_str(": ");
        pyfmt::write_value(&mut out, v, JsonStyle::DEFAULT_UNICODE);
    }
    out.push('}');
    out
}

fn ascii_json_list(items: &[Value]) -> String {
    pyfmt::dumps_array(items, JsonStyle::DEFAULT_ASCII)
}

/// How long the community details of a series that left the library are kept for its
/// return, from the first scan that did not find it.
pub const ABSENT_DETAILS_KEPT: std::time::Duration = std::time::Duration::from_secs(30 * 86_400);

/// The provider and id a series' community details come from: AniList, else MAL.
pub fn details_provider(external_ids: &Map<String, Value>) -> Option<(&'static str, i64)> {
    ["anilist", "mal"]
        .into_iter()
        .find_map(|name| Some((name, external_ids.get(name)?.as_i64()?)))
}

/// [`details_provider`] of the stored series `key`; `None` when no such row is stored.
fn linked(conn: &Connection, key: &str) -> Result<Option<Option<(&'static str, i64)>>> {
    let ids: Option<Option<String>> = conn
        .prepare_cached("SELECT external_ids FROM series_facts WHERE series_key = ?")?
        .query_row([key], |r| opt_text(r, 0))
        .optional()?;
    Ok(ids.map(|ids| details_provider(&load_json_object(ids.as_deref()))))
}

fn upsert_community(conn: &Connection, row: &CommunityDetails) -> Result<()> {
    conn.execute(
        "INSERT INTO community_details (series_key, score, tags, genres, source, fetched_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT(series_key) DO UPDATE SET \
         score = excluded.score, \
         tags = excluded.tags, \
         genres = excluded.genres, \
         source = excluded.source, \
         fetched_at = excluded.fetched_at",
        params![
            row.series_key,
            row.score,
            ascii_json_list(&row.tags),
            ascii_json_list(&row.genres),
            row.source,
            row.fetched_at
        ],
    )?;
    Ok(())
}

impl Database {
    /// Stored facts for one series key.
    pub fn get_series_facts(&self, series_key: &str) -> Result<Option<SeriesFacts>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached(SELECT_SERIES_FACTS_ONE)?
                .query_row([series_key], facts_from_row)
                .optional()?)
        })
    }

    /// Every stored series, including ones whose folder is gone.
    pub fn list_series_facts(&self) -> Result<Vec<SeriesFacts>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached(SELECT_SERIES_FACTS_ALL)?
                .query_map([], facts_from_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Only the display fields (`series_key`, `titles`, `tag`) of every stored series, for
    /// `/catalog/api/library`.
    pub fn list_series_display_facts(&self) -> Result<Vec<SeriesDisplayFacts>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached("SELECT series_key, titles, tag FROM series_facts")?
                .query_map([], |r| {
                    Ok(SeriesDisplayFacts {
                        series_key: text(r, 0)?,
                        titles: load_json_object(opt_text_cow(r, 1)?.as_deref()),
                        tag: opt_text(r, 2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Insert or replace one series' facts and shelf alignment (`updated_at` = now).
    pub fn put_series_facts(&self, row: &SeriesFacts) -> Result<()> {
        let synonyms = pyfmt::dumps_array(&row.synonyms, JsonStyle::DEFAULT_UNICODE);
        self.write(|conn| {
            // The rating and tags kept for the series are its old id's: in the same
            // transaction, so that they are gone whatever becomes of the fetch.
            if linked(conn, &row.series_key)?
                .is_some_and(|before| before != details_provider(&row.external_ids))
            {
                conn.prepare_cached("DELETE FROM community_details WHERE series_key = ?")?
                    .execute([&row.series_key])?;
            }
            conn.prepare_cached(
                "INSERT INTO series_facts (series_key, series_title, external_ids, titles, \
                 synonyms, tag, unit, facts_updated_at, spine_offset, volume_offsets, \
                 updated_by, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now')) \
                 ON CONFLICT(series_key) DO UPDATE SET \
                 series_title = excluded.series_title, \
                 external_ids = excluded.external_ids, \
                 titles = excluded.titles, \
                 synonyms = excluded.synonyms, \
                 tag = excluded.tag, \
                 unit = excluded.unit, \
                 facts_updated_at = excluded.facts_updated_at, \
                 spine_offset = excluded.spine_offset, \
                 volume_offsets = excluded.volume_offsets, \
                 updated_by = excluded.updated_by, \
                 updated_at = datetime('now')",
            )?
            .execute(params![
                row.series_key,
                row.series_title,
                unicode_json_map(&row.external_ids),
                unicode_json_map(&row.titles),
                synonyms,
                row.tag,
                row.unit,
                row.facts_updated_at,
                bindable_offset(&row.spine_offset),
                unicode_json_map(&row.volume_offsets),
                row.updated_by,
            ])?;
            Ok(())
        })
    }

    /// A previously compiled volume entry, if its sources' stat is unchanged (exact size,
    /// exact float mtime, same sidecar key) and it is a non-empty object.
    pub fn get_cached_volume_entry(
        &self,
        volume_key: &str,
        cbz_size: i64,
        cbz_mtime: f64,
        sidecar_key: &str,
    ) -> Result<Option<Map<String, Value>>> {
        let row: Option<(i64, f64, String, Option<String>)> = self.read(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT cbz_size, cbz_mtime, sidecar_key, entry_json FROM series_entry_cache \
                     WHERE volume_key = ?",
                )?
                .query_row([volume_key], |r| {
                    Ok((r.get(0)?, r.get(1)?, text(r, 2)?, opt_text(r, 3)?))
                })
                .optional()?)
        })?;
        let Some((size, mtime, key, entry)) = row else {
            return Ok(None);
        };
        if size != cbz_size || mtime != cbz_mtime || key != sidecar_key {
            return Ok(None);
        }
        let entry = load_json_object(entry.as_deref());
        Ok((!entry.is_empty()).then_some(entry))
    }

    /// The raw cache row `(entry_json, cbz_size, cbz_mtime, sidecar_key)` for callers that
    /// decide validity themselves (bunko-library compares stats with its own rules).
    /// NULL columns come back as `""`, `-1`, `NaN` and `""`, which never validate.
    pub fn cached_volume_entry_row(
        &self,
        volume_key: &str,
    ) -> Result<Option<(String, i64, f64, String)>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT entry_json, cbz_size, cbz_mtime, sidecar_key FROM series_entry_cache \
                     WHERE volume_key = ?",
                )?
                .query_row([volume_key], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, Option<i64>>(1)?.unwrap_or(-1),
                        r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
                        r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    ))
                })
                .optional()?)
        })
    }

    /// Remember a compiled volume entry against its sources' stat; an entry compiled from
    /// a `.mokuro` also keeps its `volume_uuid` (same transaction).
    pub fn put_cached_volume_entry(
        &self,
        volume_key: &str,
        series_key: &str,
        entry: &Map<String, Value>,
        cbz_size: i64,
        cbz_mtime: f64,
        sidecar_key: &str,
    ) -> Result<()> {
        self.put_cached_volume_entry_with(
            volume_key,
            series_key,
            entry,
            (cbz_size, cbz_mtime, sidecar_key),
            true,
        )
    }

    /// [`Self::put_cached_volume_entry`]; the `volume_uuid` is kept only when
    /// `remember_identity` (never for a volume in a frozen case-variant group, whose
    /// records stay as they are until it is merged). `stat`: `(cbz_size, cbz_mtime,
    /// sidecar_key)`.
    pub fn put_cached_volume_entry_with(
        &self,
        volume_key: &str,
        series_key: &str,
        entry: &Map<String, Value>,
        stat: (i64, f64, &str),
        remember_identity: bool,
    ) -> Result<()> {
        let (cbz_size, cbz_mtime, sidecar_key) = stat;
        let identity = identity_from_entry(entry).filter(|_| remember_identity);
        let entry_json = unicode_json_map(entry);
        self.write(|conn| {
            if let Some(uuid) = &identity {
                upsert_volume_identity(conn, volume_key, uuid)?;
            }
            conn.prepare_cached(
                "INSERT INTO series_entry_cache (volume_key, series_key, entry_json, cbz_size, \
                 cbz_mtime, sidecar_key, computed_at) VALUES (?, ?, ?, ?, ?, ?, datetime('now')) \
                 ON CONFLICT(volume_key) DO UPDATE SET \
                 series_key = excluded.series_key, \
                 entry_json = excluded.entry_json, \
                 cbz_size = excluded.cbz_size, \
                 cbz_mtime = excluded.cbz_mtime, \
                 sidecar_key = excluded.sidecar_key, \
                 computed_at = datetime('now')",
            )?
            .execute(params![
                volume_key,
                series_key,
                entry_json,
                cbz_size,
                cbz_mtime,
                sidecar_key
            ])?;
            Ok(())
        })
    }

    /// Drop cache rows for volumes not in `keep`; how many.
    pub fn prune_series_entry_cache(&self, keep: &HashSet<String>) -> Result<usize> {
        self.prune_keyed("series_entry_cache", "volume_key", keep)
    }

    /// Insert or replace one series folder's catalog entry (`scanned_at` = now), keyed by
    /// `folder_name` (0.5.3 `catalog_folders`).
    pub fn upsert_catalog_series(&self, row: &CatalogSeries) -> Result<()> {
        self.write(|conn| {
            conn.prepare_cached(
                "INSERT INTO catalog_folders (series_key, folder_name, cover_path, volume_count, \
                 latest_volume_modified, total_pages, total_chars, missing_pages, \
                 damaged_volumes, scanned_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now')) \
                 ON CONFLICT(folder_name) DO UPDATE SET \
                 series_key = excluded.series_key, \
                 cover_path = excluded.cover_path, \
                 volume_count = excluded.volume_count, \
                 latest_volume_modified = excluded.latest_volume_modified, \
                 total_pages = excluded.total_pages, \
                 total_chars = excluded.total_chars, \
                 missing_pages = excluded.missing_pages, \
                 damaged_volumes = excluded.damaged_volumes, \
                 scanned_at = excluded.scanned_at",
            )?
            .execute(params![
                row.series_key,
                row.folder_name,
                row.cover_path,
                row.volume_count,
                row.latest_volume_modified,
                row.total_pages,
                row.total_chars,
                row.missing_pages,
                row.damaged_volumes
            ])?;
            Ok(())
        })
    }

    /// Every catalog row, ordered by folder name.
    pub fn list_catalog_series(&self) -> Result<Vec<CatalogSeries>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT series_key, folder_name, cover_path, volume_count, \
                     latest_volume_modified, total_pages, total_chars, missing_pages, \
                     damaged_volumes FROM catalog_folders ORDER BY folder_name",
                )?
                .query_map([], |r| {
                    Ok(CatalogSeries {
                        series_key: text(r, 0)?,
                        folder_name: text(r, 1)?,
                        cover_path: opt_text(r, 2)?,
                        volume_count: r.get(3)?,
                        latest_volume_modified: r.get(4)?,
                        total_pages: r.get(5)?,
                        total_chars: r.get(6)?,
                        missing_pages: r.get(7)?,
                        damaged_volumes: r.get(8)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Drop catalog rows for folders whose name is not in `keep`; how many.
    pub fn prune_catalog_series(&self, keep: &HashSet<String>) -> Result<usize> {
        self.prune_keyed("catalog_folders", "folder_name", keep)
    }

    fn prune_keyed(&self, table: &str, key: &str, keep: &HashSet<String>) -> Result<usize> {
        self.write(|conn| {
            let mut stale = Vec::new();
            {
                let mut stmt = conn.prepare(&format!("SELECT {key} FROM {table}"))?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    if let ValueRef::Text(b) = r.get_ref(0)?
                        && let Ok(s) = std::str::from_utf8(b)
                    {
                        if !keep.contains(s) {
                            stale.push(s.to_string());
                        }
                    } else {
                        let k = text(r, 0)?;
                        if !keep.contains(&k) {
                            stale.push(k);
                        }
                    }
                }
            }
            if stale.is_empty() {
                return Ok(0);
            }
            let mut delete = conn.prepare(&format!("DELETE FROM {table} WHERE {key} = ?"))?;
            for k in &stale {
                delete.execute([k])?;
            }
            Ok(stale.len())
        })
    }

    /// Insert or replace one series' community details.
    pub fn upsert_community_details(&self, row: &CommunityDetails) -> Result<()> {
        self.write(|conn| upsert_community(conn, row))
    }

    /// Store what the provider `row.source` answered for its id `id`, unless the series
    /// has been linked elsewhere since it was asked: details belong to a provider and id
    /// ([`details_provider`]). Whether it was stored.
    pub fn put_community_answer(&self, row: &CommunityDetails, id: i64) -> Result<bool> {
        self.write(|conn| {
            let current = linked(conn, &row.series_key)?;
            if current.flatten() != Some((row.source.as_str(), id)) {
                return Ok(false);
            }
            upsert_community(conn, row)?;
            Ok(true)
        })
    }

    /// The provider `source` has nothing for its id `id`, which this series is linked to:
    /// remember that it was asked at `fetched_at`, keeping what an earlier answer for the
    /// same id gave. Nothing when the series has been linked elsewhere since.
    pub fn touch_community_details(
        &self,
        series_key: &str,
        source: &str,
        id: i64,
        fetched_at: &str,
    ) -> Result<bool> {
        self.write(|conn| {
            if linked(conn, series_key)?.flatten() != Some((source, id)) {
                return Ok(false);
            }
            // `put_series_facts` dropped the details of any other id. A database from
            // before it did may still hold another provider's.
            conn.execute(
                "INSERT INTO community_details (series_key, score, tags, genres, source, fetched_at) \
                 VALUES (?, NULL, '[]', '[]', ?, ?) \
                 ON CONFLICT(series_key) DO UPDATE SET \
                 score = CASE WHEN source = excluded.source THEN score END, \
                 tags = CASE WHEN source = excluded.source THEN tags ELSE excluded.tags END, \
                 genres = CASE WHEN source = excluded.source THEN genres ELSE excluded.genres END, \
                 source = excluded.source, \
                 fetched_at = excluded.fetched_at",
                params![series_key, source, fetched_at],
            )?;
            Ok(true)
        })
    }

    /// Follow which series with community details are gone from the library, after a scan
    /// that saw all of it but the series in `unsure`. `now`: seconds since 1970. The first
    /// scan without a catalog folder starts the clock, a folder that is back clears it,
    /// and details gone for [`ABSENT_DETAILS_KEPT`] are dropped (they can be fetched
    /// again; `series_facts` stays). Returns how many were dropped.
    pub fn track_community_absence(&self, now: f64, unsure: &HashSet<String>) -> Result<usize> {
        self.write(|conn| {
            conn.execute(
                "UPDATE community_details SET absent_since = NULL \
                 WHERE absent_since IS NOT NULL AND series_key IN \
                 (SELECT series_key FROM catalog_folders)",
                [],
            )?;
            let gone: Vec<(String, Option<f64>)> = conn
                .prepare_cached(
                    "SELECT series_key, absent_since FROM community_details \
                     WHERE NOT EXISTS (SELECT 1 FROM catalog_folders AS f \
                     WHERE f.series_key = community_details.series_key)",
                )?
                .query_map([], |r| Ok((text(r, 0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut dropped = 0;
            for (key, since) in gone {
                if unsure.contains(&key) {
                    continue;
                }
                match since {
                    // One in the future: the clock was set back.
                    Some(since) if since <= now => {
                        if now - since >= ABSENT_DETAILS_KEPT.as_secs_f64() {
                            dropped += conn.execute(
                                "DELETE FROM community_details WHERE series_key = ?",
                                [&key],
                            )?;
                        }
                    }
                    _ => {
                        conn.execute(
                            "UPDATE community_details SET absent_since = ? WHERE series_key = ?",
                            params![now, key],
                        )?;
                    }
                }
            }
            Ok(dropped)
        })
    }

    /// The series keys that have a catalog folder.
    pub fn list_catalog_series_keys(&self) -> Result<HashSet<String>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached("SELECT DISTINCT series_key FROM catalog_folders")?
                .query_map([], |r| text(r, 0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Every community row.
    pub fn list_community_details(&self) -> Result<Vec<CommunityDetails>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT series_key, score, tags, genres, source, fetched_at FROM community_details",
                )?
                .query_map([], |r| {
                    Ok(CommunityDetails {
                        series_key: text(r, 0)?,
                        score: r.get(1)?,
                        tags: load_json_array(opt_text_cow(r, 2)?.as_deref()),
                        genres: load_json_array(opt_text_cow(r, 3)?.as_deref()),
                        source: text(r, 4)?,
                        fetched_at: text(r, 5)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_db;
    use serde_json::json;

    /// An answer that comes back after the series was linked elsewhere is not stored: it
    /// would pass for the new id's for a week.
    #[test]
    fn an_answer_for_an_id_the_series_no_longer_has_is_not_stored() {
        let (_dir, db) = temp_db();
        let link = |ids: Value| {
            let mut row = facts("k", None);
            row.external_ids = ids.as_object().unwrap().clone();
            db.put_series_facts(&row).unwrap();
        };
        let answer = |score: f64| CommunityDetails {
            series_key: "k".into(),
            score: Some(score),
            source: "anilist".into(),
            fetched_at: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        };
        link(json!({"anilist": 1}));
        assert!(db.put_community_answer(&answer(10.0), 1).unwrap());
        link(json!({"anilist": 2}));
        assert!(db.list_community_details().unwrap().is_empty());
        assert!(!db.put_community_answer(&answer(10.0), 1).unwrap());
        assert!(!db.touch_community_details("k", "anilist", 1, "x").unwrap());
        assert!(db.list_community_details().unwrap().is_empty());
        assert!(db.put_community_answer(&answer(20.0), 2).unwrap());
        // The same id again, and another title: the details stay.
        link(json!({"mal": 7, "anilist": 2}));
        assert_eq!(db.list_community_details().unwrap()[0].score, Some(20.0));
    }

    /// A 0.8 beta's database has no `absent_since`: opening it adds the column and keeps
    /// the rows, whose absence counts from the first scan after that.
    #[test]
    fn a_beta_database_learns_to_track_absence_in_place() {
        let (dir, db) = temp_db();
        db.upsert_community_details(&CommunityDetails {
            series_key: "k".into(),
            score: Some(5.0),
            source: "anilist".into(),
            fetched_at: "2020-01-01T00:00:00Z".into(),
            ..Default::default()
        })
        .unwrap();
        let path = db.path().to_path_buf();
        db.with_writer_connection(|c| {
            c.execute("ALTER TABLE community_details DROP COLUMN absent_since", [])
                .unwrap()
        });
        drop(db);
        let db = Database::open(&path).unwrap();
        let nobody = HashSet::new();
        let unsure = HashSet::from(["k".to_string()]);
        let days = |n: f64| 1_800_000_000.0 + n * 86_400.0;
        assert_eq!(db.track_community_absence(days(0.0), &nobody).unwrap(), 0);
        assert_eq!(db.track_community_absence(days(29.9), &nobody).unwrap(), 0);
        assert_eq!(db.track_community_absence(days(31.0), &unsure).unwrap(), 0);
        assert_eq!(db.list_community_details().unwrap()[0].score, Some(5.0));
        assert_eq!(db.track_community_absence(days(31.0), &nobody).unwrap(), 1);
        assert!(db.list_community_details().unwrap().is_empty());
        drop(dir);
    }

    /// A facts column holding bytes that are not UTF-8 reads as before: decoded with
    /// U+FFFD in their place, then parsed (it never reads as an empty object or list).
    #[test]
    fn a_facts_column_that_is_not_utf8_reads_with_replacement_characters() {
        let (_dir, db) = temp_db();
        db.put_series_facts(&facts("k", None)).unwrap();
        db.write(|c| {
            // {"ja": "<FF>"} and ["<FF>"], as text and as a blob.
            c.execute(
                "UPDATE series_facts SET titles = CAST(X'7B226A61223A2022FF227D' AS TEXT), \
                 synonyms = X'5B22FF225D'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let got = db.get_series_facts("k").unwrap().unwrap();
        assert_eq!(got.titles["ja"], "\u{FFFD}");
        assert_eq!(got.synonyms, vec![json!("\u{FFFD}")]);
        let listed = db.list_series_facts().unwrap();
        assert_eq!(listed[0].titles, got.titles);
        let display = db.list_series_display_facts().unwrap();
        assert_eq!(display[0].titles, got.titles);
    }

    /// S16: borrowed row decoding preserves lossy UTF-8 replacement, NULL, numeric,
    /// empty, malformed, wrong-shaped values and insertion order across display facts,
    /// full facts and community tags/genres.
    #[test]
    fn borrowed_json_columns_preserve_lossy_and_edge_cases() {
        let (_dir, db) = temp_db();
        db.put_series_facts(&facts("order", None)).unwrap();
        db.put_series_facts(&facts("bad", None)).unwrap();
        db.put_series_facts(&facts("empty", None)).unwrap();
        db.write(|c| {
            // Preserve key insertion order (`z` before `a`).
            c.execute(
                "UPDATE series_facts SET titles = '{\"z\": \"last\", \"a\": \"first\"}' \
                 WHERE series_key = 'order'",
                [],
            )?;
            // Wrong shapes, numeric, and malformed text across JSON columns.
            c.execute(
                "UPDATE series_facts SET external_ids = '[]', titles = 42, \
                 synonyms = '{\"not\": \"array\"}', volume_offsets = 'not json' \
                 WHERE series_key = 'bad'",
                [],
            )?;
            c.execute(
                "UPDATE series_facts SET external_ids = '{}', titles = '', \
                 synonyms = '[]', volume_offsets = 3.5 WHERE series_key = 'empty'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let order = db.get_series_facts("order").unwrap().unwrap();
        let order_keys: Vec<&str> = order.titles.keys().map(String::as_str).collect();
        assert_eq!(order_keys, ["z", "a"]);
        let display: std::collections::HashMap<_, _> = db
            .list_series_display_facts()
            .unwrap()
            .into_iter()
            .map(|d| (d.series_key, d.titles))
            .collect();
        let display_keys: Vec<&str> = display["order"].keys().map(String::as_str).collect();
        assert_eq!(display_keys, ["z", "a"]);
        assert!(display["bad"].is_empty());
        assert!(display["empty"].is_empty());

        let bad = db.get_series_facts("bad").unwrap().unwrap();
        assert!(bad.external_ids.is_empty());
        assert!(bad.titles.is_empty());
        assert!(bad.synonyms.is_empty());
        assert!(bad.volume_offsets.is_empty());

        let empty = db.get_series_facts("empty").unwrap().unwrap();
        assert!(empty.external_ids.is_empty());
        assert!(empty.titles.is_empty());
        assert!(empty.synonyms.is_empty());
        assert!(empty.volume_offsets.is_empty());

        // Direct row-helper check for NULL, integer, float, valid UTF-8, and invalid UTF-8.
        db.read(|conn| {
            conn.query_row(
                "SELECT NULL, 42, 1.5, '{\"a\": 1}', X'5B22FF225D'",
                [],
                |r| {
                    assert_eq!(opt_text_cow(r, 0)?, None);
                    assert_eq!(opt_text_cow(r, 1)?.as_deref(), Some("42"));
                    assert_eq!(opt_text_cow(r, 2)?.as_deref(), Some("1.5"));
                    assert!(matches!(
                        opt_text_cow(r, 3)?,
                        Some(Cow::Borrowed("{\"a\": 1}"))
                    ));
                    assert_eq!(opt_text_cow(r, 4)?.as_deref(), Some("[\"\u{FFFD}\"]"));
                    assert!(load_json_object(opt_text_cow(r, 0)?.as_deref()).is_empty());
                    assert!(load_json_array(opt_text_cow(r, 0)?.as_deref()).is_empty());
                    Ok(())
                },
            )?;
            Ok(())
        })
        .unwrap();

        // Community details: non-UTF-8 text & blob, empty, wrong-shaped, and numeric.
        for key in ["c_utf8", "c_bad", "c_empty"] {
            db.upsert_community_details(&CommunityDetails {
                series_key: key.into(),
                score: Some(7.5),
                tags: vec![],
                genres: vec![],
                source: "anilist".into(),
                fetched_at: "2026-10-01T00:00:00Z".into(),
            })
            .unwrap();
        }
        db.write(|c| {
            c.execute(
                "UPDATE community_details SET tags = CAST(X'5B2261FF62225D' AS TEXT), \
                 genres = X'5B22FF225D' WHERE series_key = 'c_utf8'",
                [],
            )?;
            c.execute(
                "UPDATE community_details SET tags = '{}', genres = 123 \
                 WHERE series_key = 'c_bad'",
                [],
            )?;
            c.execute(
                "UPDATE community_details SET tags = '[]', genres = '' \
                 WHERE series_key = 'c_empty'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let comm: std::collections::HashMap<_, _> = db
            .list_community_details()
            .unwrap()
            .into_iter()
            .map(|c| (c.series_key.clone(), c))
            .collect();
        assert_eq!(comm["c_utf8"].tags, vec![json!("a\u{FFFD}b")]);
        assert_eq!(comm["c_utf8"].genres, vec![json!("\u{FFFD}")]);
        assert!(comm["c_bad"].tags.is_empty());
        assert!(comm["c_bad"].genres.is_empty());
        assert!(comm["c_empty"].tags.is_empty());
        assert!(comm["c_empty"].genres.is_empty());
    }

    fn facts(key: &str, offset: Option<Number>) -> SeriesFacts {
        SeriesFacts {
            series_key: key.into(),
            series_title: "Dr. ストーン".into(),
            external_ids: json!({"anilist": 123}).as_object().unwrap().clone(),
            titles: json!({"ja": "ドクターストーン", "en": "Dr. \"Stone\""})
                .as_object()
                .unwrap()
                .clone(),
            synonyms: vec![json!("DS"), json!("\u{1F600}")],
            tag: Some("shounen".into()),
            unit: None,
            facts_updated_at: "1970-01-01T00:00:00.000Z".into(),
            spine_offset: offset,
            volume_offsets: json!({"V1.cbz": 2.5, "V2.cbz": -40})
                .as_object()
                .unwrap()
                .clone(),
            updated_by: Some("alice".into()),
            updated_at: String::new(),
        }
    }

    #[test]
    fn series_facts_round_trip_python_spelling() {
        let (_dir, db) = temp_db();
        db.put_series_facts(&facts("dr. ストーン", Some(Number::from(-40))))
            .unwrap();
        let got = db.get_series_facts("dr. ストーン").unwrap().unwrap();
        assert_eq!(got.spine_offset, Some(Number::from(-40)));
        assert!(
            got.spine_offset.as_ref().unwrap().is_i64(),
            "NUMERIC keeps -40 an integer"
        );
        assert_eq!(got.titles["ja"], "ドクターストーン");
        assert_eq!(got.updated_at.len(), 19);
        let (titles, synonyms, offsets): (String, String, String) = db
            .with_writer_connection(|c| {
                c.query_row(
                    "SELECT titles, synonyms, volume_offsets FROM series_facts",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
            })
            .unwrap();
        // Insertion order (serde_json preserve_order), as Python's dict keeps it.
        assert_eq!(
            titles,
            "{\"ja\": \"ドクターストーン\", \"en\": \"Dr. \\\"Stone\\\"\"}"
        );
        assert_eq!(synonyms, "[\"DS\", \"\u{1F600}\"]");
        assert_eq!(offsets, "{\"V1.cbz\": 2.5, \"V2.cbz\": -40}");
        db.put_series_facts(&facts("k2", Number::from_f64(8.0)))
            .unwrap();
        assert_eq!(
            db.get_series_facts("k2").unwrap().unwrap().spine_offset,
            Some(Number::from(8))
        );
        db.put_series_facts(&facts("k3", Some(Number::from(u64::MAX))))
            .unwrap();
        assert_eq!(
            db.get_series_facts("k3").unwrap().unwrap().spine_offset,
            None
        );
        assert_eq!(db.list_series_facts().unwrap().len(), 3);
        db.with_writer_connection(|c| {
            c.execute(
                "UPDATE series_facts SET titles = 'nope', synonyms = '{}'",
                [],
            )
        })
        .unwrap();
        let got = db.get_series_facts("k2").unwrap().unwrap();
        assert!(
            got.titles.is_empty() && got.synonyms.is_empty(),
            "corrupt JSON degrades"
        );
    }

    /// S17: writing borrowed `synonyms` through `pyfmt::dumps_array` stores the exact
    /// same bytes as `pyfmt::dumps(&Value::Array(synonyms.clone()), DEFAULT_UNICODE)`
    /// across empty arrays, nested maps, control characters, floats, and Unicode.
    #[test]
    fn borrowed_synonyms_match_dumps_byte_for_byte() {
        let (_dir, db) = temp_db();
        let cases: Vec<Vec<Value>> = vec![
            vec![],
            vec![json!("plain"), json!("\u{1F600}"), json!("日本")],
            vec![
                json!({"nested": [1, 2.0, 1e-5, true, null, "a\nb\t\u{0007}\"\\"]}),
                json!([{"z": 0.0, "a": -42}, []]),
                json!(1e20),
            ],
        ];
        for (i, synonyms) in cases.iter().enumerate() {
            let expected =
                pyfmt::dumps(&Value::Array(synonyms.clone()), JsonStyle::DEFAULT_UNICODE);
            assert_eq!(
                pyfmt::dumps_array(synonyms, JsonStyle::DEFAULT_UNICODE),
                expected
            );
            assert_eq!(
                pyfmt::dumps_array(synonyms, JsonStyle::DEFAULT_ASCII),
                pyfmt::dumps(&Value::Array(synonyms.clone()), JsonStyle::DEFAULT_ASCII)
            );
            assert_eq!(
                pyfmt::dumps_array(synonyms, JsonStyle::COMPACT_ASCII),
                pyfmt::dumps(&Value::Array(synonyms.clone()), JsonStyle::COMPACT_ASCII)
            );
            let mut row = facts(&format!("syn_{i}"), None);
            row.synonyms = synonyms.clone();
            db.put_series_facts(&row).unwrap();
            let stored: String = db
                .with_writer_connection(|c| {
                    c.query_row(
                        "SELECT synonyms FROM series_facts WHERE series_key = ?",
                        [&row.series_key],
                        |r| r.get(0),
                    )
                })
                .unwrap();
            assert_eq!(stored, expected, "case {i}");
        }
    }

    #[test]
    fn entry_cache() {
        let (_dir, db) = temp_db();
        let entry = json!({"volume_uuid": "u1", "mokuro_sha256": "abc", "title": "V1 é"});
        let entry = entry.as_object().unwrap();
        db.put_cached_volume_entry("S/V1.cbz", "s", entry, 100, 1.5, "k")
            .unwrap();
        assert_eq!(
            db.get_cached_volume_entry("S/V1.cbz", 100, 1.5, "k")
                .unwrap()
                .as_ref(),
            Some(entry)
        );
        assert!(
            db.get_cached_volume_entry("S/V1.cbz", 101, 1.5, "k")
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_cached_volume_entry("S/V1.cbz", 100, 1.5000001, "k")
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_cached_volume_entry("S/V1.cbz", 100, 1.5, "j")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.remembered_volume_uuid("S/V1.cbz").unwrap().as_deref(),
            Some("u1")
        );
        let image_only = json!({"volume_uuid": "u2"});
        db.put_cached_volume_entry("S/V2.cbz", "s", image_only.as_object().unwrap(), 1, 2.0, "")
            .unwrap();
        assert_eq!(db.remembered_volume_uuid("S/V2.cbz").unwrap(), None);
        db.put_cached_volume_entry("S/V3.cbz", "s", &Map::new(), 1, 2.0, "")
            .unwrap();
        assert!(
            db.get_cached_volume_entry("S/V3.cbz", 1, 2.0, "")
                .unwrap()
                .is_none(),
            "{{}} is a miss"
        );
        let keep: HashSet<String> = ["S/V1.cbz".to_string()].into();
        assert_eq!(db.prune_series_entry_cache(&keep).unwrap(), 2);
        assert!(
            db.get_cached_volume_entry("S/V1.cbz", 100, 1.5, "k")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn catalog_and_community() {
        let (_dir, db) = temp_db();
        for (key, folder) in [("b", "Beta"), ("a", "Alpha")] {
            db.upsert_catalog_series(&CatalogSeries {
                series_key: key.into(),
                folder_name: folder.into(),
                cover_path: None,
                volume_count: 3,
                latest_volume_modified: 1700000000.25,
                total_pages: 600,
                total_chars: 12345,
                missing_pages: 1,
                damaged_volumes: 1,
            })
            .unwrap();
        }
        let rows = db.list_catalog_series().unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r.folder_name.as_str())
                .collect::<Vec<_>>(),
            ["Alpha", "Beta"]
        );
        assert_eq!(rows[0].latest_volume_modified, 1700000000.25);
        assert_eq!(
            db.prune_catalog_series(&HashSet::from(["Alpha".to_string()]))
                .unwrap(),
            1
        );
        db.upsert_community_details(&CommunityDetails {
            series_key: "a".into(),
            score: Some(8.5),
            tags: vec![json!("Time Skip"), json!("日本")],
            genres: vec![],
            source: "anilist".into(),
            fetched_at: "2026-10-01T00:00:00Z".into(),
        })
        .unwrap();
        let tags: String = db
            .with_writer_connection(|c| {
                c.query_row("SELECT tags FROM community_details", [], |r| r.get(0))
            })
            .unwrap();
        assert_eq!(tags, "[\"Time Skip\", \"\\u65e5\\u672c\"]");
        let got = db.list_community_details().unwrap();
        assert_eq!(got[0].tags[1], "日本");
        assert_eq!(got[0].score, Some(8.5));
    }
}
