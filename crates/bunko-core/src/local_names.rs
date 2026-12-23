//! Names of library entries on this server's own disk.
//!
//! A library elsewhere (a cloud account, a WebDAV server) holds names Windows cannot:
//! `Re:Zero 1`, `Who?`, `CON`. Two kinds of files are kept on this disk under such
//! names: the accounts' corrections (`users/<u>/edits/<library path>`) and the export
//! made when a library is disconnected. On Windows they get a name that can be read
//! back; everywhere else the name is used as it is.
//!
//! What Windows refuses is written as [`MARK`] and three digits, the character's
//! number: `Who?` is `Who␛063`. That is `<>:"/\|?*` and the control characters 0 to 31
//! anywhere, a dot or a space at the end, and the first letter of a device name
//! (`CON.mokuro` is `␛067ON.mokuro`). The mark itself is written twice.
//!
//! Compare names after [`library_name`], never as they stand on the disk: the first
//! letter of a device name is a different number in each case.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::names::is_windows_device_name;

/// Stands before every character that is written as something else (U+241B, SYMBOL FOR
/// ESCAPE).
pub const MARK: char = '\u{241B}';

static WINDOWS_RULES: AtomicBool = AtomicBool::new(cfg!(windows));

/// Windows' rules on this host too, for the rest of the process: for tests of what
/// uses these names.
#[doc(hidden)]
pub fn use_windows_rules() {
    WINDOWS_RULES.store(true, Ordering::Relaxed);
}

/// The name on this disk for the library entry `name`.
pub fn local_name(name: &str) -> Cow<'_, str> {
    if WINDOWS_RULES.load(Ordering::Relaxed) {
        escape(name)
    } else {
        Cow::Borrowed(name)
    }
}

/// The library entry that the name `local` on this disk stands for.
pub fn library_name(local: &str) -> Cow<'_, str> {
    if WINDOWS_RULES.load(Ordering::Relaxed) {
        unescape(local)
    } else {
        Cow::Borrowed(local)
    }
}

/// `COM¹` to `COM³` and `LPT¹` to `LPT³` are devices too.
fn is_device(name: &str) -> bool {
    is_windows_device_name(name)
        || (name.contains(['¹', '²', '³'])
            && is_windows_device_name(&name.replace(['¹', '²', '³'], "1")))
}

fn escape(name: &str) -> Cow<'_, str> {
    let device = is_device(name);
    let refused = |at: usize, c: char| match c {
        '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f' => true,
        '.' | ' ' => at + 1 == name.len(),
        _ => device && at == 0,
    };
    if !name.char_indices().any(|(i, c)| c == MARK || refused(i, c)) {
        return Cow::Borrowed(name);
    }
    let mut out = String::with_capacity(name.len() + 8);
    for (i, c) in name.char_indices() {
        if c == MARK {
            out.extend([MARK, MARK]);
        } else if refused(i, c) {
            out.push_str(&format!("{MARK}{:03}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// The inverse of [`escape`]. A name that [`escape`] does not make stands for itself.
fn unescape(local: &str) -> Cow<'_, str> {
    let read = || {
        let mut out = String::with_capacity(local.len());
        let mut rest = local;
        while let Some(at) = rest.find(MARK) {
            out.push_str(&rest[..at]);
            rest = &rest[at + MARK.len_utf8()..];
            if let Some(after) = rest.strip_prefix(MARK) {
                out.push(MARK);
                rest = after;
            } else {
                let digits = rest.get(..3)?;
                out.push(char::from(digits.parse::<u8>().ok()?));
                rest = &rest[3..];
            }
        }
        out.push_str(rest);
        Some(out)
    };
    if !local.contains(MARK) {
        return Cow::Borrowed(local);
    }
    match read() {
        Some(name) if escape(&name) == local => Cow::Owned(name),
        _ => Cow::Borrowed(local),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_windows_refuses_are_written_and_read_back() {
        for (name, local) in [
            ("Re:Zero 1", "Re␛058Zero 1"),
            ("Who?", "Who␛063"),
            ("Who?.edit.mokuro", "Who␛063.edit.mokuro"),
            ("a<b>c\"d|e*f", "a␛060b␛062c␛034d␛124e␛042f"),
            ("a\\b", "a␛092b"),
            ("Icon\r", "Icon␛013"),
            ("Vol 1.", "Vol 1␛046"),
            ("Vol. 1 ", "Vol. 1␛032"),
            ("Wait...", "Wait..␛046"),
            ("CON", "␛067ON"),
            ("con.edit.mokuro", "␛099on.edit.mokuro"),
            ("Nul .cbz", "␛078ul .cbz"),
            ("lpt1.x.y", "␛108pt1.x.y"),
            ("COM²", "␛067OM²"),
            ("a␛b", "a␛␛b"),
            ("␛063", "␛␛063"),
        ] {
            assert_eq!(escape(name), local, "{name:?}");
            assert_eq!(unescape(local), name, "{local:?}");
            // What is written is itself a name Windows takes, once and for all.
            assert!(!is_device(local), "{local:?}");
            assert!(!local.ends_with(['.', ' ']), "{local:?}");
            assert!(
                !local.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*', '\r']),
                "{local:?}"
            );
        }
    }

    #[test]
    fn every_other_name_stays_as_it_is() {
        for name in [
            "",
            "Vol 1.cbz",
            "巻 1：上.mokuro",
            ".hidden",
            "console",
            "COM10",
            "a.b c",
            "Ⅷ￼",
        ] {
            assert_eq!(escape(name), name);
            assert_eq!(unescape(name), name);
        }
        // Not a name this makes: it stands for itself, and so two names on the disk
        // never stand for one entry.
        for odd in ["a␛", "a␛06", "a␛065b", "a␛300b", "a␛é12", "␛+63", "a␛046b"] {
            assert_eq!(unescape(odd), odd, "{odd:?}");
        }
    }

    /// Two entries never share a name on the disk, whatever they are called.
    #[test]
    fn different_names_stay_different() {
        let parts = ["C", "O", "N", "␛", "0", "6", "3", "?", ":", ".", " ", "1"];
        let mut all = vec![String::new()];
        for _ in 0..4 {
            all = all
                .iter()
                .flat_map(|a| parts.map(|p| format!("{a}{p}")))
                .collect();
        }
        let local: std::collections::HashSet<String> =
            all.iter().map(|n| escape(n).into_owned()).collect();
        assert_eq!(local.len(), all.len());
        assert!(all.iter().all(|n| unescape(&escape(n)) == n.as_str()));
    }

    #[test]
    fn only_windows_needs_other_names() {
        assert_eq!(
            local_name("Who?"),
            if cfg!(windows) { "Who␛063" } else { "Who?" }
        );
        assert_eq!(library_name(&local_name("Who?")), "Who?");
    }
}
