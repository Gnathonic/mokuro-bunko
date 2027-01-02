//! `volume_identities` (spec §10.4): the `volume_uuid` each archive's primary `.mokuro`
//! last carried, kept after that file is gone so a primary made again names the same
//! volume (readers' progress knows volumes by that id). Reproduced as 0.5.2, including the
//! write-only-when-changed upsert and exact-prefix folder operations.
//!
//! What a volume is known by goes and moves together: the compiled entry
//! (`series_entry_cache`) of an archive goes with its id. After a move the next compile
//! makes the entry of the new name.

use crate::database::Database;
use crate::error::Result;
use crate::pyfmt::{self, truthy};
use crate::uploads::{normalize_volume_key, sidecar_volumes, slash_prefix_upper};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

/// `_identity_from_entry`: the id a compiled entry published FROM ITS `.mokuro`, else
/// `None` — `volume_uuid` must be a non-blank string, and the entry must come from a
/// parsed sidecar (`mokuro_sha256` truthy, or `mokuro_size` present and `mokuro_version`
/// truthy for entries from before the hash).
pub fn identity_from_entry(entry: &Map<String, Value>) -> Option<String> {
    let Some(Value::String(uuid)) = entry.get("volume_uuid") else {
        return None;
    };
    if pyfmt::strip(uuid).is_empty() {
        return None;
    }
    let has_sha = entry.get("mokuro_sha256").is_some_and(truthy);
    let has_size = entry.get("mokuro_size").is_some_and(|v| !v.is_null());
    let has_version = entry.get("mokuro_version").is_some_and(truthy);
    (has_sha || (has_size && has_version)).then(|| uuid.clone())
}

/// `_upsert_volume_identity`: no write when the uuid is unchanged.
pub(crate) fn upsert_volume_identity(
    conn: &Connection,
    volume_key: &str,
    uuid: &str,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO volume_identities (volume_key, volume_uuid, recorded_at) \
         VALUES (?, ?, datetime('now')) \
         ON CONFLICT(volume_key) DO UPDATE SET \
         volume_uuid = excluded.volume_uuid, \
         recorded_at = excluded.recorded_at \
         WHERE volume_uuid != excluded.volume_uuid",
    )?
    .execute(params![volume_key, uuid])?;
    Ok(())
}

fn head(prefix: &str) -> Option<(String, i64)> {
    let p = prefix.trim_matches('/');
    if p.is_empty() {
        return None;
    }
    let h = format!("{p}/");
    let n = h.chars().count() as i64;
    Some((h, n))
}

/// The key the compile records the archive `key` under: it always writes `.cbz`, however the
/// file spells it (`S/V.CBZ`).
fn compiled_key(key: &str) -> String {
    let stem = bunko_core::sidecar_names::cbz_stem(key);
    stem.map_or_else(|| key.to_string(), |stem| format!("{stem}.cbz"))
}

/// The compiled entry of the archive `key` goes.
fn forget_entry(conn: &Connection, key: &str) -> rusqlite::Result<usize> {
    conn.prepare_cached("DELETE FROM series_entry_cache WHERE volume_key = ?")?
        .execute([compiled_key(key)])
}

/// The compiled entries of the archives from `head` up to `upper` go.
fn forget_entries(conn: &Connection, head: &str, upper: &str) -> rusqlite::Result<usize> {
    conn.prepare_cached("DELETE FROM series_entry_cache WHERE volume_key >= ? AND volume_key < ?")?
        .execute([head, upper])
}

/// [`Database::known_series`]: the first key of all tables, then each time the first one after
/// that key's folder. `0` is the character after `/`. An empty blob, which sorts after every
/// text, stands for "no more".
fn known_series_sql() -> String {
    let first = |from: &str| {
        let tables = [
            "volume_uploads",
            "volume_identities",
            "ocr_sidecars",
            "series_entry_cache",
        ];
        let first = tables
            .map(|table| format!("ifnull((SELECT min(volume_key) FROM {table} {from}), x'')"));
        format!("min({})", first.join(", "))
    };
    let next = first(
        "WHERE volume_key >= CASE instr(at, '/') WHEN 0 THEN at || char(0) \
         ELSE substr(at, 1, instr(at, '/') - 1) || '0' END",
    );
    format!(
        "WITH RECURSIVE keys(at) AS (SELECT {} \
         UNION ALL SELECT {next} FROM keys WHERE at != x'') \
         SELECT substr(at, 1, instr(at, '/') - 1) FROM keys WHERE instr(at, '/') > 1",
        first("")
    )
}

