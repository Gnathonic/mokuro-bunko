//! Names and effective mtimes (spec §5.2, D3, D5).

use std::collections::HashSet;

use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::backend::RNode;

/// Name bytes as an index name: lossy UTF-8, then NFC. The store reads every name through
/// it, after [`mark`].
pub fn nfc(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).nfc().collect()
}

/// The sign every mark starts with.
const SIGN: char = '\u{241B}';

/// A storage's own name as Bunko shows it. Nearly every name is shown as it is, `:`
/// included (`Re:Zero 1.cbz`). What cannot be in a path segment on every host is shown
/// as a mark that [`unmark`] turns back:
///
/// | in the storage | shown |
/// |---|---|
/// | `/` | `␛／` |
/// | `\` | `␛＼` |
/// | the `:` after one first ASCII letter, also with dots before that (`X: 1`, `.X: 1`) | `␛：` |
/// | an ASCII control character, a byte that is not UTF-8, the whole names `.` and `..` | `␛` and the byte in three digits |
/// | `␛` | `␛␛` |
/// | the empty name | `␛` |
///
/// The spelling stays: a decomposed name is shown decomposed, and [`nfc`] of the answer
/// is the index's name. What a mark depends on is read under the [`fold`] (`ſ: 1` has the
/// one of `S: 1`), so two names that are one entry in the storage are one as shown, and no
/// others are. The control characters U+0080 to U+009F are shown as they are, so a number
/// above 127 is always a stray byte.
pub fn mark(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let number = |out: &mut String, b: u8| {
        out.push(SIGN);
        out.push_str(&format!("{b:03}"));
    };
    let dots = std::str::from_utf8(raw).ok().and_then(only_dots);
    if dots == Some(0) {
        out.push(SIGN);
    }
    let dots = matches!(dots, Some(1 | 2));
    let drive = drive_colon(raw);
    let mut at = 0;
    for chunk in raw.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '/' => out.extend([SIGN, '／']),
                '\\' => out.extend([SIGN, '＼']),
                '.' if dots => number(&mut out, b'.'),
                ':' if drive == Some(at) => out.extend([SIGN, '：']),
                SIGN => out.extend([SIGN, SIGN]),
                c if c.is_ascii_control() => number(&mut out, c as u8),
                c => out.push(c),
            }
            at += c.len_utf8();
        }
        for b in chunk.invalid() {
            number(&mut out, *b);
            at += 1;
        }
    }
    out
}

/// Where the `:` is that would make `raw` name a drive on Windows. Dots before the letter
/// count too: a dot before a name (Bunko puts one there for its temporary files) changes
/// nothing about its marks.
fn drive_colon(raw: &[u8]) -> Option<usize> {
    let at = raw.iter().position(|b| *b == b':')?;
    let before = fold(std::str::from_utf8(&raw[..at]).ok()?);
    let letter = before.trim_start_matches('.').as_bytes();
    matches!(letter, [b'a'..=b'z']).then_some(at)
}

/// How many dots `name` is, when its [`fold`] has nothing else in it.
fn only_dots(name: &str) -> Option<usize> {
    let mut dots = 0;
    for c in name.chars() {
        match c {
            '.' => dots += 1,
            c if is_default_ignorable(c) => {}
            _ => return None,
        }
    }
    Some(dots)
}

/// The storage's own name behind a shown one. `None` for a name [`mark`] never writes:
/// each name has exactly one mark, so two shown names never lead to one entry.
pub fn unmark(shown: &str) -> Option<Vec<u8>> {
    // The empty name.
    if let Some(raw) = shown.strip_prefix(SIGN)
        && only_dots(raw) == Some(0)
    {
        return Some(raw.into());
    }
    let mut out = Vec::with_capacity(shown.len());
    let mut chars = shown.chars();
    while let Some(c) = chars.next() {
        if c != SIGN {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            continue;
        }
        match chars.next()? {
            '／' => out.push(b'/'),
            '＼' => out.push(b'\\'),
            '：' => out.push(b':'),
            SIGN => out.extend_from_slice(SIGN.encode_utf8(&mut [0; 4]).as_bytes()),
            d => {
                let digits: String = [Some(d), chars.next(), chars.next()]
                    .into_iter()
                    .collect::<Option<_>>()?;
                if !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                out.push(digits.parse().ok()?);
            }
        }
    }
    (mark(&out) == shown).then_some(out)
}

