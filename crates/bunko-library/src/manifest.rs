//! The per-volume manifest a reader deep link points at
//! (`catalog/manifest.py`): every file the reader should fetch for one volume
//! (archive, primary OCR, OCR layers, cover, series file) with size and
//! modification time, built from ONE directory listing.
//!
//! Which files are the volume's is sidecar names rule 2 ([`Folder::volume_files`]):
//! `Vol 1.5.mokuro` is the primary OCR of `Vol 1.5` when `Vol 1.5.cbz` is there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bunko_core::sidecar_names::{Folder, LayerClass, VolumeFile, cbz_stem, layer_class};
use bunko_store::{Meta, fs};

use crate::fsutil::{self, py_mtime, size_of};
use crate::isodate;
use crate::pyjson::{JsonObject, JsonValue};

pub const MANIFEST_VERSION: i64 = 1;

/// `urllib.parse.quote(value.encode("utf-8"), safe="!*'()")` — JS
/// `encodeURIComponent`-compatible.
pub fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~!*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `/mokuro-reader/<series>/<file>`, each segment escaped as the catalog does.
pub fn reader_file_url(series: &str, file_name: &str) -> String {
    format!(
        "/{}/{}/{}",
        crate::paths::READER_ROOT,
        encode_component(series),
        encode_component(file_name)
    )
}

/// The URL of a volume's manifest, as the catalog's link builds it.
pub fn manifest_url(series: &str, volume: &str) -> String {
    format!(
        "/catalog/api/manifest?series={}&volume={}",
        encode_component(series),
        encode_component(volume)
    )
}

fn file_entry(series: &str, name: &str, meta: &Meta) -> JsonObject {
    let mut entry = JsonObject::new();
    entry.insert("url", JsonValue::from(reader_file_url(series, name)));
    entry.insert("size", JsonValue::from(size_of(meta)));
    entry.insert(
        "modified",
        JsonValue::from(isodate::iso_seconds_stamp(py_mtime(meta)).unwrap_or_default()),
    );
    entry
}

/// A regular file (symlinks followed), with its stat.
fn file_meta(path: &Path) -> Option<Meta> {
    fsutil::stat(path).filter(|meta| meta.is_file())
}

fn with_meta<'a>(
    entries: &HashMap<String, PathBuf>,
    name: Option<&'a str>,
) -> Option<(&'a str, Meta)> {
    let name = name?;
    Some((name, file_meta(entries.get(name)?)?))
}

