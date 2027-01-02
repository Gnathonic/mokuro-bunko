//! Virtual DAV paths: decoding, classification, physical mapping, hrefs.
//!
//! The DAV tree (0.5.2 `PathMapper`, spec §8.1):
//!
//! | virtual | physical |
//! |---|---|
//! | `/` | none (virtual, one member `mokuro-reader`) |
//! | `/mokuro-reader` | none (virtual merged view) |
//! | `/mokuro-reader/{volume-data,profiles,goals,positions}.json` | `users/<username>/<name>` |
//! | `/mokuro-reader/history/**` | `users/<username>/history/**` |
//! | `/mokuro-reader/<folder>/<Vol>.edit[-<n>].mokuro` | `users/<username>/edits/<rel>` (D27, `personal`) |
//! | `/mokuro-reader/<rel>` | `library/<rel>` (resolved, must stay inside) |
//! | anything else (incl. `/inbox`) | nothing |

use std::borrow::Cow;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use bunko_core::reader_tree;
pub use bunko_core::reader_tree::{PER_USER_FILES, READER_ROOT};

/// One of the account's root files (`goals.json`, ...), in any case.
pub fn is_per_user_name(name: &str) -> bool {
    PER_USER_FILES.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// Percent-decode a request path to UTF-8 (spec §3.1). `None` for invalid UTF-8 or a NUL
/// byte (0.5.2 answered a bare 500; 400 here).
pub fn decode_request_path(raw: &str) -> Option<String> {
    let bytes: Vec<u8> = percent_decode_str(raw).collect();
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// May a request name this decoded path? Not with a NUL byte or a `..` segment, and on
/// Windows not with a `\`: no name there has one, and `/` separates the folders of a
/// request.
pub fn is_clean_path(decoded: &str) -> bool {
    !decoded.contains('\0')
        && !(cfg!(windows) && decoded.contains('\\'))
        && !decoded.split(['/', '\\']).any(|seg| seg == "..")
}

/// A `Destination` header value, still encoded, in its parts (`prefix`, `path` and
/// `suffix` follow each other in it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Destination<'a> {
    /// `http://host` of a full address, empty for a bare path.
    pub prefix: &'a str,
    /// The `host[:port]` of a full address.
    pub authority: Option<&'a str>,
    pub path: &'a str,
    /// The query and the fragment, which are not part of the path.
    pub suffix: &'a str,
}

impl<'a> Destination<'a> {
    /// Split a header value: an address, or a path when it starts with `/` (a `://` in
    /// it is part of the path). Nothing is decoded before the split, so an escaped `#` or
    /// `?` belongs to a name, and an escaped `/` starts no address: it separates folders,
    /// as in a request's own path.
    pub fn split(raw: &'a str) -> Self {
        let (address, suffix) = raw.split_at(raw.find(['?', '#']).unwrap_or(raw.len()));
        let host = (!address.starts_with('/'))
            .then(|| address.find("://"))
            .flatten()
            .map(|i| i + 3);
        let Some(host) = host else {
            return Self {
                prefix: "",
                authority: None,
                path: address,
                suffix,
            };
        };
        let (prefix, path) = match address[host..].find('/') {
            Some(i) => address.split_at(host + i),
            None => (address, "/"),
        };
        Self {
            prefix,
            authority: Some(&prefix[host..]),
            path,
            suffix,
        }
    }

    /// The path, decoded once. `None` when it is not UTF-8 or not [`is_clean_path`]: such
    /// a request is refused.
    pub fn decoded_path(&self) -> Option<String> {
        decode_request_path(self.path).filter(|p| is_clean_path(p))
    }
}

/// The decoded path a `Destination` header names. Everything that reads the header
/// (authorization and WebDAV above all) takes the path from here, so that all of them get
/// the same decoded one. `None`: WebDAV refuses the request (400).
pub fn destination_path(raw: &str) -> Option<String> {
    Destination::split(raw).decoded_path()
}

/// `"/" + path.strip("/")`, the normalisation every 0.5.2 path helper applies.
pub fn normalize(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    let mut out = String::with_capacity(trimmed.len() + 1);
    out.push('/');
    out.push_str(trimmed);
    out
}

/// `path`, decoded and below the reader root, in the one form that all of Bunko decides by and
/// acts on: no empty and no `.` segment in it, the closing `/` of a folder kept. `None`: it has
/// that form, or it is no path below the reader root.
pub(crate) fn one_form(path: &str) -> Option<String> {
    let Cow::Owned(mut form) = crate::canonical_path(path) else {
        return None;
    };
    if path.ends_with('/') || path.ends_with("/.") {
        form.push('/');
    }
    match classify(&form) {
        Target::ReaderRoot | Target::Progress(_) | Target::Library(_) => Some(form),
        Target::Root | Target::Inbox | Target::Other => None,
    }
}

/// What a (normalised) virtual path is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Root,
    ReaderRoot,
    /// `/mokuro-reader/<rel>` of the caller's own tree (`reader_tree::per_user`): a root
    /// file, `history` or below it, in any case. Carries the rel with its per-user name
    /// in the canonical spelling, trailing `/` trimmed.
    Progress(String),
    /// `/mokuro-reader/<rel>` (rel non-empty, not a per-user name)
    Library(String),
    /// `/inbox` and below: mapped by 0.5.2 but never served.
    Inbox,
    Other,
}