/// Nothing in `name` needs a mark and it holds none: it is the storage's own name.
fn is_plain(name: &str) -> bool {
    !matches!(only_dots(name), Some(0..=2))
        && !name
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b'/' | b'\\' | b':'))
        && !name.contains(SIGN)
}

/// A clean name: one that can be one library path segment on every host, so exactly what
/// [`mark`] writes. Names from a storage or a client are untrusted, so the empty name,
/// `.`, `..`, anything holding `/`, `\`, a `:` that names a Windows drive or an ASCII
/// control character is refused, and so is a mark `mark` would not write.
pub fn is_safe_segment(name: &str) -> bool {
    use std::path::{Component, Path};
    if !is_plain(name) && unmark(name).is_none() {
        return false;
    }
    // Exactly one normal component on this platform: no drive or UNC prefix (Windows
    // `C:x` would replace the base on `join`), no root, nothing that parses as more.
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(part)), None) if part == std::ffi::OsStr::new(name)
    )
}

/// Can `raw`, a storage's own name, be one part of a path or an address? A turned-back
/// mark may hold what the shown name kept out, so whatever builds a path from names
/// asks this about the bytes it is about to use: no `/` and no NUL, not empty, not `.`
/// or `..`. Some servers read a `\` as a `/`: beside one nothing may stand that is only
/// dots and spaces (Windows drops those at the end of a name).
#[cfg(any(feature = "folder", feature = "webdav", test))]
pub(crate) fn is_path_name(raw: &[u8]) -> bool {
    let climbs = |part: &[u8]| !part.is_empty() && part.iter().all(|b| matches!(b, b'.' | b' '));
    !raw.is_empty()
        && !raw.iter().any(|b| matches!(b, b'/' | 0))
        && !matches!(raw, b"." | b"..")
        && !(raw.contains(&b'\\') && raw.split(|b| *b == b'\\').any(climbs))
}

/// The storage's own name behind the shown segment of a path id, for the path or the
/// address of its entry; `None` when it may not be in one ([`is_path_name`]).
#[cfg(any(feature = "folder", feature = "webdav", test))]
pub(crate) fn path_name(shown: &str) -> Option<Vec<u8>> {
    let raw = if is_plain(shown) {
        shown.as_bytes().to_vec()
    } else {
        unmark(shown)?
    };
    is_path_name(&raw).then_some(raw)
}

use bunko_core::names::is_default_ignorable;
pub use bunko_core::names::is_windows_device_name;

/// The spelling-insensitive form two names collide under: the one filename fold (full
/// Unicode case folding and canonical normalization, [`bunko_core::names::fold_name`],
/// the same rule as bunko-dav's `fold_name`).
pub use bunko_core::names::fold_name as fold;

/// A path-id provider's pid (a `/`-separated path, WebDAV) as a server that folds
/// spelling would compare it: every segment under [`fold`]. Two pids that fold alike
/// may be one resource there (the old and the new spelling of a case-only rename).
pub fn fold_path_pid(pid: &str) -> String {
    pid.split('/').map(fold).collect::<Vec<_>>().join("/")
}

/// Whether an answer about the pid `got` is one about `asked`: the same path, in whatever
/// spelling a server that folds spelling gives it. Some servers take the bytes of a name for
/// another one and answer with that entry (Nextcloud reads `caf%E9` as `café`): that says
/// nothing about the one asked for.
pub fn answers_for(got: &str, asked: &str) -> bool {
    got == asked || fold_path_pid(got) == fold_path_pid(asked)
}

