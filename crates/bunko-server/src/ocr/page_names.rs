//! The pages a `.mokuro` with bad content still names ([`super::unusable`]): one that
//! breaks off or has a mistake in it, compressed or not, or is in another encoding.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use bunko_library::compat::Named;
use bunko_library::sidecar;
use bunko_store::fs;

use crate::thumbs::{LOST, MAX_ODD, MAX_PACKED, decoded, utf16_unit};

/// More pages than any volume has.
const MAX_PAGES: usize = 50_000;
/// Longer than the name of any page.
const MAX_NAME: usize = 4096;
/// Longer than the names of all pages of any volume.
const MAX_NAMES: usize = 16 << 20;

/// The pages a file names, as far as they can be read.
#[derive(Debug, Default, PartialEq)]
pub(super) struct PageNames {
    pub names: Vec<String>,
    /// Pages it has besides, whose names cannot be read.
    pub lost: usize,
    pub named: Named,
}

/// Read the names in the file at `path`, of at most `cap` bytes, inflated or not. One that
/// takes more memory than the look at its content may is an error, not read in part.
pub(super) fn read(path: &Path, cap: u64) -> io::Result<PageNames> {
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let data = sidecar::read_capped_from(file, len, cap)?;
    // A share can end a read early without an error.
    if data.len() as u64 != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    names_in(data, cap)
}