/// The class of a path for MOVE/COPY (0.5.2 `PathMapper.get_path_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathClass {
    Root,
    ReaderRoot,
    Progress,
    Library,
    Inbox,
    Unknown,
}

pub fn classify(path: &str) -> Target {
    let norm = normalize(path);
    if norm == "/" {
        return Target::Root;
    }
    let reader = format!("/{READER_ROOT}");
    if norm == reader {
        return Target::ReaderRoot;
    }
    if let Some(rel) = norm.strip_prefix(&format!("{reader}/")) {
        if let Some(canonical) = reader_tree::canonical_per_user_rel(rel) {
            return Target::Progress(canonical.trim_matches('/').to_string());
        }
        return Target::Library(rel.to_string());
    }
    if norm == "/inbox" || norm.starts_with("/inbox/") {
        return Target::Inbox;
    }
    Target::Other
}

/// `/mokuro-reader/history` or anything below it: the account's reading history, which
/// is never moved, copied, locked or PROPPATCHed.
pub fn is_history_path(path: &str) -> bool {
    matches!(classify(path), Target::Progress(rel) if reader_tree::is_history_rel(&rel))
}

pub fn class_of(path: &str) -> PathClass {
    match classify(path) {
        Target::Root => PathClass::Root,
        Target::ReaderRoot => PathClass::ReaderRoot,
        Target::Progress(_) => PathClass::Progress,
        Target::Library(_) => PathClass::Library,
        Target::Inbox => PathClass::Inbox,
        Target::Other => PathClass::Unknown,
    }
}

/// WsgiDAV `get_uri_parent`: `None` for the root, else the parent with a trailing `/`.
pub fn uri_parent(path: &str) -> Option<String> {
    if path.trim().is_empty() || path.trim() == "/" {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    let cut = trimmed.rfind('/')?;
    Some(format!("{}/", &trimmed[..cut]))
}

/// WsgiDAV `get_uri_name`: the last segment.
pub fn uri_name(path: &str) -> &str {
    path.trim_matches('/').rsplit('/').next().unwrap_or("")
}

/// WsgiDAV `join_uri`.
pub fn join_uri(base: &str, name: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        name.trim_start_matches('/')
    )
}

/// WsgiDAV `is_equal_or_child_uri(parent, child)` on normalised paths.
pub fn is_equal_or_child(parent: &str, child: &str) -> bool {
    let p = format!("{}/", parent.trim_end_matches('/'));
    let c = format!("{}/", child.trim_end_matches('/'));
    c.starts_with(&p)
}

/// WsgiDAV href encoding: `quote(path, safe="/!*'(),$-_|.")` (plus Python's always-safe
/// `~`).
const HREF_ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'!')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b',')
    .remove(b'$')
    .remove(b'-')
    .remove(b'_')
    .remove(b'|')
    .remove(b'.')
    .remove(b'~');

pub fn push_href(out: &mut String, path: &str, collection: bool) {
    let start = out.len();
    for chunk in utf8_percent_encode(path, HREF_ESCAPE) {
        out.push_str(chunk);
    }
    if collection && !out[start..].ends_with('/') {
        out.push('/');
    }
}

pub fn href(path: &str, collection: bool) -> String {
    let mut p = String::with_capacity(path.len() + usize::from(collection));
    push_href(&mut p, path, collection);
    p
}

/// `quote(s, safe="/")` (nginx X-Accel path, spec §8.10).
const ACCEL_ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub fn quote_path(s: &str) -> String {
    utf8_percent_encode(s, ACCEL_ESCAPE).to_string()
}

/// Python `PurePath.suffix` (3.12): the last `.xxx` of the name, empty for dotfiles and a
/// trailing dot.
pub fn py_suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => &name[i..],
        _ => "",
    }
}

/// Python `PurePath.stem`.
pub fn py_stem(name: &str) -> &str {
    let suffix = py_suffix(name);
    &name[..name.len() - suffix.len()]
}