/// `H(pid‖cver)`: the first 8 bytes (big-endian) of `sha256(pid ‖ 0x00 ‖ cver)`.
pub fn version_salt(pid: &str, cver: &str) -> u64 {
    let mut h = Sha256::new();
    h.update(pid.as_bytes());
    h.update([0u8]);
    h.update(cver.as_bytes());
    let d = h.finalize();
    u64::from_be_bytes(d[..8].try_into().expect("sha256 is 32 bytes"))
}

/// The effective mtime (D3): `trunc_G(base) + (H(pid‖cver) mod G)`, in ns.
///
/// The salt stays below G, so the listed timestamp truncated to G (and so the reader's
/// `int(mtime)`) is unchanged, while two versions within one G still differ.
pub fn effective_mtime_ns(base_ms: i64, granularity_ns: i64, pid: &str, cver: &str) -> i128 {
    let g = i128::from(granularity_ns.max(1));
    let base = i128::from(base_ms) * 1_000_000;
    let trunc = base - base.rem_euclid(g);
    trunc + i128::from(version_salt(pid, cver)) % g
}

/// Order root candidates canonically (D5, the reader's rule): a root whose parent is
/// the account's top folder `top` first, then the oldest created, then the smallest
/// pid (byte order). The first is the write root. Duplicate pids are dropped.
pub fn sort_roots_canonical(v: &mut Vec<RNode>, top: Option<&str>) {
    let below_top = |n: &RNode| u8::from(top.is_none_or(|t| n.parent.as_deref() != Some(t)));
    v.sort_by(|a, b| {
        (below_top(a), a.created_ms, &a.pid).cmp(&(below_top(b), b.created_ms, &b.pid))
    });
    let mut seen = HashSet::new();
    v.retain(|n| seen.insert(n.pid.clone()));
}

/// Per-user files a duplicate-folder merge never trashes: both copies move into the
/// canonical folder (their contents merge by key, so neither copy is a loser).
/// Compared folded.
pub const KEEP_BOTH_FOLDED: [&str; 3] = ["volume-data.json", "goals.json", "positions.json"];

/// Bunko's status files: kept by a merge like [`KEEP_BOTH_FOLDED`], but by exact name
/// (Bunko writes only this spelling).
pub const CONTROL_FILES: [&str; 2] = [".mokuro-bunko.json", ".mokuro-queue.json"];

/// A series' OCR queue file (queue file v2): the lease holder's status writer
/// regenerates it, so a duplicate-folder merge keeps the newer copy and trashes the
/// other (it is not kept twice).
pub use bunko_core::names::SERIES_QUEUE_FILE;

/// The leftover root queue file of a 0.8 pre-release (queue file v2 §3): never written
/// any more; the lease holder deletes it.
pub const ROOT_QUEUE_FILE: &str = ".mokuro-queue.json";

/// `rel` names a series' queue file: two segments or more, the last folding to
/// [`SERIES_QUEUE_FILE`].
pub fn is_series_queue_path(rel: &crate::index::RelPath) -> bool {
    let segs = rel.segments();
    segs.len() >= 2
        && segs
            .last()
            .is_some_and(|n| bunko_core::names::is_fixed_name(n, SERIES_QUEUE_FILE))
}

/// A merge moves every copy of `name` in, never trashing one (same-name collision
/// rule). History `.events` files and `profiles.json` are not kept twice: the newer
/// write wins, as the reader's own import does.
pub fn dedup_keeps_both(name: &str) -> bool {
    KEEP_BOTH_FOLDED.contains(&fold(name).as_str()) || CONTROL_FILES.contains(&name)
}

/// The local folder driver's in-folder trash (D16).
pub const FOLDER_TRASH_DIR: &str = ".mokuro-bunko-trash";