/// `build_volume_manifest`: the manifest for `<series_dir>/<volume>.cbz`, or
/// `None` when there is no such archive. `series` is the name URLs are built
/// with; `layer_order` the configured generation order (layers it names come
/// first, the rest alphabetically). The caller has already gated the read and
/// checked `series_dir` is inside the library; it adds `ocr.sha256`
/// (see [`with_ocr_sha256`]), `pending` and `recheck_after`.
pub fn build_volume_manifest(
    series_dir: &Path,
    series: &str,
    volume: &str,
    layer_order: &[String],
) -> Option<JsonObject> {
    let mut entries: HashMap<String, PathBuf> =
        fsutil::list_dir(series_dir).ok()?.into_iter().collect();
    let losers = fsutil::case_losers(series_dir, entries.keys().map(String::as_str));
    // What rule 2 reads (as the catalog index, `scan_dir`): the names a request reaches,
    // and every shadowed archive, whose own files are never the volume's.
    let mut listed: Vec<String> = entries
        .keys()
        .filter(|n| !losers.contains(*n) || cbz_stem(n).is_some())
        .cloned()
        .collect();
    listed.sort_unstable();
    entries.retain(|n, _| !losers.contains(n));
    // The archive in any spelling (`kingdom/v` for `Kingdom/V.CBZ`): one name is one
    // entry on every host. Its listed stem is what its files are matched by.
    let wanted = format!("{volume}.cbz");
    let archive_name: String = if entries.contains_key(&wanted) {
        wanted
    } else {
        let fold = bunko_core::sidecar_names::fold(&wanted);
        entries
            .keys()
            .filter(|n| cbz_stem(n).is_some() && bunko_core::sidecar_names::fold(n) == fold)
            .min()?
            .clone()
    };
    let archive_meta = file_meta(entries.get(&archive_name)?)?;
    // Rule 2 over the listing: the primary, the cover and the layers in any spelling
    // (`V.MOKURO`, `v.webp`, `V.GCV.mokuro`) are the volume's; one listed as `.mokuro`
    // and as `.mokuro.gz` is its plain file.
    let names: Vec<&str> = listed.iter().map(String::as_str).collect();
    let volume_files = Folder::new(&names).volume_files(&archive_name);
    let mut plain_ocr: Option<&str> = None;
    let mut gz_ocr: Option<&str> = None;
    let mut cover: Option<&str> = None;
    let mut layers: HashMap<&str, &str> = HashMap::new();
    for (name, file) in &volume_files {
        match file {
            VolumeFile::Primary { gz: false } => plain_ocr = Some(name),
            VolumeFile::Primary { gz: true } => gz_ocr = Some(name),
            VolumeFile::Cover => cover = Some(name),
            VolumeFile::NoCover => {}
            VolumeFile::Layer { id, gz } => {
                // Anonymous-capable: never anyone's personal corrections (D27).
                if layer_class(id) != LayerClass::Personal
                    && (!gz || !layers.contains_key(id.as_ref()))
                {
                    layers.insert(id, name);
                }
            }
        }
    }
    let layer_files: HashMap<&str, (&str, Meta)> = layers
        .into_iter()
        .filter_map(|(id, name)| Some((id, (name, file_meta(&entries[name])?))))
        .collect();
    let mut ordered: Vec<&str> = Vec::new();
    for id in layer_order {
        if layer_files.contains_key(id.as_str()) && !ordered.contains(&id.as_str()) {
            ordered.push(id.as_str());
        }
    }
    let mut rest: Vec<&str> = layer_files
        .keys()
        .copied()
        .filter(|id| !ordered.contains(id))
        .collect();
    rest.sort_unstable();
    ordered.extend(rest);

    let ocr = with_meta(&entries, plain_ocr).or_else(|| with_meta(&entries, gz_ocr));
    let cover = with_meta(&entries, cover);
    let series_file = entries
        .keys()
        .map(String::as_str)
        .filter(|n| bunko_core::names::is_fixed_name(n, crate::paths::SERIES_FILE_NAME))
        .min()
        .and_then(|name| Some((name, file_meta(&entries[name])?)));

    let entry_or_null = |item: Option<(&str, Meta)>| match item {
        Some((name, meta)) => JsonValue::Object(file_entry(series, name, &meta)),
        None => JsonValue::Null,
    };
    let mut manifest = JsonObject::new();
    manifest.insert("version", JsonValue::from(MANIFEST_VERSION));
    manifest.insert("series", JsonValue::from(series));
    manifest.insert("volume", JsonValue::from(volume));
    manifest.insert(
        "archive",
        JsonValue::Object(file_entry(series, &archive_name, &archive_meta)),
    );
    manifest.insert("ocr", entry_or_null(ocr));
    let layers_json: Vec<JsonValue> = ordered
        .into_iter()
        .map(|id| {
            let (name, meta) = &layer_files[id];
            let mut layer = JsonObject::new();
            layer.insert("id", JsonValue::from(id));
            for (key, value) in file_entry(series, name, meta).0 {
                layer.insert(key, value);
            }
            JsonValue::Object(layer)
        })
        .collect();
    manifest.insert("layers", JsonValue::Array(layers_json));
    manifest.insert("cover", entry_or_null(cover));
    manifest.insert("series_file", entry_or_null(series_file));
    Some(manifest)
}

/// Add the cached `sha256` to the manifest's `ocr` entry (only when the
/// metadata pass's hash of this very sidecar is current; never computed on a
/// request).
pub fn with_ocr_sha256(manifest: &mut JsonObject, digest: &str) {
    for (key, value) in &mut manifest.0 {
        if key == "ocr"
            && let JsonValue::Object(ocr) = value
        {
            ocr.insert("sha256", JsonValue::from(digest));
        }
    }
}