/// A path's file name as UTF-8 (lossy only for names the request could never address).
pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Resolve `rel` under the canonical directory `base`, following symlinks like Python's
/// `Path.resolve()` (realpath, non-strict), and require the result to stay inside `base`
/// (0.5.2 `safe_resolve_under`, spec §3.3). `base` must already be canonical.
pub fn resolve_under(base: &Path, rel: &str) -> Option<PathBuf> {
    resolve(base, rel, true)
}

/// [`resolve_under`], but `rel` itself as its folder lists it: a link, not what it leads to.
pub fn entry_under(base: &Path, rel: &str) -> Option<PathBuf> {
    resolve(base, rel, false)
}

fn resolve(base: &Path, rel: &str, follow_last: bool) -> Option<PathBuf> {
    let names = split_rel(rel)
        .into_iter()
        .filter(|n| !["", "."].contains(n));
    let mut pending: VecDeque<OsString> = names.map(OsString::from).collect();
    let mut cur = base.to_path_buf();
    let mut links = 0u32;
    let mut probing = true;
    while let Some(comp) = pending.pop_front() {
        if comp == ".." {
            // After a missing component the rest is only joined lexically, so a `..`
            // there could step back out through a symlink the OS would follow
            // (`nope/../link/x`). Python's realpath resolved it; refuse instead.
            if !probing {
                return None;
            }
            cur.pop();
            continue;
        }
        cur.push(&comp);
        if !probing {
            continue;
        }
        match bunko_store::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.is_symlink() && (follow_last || !pending.is_empty()) => {
                links += 1;
                if links > 40 {
                    return None;
                }
                let target = bunko_store::fs::read_link(&cur).ok()?;
                cur.pop();
                let mut front: Vec<OsString> = Vec::new();
                if target.is_absolute() {
                    cur = PathBuf::new();
                }
                for c in target.components() {
                    match c {
                        Component::Prefix(_) | Component::RootDir => cur.push(c.as_os_str()),
                        Component::CurDir => {}
                        Component::ParentDir => front.push(OsString::from("..")),
                        Component::Normal(n) => front.push(n.to_os_string()),
                    }
                }
                for c in front.into_iter().rev() {
                    pending.push_front(c);
                }
            }
            Ok(_) => {}
            // Python keeps going lexically after the first missing component.
            Err(_) => probing = false,
        }
    }
    cur.starts_with(base).then_some(cur)
}

fn split_rel(rel: &str) -> Vec<&str> {
    #[cfg(windows)]
    {
        rel.split(['/', '\\']).collect()
    }
    #[cfg(not(windows))]
    {
        rel.split('/').collect()
    }
}