/// The suffix every file the local folder driver trashes gets, so no reader lists it.
pub const TRASHED_SUFFIX: &str = ".bunko-trashed";

/// A name Bunko reserves on the provider for its own transient files: the WebDAV
/// driver's staged uploads (`.bunko-<file>-<op>.tmp`, and `.<name>.bunko-<op>.tmp` as
/// earlier versions named them), the folder driver's (`.bunko-<token>.tmp`) and its
/// case-rename stops (`.bunko-case-*`), probe leftovers (`.bunko-probe-*`), and the folder
/// driver's trash (`.mokuro-bunko-trash`, and `*.bunko-trashed` files). Compared folded, because a case-insensitive provider
/// resolves any spelling to the same node. The store never lists one, and its shim
/// never creates, moves or removes one.
pub fn is_reserved_name(seg: &str) -> bool {
    let s = fold(seg);
    s.starts_with(".bunko-probe-")
        || s.starts_with(".bunko-case-")
        || (s.starts_with('.') && s.ends_with(".tmp") && s.contains(".bunko-"))
        || s == FOLDER_TRASH_DIR
        || s.ends_with(TRASHED_SUFFIX)
}

/// How old a plain file called `name` must be to be junk: a leftover nobody comes back
/// to. A staged upload of Bunko's own ([`is_reserved_name`] has the forms) after a day, a
/// browser's swap file after ten minutes. `None` for any other name, a case-rename stop
/// (`.bunko-case-*`) above all: it can be the only name a file of the owner's has.
#[cfg(any(feature = "folder", feature = "webdav", feature = "testing", test))]
pub(crate) fn junk_after(name: &str) -> Option<std::time::Duration> {
    use std::time::Duration;
    let s = fold(name);
    let staged = s.starts_with('.')
        && s.ends_with(".tmp")
        && s.contains(".bunko-")
        && !s.starts_with(".bunko-case-")
        && !s.starts_with(".bunko-probe-");
    if staged {
        Some(Duration::from_secs(24 * 3600))
    } else if s.ends_with(".crswap") {
        Some(Duration::from_secs(600))
    } else {
        None
    }
}