/// `{volume_title: (page_count, missing_pages)}` read back out of a compiled
/// `<Series>/series.json` (the catalog's per-volume damage badges; catalog
/// `_damage_by_volume_title`). Missing or corrupt file: empty.
pub fn damage_by_volume_title(series_dir: &Path) -> HashMap<String, (i64, i64)> {
    let mut damage = HashMap::new();
    let Ok(text) = fs::read_to_string(crate::fsutil::spelled(
        series_dir,
        crate::paths::SERIES_FILE_NAME,
    )) else {
        return damage;
    };
    let Ok(JsonValue::Object(raw)) = crate::pyjson::parse(&text) else {
        return damage;
    };
    let Some(JsonValue::Array(volumes)) = raw.get("volumes") else {
        return damage;
    };
    for entry in volumes {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let (Some(JsonValue::Str(title)), Some(JsonValue::Num(crate::pyjson::JsonNum::Int(pages)))) =
            (entry.get("volume_title"), entry.get("page_count"))
        else {
            continue;
        };
        let matched = match entry.get("matched_page_count") {
            Some(JsonValue::Num(crate::pyjson::JsonNum::Int(matched))) => Some(*matched),
            _ => None,
        };
        damage.insert(
            title.clone(),
            (*pages, crate::schema::missing_page_count(*pages, matched)),
        );
    }
    damage
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A volume asked for in another spelling than the folder lists, its files
    /// spelled otherwise too, is found: one name is one entry on every host.
    #[test]
    fn a_volume_in_any_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for name in ["V.CBZ", "V.MOKURO", "V.WEBP", "Series.json"] {
            fs::write(d.join(name), b"{}").unwrap();
        }
        let m = build_volume_manifest(d, "Kingdom", "v", &[]).expect("found");
        let url = |key: &str| match m.get(key) {
            Some(JsonValue::Object(o)) => match o.get("url") {
                Some(JsonValue::Str(u)) => u.clone(),
                other => panic!("{key}: {other:?}"),
            },
            other => panic!("{key}: {other:?}"),
        };
        assert!(url("archive").ends_with("/V.CBZ"), "{}", url("archive"));
        assert!(url("ocr").ends_with("/V.MOKURO"), "{}", url("ocr"));
        assert!(url("cover").ends_with("/V.WEBP"), "{}", url("cover"));
        assert!(
            url("series_file").ends_with("/Series.json"),
            "{}",
            url("series_file")
        );
        assert!(build_volume_manifest(d, "Kingdom", "w", &[]).is_none());
    }

    /// An archive or a sidecar whose suffix only the fold shows is the volume's too
    /// (sidecar names rule 2), and a gzipped one is told by its fold.
    #[test]
    fn suffixes_the_fold_shows() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for name in ["V.cb\u{200B}z", "V.mokuro.g\u{200D}z", "V.x.cb\u{200B}z"] {
            fs::write(d.join(name), b"{}").unwrap();
        }
        let m = build_volume_manifest(d, "S", "v", &[]).expect("found");
        for (key, name) in [("archive", "V.cb\u{200B}z"), ("ocr", "V.mokuro.g\u{200D}z")] {
            let Some(JsonValue::Object(entry)) = m.get(key) else {
                panic!("{key}: {:?}", m.get(key));
            };
            assert_eq!(
                entry.get("url").and_then(JsonValue::as_str),
                Some(reader_file_url("S", name).as_str())
            );
        }
    }

    /// A layer in any spelling (its id, its stem, its suffix) is in the volume's
    /// manifest, the id folded and the file under its listed name; a correction in none.
    #[test]
    fn layers_in_any_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for name in [
            "Stra\u{df}e.cbz",
            "Stra\u{df}e.GCV.mokuro",
            "STRASSE.x.mokuro",
            "strasse.X.mokuro.gz",
            "stra\u{df}e.hayai.MOKURO.GZ",
            "STRASSE.EDIT.mokuro",
            "Stra\u{df}e.y.cbz",
            "STRASSE.y.mokuro",
        ] {
            fs::write(d.join(name), b"{}").unwrap();
        }
        let m = build_volume_manifest(d, "S", "Stra\u{df}e", &["x".to_string()]).expect("found");
        let Some(JsonValue::Array(layers)) = m.get("layers") else {
            panic!("{:?}", m.get("layers"));
        };
        let got: Vec<(&str, &str)> = layers
            .iter()
            .map(|l| {
                let field = |k| l.as_object().unwrap().get(k).unwrap().as_str().unwrap();
                (field("id"), field("url"))
            })
            .collect();
        let url = |name| reader_file_url("S", name);
        assert_eq!(
            got,
            [
                // The plain file of a layer before its `.gz`.
                ("x", url("STRASSE.x.mokuro").as_str()),
                ("gcv", url("Stra\u{df}e.GCV.mokuro").as_str()),
                ("hayai", url("stra\u{df}e.hayai.MOKURO.GZ").as_str()),
            ]
        );
    }

    /// The files of an archive that another spelling of its name hides stay its own, as
    /// the catalog index and a request read them: the volume that hides it lists none of
    /// them. (Two archives there only on a case-sensitive disk.)
    #[test]
    fn a_hidden_archives_files_are_in_no_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for name in [
            "V.cbz",
            "v.cbz",
            "v.mokuro",
            "v.webp",
            "v.gcv.mokuro",
            "V.hayai.mokuro",
        ] {
            fs::write(d.join(name), b"{}").unwrap();
        }
        if fs::read_dir(d).unwrap().count() < 6 {
            return;
        }
        let m = build_volume_manifest(d, "S", "V", &[]).expect("found");
        let Some(JsonValue::Array(layers)) = m.get("layers") else {
            panic!("{:?}", m.get("layers"));
        };
        let ids: Vec<_> = layers
            .iter()
            .map(|l| l.as_object().unwrap().get("id").unwrap().as_str().unwrap())
            .collect();
        assert_eq!(ids, ["hayai"]);
        for key in ["ocr", "cover"] {
            assert!(
                matches!(m.get(key), Some(JsonValue::Null)),
                "{key}: {:?}",
                m.get(key)
            );
        }
    }

    #[test]
    fn encodes_like_encode_uri_component() {
        assert_eq!(encode_component("Dr Stone 01"), "Dr%20Stone%2001");
        assert_eq!(encode_component("a/b!*'()~"), "a%2Fb!*'()~");
        assert_eq!(encode_component("日"), "%E6%97%A5");
        assert_eq!(
            manifest_url("A B", "v&1"),
            "/catalog/api/manifest?series=A%20B&volume=v%261"
        );
    }
}
