//! Seeded generators for the differential tests of the WebDAV fast paths
//! (`path_case_diff.rs`, `resource_diff.rs`, `propfind_diff.rs`, `cache_diff.rs`). Test
//! only.

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub(crate) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    pub(crate) fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

/// `BUNKO_DIFF_CASES` (a multiplier on every case count; default 1).
pub(crate) fn scale() -> usize {
    std::env::var("BUNKO_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// A default case count: `release` in a release build, a tenth of it in a debug build
/// (where these loops run ten to fifty times slower), times `BUNKO_DIFF_CASES` either way.
pub(crate) fn cases(release: usize) -> usize {
    let base = if cfg!(debug_assertions) {
        (release / 10).max(1)
    } else {
        release
    };
    base * scale()
}

/// What the file system under a test's temp dir can keep apart, found by trying.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Host {
    /// `CaseProbe` and `caseprobe` are one entry.
    pub(crate) folds_case: bool,
    /// The precomposed and the decomposed spelling of one text are one entry.
    pub(crate) folds_normalization: bool,
}

impl Host {
    /// Probes `dir` (a scratch folder of the test). `BUNKO_DIFF_FOLDING_FS=1` makes the
    /// answer "folds both" without touching the disk, to rehearse a case-insensitive host
    /// (macOS, Windows) on one that is not; the entries dropped are then dropped for real.
    pub(crate) fn probe(dir: &std::path::Path) -> Host {
        if std::env::var_os("BUNKO_DIFF_FOLDING_FS").is_some_and(|v| v == "1") {
            return Host {
                folds_case: true,
                folds_normalization: true,
            };
        }
        // Fixtures are written with std::fs on purpose.
        #[allow(clippy::disallowed_methods)]
        let kept_apart = |a: &str, b: &str| {
            let probe = dir.join("host-probe");
            std::fs::create_dir_all(&probe).unwrap();
            std::fs::write(probe.join(a), b"x").unwrap();
            let apart = std::fs::write(probe.join(b), b"y").is_ok()
                && std::fs::read_dir(&probe).unwrap().count() == 2;
            std::fs::remove_dir_all(&probe).unwrap();
            apart
        };
        Host {
            folds_case: !kept_apart("CaseProbe", "caseprobe"),
            folds_normalization: !kept_apart("\u{E9}", "e\u{301}"),
        }
    }

    /// The name this host files `name` under: two names with one key are one entry here.
    fn key(&self, name: &str) -> String {
        use unicode_normalization::UnicodeNormalization;
        let name: String = if self.folds_normalization {
            name.nfc().collect()
        } else {
            name.to_string()
        };
        if self.folds_case {
            name.to_lowercase()
        } else {
            name
        }
    }

    /// `entries` without every entry whose name an earlier one already took on this host
    /// (all of them where the host keeps every name apart).
    pub(crate) fn expressible(&self, entries: &[(String, bool)]) -> Vec<(String, bool)> {
        let mut seen = std::collections::HashSet::new();
        let kept: Vec<(String, bool)> = entries
            .iter()
            .filter(|(n, _)| seen.insert(self.key(n)))
            .cloned()
            .collect();
        // No two kept names may be one entry on this host.
        let keys: std::collections::HashSet<String> =
            kept.iter().map(|(n, _)| self.key(n)).collect();
        assert_eq!(keys.len(), kept.len(), "colliding names kept: {kept:?}");
        kept
    }

    /// One line for the log: what this host folds.
    pub(crate) fn describe(&self) -> String {
        format!(
            "host folds case: {}, folds normalization: {}",
            self.folds_case, self.folds_normalization
        )
    }
}

/// Creates `name` (a folder or a one-byte file) in `dir`. False when the host already has
/// an entry it files under that name, or cannot hold the name at all: a fold [`Host`]
/// did not foresee (a case-folding file system may also file "Straße" and "STRASSE" as
/// one), or a name it rejects. The dropped name cannot change an old-against-new answer:
/// both read the listing off the disk. Callers count the refusals for the log.
#[allow(clippy::disallowed_methods)]
pub(crate) fn make_entry(dir: &std::path::Path, name: &str, is_dir: bool) -> bool {
    let p = dir.join(name);
    if std::fs::symlink_metadata(&p).is_ok() {
        return false;
    }
    let made = if is_dir {
        std::fs::create_dir(&p)
    } else {
        std::fs::write(&p, b"x")
    };
    made.is_ok()
}

/// `Vol <not text>.<ext>` as a file name: raw bytes where the OS allows them (Unix;
/// macOS refuses to create such a file, so callers tolerate a failure), a lone surrogate
/// on Windows.
pub(crate) fn non_utf8_name(ext: &str) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut raw = b"Vol \xff.".to_vec();
        raw.extend_from_slice(ext.as_bytes());
        std::ffi::OsString::from_vec(raw)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let mut wide: Vec<u16> = "Vol ".encode_utf16().collect();
        wide.push(0xD800);
        wide.extend(format!(".{ext}").encode_utf16());
        std::ffi::OsString::from_wide(&wide)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::ffi::OsString::from(format!("Vol .{ext}"))
    }
}