/// A file that macOS or Windows writes into a folder by itself: how the folder looks there.
pub(crate) fn is_folder_litter(name: &str) -> bool {
    matches!(
        fold(name).as_str(),
        ".ds_store" | "thumbs.db" | "desktop.ini"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Only a name Bunko or a browser gives a file for a while is ever junk, and never the
    /// stop of a case rename.
    #[test]
    fn only_leftovers_are_junk() {
        let day = Some(Duration::from_secs(24 * 3600));
        for (name, after) in [
            (".v1.cbz.bunko-1f.tmp", day),
            (".bunko-0123456789abcdef.tmp", day),
            (".V1.CBZ.BUNKO-1F.TMP", day),
            ("v1.cbz.crswap", Some(Duration::from_secs(600))),
            (".bunko-case-0123456789abcdef.tmp", None),
            (".bunko-probe-1f.tmp", None),
            ("v1.cbz.bunko-1f.tmp", None),
            ("v1.cbz.bunko-trashed", None),
            (".v1.cbz.tmp", None),
            ("v1.cbz", None),
            ("", None),
        ] {
            assert_eq!(junk_after(name), after, "{name:?}");
        }
    }

    #[test]
    fn a_name_that_cannot_travel_is_marked_and_any_other_is_shown_as_it_is() {
        for (raw, shown) in [
            ("Ranma 1/2", "Ranma 1␛／2"),
            ("a\\b", "a␛＼b"),
            ("X: 1", "X␛： 1"),
            (".X: 1", ".X␛： 1"),
            ("...X: 1", "...X␛： 1"),
            ("\u{212A}: 1", "\u{212A}␛： 1"),
            ("D\u{200B}: Gray", "D\u{200B}␛： Gray"),
            ("\u{200B}D: Gray", "\u{200B}D␛： Gray"),
            ("ſ: 1", "ſ␛： 1"),
            ("ı: 1", "ı␛： 1"),
            ("Icon\r", "Icon␛013"),
            ("\0\x7f", "␛000␛127"),
            (".", "␛046"),
            ("..", "␛046␛046"),
            (".\u{200B}.", "␛046\u{200B}␛046"),
            ("", "␛"),
            ("\u{200B}", "␛\u{200B}"),
            ("␛", "␛␛"),
            ("␛／", "␛␛／"),
            ("␛013", "␛␛013"),
        ] {
            assert_eq!(mark(raw.as_bytes()), shown, "{raw:?}");
            assert_eq!(unmark(shown).as_deref(), Some(raw.as_bytes()), "{shown}");
            assert!(is_safe_segment(shown), "{shown}");
        }
        assert_eq!(mark(b"caf\xe9 \xff.cbz"), "caf␛233 ␛255.cbz");
        assert_eq!(unmark("caf␛233").as_deref(), Some(&b"caf\xe9"[..]));
        for same in [
            "Re:Zero 1.cbz",
            "XY: 1",
            "X.: 1",
            "X\u{301}: 1",
            "1: 2",
            "é: 1",
            "Ranma 1／2",
            "...",
            "..a",
            "CON",
            "dot.",
            "a\u{85}b",
            "Cafe\u{301}.cbz",
        ] {
            assert_eq!(mark(same.as_bytes()), same);
            assert!(is_safe_segment(same), "{same:?}");
        }
    }

    #[test]
    fn a_mark_that_bunko_does_not_write_is_refused() {
        for bad in [
            "a␛",
            "a␛\u{200B}",
            "␛\u{200B}x",
            "␛x",
            "␛1",
            "␛12",
            "␛256",
            "␛１３",
            // Characters and names that need no mark, or another one.
            "␛097",
            "␛047",
            "␛092",
            "␛058",
            "Re␛：Zero",
            "␛046a",
            "␛046␛046␛046",
            "␛046\u{200B}.",
            "a␛046",
            "caf␛195␛169",
            // The name itself, where the mark is due.
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            ".\u{200B}",
            "\u{200B}",
            "X: 1",
            "..X: 1",
            "\u{212A}: 1",
            "ſ: 1",
            "X\u{200B}: 1",
            "Icon\r",
        ] {
            assert_eq!(unmark(bad), None, "{bad:?}");
            assert!(!is_safe_segment(bad), "{bad:?}");
            assert_eq!(path_name(bad), None, "{bad:?}");
        }
    }

    /// No character folds to one a mark is made of or stands for, so none can hide there.
    #[test]
    fn the_fold_makes_no_character_that_the_marks_look_at() {
        let marks = ['.', '/', '\\', ':', '／', '＼', '：', SIGN];
        for c in '\0'..=char::MAX {
            let folded = fold(&c.to_string());
            assert!(folded.is_empty() || !is_default_ignorable(c), "{c:?}");
            assert!(
                folded
                    .chars()
                    .all(|f| f == c || !(marks.contains(&f) || f.is_ascii_control())),
                "{c:?} folds to {folded:?}"
            );
        }
    }

    /// Names made of the pieces the rule looks at, over and over: a mark gives the name
    /// back, in either Unicode form, and is one path part on every host. Two names are one
    /// under the fold as shown exactly when they are one in the storage: what an account
    /// owns, what a merge joins and which files are a volume's are decided on it.
    #[test]
    fn every_name_has_one_mark_and_comes_back_from_it() {
        const PIECES: [&[u8]; 32] = [
            b"/",
            b"\\",
            b":",
            b".",
            b"..",
            b" ",
            b"X",
            b"k",
            b"1",
            b"013",
            b"\r",
            b"\0",
            b"\x7f",
            b"\xff",
            b"\x85",
            b"\xc3",
            b"\xa9",
            "é".as_bytes(),
            "e\u{301}".as_bytes(),
            "\u{301}".as_bytes(),
            "\u{212A}".as_bytes(),
            b"x",
            "ſ".as_bytes(),
            "ı".as_bytes(),
            "\u{200B}".as_bytes(),
            "\u{85}".as_bytes(),
            "␛".as_bytes(),
            "／".as_bytes(),
            "＼".as_bytes(),
            "：".as_bytes(),
            "が".as_bytes(),
            b".cbz",
        ];
        let mut seed = 0x2026_1223_u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % n
        };
        let mut shown_as = std::collections::HashMap::new();
        let mut one = std::collections::HashMap::new();
        let mut one_shown = std::collections::HashMap::new();
        for _ in 0..200_000 {
            let raw: Vec<u8> = (0..next(6))
                .flat_map(|_| PIECES[next(32)].to_vec())
                .collect();
            let shown = mark(&raw);
            assert_eq!(unmark(&shown).as_ref(), Some(&raw), "{shown:?}");
            let composed = nfc(shown.as_bytes());
            assert_eq!(nfc(composed.as_bytes()), composed);
            for name in [&shown, &composed] {
                assert!(is_safe_segment(name), "{name:?} of {raw:?}");
                assert!(!name.contains(['/', '\\']) && !name.chars().any(|c| c.is_ascii_control()));
                assert!(!matches!(name.as_str(), "" | "." | ".."));
                // `C:` at the start is a drive on Windows, whatever follows.
                let b = name.as_bytes();
                assert!(
                    !(b[0].is_ascii_alphabetic() && b.get(1) == Some(&b':')),
                    "{name:?}"
                );
            }
            // Two names meet only as two Unicode forms of one.
            if let Ok(text) = std::str::from_utf8(&raw) {
                let name = nfc(text.as_bytes());
                assert_eq!(mark(name.as_bytes()), composed, "{raw:?}");
                let first = shown_as.entry(composed).or_insert_with(|| name.clone());
                assert_eq!(*first, name);
                let (a, b) = (fold(text), fold(&shown));
                assert_eq!(one.entry(a.clone()).or_insert(b.clone()), &b, "{raw:?}");
                assert_eq!(one_shown.entry(b).or_insert(a.clone()), &a, "{raw:?}");
            }
            // The name of a staged upload beside it.
            let temp = [b".", &raw[..], b".bunko-1.tmp"].concat();
            assert!(is_safe_segment(&mark(&temp)) && is_reserved_name(&mark(&temp)));
            // Turned back for a path, it is one part of it.
            if let Some(raw) = path_name(&shown) {
                assert!(!raw.contains(&b'/') && !raw.contains(&0));
                let mut parts = raw.split(|b| *b == b'\\');
                assert!(!parts.any(|p| matches!(p, b"." | b"..")), "{shown:?}");
            }
        }
    }

    #[test]
    fn a_name_turned_back_for_a_path_never_leaves_its_folder() {
        for bad in [
            "a␛／b",
            "␛／",
            "␛",
            "␛046",
            "␛046␛046",
            "␛000",
            "..␛＼x",
            "a␛＼..␛＼b",
            "a␛＼.",
            "a␛＼.. ",
            "a␛＼ .␛＼b",
        ] {
            assert!(is_safe_segment(bad), "{bad}");
            assert_eq!(path_name(bad), None, "{bad}");
        }
        for (ok, raw) in [
            ("Re:Zero 1.cbz", &b"Re:Zero 1.cbz"[..]),
            ("X␛： 1", b"X: 1"),
            ("a␛＼b", b"a\\b"),
            ("a␛＼..b␛＼c..", b"a\\..b\\c.."),
            ("Icon␛013", b"Icon\r"),
            ("caf␛233", b"caf\xe9"),
        ] {
            assert_eq!(path_name(ok).as_deref(), Some(raw), "{ok}");
        }
    }

    #[test]
    fn an_answer_is_for_its_own_path_in_any_spelling() {
        for (got, asked) in [
            ("S/v1.cbz", "S/v1.cbz"),
            ("s/V1.CBZ", "S/v1.cbz"),
            ("Caf\u{e9}/1.cbz", "Cafe\u{301}/1.cbz"),
            ("", ""),
        ] {
            assert!(answers_for(got, asked), "{got} for {asked}");
        }
        for (got, asked) in [
            // What Nextcloud makes of a byte that is not UTF-8.
            ("S/caf\u{e9}.cbz", "S/caf␛233.cbz"),
            ("S/v1.cbz", "S/v1.mokuro"),
            ("S", "S/v1.cbz"),
            ("T/v1.cbz", "S/v1.cbz"),
            ("", "S"),
        ] {
            assert!(!answers_for(got, asked), "{got} for {asked}");
        }
    }

    fn root(pid: &str, parent: &str, created_ms: i64) -> RNode {
        RNode {
            pid: pid.into(),
            parent: Some(parent.into()),
            name_raw: b"mokuro-reader".to_vec(),
            is_dir: true,
            size: 0,
            base_mtime_ms: 0,
            created_ms,
            version: String::new(),
            cver: String::new(),
            pin: None,
            hash: None,
            trashed: false,
        }
    }

    fn pids(v: &[RNode]) -> Vec<&str> {
        v.iter().map(|n| n.pid.as_str()).collect()
    }

    #[test]
    fn sort_roots_canonical_puts_top_level_first_then_oldest_then_smallest_pid() {
        let mut v = vec![
            root("nested-old", "some-folder", 1),
            root("top-new", "top", 30),
            root("top-b", "top", 20),
            root("top-a", "top", 20),
            root("top-new", "top", 30),
        ];
        sort_roots_canonical(&mut v, Some("top"));
        assert_eq!(pids(&v), ["top-a", "top-b", "top-new", "nested-old"]);
        // The account top unknown: age, then pid.
        sort_roots_canonical(&mut v, None);
        assert_eq!(pids(&v), ["nested-old", "top-a", "top-b", "top-new"]);
    }

    #[test]
    fn reserved_names_cover_every_driver_internal_name() {
        for n in [
            ".bunko-probe-x1",
            ".Vol 1.cbz.bunko-17.tmp",
            ".bunko-0123456789abcdef.tmp",
            ".bunko-case-77.tmp",
            ".BUNKO-CASE-77",
            ".mokuro-bunko-trash",
            ".Mokuro-Bunko-Trash",
            "Vol 1.cbz.bunko-trashed",
            "catalog.json.BUNKO-TRASHED",
        ] {
            assert!(is_reserved_name(n), "{n}");
        }
        for n in [
            "Vol 1.cbz",
            ".mokuro-bunko.json",
            ".mokuro-queue.json",
            "bunko-case.txt",
            ".mokuro-bunko-trash.txt",
            "x.bunko-trashed.cbz",
            "a.tmp",
        ] {
            assert!(!is_reserved_name(n), "{n}");
        }
    }

    #[test]
    fn dedup_keeps_both_folds_the_user_files_and_matches_control_files_exactly() {
        for n in ["volume-data.json", "Goals.JSON", "POSITIONS.json"] {
            assert!(dedup_keeps_both(n), "{n}");
        }
        for n in [".mokuro-bunko.json", ".mokuro-queue.json"] {
            assert!(dedup_keeps_both(n), "{n}");
        }
        for n in [
            ".Mokuro-Bunko.json",
            ".mokuro-queue.JSON",
            "profiles.json",
            "series.json",
            "2026-10.events",
            "volume-data.json.bak",
        ] {
            assert!(!dedup_keeps_both(n), "{n}");
        }
    }
}