fn names_in(mut data: Vec<u8>, cap: u64) -> io::Result<PageNames> {
    let mut named = Named::All;
    for again in 0..MAX_PACKED {
        if !data.starts_with(b"\x1f\x8b") {
            break;
        }
        let cap = if again > 0 { cap.min(MAX_ODD) } else { cap };
        let (inflated, wrong) = sidecar::gunzip_start(&data, cap)?;
        data = inflated;
        if wrong {
            named = Named::Doubtful;
        }
    }
    let part = |named| match named {
        Named::All => Named::Some,
        named => named,
    };
    if utf16_unit(&data).is_some() && data.len() as u64 > MAX_ODD {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let (text, _) = decoded(data);
    let text = text.trim_start_matches('\u{feff}');
    // Any other, one with a lost byte too, cannot be compared.
    let whole = |name: &String| !name.is_empty() && name.len() <= MAX_NAME && !name.contains(LOST);
    // With bytes lost inside its strings alone the text still is JSON.
    let compiled = sidecar::compile_text(text, MAX_PAGES);
    if let Some(paths) = compiled.and_then(|c| c.pages?.paths) {
        let pages = paths.len();
        let names: Vec<String> = paths.into_iter().flatten().filter(whole).collect();
        let lost = pages - names.len();
        if lost > 0 {
            named = part(named);
        }
        if names.iter().map(String::len).sum::<usize>() > MAX_NAMES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        return Ok(PageNames { names, lost, named });
    }
    // Once each: a text that was written again behind a part of itself has them twice. Two
    // that lost bytes may look the same and be two.
    let mut seen = HashSet::new();
    let (mut names, mut lost, mut long) = (Vec::new(), 0, 0);
    for name in named_anywhere(text) {
        if !whole(&name) {
            lost += 1;
        } else if seen.insert(name.clone()) {
            long += name.len();
            names.push(name);
        }
        if names.len() + lost > MAX_PAGES || long > MAX_NAMES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
    }
    let named = part(named);
    Ok(PageNames { names, lost, named })
}

/// Each `"img_path": "<name>"` in a text that is no JSON as a whole. No bracket or quote
/// says where in it one is: a mistake, or the second byte of a character in another
/// encoding, may have shifted them all. What says that it is a key is what is right beside
/// it; in an OCR line its quotes would have a backslash before them. A name that is no
/// text (a lost byte took its backslash) has [`LOST`] in it; one that breaks off is none.
fn named_anywhere(text: &str) -> impl Iterator<Item = String> + '_ {
    const KEY: &str = "\"img_path\"";
    let space = [' ', '\t', '\r', '\n'];
    text.match_indices(KEY).filter_map(move |(at, _)| {
        let before = text[..at].trim_end_matches(space);
        let behind = text[at + KEY.len()..].trim_start_matches(space);
        let name = behind
            .strip_prefix(':')
            .filter(|_| before.ends_with(['{', ',']))?;
        let mut value = serde_json::Deserializer::from_str(name).into_iter::<String>();
        match value.next()? {
            Ok(name) => Some(name),
            Err(e) if e.is_eof() => None,
            Err(_) => {
                let (raw, _) = name
                    .trim_start_matches(space)
                    .strip_prefix('"')?
                    .split_once('"')?;
                Some(raw.chars().take(MAX_NAME).chain([LOST]).collect())
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const CAP: u64 = 1 << 20;

    fn gzipped(data: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(data).unwrap();
        gz.finish().unwrap()
    }

    fn joined(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn the_names_that_can_be_read() {
        let whole = br#"{"pages":[{"img_path":"a/1.png","blocks":[{"lines":["x"]}]},{"blocks":[],"img_path" : "\u3042\"2.png"}]}"#;
        let both = ["a/1.png", "あ\"2.png"];
        let one = ["a/1.png"];
        let cases: Vec<(&str, Vec<u8>, &[&str], bool)> = vec![
            ("whole", whole.to_vec(), &both, true),
            ("a mark before it", joined(&[b"\xef\xbb\xbf", whole]), &both, true),
            ("compressed twice", gzipped(&gzipped(whole)), &both, true),
            ("cut behind the names", whole[..whole.len() - 1].to_vec(), &both, false),
            ("cut in a name", whole[..whole.len() - 8].to_vec(), &one, false),
            (
                "a mistake before the names",
                joined(&[br#"{"version":1,,"#, &whole[1..]]),
                &both,
                false,
            ),
            (
                "a byte lost in a line",
                br#"{"pages":[{"img_path":"1.png","blocks":[{"lines":["#
                    .iter()
                    .chain(b"\"a\xffb\"]}]}]}")
                    .copied()
                    .collect(),
                &["1.png"],
                true,
            ),
            (
                "a byte lost in a name",
                b"{\"pages\":[{\"img_path\":\"1.png\"},{\"img_path\":\"\xff2.png\"}]}".to_vec(),
                &["1.png"],
                false,
            ),
            (
                "a byte lost in a key",
                b"{\"p\xffges\":[{\"img_path\":\"1.png\"}]}".to_vec(),
                &["1.png"],
                false,
            ),
            (
                "a page without a name",
                br#"{"pages":[{"img_path":"1.png"},{"img_path":null}]}"#.to_vec(),
                &["1.png"],
                false,
            ),
            (
                // Each second byte is a backslash; the last name begins with one of them.
                "Shift_JIS",
                b"{\"pages\":[{\"img_path\":\"1.png\",\"blocks\":[{\"lines\":[\"\x95\x5c\"]}]},{\"img_path\":\"2.png\",\"blocks\":[{\"lines\":[\"\x83\x5c\",\"\x95\x5c\"]}]},{\"img_path\":\"\x95\x5c3.png\"},{\"img_path\":\"4.png\"}]}".to_vec(),
                &["1.png", "2.png", "4.png"],
                false,
            ),
            (
                "the word in a line, in a layer that breaks off",
                br#"{"pages":[{"img_path":"1.png","blocks":[{"lines":["{\"img_path\":\"no.png\"}","img_path",",\"img_path","x"]}]},"#.to_vec(),
                &["1.png"],
                false,
            ),
            (
                "UTF-16 that breaks off",
                std::str::from_utf8(&whole[..whole.len() - 1])
                    .unwrap()
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
                &both,
                false,
            ),
            (
                "written again behind a part of it",
                br#"{"pages":[{"img_path":"1.png"},{"img_path":"2.png"},{"pages":[{"img_path":"1.png"},{"img_path":"2.png"},{"img_path":"3.png"}]}"#.to_vec(),
                &["1.png", "2.png", "3.png"],
                false,
            ),
            ("no pages", b"{\"pages\":[".to_vec(), &[], false),
            ("zeros", vec![0; 200], &[], false),
        ];
        for (what, data, names, all) in cases {
            let found = names_in(data, CAP).unwrap();
            let named = if all { Named::All } else { Named::Some };
            let lost = usize::from(matches!(
                what,
                "a byte lost in a name" | "a page without a name" | "Shift_JIS"
            ));
            assert_eq!(found.lost, lost, "{what}");
            assert_eq!(
                (&found.names[..], found.named),
                (
                    &names.iter().map(|n| n.to_string()).collect::<Vec<_>>()[..],
                    named
                ),
                "{what}"
            );
        }
    }

    /// Of a compressed file that breaks off or has wrong bytes, all that comes before.
    #[test]
    fn the_names_in_a_damaged_gzip() {
        // Digits that hardly compress: the names are spread over the whole file.
        let page = |n: u32| {
            let line: String = (0..200)
                .map(|i| (i * n * 7919 % 10007).to_string())
                .collect();
            format!(r#"{{"img_path":"{n}.png","blocks":[{{"lines":["{line}"]}}]}}"#)
        };
        let pages: Vec<String> = (1..=300).map(page).collect();
        let gz = gzipped(format!(r#"{{"pages":[{}]}}"#, pages.join(",")).as_bytes());
        let all = names_in(gz.clone(), CAP).unwrap();
        assert_eq!((all.names.len(), all.named), (300, Named::All));
        let half = names_in(gz[..gz.len() / 2].to_vec(), CAP).unwrap();
        assert!(
            (100..200).contains(&half.names.len()),
            "{}",
            half.names.len()
        );
        assert!(half.named == Named::Some && all.names.starts_with(&half.names));
        // Wrong bytes: what is read up to them, and maybe names that they make.
        let mut wrong = gz.clone();
        let (at, end) = (gz.len() / 2, gz.len() / 2 + 200);
        wrong[at..end].fill(0xff);
        let found = names_in(wrong, CAP).unwrap();
        assert!(all.names[..100].iter().all(|n| found.names.contains(n)));
        assert_eq!(found.named, Named::Doubtful);
        // With a wrong checksum nobody knows which bytes are.
        let mut wrong = gz.clone();
        let crc = gz.len() - 8;
        wrong[crc] ^= 0xff;
        let found = names_in(wrong, CAP).unwrap();
        assert_eq!((found.names, found.named), (all.names, Named::Doubtful));
    }

    /// What would take too much memory is not read in part: the file stays.
    #[test]
    fn a_text_that_is_too_long_is_not_read() {
        let refused = |data: Vec<u8>, cap: u64| {
            names_in(data, cap)
                .map(|n| n.names.len())
                .map_err(|e| e.kind())
        };
        let large = Err(io::ErrorKind::FileTooLarge);
        let text = vec![b' '; 4 << 10];
        assert_eq!(refused(gzipped(&text), 4 << 10), Ok(0));
        assert_eq!(refused(gzipped(&text), (4 << 10) - 1), large);
        // Compressed again, in a file that breaks off, and UTF-16.
        let long = vec![b' '; MAX_ODD as usize + 1];
        let cap = 4 * MAX_ODD;
        let mut again = gzipped(&gzipped(&long));
        again.truncate(again.len() - 4);
        assert_eq!(refused(again, cap), large);
        assert_eq!(refused(gzipped(&long), cap), Ok(0));
        let mut utf16 = long;
        utf16[..2].copy_from_slice(b"\xff\xfe");
        assert_eq!(refused(utf16, cap), large);
        // More names than any volume has.
        let mut many = String::from("{\"pages\":[");
        for n in 0..=MAX_PAGES {
            many.push_str(&format!("{{\"img_path\":\"{n}\"}},"));
        }
        assert_eq!(refused(many.clone().into_bytes(), cap), large);
        many.replace_range(many.len() - 1.., "]}");
        assert_eq!(refused(many.into_bytes(), cap), large);
        // And longer ones.
        let name = "n".repeat(MAX_NAME - 5);
        let mut long = String::from("{\"pages\":[");
        for n in 0..MAX_NAMES / MAX_NAME + 10 {
            long.push_str(&format!("{{\"img_path\":\"{n:05}{name}\"}},"));
        }
        assert_eq!(refused(long.clone().into_bytes(), cap), large);
        long.replace_range(long.len() - 1.., "]}");
        assert_eq!(refused(long.into_bytes(), cap), large);
        // Pages that say nothing: those that do are found without a list of all.
        let empty = "0,".repeat(MAX_PAGES);
        let empty = format!(r#"{{"pages":[{empty}{{"img_path":"1.png"}}]}}"#);
        let found = names_in(empty.into_bytes(), cap).unwrap();
        assert_eq!((found.names.len(), found.lost), (1, 0));
    }

    #[test]
    fn a_file_over_the_cap_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("V.mokuro");
        // unmounted: a fixture.
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, br#"{"pages":[{"img_path":"1.png"}]}"#).unwrap();
        assert_eq!(read(&path, CAP).unwrap().names, ["1.png"]);
        let refused = read(&path, 10).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::FileTooLarge);
    }
}
