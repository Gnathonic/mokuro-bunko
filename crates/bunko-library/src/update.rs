//! Client-submitted series facts: validating an untrusted `PUT
//! <Series>/series.json` body (`metadata/validate.py`) and merging it into
//! the stored state (`metadata/merge.py`).
//!
//! Two independent merges: FACTS on the facts stamp (newest wins, ties keep
//! the incoming copy, a factless payload needs a STRICTLY newer stamp), and
//! INDEX (shelf alignment) by presence, never touching the facts stamp.

use std::collections::{HashMap, HashSet};

use crate::compat::normalize_updated_at;
use crate::pyjson::{self, JsonNum, JsonObject, JsonValue, ParseOptions};
use crate::pyunicode;
use crate::schema::{ID_KEYS, SeriesFacts, SeriesIndexData, TITLE_KEYS, TRACKING_UNITS};

/// Largest accepted PUT body (`MAX_UPDATE_BODY_BYTES`, 4 MiB).
pub const MAX_UPDATE_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// Shelf offsets a client PUT may leave stored for ids that are no volume of the series.
/// A PUT that adds one beyond it is refused as a whole. Those of the volumes the series
/// has are not counted, and what is stored already is never cut.
pub const MAX_UNKNOWN_OFFSETS: usize = 5000;
/// Longest id a client PUT may add an offset for when it is no volume of the series.
pub const MAX_UNKNOWN_UUID_CHARS: usize = 128;

/// A validated update REQUEST — not a file, and not authoritative.
#[derive(Debug, Clone)]
pub struct SeriesUpdate {
    pub facts: SeriesFacts,
    pub spine_offset: Option<JsonNum>,
    /// Absence is silence (inherit); presence (a number or null) replaces, and
    /// `0`, `null` or a non-finite number clears. Any other type is silence.
    pub spine_offset_present: bool,
    pub volume_offsets: JsonObject,
    /// Volumes the payload named at all, first-seen order. Listed WITHOUT an
    /// offset clears a stored one.
    pub listed_uuids: Vec<String>,
    /// Everything the payload says is in this value: no key Bunko does not write, no
    /// entry or value it could not take. False: the payload says more than this does,
    /// so it does not stand in for the payload.
    pub complete: bool,
}

/// `_is_offset`: a real, finite, non-zero number (never a bool), kept verbatim.
fn as_offset(value: Option<&JsonValue>) -> Option<JsonNum> {
    let num = value?.as_num()?;
    (num.is_finite() == Some(true) && num.is_truthy()).then(|| num.clone())
}

fn facts_from(raw: &JsonObject, updated_at: String) -> SeriesFacts {
    let mut external_ids = JsonObject::new();
    if let Some(JsonValue::Object(ids)) = raw.get("external_ids") {
        for key in ID_KEYS {
            if let Some(JsonValue::Num(num)) = ids.get(key)
                && num.is_int()
                && num.is_positive()
            {
                external_ids.insert(*key, JsonValue::Num(num.clone()));
            }
        }
    }
    let mut titles = JsonObject::new();
    if let Some(JsonValue::Object(raw_titles)) = raw.get("titles") {
        for key in TITLE_KEYS {
            if let Some(JsonValue::Str(text)) = raw_titles.get(key)
                && !pyunicode::strip(text).is_empty()
            {
                titles.insert(*key, JsonValue::from(text.as_str()));
            }
        }
    }
    let synonyms = match raw.get("synonyms") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter(|item| {
                item.as_str()
                    .is_some_and(|text| !pyunicode::strip(text).is_empty())
            })
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let tag = raw
        .get("tag")
        .and_then(JsonValue::as_str)
        .map(pyunicode::strip)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned);
    let unit = raw
        .get("unit")
        .and_then(JsonValue::as_str)
        .filter(|unit| TRACKING_UNITS.contains(unit))
        .map(str::to_owned);
    SeriesFacts {
        external_ids,
        titles,
        synonyms,
        tag,
        unit,
        updated_at,
    }
}

