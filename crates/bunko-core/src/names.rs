//! Which file names are one entry: the one filename fold.
//!
//! Bunko works to the lowest common denominator of the filesystems a library lives on,
//! so it joins every pair of names any of them joins: Linux casefold (full Unicode case
//! folding, `Straße` = `STRASSE`, `ſ` = `s`, `ς` = `σ`), APFS (canonical
//! normalization: a decomposed `é` = the composed one), NTFS and exFAT (a simple
//! uppercase table: `ı` = `i`). Linux casefold also drops every Unicode
//! default-ignorable code point when it compares names (zero width space and joiners,
//! bidi marks, variation selectors, the soft hyphen, the Hangul fillers, tag
//! characters: `Vol\u{200B}1` = `Vol1`), so the fold drops them too. Two names are one
//! entry when [`fold_name`] gives the same string for both, on every host, a remote
//! store included.
//!
//! This is the FILENAME fold only. Sidecar names rule v1 (which files are a volume's,
//! the contract with Mokuro Reader) folds stems its own way
//! ([`crate::sidecar_names::stem_fold`]) and is not changed by it.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use unicode_normalization::UnicodeNormalization;

use crate::casefold_table::CASEFOLD;
use crate::ignorable_table::DEFAULT_IGNORABLE;

/// The OCR queue file v2 in each series folder (`docs/design/queue-file-v2.md`): Bunko
/// generates it, serves it over HTTP from memory and (as the lease holder) writes it to
/// a connected store. Recognised in every spelling the fold joins ([`is_fixed_name`]).
pub const SERIES_QUEUE_FILE: &str = ".mokuro-series-queue.json";

/// The library's marker file, at the root of a connected library: Bunko's own (the lease
/// holder writes it, and Bunko reads it from the store). Over HTTP it is a name nothing
/// has, in every folder ([`is_marker_name`]).
pub const MARKER_FILE: &str = ".mokuro-bunko.json";

/// Is `c` a Default_Ignorable_Code_Point (UCD 15.0.0, [`DEFAULT_IGNORABLE`])?
pub fn is_default_ignorable(c: char) -> bool {
    let cp = c as u32;
    DEFAULT_IGNORABLE
        .binary_search_by(|&(lo, hi)| {
            if hi < cp {
                std::cmp::Ordering::Less
            } else if lo > cp {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// The full case folding of `c` (CaseFolding.txt status C and F), appended to `out`.
fn push_casefold(out: &mut String, c: char) {
    match CASEFOLD.binary_search_by_key(&(c as u32), |&(cp, _)| cp) {
        Ok(i) => out.push_str(CASEFOLD[i].1),
        Err(_) => out.push(c),
    }
}

fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        push_casefold(&mut out, c);
    }
    out
}

/// The form two names that are one entry share: the default-ignorable code points
/// dropped, canonical decomposition, full Unicode case folding, then the case folding
/// of its uppercase (so a letter an uppercase table joins with another, `ı` with `i`,
/// folds alike too), recomposed (NFC). Idempotent. ASCII names fold to their ASCII
/// lowercase.
pub fn fold_name(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    let decomposed: String = name
        .chars()
        .filter(|c| !is_default_ignorable(*c))
        .nfd()
        .collect();
    let folded = casefold(&decomposed);
    let again = casefold(&folded.to_uppercase());
    again
        .nfd()
        .collect::<String>()
        .nfc()
        .filter(|c| !is_default_ignorable(*c))
        .collect()
}

/// Is `name` the fixed name `fixed` (`series.json`, `catalog.json`, a per-user name)
/// in some spelling: one entry with it by the filename fold ([`fold_name`])? Every name
/// the server treats specially is recognised this way, so `ſeries.json`,
/// `SERIES.JSON` and `series\u{200B}.json`, which every host makes one file, are
/// `series.json` everywhere it is checked.
pub fn is_fixed_name(name: &str, fixed: &str) -> bool {
    if name.is_ascii() && fixed.is_ascii() {
        return name.eq_ignore_ascii_case(fixed);
    }
    fold_name(name) == fold_name(fixed)
}

/// Is `name` that of a library's marker file ([`MARKER_FILE`]), or of a copy a file-sync
/// program made beside it (`.mokuro-bunko.sync-conflict-….json`, `.mokuro-bunko (1).json`),
/// in any spelling the filename fold joins?
pub fn is_marker_name(name: &str) -> bool {
    // Nearly every other name is told apart by its first letter, without folding it.
    if !name
        .trim_start_matches(is_default_ignorable)
        .starts_with('.')
    {
        return false;
    }
    let name = fold_name(name);
    name.strip_suffix(".json")
        .is_some_and(|stem| stem.starts_with(".mokuro-bunko"))
}

/// `CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9`, `CONIN$`, `CONOUT$`, with
/// or without an extension and trailing dots or spaces, in any case. On Windows a path
/// ending in one of these opens a device, so a remote entry with such a name is
/// refused there. Names NTFS merely forbids (`<>"|?*`, a trailing dot) are allowed:
/// they cannot alias another path, `?` is common in real titles, and where a cloud
/// name becomes a file on the local disk it is written another way
/// ([`crate::local_names`]).
pub fn is_windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.']);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (upper.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.as_bytes()[3].is_ascii_digit())
}

/// Stack-allocated buffer size for [`FoldKey::Ascii`] hashing.
const FOLD_KEY_STACK: usize = 256;

/// A filename folded under [`fold_name`] for equality and hashing, without allocating for
/// ASCII names up to [`FOLD_KEY_STACK`] bytes.
///
/// Two `FoldKey`s are equal and hash identically if and only if [`fold_name`] gives the
/// same string for both, including across ASCII and non-ASCII spellings (`"STRASSE"` and
/// `"Straße"`, `"s.cbz"` and `"ſ.cbz"`, `"Vol1"` and `"Vol\u{200B}1"`).
#[derive(Debug, Clone)]
pub enum FoldKey<'a> {
    /// An ASCII slice of at most [`FOLD_KEY_STACK`] bytes, compared and hashed as its
    /// ASCII lowercase.
    Ascii(&'a str),
    /// A folded string from [`fold_name`].
    Owned(String),
}

impl<'a> FoldKey<'a> {
    pub fn new(name: &'a str) -> Self {
        if name.is_ascii() && name.len() <= FOLD_KEY_STACK {
            Self::Ascii(name)
        } else {
            Self::Owned(fold_name(name))
        }
    }
}

impl PartialEq for FoldKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ascii(a), Self::Ascii(b)) => a.eq_ignore_ascii_case(b),
            (Self::Ascii(a), Self::Owned(b)) | (Self::Owned(b), Self::Ascii(a)) => {
                a.len() == b.len()
                    && a.as_bytes()
                        .iter()
                        .zip(b.as_bytes())
                        .all(|(&x, &y)| x.to_ascii_lowercase() == y)
            }
            (Self::Owned(a), Self::Owned(b)) => a == b,
        }
    }
}