/// Characters one spelling of a name may swap for another the filename fold joins.
const SWAPS: &[&[&str]] = &[
    &["k", "K", "\u{212A}"],
    &["s", "S", "\u{17F}"],
    &["i", "I", "\u{131}"],
    &["e", "E"],
    &["\u{E9}", "e\u{301}", "\u{C9}"],
    &["a", "A"],
    &["o", "O"],
    &["v", "V"],
    &["l", "L"],
    &["n", "N"],
    &["g", "G"],
    &["d", "D"],
    &["m", "M"],
    &["u", "U"],
    &["r", "R"],
    &["c", "C"],
    &["b", "B"],
    &["z", "Z"],
    &["h", "H"],
    &["y", "Y"],
    &["t", "T"],
    &["j", "J"],
    &["p", "P"],
    &["w", "W"],
    &["\u{DF}", "ss", "SS", "\u{1E9E}"],
    &["\u{FB01}", "fi", "FI"],
];

/// `name` respelled: letters swapped within [`SWAPS`], sometimes an ignorable added.
pub(crate) fn respell(rng: &mut Rng, name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    'outer: while !rest.is_empty() {
        if rng.below(2) == 0 {
            for class in SWAPS {
                for member in class.iter() {
                    if !member.is_empty() && rest.starts_with(member) {
                        out.push_str(rng.pick(class));
                        rest = &rest[member.len()..];
                        continue 'outer;
                    }
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
        if rng.below(60) == 0 {
            out.push(*rng.pick(&['\u{200B}', '\u{AD}']));
        }
    }
    out
}

/// Library names that matter to the case rules: series folders, archives and their
/// sidecars, fixed names, per-user names, and names a non-ASCII spelling folds onto.
pub(crate) const TEMPLATES: &[&str] = &[
    "Kingdom",
    "Kingdom.cbz",
    "Kingdom.mokuro",
    "Vol 1.cbz",
    "Vol 1.mokuro",
    "Vol 1.hayai.mokuro",
    "Vol 1.edit.mokuro",
    "Vol 1.curated.mokuro",
    "Vol 1.webp",
    "Vol 1.nocover",
    "Vol 2.cbz",
    "Vol 2.mokuro.gz",
    "Stra\u{DF}e",
    "strasse.cbz",
    "Strasse.mokuro",
    "k.cbz",
    "k.mokuro",
    "fi",
    "Vol1",
    "series.json",
    "catalog.json",
    ".mokuro-series-queue.json",
    "history",
    "goals.json",
    "volume-data.json",
    "Pok\u{E9}mon",
    "\u{65E5}\u{672C}",
    "notes.txt",
];

/// Names that belong together: an archive with its sidecars and layers, or the names
/// the server treats specially.
pub(crate) const FAMILIES: &[&[&str]] = &[
    &[
        "Vol 1.cbz",
        "Vol 1.mokuro",
        "Vol 1.edit.mokuro",
        "Vol 1.curated.mokuro",
        "Vol 1.hayai.mokuro",
        "Vol 1.webp",
        "Vol 1.nocover",
    ],
    &[
        "Kingdom",
        "Kingdom.cbz",
        "Kingdom.mokuro",
        "kingdom.edit.mokuro",
    ],
    &["Stra\u{DF}e.cbz", "STRASSE.mokuro", "strasse.edit.mokuro"],
    &["k.cbz", "\u{212A}.mokuro", "K.edit.mokuro"],
    &[
        "series.json",
        ".mokuro-series-queue.json",
        "history",
        "goals.json",
        "History",
    ],
];

/// One generated folder: unique names (bytes), each with whether it is a folder.
pub(crate) fn listing(rng: &mut Rng) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    let count = 1 + rng.below(12);
    // A few templates per folder, so spellings of one name meet often.
    let mut pool: Vec<&str> = (0..1 + rng.below(5))
        .map(|_| *rng.pick(TEMPLATES))
        .collect();
    // Half the folders also hold a whole volume family (an archive, its sidecars and
    // layers), so rule v1's hidden files and the personal layers come up.
    if rng.below(2) == 0 {
        pool.extend_from_slice(rng.pick(FAMILIES));
    }
    for _ in 0..count {
        let template = *rng.pick(&pool);
        let name = if rng.below(4) == 0 {
            template.to_string()
        } else {
            respell(rng, template)
        };
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            continue;
        }
        if out.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let looks_like_file = template.contains('.') && !template.starts_with("Vol1");
        let dir = if looks_like_file {
            rng.below(8) == 0
        } else {
            rng.below(8) != 0
        };
        out.push((name, dir));
    }
    out
}