/// The keys of a compiled `series.json` and of its volume entries.
const FILE_KEYS: &[&str] = &[
    "version",
    "series_title",
    "external_ids",
    "titles",
    "synonyms",
    "tag",
    "unit",
    "spine_offset",
    "updated_at",
    "volumes",
];
const VOLUME_KEYS: &[&str] = &[
    "volume_uuid",
    "volume_title",
    "page_count",
    "matched_page_count",
    "character_count",
    "mokuro_version",
    "spine_width",
    "archive_size",
    "mokuro_size",
    "mokuro_modified",
    "mokuro_sha256",
    "cover_size",
    "cover_modified",
    "offset",
];

/// [`SeriesUpdate::complete`]: `facts`, `listed` volumes and `offsets` are all that
/// `raw` says.
fn says_nothing_more(raw: &JsonObject, facts: &SeriesFacts, listed: usize, offsets: usize) -> bool {
    let keys_known =
        |object: &JsonObject, known: &[&str]| object.iter().all(|(key, _)| known.contains(&key));
    let object_len = |key: &str| match raw.get(key) {
        None => Some(0),
        Some(JsonValue::Object(object)) => Some(object.len()),
        Some(_) => None,
    };
    let synonyms = match raw.get("synonyms") {
        None => Some(0),
        Some(JsonValue::Array(items)) => Some(items.len()),
        Some(_) => None,
    };
    let volumes: &[JsonValue] = match raw.get("volumes") {
        None => &[],
        Some(JsonValue::Array(volumes)) => volumes,
        Some(_) => return false,
    };
    keys_known(raw, FILE_KEYS)
        && object_len("external_ids") == Some(facts.external_ids.len())
        && object_len("titles") == Some(facts.titles.len())
        && synonyms == Some(facts.synonyms.len())
        && raw.contains_key("tag") == facts.tag.is_some()
        && raw.contains_key("unit") == facts.unit.is_some()
        && raw
            .get("spine_offset")
            .is_none_or(|spine| as_offset(Some(spine)).is_some())
        // Every entry was taken, none twice, and so was every offset.
        && volumes.len() == listed
        && volumes
            .iter()
            .filter(|volume| {
                volume
                    .as_object()
                    .is_some_and(|volume| volume.contains_key("offset"))
            })
            .count()
            == offsets
        && volumes.iter().all(|volume| {
            volume
                .as_object()
                .is_some_and(|volume| keys_known(volume, VOLUME_KEYS))
        })
}

/// `parse_series_update(payload, now=now)`: `None` means "reject" (400).
pub fn parse_series_update(payload: &[u8], now: f64) -> Option<SeriesUpdate> {
    let text = pyjson::strip_bom(std::str::from_utf8(payload).ok()?);
    let JsonValue::Object(decoded) = pyjson::parse_with(
        text,
        ParseOptions {
            allow_constants: false,
        },
    )
    .ok()?
    else {
        return None;
    };
    // `version not in (1, 2)` with bools excluded; `1.0 == 1` in Python.
    let version_ok = matches!(decoded.get("version"), Some(JsonValue::Num(num))
        if num.py_eq(&JsonNum::Int(1)) || num.py_eq(&JsonNum::Int(2)));
    if !version_ok {
        return None;
    }
    let updated_at = normalize_updated_at(decoded.get("updated_at"), now)?;

    let spine_offset = as_offset(decoded.get("spine_offset"));
    // 0.5.2 read `0` as absence, so a stored offset could never be reset; the
    // reader now sends an explicit `0` only for a deliberate reset.
    let spine_offset_present = matches!(
        decoded.get("spine_offset"),
        Some(JsonValue::Null | JsonValue::Num(_))
    );

    let mut volume_offsets = JsonObject::new();
    let mut listed: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(JsonValue::Array(volumes)) = decoded.get("volumes") {
        for raw_entry in volumes {
            let JsonValue::Object(entry) = raw_entry else {
                continue;
            };
            let Some(uuid) = entry.get("volume_uuid").and_then(JsonValue::as_str) else {
                continue;
            };
            if pyunicode::strip(uuid).is_empty() || !seen.insert(uuid.to_owned()) {
                continue;
            }
            listed.push(uuid.to_owned());
            if let Some(offset) = as_offset(entry.get("offset")) {
                // `seen` above: no id comes twice.
                volume_offsets
                    .0
                    .push((uuid.to_owned(), JsonValue::Num(offset)));
            }
        }
    }
    let facts = facts_from(&decoded, updated_at);
    Some(SeriesUpdate {
        complete: says_nothing_more(&decoded, &facts, listed.len(), volume_offsets.len()),
        facts,
        spine_offset,
        spine_offset_present,
        volume_offsets,
        listed_uuids: listed,
    })
}