impl Eq for FoldKey<'_> {}

impl Hash for FoldKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Ascii(s) => {
                let mut buf = [0u8; FOLD_KEY_STACK];
                for (dst, &b) in buf.iter_mut().zip(s.as_bytes()) {
                    *dst = b.to_ascii_lowercase();
                }
                state.write_usize(s.len());
                state.write(&buf[..s.len()]);
            }
            Self::Owned(s) => {
                state.write_usize(s.len());
                state.write(s.as_bytes());
            }
        }
    }
}

/// Do any two names in `names` fold alike under [`fold_name`]?
///
/// When `false`, [`crate::fold_groups::FoldGroups::new`] over the same names has no
/// groups and hides nothing, so callers that only need the hidden set can skip building
/// the full group tables.
pub fn has_fold_collision<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let iter = names.into_iter();
    let mut seen = HashSet::with_capacity(iter.size_hint().0);
    for name in iter {
        if !seen.insert(FoldKey::new(name)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::fold_name;

    #[test]
    fn fixed_names_are_recognised_in_every_spelling_the_fold_joins() {
        for name in [
            "series.json",
            "Series.JSON",
            "\u{17F}eries.json",
            "series\u{200B}.json",
            "SER\u{AD}IES.json",
        ] {
            assert!(super::is_fixed_name(name, "series.json"), "{name:?}");
        }
        for name in ["series.json.bak", "series_json", "serie.json", "seriesjson"] {
            assert!(!super::is_fixed_name(name, "series.json"), "{name:?}");
        }
    }

    #[test]
    fn the_marker_and_the_copies_made_beside_it_are_recognised_in_every_spelling() {
        for name in [
            super::MARKER_FILE,
            ".MOKURO-BUNKO.JSON",
            "\u{200B}.mokuro-bunko.j\u{17F}on",
            ".mokuro-bunko.sync-conflict-20260101-101010-ABCDEFG.json",
            ".mokuro-bunko (1).json",
        ] {
            assert!(super::is_marker_name(name), "{name:?}");
        }
        for name in [
            "mokuro-bunko.json",
            ".mokuro-bunko",
            ".mokuro-bunko-trash",
            ".mokuro-queue.json",
            super::SERIES_QUEUE_FILE,
            "Vol 1.cbz",
            "",
        ] {
            assert!(!super::is_marker_name(name), "{name:?}");
        }
    }

    #[test]
    fn names_any_host_joins_fold_alike() {
        let same = [
            ("Kingdom", "KINGDOM"),
            ("Straße", "STRASSE"),
            ("Straße", "strasse"),
            ("ẞ", "ss"),
            ("ſ.cbz", "s.cbz"),
            ("ΟΔΟΣ", "οδος"),
            ("οδος", "οδοσ"),
            ("\u{212A}", "k"),
            ("ı", "I"),
            ("ﬁle", "FILE"),
            ("Pok\u{e9}mon", "POKE\u{301}MON"),
            ("\u{1F1}", "\u{1F3}"),
            ("\u{130}", "i\u{307}"),
        ];
        for (a, b) in same {
            assert_eq!(fold_name(a), fold_name(b), "{a:?} and {b:?}");
        }
        assert_ne!(fold_name("a"), fold_name("b"));
        assert_ne!(fold_name("Vol 1"), fold_name("Vol 2"));
        assert_eq!(fold_name("Kingdom/Vol 1.CBZ"), "kingdom/vol 1.cbz");
    }

    /// Every Default_Ignorable_Code_Point (the generated UCD 15.0.0 table) is dropped,
    /// wherever it stands in a name, as Linux casefold drops it: a name that differs
    /// from another only by such code points is that name. And only those are: the
    /// characters around each range still count.
    #[test]
    fn default_ignorable_code_points_are_no_part_of_a_name() {
        use crate::ignorable_table::DEFAULT_IGNORABLE;
        let mut count = 0;
        for &(lo, hi) in DEFAULT_IGNORABLE {
            for cp in lo..=hi {
                let c = char::from_u32(cp).expect("no surrogate is default-ignorable");
                count += 1;
                assert!(super::is_default_ignorable(c), "U+{cp:04X}");
                for name in [
                    format!("Vol{c}1.cbz"),
                    format!("{c}Vol1.cbz"),
                    format!("Vol1.cbz{c}"),
                    format!("V{c}{c}OL1.CBZ"),
                ] {
                    assert_eq!(fold_name(&name), "vol1.cbz", "U+{cp:04X} in {name:?}");
                }
                assert_eq!(fold_name(&c.to_string()), "", "U+{cp:04X} alone");
            }
            for edge in [lo.checked_sub(1), hi.checked_add(1)].into_iter().flatten() {
                if let Some(c) = char::from_u32(edge)
                    && !super::is_default_ignorable(c)
                {
                    assert_ne!(fold_name(&format!("a{c}b")), "ab", "U+{edge:04X}");
                }
            }
        }
        // UCD 15.0.0 lists 4174 (Linux casefold, on Unicode 12.1, drops 4173 of them:
        // all but U+180F, which 12.1 does not have).
        assert_eq!(count, 4174);
        // The names the verifier reported: zero width space, ZWJ, LRM, a variation
        // selector, word joiner, CGJ, Hangul filler.
        for c in [
            '\u{200B}', '\u{200D}', '\u{200E}', '\u{FE0F}', '\u{2060}', '\u{034F}', '\u{3164}',
        ] {
            assert_eq!(fold_name(&format!("Kingdom{c}")), fold_name("KINGDOM"));
        }
        // A grapheme joiner between a letter and its accent: the accent still joins.
        assert_eq!(fold_name("E\u{34F}\u{301}"), fold_name("\u{e9}"));
        // Visible format characters that are not default-ignorable stay.
        assert_ne!(fold_name("a\u{0600}b"), fold_name("ab"));
        assert_ne!(fold_name("a\u{00A0}b"), fold_name("ab"));
    }

    #[test]
    fn the_fold_is_idempotent() {
        for name in [
            "Straße",
            "ΟΔΟΣ ς",
            "\u{130}stanbul",
            "ǅemal",
            "POKE\u{301}MON",
            "ﬃ",
            "\u{345}\u{3b1}",
            "J̌",
            "V\u{200B}ol\u{FE0F}",
            "E\u{34F}\u{301}",
        ] {
            let once = fold_name(name);
            assert_eq!(fold_name(&once), once, "{name:?}");
        }
    }

    #[test]
    fn fold_key_matches_fold_name_and_hash_across_ascii_and_unicode() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let hash_of = |k: &super::FoldKey<'_>| {
            let mut h = DefaultHasher::new();
            k.hash(&mut h);
            h.finish()
        };

        let pairs = [
            ("Kingdom", "KINGDOM"),
            ("Straße", "STRASSE"),
            ("Straße", "strasse"),
            ("ſ.cbz", "S.CBZ"),
            ("ı", "I"),
            ("\u{212A}", "k"),
            ("Vol\u{200B}1.cbz", "VOL1.CBZ"),
            ("Pok\u{e9}mon", "POKE\u{301}MON"),
            ("ΟΔΟΣ", "οδοσ"),
            (&"A".repeat(300), &"a".repeat(300)),
        ];
        for (a, b) in pairs {
            let ka = super::FoldKey::new(a);
            let kb = super::FoldKey::new(b);
            assert_eq!(ka, kb, "{a:?} vs {b:?}");
            assert_eq!(kb, ka, "{b:?} vs {a:?}");
            assert_eq!(hash_of(&ka), hash_of(&kb), "hash {a:?} vs {b:?}");
            assert!(super::has_fold_collision([a, b]), "{a:?} vs {b:?}");
        }
        assert!(!super::has_fold_collision([
            "Series 0001",
            "Series 0002",
            "Straße",
            "Pokemon"
        ]));
    }
}