/// `rel` of `path` under `base` with `/` separators, or `None` when outside.
pub fn relative_posix(path: &Path, base: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

/// 0.5.2 compiled-metadata predicate (`metadata/paths.py`): `catalog.json` at the library
/// root or `<one folder>/series.json`, after lexical normalisation.
pub fn is_compiled_metadata_path(path: &str) -> bool {
    let norm = lexical_normpath(path);
    let Some(rel) = norm.strip_prefix(&format!("/{READER_ROOT}/")) else {
        return false;
    };
    if rel.is_empty() || reader_tree::is_per_user_rel(rel) {
        return false;
    }
    // Every spelling the filename fold joins (`ſeries.json`, `catalog\u{200B}.json`):
    // every host makes them one file with the compiled one.
    let parts: Vec<&str> = rel.split('/').collect();
    match parts.as_slice() {
        [name] => bunko_core::names::is_fixed_name(name, "catalog.json"),
        [series, name] => {
            !series.trim().is_empty() && bunko_core::names::is_fixed_name(name, "series.json")
        }
        _ => false,
    }
}

/// `posixpath.normpath("/" + p.strip("/"))`.
fn lexical_normpath(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

/// Bunko's own temporary names, hidden from listings and never walked: the staging
/// files of in-flight uploads (`.<name>.upload-<random>.tmp`, spec Q3) and the name a
/// case-only rename passes through (`.bunko-case-...`,
/// [`bunko_store::fs::CASE_RENAME_PREFIX`]; one an interrupted rename left behind is
/// doctor's to report, never a client's to delete).
pub fn is_staging_name(name: &str) -> bool {
    (name.starts_with('.') && name.ends_with(".tmp") && name.contains(".upload-"))
        || name.starts_with(bunko_store::fs::CASE_RENAME_PREFIX)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // fixtures are written with std::fs
mod tests {
    use super::*;

    #[test]
    fn classify_paths() {
        assert_eq!(classify("/"), Target::Root);
        assert_eq!(classify(""), Target::Root);
        assert_eq!(classify("/mokuro-reader/"), Target::ReaderRoot);
        assert_eq!(
            classify("/mokuro-reader/goals.json"),
            Target::Progress("goals.json".into())
        );
        assert_eq!(
            classify("/mokuro-reader/positions.json"),
            Target::Progress("positions.json".into())
        );
        assert_eq!(
            classify("/mokuro-reader/history/"),
            Target::Progress("history".into())
        );
        assert_eq!(
            classify("/mokuro-reader/history/dev/x.events"),
            Target::Progress("history/dev/x.events".into())
        );
        // A per-user name in any case is the caller's own entry, canonically spelled.
        assert_eq!(
            classify("/mokuro-reader/History/v.cbz"),
            Target::Progress("history/v.cbz".into())
        );
        assert!(is_history_path("/mokuro-reader/history"));
        assert!(is_history_path("/mokuro-reader/history/d/x"));
        assert!(!is_history_path("/mokuro-reader/goals.json"));
        assert!(is_history_path("/mokuro-reader/History/x"));
        assert_eq!(
            classify("/mokuro-reader/Goals.json"),
            Target::Progress("goals.json".into())
        );
        assert_eq!(
            classify("/mokuro-reader/S/Goals.json"),
            Target::Library("S/Goals.json".into())
        );
        assert_eq!(
            classify("/mokuro-reader/S/v.cbz/"),
            Target::Library("S/v.cbz".into())
        );
        assert_eq!(classify("/inbox/x"), Target::Inbox);
        assert_eq!(classify("/foo"), Target::Other);
    }

    #[test]
    fn hrefs_and_suffixes() {
        assert_eq!(
            href("/mokuro-reader/Series Ω/Vol #1.cbz", false),
            "/mokuro-reader/Series%20%CE%A9/Vol%20%231.cbz"
        );
        assert_eq!(href("/mokuro-reader", true), "/mokuro-reader/");
        assert_eq!(href("/", true), "/");
        assert_eq!(
            quote_path("Series Ω/Vol #1.cbz"),
            "Series%20%CE%A9/Vol%20%231.cbz"
        );
        assert_eq!(py_suffix("a.tar.gz"), ".gz");
        assert_eq!(py_suffix(".hidden"), "");
        assert_eq!(py_suffix("a."), "");
        assert_eq!(py_stem("Vol 1.cbz"), "Vol 1");
        assert_eq!(
            uri_parent("/mokuro-reader/x.cbz"),
            Some("/mokuro-reader/".into())
        );
        assert_eq!(uri_parent("/mokuro-reader/"), Some("/".into()));
        assert_eq!(uri_parent("/"), None);
    }

    #[test]
    fn compiled_paths() {
        assert!(is_compiled_metadata_path("/mokuro-reader/catalog.json"));
        assert!(is_compiled_metadata_path("/mokuro-reader//Catalog.JSON"));
        assert!(is_compiled_metadata_path("/mokuro-reader/S/series.json"));
        assert!(is_compiled_metadata_path(
            "/mokuro-reader/x/../S/./series.json"
        ));
        assert!(!is_compiled_metadata_path("/mokuro-reader/S/T/series.json"));
        assert!(!is_compiled_metadata_path("/mokuro-reader/S/catalog.json"));
        assert!(!is_compiled_metadata_path(
            "/mokuro-reader/volume-data.json"
        ));
        assert!(!is_compiled_metadata_path(
            "/mokuro-reader/history/series.json"
        ));
    }

    #[test]
    fn resolve_contains() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::create_dir(base.join("lib")).unwrap();
        let lib = base.join("lib");
        std::fs::create_dir(lib.join("S")).unwrap();
        assert_eq!(resolve_under(&lib, "S/x.cbz"), Some(lib.join("S/x.cbz")));
        assert_eq!(resolve_under(&lib, "../escape"), None);
        assert_eq!(resolve_under(&lib, "S/../../lib/S"), Some(lib.join("S")));
        assert_eq!(resolve_under(&lib, ""), Some(lib.clone()));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&base, lib.join("out")).unwrap();
            assert_eq!(resolve_under(&lib, "out/lib/S"), Some(lib.join("S")));
            assert_eq!(resolve_under(&lib, "out"), None);
            std::os::unix::fs::symlink("S", lib.join("inside")).unwrap();
            assert_eq!(
                resolve_under(&lib, "inside/v.cbz"),
                Some(lib.join("S/v.cbz"))
            );
            for (rel, entry) in [
                ("inside", "inside"),
                ("inside/./", "inside"),
                ("inside/v.cbz", "S/v.cbz"),
                ("S/../inside/.", "inside"),
                ("inside/..", ""),
            ] {
                assert_eq!(entry_under(&lib, rel), Some(lib.join(entry)), "{rel}");
            }
            assert_eq!(entry_under(&lib, "out/escape"), None);
        }
    }
}