/// What bunko currently holds for one series.
#[derive(Debug, Clone)]
pub struct StoredSeries {
    pub facts: SeriesFacts,
    pub index: SeriesIndexData,
}

/// The merged state and what moved.
#[derive(Debug, Clone)]
pub struct MergeResult {
    pub facts: SeriesFacts,
    pub index: SeriesIndexData,
    pub facts_changed: bool,
    pub index_changed: bool,
}

impl MergeResult {
    /// Did anything move? Drives "rewrite the files or not".
    pub fn changed(&self) -> bool {
        self.facts_changed || self.index_changed
    }
}

fn merge_facts(stored: Option<&SeriesFacts>, incoming: &SeriesFacts) -> SeriesFacts {
    let Some(stored) = stored else {
        return incoming.clone();
    };
    let incoming_wins = if incoming.has_facts() {
        incoming.updated_at >= stored.updated_at
    } else {
        incoming.updated_at > stored.updated_at
    };
    if incoming_wins {
        incoming.clone()
    } else {
        stored.clone()
    }
}

fn merge_index(stored: Option<&SeriesIndexData>, update: &SeriesUpdate) -> SeriesIndexData {
    let base = stored.cloned().unwrap_or_default();
    let spine_offset = if update.spine_offset_present {
        update.spine_offset.clone()
    } else {
        base.spine_offset
    };
    // One walk of each: a series' map and an update may both name thousands.
    let listed: HashSet<&str> = update.listed_uuids.iter().map(String::as_str).collect();
    let mut incoming: HashMap<&str, &JsonValue> = update.volume_offsets.iter().collect();
    let mut offsets = JsonObject::new();
    for (uuid, stored) in base.volume_offsets.0 {
        match incoming.remove(uuid.as_str()) {
            Some(offset) => offsets.0.push((uuid, offset.clone())),
            None if listed.contains(uuid.as_str()) => {}
            None => offsets.0.push((uuid, stored)),
        }
    }
    for (uuid, offset) in update.volume_offsets.iter() {
        if incoming.contains_key(uuid) {
            offsets.0.push((uuid.to_owned(), offset.clone()));
        }
    }
    SeriesIndexData {
        spine_offset,
        volume_offsets: offsets,
    }
}