impl Database {
    /// The volumes at or below `rel` (an archive, its sidecar, or a folder) that any table
    /// knows, each with its id. A sidecar can belong to two ([`sidecar_volumes`]).
    pub fn known_volumes(&self, rel: &str) -> Result<Vec<(String, Option<String>)>> {
        const AT_OR_BELOW: &str =
            "WHERE volume_key IN (?1, ?2, ?3) OR (volume_key >= ?4 AND volume_key < ?5)";
        let Some((head, _)) = head(rel) else {
            return Ok(Vec::new());
        };
        let [layer_of, at] = sidecar_volumes(rel).map(Option::unwrap_or_default);
        let upper = slash_prefix_upper(&head);
        self.read(|conn| {
            Ok(conn
                .prepare_cached(&format!(
                    "SELECT k.volume_key, i.volume_uuid FROM ( \
                     SELECT volume_key FROM volume_uploads {AT_OR_BELOW} \
                     UNION SELECT volume_key FROM volume_identities {AT_OR_BELOW} \
                     UNION SELECT volume_key FROM ocr_sidecars {AT_OR_BELOW} \
                     UNION SELECT volume_key FROM series_entry_cache {AT_OR_BELOW}) AS k \
                     LEFT JOIN volume_identities AS i ON i.volume_key = k.volume_key \
                     ORDER BY k.volume_key"
                ))?
                .query_map([&layer_of, &at, &compiled_key(&at), &head, &upper], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The top-level folder of every volume that [`Self::known_volumes`] knows, each spelling
    /// once, by code point. One index lookup per folder and table, however many volumes it has.
    pub fn known_series(&self) -> Result<Vec<String>> {
        self.read(|conn| {
            let mut names = conn
                .prepare_cached(&known_series_sql())?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            names.sort();
            Ok(names)
        })
    }

    /// Every archive recorded with this id.
    pub fn volumes_with_uuid(&self, uuid: &str) -> Result<Vec<String>> {
        self.read(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT volume_key FROM volume_identities WHERE volume_uuid = ? \
                     ORDER BY volume_key",
                )?
                .query_map([uuid], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Keep the id this archive's primary `.mokuro` carries (newest wins). Keyed by the
    /// archive; a sidecar path maps to it.
    pub fn remember_volume_uuid(
        &self,
        library_relative_path: &str,
        volume_uuid: &str,
    ) -> Result<()> {
        self.remember_volume_uuid_if(library_relative_path, volume_uuid, || true)
    }

    /// [`Self::remember_volume_uuid`], unless the volume is gone: only while it `stands`
    /// ([`Self::write_while`]).
    pub fn remember_volume_uuid_if(
        &self,
        library_relative_path: &str,
        volume_uuid: &str,
        stands: impl Fn() -> bool,
    ) -> Result<()> {
        let Some(key) = normalize_volume_key(library_relative_path) else {
            return Ok(());
        };
        if pyfmt::strip(volume_uuid).is_empty() {
            return Ok(());
        }
        self.write_while(stands, |conn| {
            upsert_volume_identity(conn, &key, volume_uuid)
        })
    }

    /// The id this archive's primary last carried.
    pub fn remembered_volume_uuid(&self, library_relative_path: &str) -> Result<Option<String>> {
        let Some(key) = normalize_volume_key(library_relative_path) else {
            return Ok(None);
        };
        self.read(|conn| {
            Ok(conn
                .prepare_cached("SELECT volume_uuid FROM volume_identities WHERE volume_key = ?")?
                .query_row([&key], |r| r.get(0))
                .optional()?)
        })
    }

    /// The archive is gone: a new one starts fresh. Its compiled entry goes too.
    pub fn forget_volume_uuid(&self, library_relative_path: &str) -> Result<()> {
        let Some(key) = normalize_volume_key(library_relative_path) else {
            return Ok(());
        };
        self.forget(|conn| {
            forget_entry(conn, &key)?;
            conn.execute(
                "DELETE FROM volume_identities WHERE volume_key IN (?, ?)",
                [&key, &compiled_key(&key)],
            )?;
            Ok(())
        })
    }

    /// The volumes at or below `rel` go, and a rename can have left the id of one under its
    /// old name. That row goes too when nothing else is known by the name, and `gone(name)`
    /// holds: no archive is listed there. How many. Asked before the ids at `rel` go.
    pub fn forget_former_names(&self, rel: &str, gone: impl Fn(&str) -> bool) -> Result<usize> {
        let Some((head, _)) = head(rel) else {
            return Ok(0);
        };
        let at = normalize_volume_key(rel).unwrap_or_default();
        let upper = slash_prefix_upper(&head);
        self.write(|conn| {
            let names: Vec<String> = conn
                .prepare_cached(
                    "SELECT i.volume_key FROM volume_identities AS i \
                     WHERE i.volume_uuid IN (SELECT volume_uuid FROM volume_identities \
                     WHERE volume_key = ?1 OR (volume_key >= ?2 AND volume_key < ?3)) \
                     AND i.volume_key != ?1 AND NOT (i.volume_key >= ?2 AND i.volume_key < ?3) \
                     AND NOT EXISTS (SELECT 1 FROM volume_uploads WHERE volume_key = i.volume_key) \
                     AND NOT EXISTS (SELECT 1 FROM ocr_sidecars WHERE volume_key = i.volume_key) \
                     AND NOT EXISTS \
                     (SELECT 1 FROM series_entry_cache WHERE volume_key = i.volume_key)",
                )?
                .query_map([&at, &head, &upper], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut forgotten = 0;
            for name in names.iter().filter(|name| gone(name)) {
                forgotten += conn
                    .prepare_cached("DELETE FROM volume_identities WHERE volume_key = ?")?
                    .execute([name])?;
            }
            Ok(forgotten)
        })
    }

    /// Every archive under a folder (exact prefix), the compiled entries too; how many ids.
    pub fn forget_volume_uuids_under_prefix(&self, library_prefix: &str) -> Result<usize> {
        let Some((head, _)) = head(library_prefix) else {
            return Ok(0);
        };
        let upper = slash_prefix_upper(&head);
        self.forget(|conn| {
            forget_entries(conn, &head, &upper)?;
            Ok(conn
                .prepare_cached(
                    "DELETE FROM volume_identities WHERE volume_key >= ? AND volume_key < ?",
                )?
                .execute(params![head, upper])?)
        })
    }

    /// One archive moved: its id follows it (a row already at the new key is replaced),
    /// and the compiled entry of the old name goes. The per-volume form of
    /// [`Database::rename_volume_uuids_under_prefix`].
    pub fn rename_volume_uuid(&self, old_relative: &str, new_relative: &str) -> Result<usize> {
        let (Some(old), Some(new)) = (
            normalize_volume_key(old_relative),
            normalize_volume_key(new_relative),
        ) else {
            return Ok(0);
        };
        if old == new {
            return Ok(0);
        }
        self.forget(|conn| {
            forget_entry(conn, &old)?;
            Ok(conn.execute(
                "UPDATE OR REPLACE volume_identities SET volume_key = ? \
                 WHERE volume_key IN (?, ?)",
                [&new, &old, &compiled_key(&old)],
            )?)
        })
    }

    /// A folder moved: the ids of its archives follow, and the compiled entries of the old
    /// names go.
    pub fn rename_volume_uuids_under_prefix(
        &self,
        old_prefix: &str,
        new_prefix: &str,
    ) -> Result<usize> {
        let (Some((old_head, n)), Some((new_head, _))) = (head(old_prefix), head(new_prefix))
        else {
            return Ok(0);
        };
        if old_head == new_head {
            return Ok(0);
        }
        let upper = slash_prefix_upper(&old_head);
        self.forget(|conn| {
            forget_entries(conn, &old_head, &upper)?;
            Ok(conn
                .prepare_cached(
                    "UPDATE OR REPLACE volume_identities SET volume_key = ? || substr(volume_key, ?) \
                     WHERE volume_key >= ? AND volume_key < ?",
                )?
                .execute(params![new_head, n + 1, old_head, upper])?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_db;
    use serde_json::json;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn identity_rules() {
        assert_eq!(
            identity_from_entry(&obj(json!({"volume_uuid": "u1", "mokuro_sha256": "abc"})))
                .as_deref(),
            Some("u1")
        );
        assert_eq!(
            identity_from_entry(&obj(
                json!({"volume_uuid": "u1", "mokuro_size": 0, "mokuro_version": "0.2"})
            ))
            .as_deref(),
            Some("u1")
        );
        assert!(
            identity_from_entry(&obj(
                json!({"volume_uuid": "u1", "mokuro_size": null, "mokuro_version": "0.2"})
            ))
            .is_none()
        );
        assert!(
            identity_from_entry(&obj(json!({"volume_uuid": "u1", "mokuro_sha256": ""}))).is_none()
        );
        assert!(
            identity_from_entry(&obj(json!({"volume_uuid": "  ", "mokuro_sha256": "x"}))).is_none()
        );
        assert!(
            identity_from_entry(&obj(json!({"volume_uuid": 5, "mokuro_sha256": "x"}))).is_none()
        );
    }

    #[test]
    fn remember_forget_rename() {
        let (_dir, db) = temp_db();
        db.remember_volume_uuid("S/V1.mokuro", "u1").unwrap();
        db.remember_volume_uuid("S/V2.cbz", "u2").unwrap();
        db.remember_volume_uuid("S/V3.cbz", " ").unwrap();
        db.remember_volume_uuid("S/readme.txt", "u9").unwrap();
        assert_eq!(
            db.remembered_volume_uuid("S/V1.cbz").unwrap().as_deref(),
            Some("u1")
        );
        assert_eq!(db.remembered_volume_uuid("S/V3.cbz").unwrap(), None);
        let stamp = |db: &Database| -> String {
            db.with_writer_connection(|c| {
                c.query_row(
                    "SELECT recorded_at FROM volume_identities WHERE volume_key='S/V1.cbz'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap()
        };
        db.with_writer_connection(|c| {
            c.execute("UPDATE volume_identities SET recorded_at = 'old'", [])
        })
        .unwrap();
        db.remember_volume_uuid("S/V1.cbz", "u1").unwrap();
        assert_eq!(stamp(&db), "old", "unchanged uuid: no write");
        db.remember_volume_uuid("S/V1.cbz", "u1b").unwrap();
        assert_ne!(stamp(&db), "old");
        assert_eq!(db.rename_volume_uuids_under_prefix("S", "T").unwrap(), 2);
        assert_eq!(
            db.remembered_volume_uuid("T/V2.cbz").unwrap().as_deref(),
            Some("u2")
        );
        db.forget_volume_uuid("T/V2.webp").unwrap();
        assert_eq!(db.remembered_volume_uuid("T/V2.cbz").unwrap(), None);
        assert_eq!(db.forget_volume_uuids_under_prefix("/T/").unwrap(), 1);
    }

    #[test]
    fn one_volume_renames() {
        let (_dir, db) = temp_db();
        db.remember_volume_uuid("kingdom/V1.cbz", "u1").unwrap();
        db.remember_volume_uuid("kingdom/V2.cbz", "u2").unwrap();
        assert_eq!(
            db.rename_volume_uuid("kingdom/V1.mokuro", "Kingdom/V1.cbz")
                .unwrap(),
            1
        );
        assert_eq!(
            db.remembered_volume_uuid("Kingdom/V1.cbz")
                .unwrap()
                .as_deref(),
            Some("u1")
        );
        assert_eq!(db.remembered_volume_uuid("kingdom/V1.cbz").unwrap(), None);
        assert_eq!(
            db.remembered_volume_uuid("kingdom/V2.cbz")
                .unwrap()
                .as_deref(),
            Some("u2")
        );
        assert_eq!(db.rename_volume_uuid("x.txt", "y.cbz").unwrap(), 0);
    }

    fn keys(rows: Vec<(String, Option<String>)>) -> Vec<String> {
        rows.into_iter().map(|(key, _)| key).collect()
    }

    fn entry(db: &Database, key: &str, uuid: Option<&str>) {
        let entry = json!({"volume_uuid": uuid, "mokuro_sha256": uuid.map(|_| "abc")});
        db.put_cached_volume_entry(key, "s", &obj(entry), 1, 2.0, "")
            .unwrap();
    }

    fn ocr_row(db: &Database, sidecar: &str, volume: &str) {
        db.record_ocr_sidecar(&crate::OcrSidecar {
            sidecar_path: sidecar.into(),
            volume_key: volume.into(),
            generation_id: "g".into(),
            generation_name: "G".into(),
            machine: "local".into(),
            ..Default::default()
        })
        .unwrap();
    }

    /// Each table alone makes a volume known, and only the volumes at or below the path
    /// count: not those of a series whose name begins alike, nor those a pattern would match.
    #[test]
    fn known_volumes_come_from_every_table() {
        let (_dir, db) = temp_db();
        db.record_volume_upload("Ser_A 100%/upload.cbz", "alice")
            .unwrap();
        db.remember_volume_uuid("Ser_A 100%/id.cbz", "u1").unwrap();
        ocr_row(&db, "Ser_A 100%/ocr.mokuro", "Ser_A 100%/ocr.cbz");
        entry(&db, "Ser_A 100%/entry.cbz", None);
        entry(&db, "Ser_A 100%/below/deep.cbz", Some("u2"));
        for other in ["Ser_A 100%2", "SerXA 100%", "Ser_A 100", "ser_a 100%"] {
            entry(&db, &format!("{other}/entry.cbz"), Some("u3"));
        }
        db.record_volume_upload("loose.cbz", "alice").unwrap();

        assert_eq!(
            db.known_series().unwrap(),
            [
                "SerXA 100%",
                "Ser_A 100",
                "Ser_A 100%",
                "Ser_A 100%2",
                "ser_a 100%"
            ]
        );
        let id = |u: &str| Some(u.to_string());
        let below = [
            ("Ser_A 100%/below/deep.cbz".to_string(), id("u2")),
            ("Ser_A 100%/entry.cbz".to_string(), None),
            ("Ser_A 100%/id.cbz".to_string(), id("u1")),
            ("Ser_A 100%/ocr.cbz".to_string(), None),
            ("Ser_A 100%/upload.cbz".to_string(), None),
        ];
        assert_eq!(db.known_volumes("Ser_A 100%").unwrap(), below);
        assert_eq!(db.known_volumes("/Ser_A 100%/").unwrap(), below);
        for volume in ["upload", "id", "ocr", "entry"] {
            for name in ["cbz", "mokuro", "mokuro.gz", "webp", "hayai.mokuro"] {
                assert_eq!(
                    keys(
                        db.known_volumes(&format!("Ser_A 100%/{volume}.{name}"))
                            .unwrap()
                    ),
                    [format!("Ser_A 100%/{volume}.cbz")]
                );
            }
        }
        for unknown in ["Ser_A 100%/other.cbz", "Ser_A 100%/notes.txt", "Ser", ""] {
            assert_eq!(db.known_volumes(unknown).unwrap(), [], "{unknown}");
        }
        assert_eq!(keys(db.known_volumes("loose.cbz").unwrap()), ["loose.cbz"]);
        assert_eq!(
            db.volumes_with_uuid("u3").unwrap(),
            [
                "SerXA 100%/entry.cbz",
                "Ser_A 100%2/entry.cbz",
                "Ser_A 100/entry.cbz",
                "ser_a 100%/entry.cbz"
            ]
        );
        assert_eq!(db.volumes_with_uuid("u9").unwrap(), [""; 0]);
    }

    /// `V.digital.mokuro` is a layer of `V.cbz` or the text of `V.digital.cbz`: it is known by
    /// either. An archive or a cover is of one volume only.
    #[test]
    fn a_sidecar_with_a_dotted_name_is_known_by_both_volumes() {
        let (_dir, db) = temp_db();
        let known = |rel: &str| keys(db.known_volumes(rel).unwrap());
        let (short, long) = ("S/V.cbz", "S/V.digital.cbz");
        db.record_volume_upload(long, "alice").unwrap();
        assert_eq!(known("S/V.digital.mokuro"), [long]);
        entry(&db, short, None);
        for name in ["mokuro", "mokuro.gz", "MOKURO"] {
            assert_eq!(known(&format!("S/V.digital.{name}")), [short, long]);
        }
        for name in ["cbz", "webp"] {
            assert_eq!(known(&format!("S/V.digital.{name}")), [long]);
        }
        for name in ["cbz", "mokuro", "hayai.mokuro"] {
            assert_eq!(known(&format!("S/V.{name}")), [short]);
        }
    }

    /// Every folder once, whichever tables know it and whatever sorts around it: files beside
    /// the series, names that begin alike, and keys that are no volume in a series.
    #[test]
    fn known_series_are_each_folder_once() {
        let (_dir, db) = temp_db();
        assert_eq!(db.known_series().unwrap(), [""; 0]);
        let mut all = Vec::new();
        for (n, series) in [
            "S",
            "S 2",
            "S.cbz",
            "S0",
            "S!",
            "s",
            "\u{304c}",
            "\u{10ffff}",
        ]
        .into_iter()
        .enumerate()
        {
            all.push(series.to_string());
            for v in ["1", "sub/2", "\u{10ffff}"] {
                let key = format!("{series}/{v}.cbz");
                match n % 4 {
                    0 => db.record_volume_upload(&key, "alice").unwrap(),
                    1 => db.remember_volume_uuid(&key, "u").unwrap(),
                    2 => ocr_row(&db, &format!("{series}/{v}.mokuro"), &key),
                    _ => entry(&db, &key, None),
                }
                entry(&db, &key, None);
            }
        }
        for loose in [
            "S.cbz",
            "S.cbz2.cbz",
            "a.cbz",
            "\u{10ffff}.cbz",
            "",
            "/x.cbz",
        ] {
            entry(&db, loose, None);
        }
        all.sort();
        assert_eq!(db.known_series().unwrap(), all);

        // Never a pass over a table.
        let plan: Vec<String> = db
            .read(|conn| {
                Ok(conn
                    .prepare(&format!("EXPLAIN QUERY PLAN {}", known_series_sql()))?
                    .query_map([], |r| r.get(3))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        let tables = ["volume_", "ocr_sidecars", "series_entry_cache"];
        let reads = |line: &&String| tables.iter().any(|table| line.contains(table));
        assert_eq!(plan.iter().filter(reads).count(), 8, "{plan:#?}");
        assert!(
            !plan.iter().filter(reads).any(|l| l.contains("SCAN")),
            "{plan:#?}"
        );
    }

    /// Nothing is left of a volume that goes or moves, also when it never had an id.
    #[test]
    fn the_compiled_entry_goes_and_moves_with_the_id() {
        let (_dir, db) = temp_db();
        let known = |rel: &str| keys(db.known_volumes(rel).unwrap());
        for (volume, uuid) in [
            ("a", Some("u1")),
            ("b", None),
            ("c", Some("u3")),
            ("d", None),
        ] {
            entry(&db, &format!("S/{volume}.cbz"), uuid);
        }
        entry(&db, "S2/a.cbz", None);

        db.forget_volume_uuid("S/a.cbz").unwrap();
        db.forget_volume_uuid("S/b.cbz").unwrap();
        assert_eq!(known("S"), ["S/c.cbz", "S/d.cbz"]);

        // The id comes along; the next compile makes the entry of the new name.
        assert_eq!(db.rename_volume_uuid("S/c.cbz", "S/e.cbz").unwrap(), 1);
        assert_eq!(db.rename_volume_uuid("S/d.cbz", "S/f.cbz").unwrap(), 0);
        assert_eq!(
            db.known_volumes("S").unwrap(),
            [("S/e.cbz".to_string(), Some("u3".to_string()))]
        );

        entry(&db, "S/g.cbz", None);
        assert_eq!(db.rename_volume_uuids_under_prefix("S", "T").unwrap(), 1);
        assert_eq!(known("S"), [""; 0]);
        assert_eq!(known("T"), ["T/e.cbz"]);

        entry(&db, "T/h.cbz", None);
        assert_eq!(db.forget_volume_uuids_under_prefix("T").unwrap(), 1);
        assert_eq!(known("T"), [""; 0]);
        assert_eq!(known("S2"), ["S2/a.cbz"]);
    }

    /// A volume that goes takes the id along that a rename left under its old name; a name
    /// that is known by more than that, or listed, keeps it, and so does another id.
    #[test]
    fn an_old_name_goes_with_the_volume() {
        let (_dir, db) = temp_db();
        let set = |keys: &[&str]| {
            for key in keys {
                db.remember_volume_uuid(key, "u1").unwrap();
            }
        };
        let names = [
            "Old/up.cbz",
            "Old/ocr.cbz",
            "Old/entry.cbz",
            "Old/listed.cbz",
        ];
        db.record_volume_upload("Old/up.cbz", "alice").unwrap();
        ocr_row(&db, "Old/ocr.mokuro", "Old/ocr.cbz");
        entry(&db, "Old/entry.cbz", None);
        set(&names);
        db.remember_volume_uuid("Old/other.cbz", "u2").unwrap();
        for rel in ["S/V.cbz", "S"] {
            set(&["S/V.cbz", "Old/V.cbz"]);
            let gone = |name: &str| name != "Old/listed.cbz";
            assert_eq!(db.forget_former_names(rel, gone).unwrap(), 1, "{rel}");
            assert_eq!(db.remembered_volume_uuid("Old/V.cbz").unwrap(), None);
            // Its own goes with the volume.
            let left = db.volumes_with_uuid("u1").unwrap();
            assert_eq!(left.len(), names.len() + 1, "{rel}: {left:?}");
            assert!(left.contains(&"S/V.cbz".to_string()));
        }
        assert!(
            db.remembered_volume_uuid("Old/other.cbz")
                .unwrap()
                .is_some()
        );
        for rel in ["", "Other", "Other/V.cbz"] {
            assert_eq!(db.forget_former_names(rel, |_| true).unwrap(), 0, "{rel}");
        }
    }

    /// The compile writes `.cbz` for an archive whose name ends in `.CBZ`: that is the row
    /// that is known, goes and moves.
    #[test]
    fn an_archive_in_capitals_has_the_entry_the_compile_made() {
        let (_dir, db) = temp_db();
        entry(&db, "S/v.cbz", Some("u1"));
        entry(&db, "S/w.cbz", Some("u2"));
        assert_eq!(keys(db.known_volumes("S/v.CBZ").unwrap()), ["S/v.cbz"]);
        db.forget_volume_uuid("S/v.CBZ").unwrap();
        assert_eq!(db.rename_volume_uuid("S/w.CBZ", "S/x.cbz").unwrap(), 1);
        assert_eq!(keys(db.known_volumes("S").unwrap()), ["S/x.cbz"]);
    }

    /// What is known of a volume is written only while its archive is there. One that goes right
    /// after that look is forgotten: then it is looked at again.
    #[test]
    fn nothing_is_kept_of_a_volume_that_is_forgotten_meanwhile() {
        let forgets: [fn(&Database) -> Result<usize>; 4] = [
            |db| db.forget_volume_uuid("S/V.cbz").map(|()| 0),
            |db| db.forget_volume_uuids_under_prefix("S"),
            |db| db.rename_volume_uuid("S/V.cbz", "S/W.cbz"),
            |db| db.rename_volume_uuids_under_prefix("S", "T"),
        ];
        let compiled = obj(json!({"volume_uuid": "u1", "mokuro_sha256": "abc"}));
        for (n, forget) in forgets.into_iter().enumerate() {
            for stays in [false, true] {
                for id_only in [false, true] {
                    let (_dir, db) = temp_db();
                    let looks = std::cell::Cell::new(0);
                    let stands = || {
                        looks.set(looks.get() + 1);
                        if looks.get() == 1 {
                            forget(&db).unwrap();
                        }
                        looks.get() == 1 || stays
                    };
                    match id_only {
                        true => db.remember_volume_uuid_if("S/V.cbz", "u1", stands),
                        false => {
                            let stat = (1, 2.0, "");
                            db.put_cached_volume_entry_with(
                                "S/V.cbz", "s", &compiled, stat, true, stands,
                            )
                        }
                    }
                    .unwrap();
                    let known: &[&str] = if stays { &["S/V.cbz"] } else { &[] };
                    let what = format!("{n}, stays: {stays}, only an id: {id_only}");
                    assert_eq!(keys(db.known_volumes("S").unwrap()), known, "{what}");
                    assert_eq!(looks.get(), 2, "{what}");
                }
            }
        }
    }

    /// The look at the archive can take as long as its disk likes: every other write goes on.
    #[test]
    fn a_look_at_an_archive_holds_up_no_other_write() {
        let (_dir, db) = temp_db();
        let db = std::sync::Arc::new(db);
        let stands = || {
            let (other, (done, heard)) = (db.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || {
                other.record_volume_upload("T/V.cbz", "alice").unwrap();
                done.send(()).unwrap();
            });
            let waited = heard.recv_timeout(std::time::Duration::from_secs(10));
            waited.expect("another write goes on");
            true
        };
        db.remember_volume_uuid_if("S/V.cbz", "u1", stands).unwrap();
        db.put_cached_volume_entry_with("S/W.cbz", "s", &Map::new(), (1, 2.0, ""), true, stands)
            .unwrap();
        assert_eq!(keys(db.known_volumes("S").unwrap()), ["S/V.cbz", "S/W.cbz"]);
    }
}
