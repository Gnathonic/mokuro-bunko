//! Differential test: `/catalog/api/library` as the server answers it now (JSON written
//! directly) against the a8150c0f answer (a `serde_json::Map` per series, the facts from
//! `list_series_facts`, the community details through `json!`, then
//! `pyfmt::dumps(DEFAULT_ASCII)`), rebuilt here from the same database rows. Byte for
//! byte, identity and gzip, on generated catalogs: every optional field present, absent
//! or null, strings that need escapes, floats where Python's repr and Rust's formatting
//! part ways, extreme integers, and the index fallback before the first pass.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod library_support;

use std::collections::HashMap;
use std::io::Read as _;

use bunko_db::pyfmt::{self, JsonStyle};
use bunko_db::{CatalogSeries, CommunityDetails, Database, SeriesFacts};
use bunko_library::compat::normalize_volume_title_key;
use library_support::*;
use serde_json::{Map, Number, Value, json};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn scale() -> usize {
    std::env::var("BUNKO_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

const CHARS: &[char] = &[
    'a',
    'Z',
    '0',
    ' ',
    '"',
    '\\',
    '/',
    '\n',
    '\t',
    '\u{0}',
    '\u{1}',
    '\u{1F}',
    '\u{7F}',
    '\u{80}',
    '\u{A0}',
    '\u{E9}',
    '\u{65E5}',
    '\u{2028}',
    '\u{2029}',
    '\u{FEFF}',
    '\u{FFFD}',
    '\u{FFFF}',
    '\u{1F600}',
    '\u{10FFFF}',
    '\u{212A}',
    '\'',
    '<',
    '&',
];

fn text(rng: &mut Rng, max: usize) -> String {
    let len = rng.below(max + 1);
    (0..len).map(|_| CHARS[rng.below(CHARS.len())]).collect()
}

fn float(rng: &mut Rng) -> f64 {
    match rng.below(6) {
        0 => *[
            0.0,
            -0.0,
            1.0,
            1e16,
            1e-5,
            0.1,
            1_790_878_208.881_31,
            f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            f64::INFINITY,
            f64::NEG_INFINITY,
            123_456_789_012_345_680.0,
        ]
        .get(rng.below(13))
        .unwrap(),
        1 => f64::from_bits(rng.next()),
        2 => (rng.next() % 1_000_000) as f64,
        _ => (rng.next() % 10_000_000_000) as f64 / 10f64.powi(rng.below(8) as i32),
    }
}

fn int(rng: &mut Rng) -> i64 {
    match rng.below(4) {
        0 => *[0, -1, i64::MIN, i64::MAX, 1 << 53, (1 << 53) + 1]
            .get(rng.below(6))
            .unwrap(),
        1 => rng.next() as i64,
        _ => (rng.next() % 5000) as i64,
    }
}

fn value(rng: &mut Rng, depth: usize) -> Value {
    match rng.below(if depth > 1 { 6 } else { 8 }) {
        0 => Value::Null,
        1 => Value::Bool(rng.below(2) == 0),
        2 => Value::from(int(rng)),
        3 => Number::from_f64(float(rng)).map_or(Value::Null, Value::Number),
        4 | 5 => Value::String(text(rng, 12)),
        6 => Value::Array((0..rng.below(4)).map(|_| value(rng, depth + 1)).collect()),
        _ => Value::Object(
            (0..rng.below(4))
                .map(|_| (text(rng, 6), value(rng, depth + 1)))
                .collect(),
        ),
    }
}

/// `/catalog/api/library` at a8150c0f over the catalog rows (no analytics, so no ranks).
fn old_library(db: &Database, env: &Env) -> String {
    // `display_facts`, from every column of every series row.
    let mut facts: HashMap<String, Map<String, Value>> = HashMap::new();
    for row in db.list_series_facts().unwrap() {
        let mut entry = Map::new();
        if !row.titles.is_empty() {
            entry.insert("titles".into(), Value::Object(row.titles));
        }
        if let Some(tag) = row.tag.filter(|t| !pyfmt::strip(t).is_empty()) {
            entry.insert("tag".into(), Value::String(tag));
        }
        if !entry.is_empty() {
            facts.insert(row.series_key, entry);
        }
    }
    let rows = db.list_catalog_series().unwrap_or_default();
    let mut series: Vec<Value> = Vec::new();
    if !rows.is_empty() {
        let community: HashMap<String, Value> = db
            .list_community_details()
            .map(|rows| {
                rows.into_iter()
                    .map(|row| {
                        let score = row.score.map_or(Value::Null, Value::from);
                        (
                            row.series_key,
                            json!({"score": score, "tags": row.tags, "genres": row.genres, "source": row.source}),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        for row in rows {
            let mut info = Map::new();
            info.insert("name".into(), Value::String(row.folder_name.clone()));
            info.insert("path".into(), Value::String(row.folder_name));
            info.insert(
                "cover".into(),
                row.cover_path.map_or(Value::Null, Value::String),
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
                info.extend(extra.clone());
            }
            if let Some(details) = community.get(&row.series_key) {
                info.insert("community".into(), details.clone());
            }
            series.push(Value::Object(info));
        }
    } else {
        let snapshot = env.runtime.index().get_snapshot();
        for entry in &snapshot.series {
            let mut info = Map::new();
            info.insert("name".into(), Value::String(entry.name.clone()));
            info.insert("path".into(), Value::String(entry.name.clone()));
            info.insert(
                "cover".into(),
                entry.cover.clone().map_or(Value::Null, Value::String),
            );
            info.insert("volume_count".into(), Value::from(entry.volumes.len()));
            if let Some(extra) = facts.get(&normalize_volume_title_key(&entry.name)) {
                info.extend(extra.clone());
            }
            series.push(Value::Object(info));
        }
    }
    pyfmt::dumps(&json!({ "series": series }), JsonStyle::DEFAULT_ASCII)
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .unwrap();
    out
}

async fn compare(env: &Env, label: &str) -> (usize, bool) {
    let want = old_library(&env.db, env);
    let plain = env.send(get("/catalog/api/library")).await;
    assert_eq!(plain.status, 200, "{label}");
    assert_eq!(plain.text(), want, "{label}");
    let gz = env
        .send(
            req("GET", "/catalog/api/library")
                .header("accept-encoding", "gzip")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await;
    let gzipped = gz.header("content-encoding") == Some("gzip");
    if gzipped {
        assert_eq!(gunzip(&gz.body), want.as_bytes(), "{label} (gzip)");
    } else {
        assert_eq!(gz.text(), want, "{label} (small, sent plain)");
    }
    (want.len(), gzipped)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_library_json_matches_the_value_tree() {
    let rounds = 150 * scale();
    let mut rng = Rng(0xCA7A_1065 | 1);
    let (mut bytes, mut series_total, mut fallback_rounds) = (0usize, 0usize, 0usize);
    let (
        mut titled,
        mut tagged,
        mut with_community,
        mut nulls,
        mut fallback_series,
        mut gzip_rounds,
    ) = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    let mut refused_names = 0usize;
    for round in 0..rounds {
        let env = Env::new(|_| {});
        let count = rng.below(25);
        let fallback = round % 5 == 0;
        let mut keys: Vec<String> = Vec::new();
        if fallback {
            // No catalog rows yet: the index fallback lists the library's folders.
            fallback_rounds += 1;
            for i in 0..count.min(8) {
                let name = format!("S{i} {}", text(&mut rng, 6).replace(['/', '\0'], "_"));
                let name = name.trim_end().to_string();
                // A file system may refuse the name (control characters and
                // noncharacters are "Illegal byte sequence" on APFS, reserved on NTFS):
                // that series is left out, and both sides list what is there.
                let dir = env.library.join(&name);
                let made = std::fs::create_dir_all(&dir).is_ok();
                // The draws below stay the same either way, so every host generates
                // the same rounds.
                let with_volume = rng.below(2) == 0;
                if !made {
                    refused_names += 1;
                    continue;
                }
                if with_volume {
                    write_cbz(&dir.join("Vol 1.cbz"), 1);
                }
                keys.push(normalize_volume_title_key(&name));
            }
        } else {
            for i in 0..count {
                let key = if rng.below(4) == 0 {
                    text(&mut rng, 8)
                } else {
                    format!("key{}", rng.below(30))
                };
                keys.push(key.clone());
                let row = CatalogSeries {
                    series_key: key,
                    folder_name: format!("{}{i}", text(&mut rng, 10)),
                    cover_path: (rng.below(3) != 0).then(|| text(&mut rng, 10)),
                    volume_count: int(&mut rng),
                    // NaN binds as NULL, which the column refuses.
                    latest_volume_modified: Some(float(&mut rng))
                        .filter(|f| !f.is_nan())
                        .unwrap_or(0.5),
                    total_pages: int(&mut rng),
                    total_chars: int(&mut rng),
                    missing_pages: int(&mut rng),
                    damaged_volumes: int(&mut rng),
                };
                env.db.upsert_catalog_series(&row).unwrap();
            }
        }
        for key in &keys {
            if rng.below(3) == 0 {
                let titles = match value(&mut rng, 0) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                };
                let tag = match rng.below(4) {
                    0 => None,
                    1 => Some(["", "  ", "\t\u{3000}", "HD"][rng.below(4)].to_string()),
                    _ => Some(text(&mut rng, 6)),
                };
                env.db
                    .put_series_facts(&SeriesFacts {
                        series_key: key.clone(),
                        series_title: text(&mut rng, 6),
                        titles,
                        tag,
                        synonyms: (0..rng.below(3)).map(|_| value(&mut rng, 1)).collect(),
                        ..Default::default()
                    })
                    .unwrap();
            }
            if rng.below(3) == 0 {
                let score = match rng.below(3) {
                    0 => None,
                    _ => Some(float(&mut rng)),
                };
                env.db
                    .upsert_community_details(&CommunityDetails {
                        series_key: key.clone(),
                        score,
                        tags: (0..rng.below(4)).map(|_| value(&mut rng, 1)).collect(),
                        genres: (0..rng.below(4)).map(|_| value(&mut rng, 1)).collect(),
                        source: text(&mut rng, 6),
                        fetched_at: "2026-01-01T00:00:00Z".into(),
                    })
                    .unwrap();
            }
        }
        series_total += count;
        let want = old_library(&env.db, &env);
        titled += want.matches("\"titles\": ").count();
        tagged += want.matches("\"tag\": ").count();
        with_community += want.matches("\"community\": ").count();
        nulls += want.matches(": null").count();
        if fallback {
            fallback_series += want.matches("\"volume_count\": ").count();
        }
        let (len, gzipped) = compare(&env, &format!("round {round}")).await;
        bytes += len;
        gzip_rounds += usize::from(gzipped);
    }
    eprintln!(
        "catalog: {rounds} catalogs ({fallback_rounds} from the index fallback, {fallback_series} series there), {series_total} series, \
         {bytes} bytes identical; {titled} with titles, {tagged} with a tag, {with_community} with community details, {nulls} nulls, \
         {gzip_rounds} catalogs also checked gzip-encoded; {refused_names} folder names this file system refused"
    );
    assert!(
        titled > 0 && tagged > 0 && with_community > 0 && fallback_series > 0 && gzip_rounds > 0
    );
}