/// `merge_series_update`: fold a validated update into the stored state.
pub fn merge_series_update(stored: Option<&StoredSeries>, update: &SeriesUpdate) -> MergeResult {
    let facts = merge_facts(stored.map(|s| &s.facts), &update.facts);
    let index = merge_index(stored.map(|s| &s.index), update);
    MergeResult {
        facts_changed: stored.is_none_or(|s| !facts.py_eq(&s.facts)),
        index_changed: stored.is_none_or(|s| !index.py_eq(&s.index)),
        facts,
        index,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_800_000_000.0;

    #[test]
    fn validation_rules() {
        assert!(parse_series_update(b"{\"version\":2}", NOW).is_none());
        assert!(
            parse_series_update(
                b"{\"version\":true,\"updated_at\":\"2026-01-01T00:00:00Z\"}",
                NOW
            )
            .is_none()
        );
        assert!(
            parse_series_update(
                b"{\"version\":1.0,\"updated_at\":\"2026-01-01T00:00:00Z\"}",
                NOW
            )
            .is_some()
        );
        assert!(
            parse_series_update(
                b"{\"version\":2,\"updated_at\":\"2026-01-01T00:00:00Z\",\"x\":NaN}",
                NOW
            )
            .is_none()
        );
        let update = parse_series_update(
            br#"{"version":2,"updated_at":"2026-01-01T00:00:00Z","external_ids":{"anilist":98416.0,"mal":5},"tag":"  HD  ","spine_offset":-40,"volumes":[{"volume_uuid":"u","offset":0},{"volume_uuid":"u","offset":3}]}"#,
            NOW,
        )
        .unwrap();
        assert_eq!(update.facts.external_ids.len(), 1);
        assert_eq!(update.facts.tag.as_deref(), Some("HD"));
        assert!(update.spine_offset_present);
        assert_eq!(update.listed_uuids, vec!["u".to_owned()]);
        assert!(update.volume_offsets.is_empty());
    }

    /// Rule v1: a BOM a Windows editor left in front of the PUT body is not a reason
    /// to refuse it.
    #[test]
    fn a_bom_prefixed_body_parses() {
        let body = "\u{feff}{\"version\":2,\"updated_at\":\"2026-01-01T00:00:00Z\",\"tag\":\"HD\"}";
        let update = parse_series_update(body.as_bytes(), NOW).unwrap();
        assert_eq!(update.facts.tag.as_deref(), Some("HD"));
    }

    fn spine_of(body: &str) -> (bool, Option<String>) {
        let payload = format!(r#"{{"version":2,"updated_at":"2026-01-01T00:00:00Z"{body}}}"#);
        let update = parse_series_update(payload.as_bytes(), NOW).unwrap();
        let value = update.spine_offset.map(|num| format!("{num:?}"));
        (update.spine_offset_present, value)
    }

    /// A present `0` or `null` is a deliberate reset (the reader sends it only
    /// for one); an absent key or a non-number stays silent.
    #[test]
    fn spine_offset_key_presence() {
        assert_eq!(spine_of(r#","spine_offset":0"#), (true, None));
        assert_eq!(spine_of(r#","spine_offset":null"#), (true, None));
        assert_eq!(spine_of(r#","spine_offset":"x""#), (false, None));
        assert_eq!(spine_of(r#","spine_offset":true"#), (false, None));
        assert_eq!(spine_of(""), (false, None));
        assert_eq!(
            spine_of(r#","spine_offset":-40"#),
            (true, Some("Int(-40)".to_owned()))
        );
        // Overflows float conversion: not a usable offset, so it clears.
        let huge = format!(r#","spine_offset":{}"#, "9".repeat(400));
        assert_eq!(spine_of(&huge), (true, None));
    }

    #[test]
    fn a_zero_spine_offset_clears_the_stored_one() {
        let stored = StoredSeries {
            facts: SeriesFacts {
                updated_at: "2026-01-01T00:00:00.000Z".into(),
                ..Default::default()
            },
            index: SeriesIndexData {
                spine_offset: Some(JsonNum::Int(-40)),
                volume_offsets: JsonObject::new(),
            },
        };
        let zero = parse_series_update(
            br#"{"version":2,"updated_at":"2026-01-01T00:00:00Z","spine_offset":0}"#,
            NOW,
        )
        .unwrap();
        let cleared = merge_series_update(Some(&stored), &zero);
        assert!(cleared.index.spine_offset.is_none());
        assert!(cleared.index_changed);

        let absent =
            parse_series_update(br#"{"version":2,"updated_at":"2026-01-01T00:00:00Z"}"#, NOW)
                .unwrap();
        let kept = merge_series_update(Some(&stored), &absent);
        assert!(matches!(kept.index.spine_offset, Some(JsonNum::Int(-40))));
        assert!(!kept.index_changed);
    }

    #[test]
    fn factless_needs_strictly_newer() {
        let stored = StoredSeries {
            facts: SeriesFacts {
                tag: Some("x".into()),
                updated_at: "2026-01-01T00:00:00.000Z".into(),
                ..Default::default()
            },
            index: SeriesIndexData::default(),
        };
        let tie = parse_series_update(br#"{"version":2,"updated_at":"2026-01-01T00:00:00Z"}"#, NOW)
            .unwrap();
        let result = merge_series_update(Some(&stored), &tie);
        assert!(!result.changed());
        let newer =
            parse_series_update(br#"{"version":2,"updated_at":"2026-01-01T00:00:01Z"}"#, NOW)
                .unwrap();
        assert!(merge_series_update(Some(&stored), &newer).facts_changed);
    }
}