/// The a8150c0f versions of the helpers the fast paths replaced.
pub(crate) mod old {
    use std::time::{Duration, UNIX_EPOCH};

    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

    use crate::paths;

    /// `resource::http_date` (`httpdate`, which panics past the year 9999).
    pub(crate) fn http_date(secs: i64) -> String {
        let t = if secs >= 0 {
            UNIX_EPOCH + Duration::from_secs(secs as u64)
        } else {
            UNIX_EPOCH
        };
        httpdate::fmt_http_date(t)
    }

    /// `resource::rfc3339`.
    pub(crate) fn rfc3339(secs: i64) -> String {
        match time::OffsetDateTime::from_unix_timestamp(secs) {
            Ok(t) => format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                t.year(),
                u8::from(t.month()),
                t.day(),
                t.hour(),
                t.minute(),
                t.second()
            ),
            Err(_) => "1970-01-01T00:00:00Z".to_string(),
        }
    }

    /// `resource::content_type`.
    pub(crate) fn content_type(name: &str) -> &'static str {
        let lower = name.to_lowercase();
        if lower.ends_with(".json.gz") || lower.ends_with(".mokuro.gz") {
            return "application/gzip";
        }
        match paths::py_suffix(&lower) {
            ".cbz" => "application/vnd.comicbook+zip",
            ".cbr" => "application/vnd.comicbook-rar",
            ".zip" => "application/zip",
            ".gz" => "application/gzip",
            ".json" => "application/json",
            ".jpg" | ".jpeg" => "image/jpeg",
            ".png" => "image/png",
            ".gif" => "image/gif",
            ".webp" => "image/webp",
            _ => "application/octet-stream",
        }
    }

    /// `xml::escape_text`.
    pub(crate) fn escape_text(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                c => out.push(c),
            }
        }
        out
    }

    /// `xml::escape_attr`.
    pub(crate) fn escape_attr(s: &str) -> String {
        escape_text(s).replace('"', "&quot;")
    }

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

    /// `paths::href`.
    pub(crate) fn href(path: &str, collection: bool) -> String {
        let mut p = utf8_percent_encode(path, HREF_ESCAPE).to_string();
        if collection && !p.ends_with('/') {
            p.push('/');
        }
        p
    }

    /// `xml::prop_open_tag`.
    pub(crate) fn prop_open_tag(ns: Option<&str>, local: &str, empty: bool) -> String {
        let end = if empty { " />" } else { ">" };
        match ns {
            Some(crate::xml::DAV_NS) => format!("<D:{local}{end}"),
            Some(ns) => format!("<ns0:{local} xmlns:ns0=\"{}\"{end}", escape_attr(ns)),
            None => format!("<{local}{end}"),
        }
    }

    /// `xml::prop_close_tag`.
    pub(crate) fn prop_close_tag(ns: Option<&str>, local: &str) -> String {
        match ns {
            Some(crate::xml::DAV_NS) => format!("</D:{local}>"),
            Some(_) => format!("</ns0:{local}>"),
            None => format!("</{local}>"),
        }
    }
}

/// Allocation counting for this test binary: every thread counts its own allocations
/// (reallocations included), so a measurement on one thread is not disturbed by tests
/// running on others.
pub(crate) mod count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static ALLOCS: Cell<u64> = const { Cell::new(0) };
        static BYTES: Cell<u64> = const { Cell::new(0) };
    }

    struct Counting;

    fn note(size: usize) {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        let _ = BYTES.try_with(|c| c.set(c.get() + size as u64));
    }

    // SAFETY: forwards to the system allocator unchanged.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            note(new_size);
            unsafe { System.realloc(ptr, layout, new_size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    /// Allocations and bytes requested on this thread while `f` runs.
    pub(crate) fn measure<T>(f: impl FnOnce() -> T) -> (T, u64, u64) {
        let (a0, b0) = (ALLOCS.with(Cell::get), BYTES.with(Cell::get));
        let out = f();
        let (a1, b1) = (ALLOCS.with(Cell::get), BYTES.with(Cell::get));
        (out, a1 - a0, b1 - b0)
    }
}
