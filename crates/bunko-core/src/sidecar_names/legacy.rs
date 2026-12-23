//! How released Mokuro Reader reads sidecar names, for doctor's reports and for one
//! refusal (`bunko_dav`'s layer PUT: a correction is not saved into a shared file such a
//! reader does not show). Nothing else is decided here: Bunko reads, writes, governs and
//! sweeps every name by rule 2 ([`super`]).
//!
//! Both released rules are `classifyMokuroSidecar` as shipped: `.cbz`, `.mokuro` and
//! `.mokuro.gz` are matched on the name's Unicode lowercase and cut off the name by
//! length, and a layer id is the last segment of the base, matched against
//! `^[a-z0-9-]{1,32}$`. They differ in two things ([`Released`]):
//!
//! - 1.10.0 and earlier ("R0") compare stems lowercased, without NFC, and lowercase the
//!   id;
//! - 1.11 and 1.12 (sidecar names rule 1) compare stems NFC, then lowercased, and take
//!   the id as written (`V.EDIT.mokuro` is no volume's file).
//!
//! Each joins less than fold v2 (every pair they join, the fold joins), so they attribute
//! a subset of what rule 2 does, with one exception: archives `A` and `B` where `B`'s
//! stem folds like `A`'s stem plus `.<id>` but does not compare like it (`STRASSE.fix.cbz`
//! beside `Straße.cbz`): they show `Straße.fix.mokuro` as `A`'s layer `fix`, rule 2 as
//! `B`'s primary ([`DiffKind::Misread`]). Every other difference is a file rule 2
//! attributes and they do not see at all ([`DiffKind::Unseen`]: `STRASSE.mokuro` beside
//! `Straße.cbz`).

use unicode_normalization::UnicodeNormalization;

use super::{Folder, SidecarClass, classify, fold};

/// What one reading makes of a `.mokuro` name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading<'a> {
    /// The primary of the listed archive `archive`.
    Primary { archive: &'a str },
    /// Layer `id` of the listed archive `archive`.
    Layer { archive: &'a str, id: String },
    /// No archive's.
    Orphan,
}

impl Reading<'_> {
    /// The same attribution, an archive's spellings of one fold being one archive.
    fn agrees(&self, other: &Reading<'_>) -> bool {
        match (self, other) {
            (Reading::Orphan, Reading::Orphan) => true,
            (Reading::Primary { archive: a }, Reading::Primary { archive: b }) => {
                fold(a) == fold(b)
            }
            (Reading::Layer { archive: a, id: x }, Reading::Layer { archive: b, id: y }) => {
                x == y && fold(a) == fold(b)
            }
            _ => false,
        }
    }
}

/// `raw` without its last `units` UTF-16 code units (JavaScript's `slice(0, -n)`), or
/// `None` when that would split a character.
fn cut_utf16(raw: &str, units: usize) -> Option<&str> {
    let mut left = units;
    for (i, c) in raw.char_indices().rev() {
        if left == 0 {
            return Some(&raw[..i + c.len_utf8()]);
        }
        left = left.checked_sub(c.len_utf16())?;
    }
    (left == 0).then_some("")
}

fn released_mokuro(name: &str) -> Option<(&str, bool)> {
    let lower = name.to_lowercase();
    if lower.ends_with(".mokuro.gz") {
        return cut_utf16(name, 10).map(|base| (base, true));
    }
    if lower.ends_with(".mokuro") {
        return cut_utf16(name, 7).map(|base| (base, false));
    }
    None
}

fn released_cbz_stem(name: &str) -> Option<&str> {
    if name.to_lowercase().ends_with(".cbz") {
        cut_utf16(name, 4)
    } else {
        None
    }
}

fn is_released_layer_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The name rule a released Mokuro Reader pairs files by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Released {
    /// 1.10.0 and earlier.
    R0,
    /// 1.11 and 1.12: sidecar names rule 1.
    Rule1,
}

/// The listed archives as a released reader compares them: name, stem, compared stem.
type Archives<'a> = Vec<(&'a str, &'a str, String)>;

impl Released {
    /// A stem as this reader compares it.
    fn compared(self, stem: &str) -> String {
        match self {
            Released::R0 => stem.to_lowercase(),
            Released::Rule1 => stem.nfc().collect::<String>().to_lowercase(),
        }
    }

    fn archives<'a>(self, names: &[&'a str]) -> Archives<'a> {
        names
            .iter()
            .filter_map(|&n| released_cbz_stem(n).map(|stem| (n, stem, self.compared(stem))))
            .collect()
    }

    /// How this reader reads the `.mokuro` name `name` beside `archives`. Where several
    /// of them compare alike, the one spelled exactly like the stem, else the smallest,
    /// stands for them.
    fn reads<'a>(self, name: &str, archives: &Archives<'a>) -> Reading<'a> {
        let pick = |stem: &str| -> Option<&'a str> {
            let wanted = self.compared(stem);
            let found = || archives.iter().filter(|(_, _, c)| *c == wanted);
            found()
                .find(|(_, raw, _)| *raw == stem)
                .or_else(|| found().min())
                .map(|(archive, _, _)| *archive)
        };
        let Some((base, _)) = released_mokuro(name) else {
            return Reading::Orphan;
        };
        if let Some(archive) = pick(base) {
            return Reading::Primary { archive };
        }
        let Some(dot) = base.rfind('.').filter(|&dot| dot > 0) else {
            return Reading::Orphan;
        };
        let id = match self {
            Released::R0 => base[dot + 1..].to_lowercase(),
            Released::Rule1 => base[dot + 1..].to_string(),
        };
        if !is_released_layer_id(&id) {
            return Reading::Orphan;
        }
        match pick(&base[..dot]) {
            Some(archive) => Reading::Layer { archive, id },
            None => Reading::Orphan,
        }
    }
}

/// How a released reader reads the `.mokuro` name `name` in a folder whose listed files
/// are `names`.
pub fn released_reading<'a>(rule: Released, name: &str, names: &[&'a str]) -> Reading<'a> {
    rule.reads(name, &rule.archives(names))
}

/// How rule 2 reads the `.mokuro` name `name` of `folder`, the archive as it is shown
/// ([`Folder::display_archive`]).
pub fn rule2_reading<'a>(name: &str, folder: &Folder<'a>) -> Reading<'a> {
    let archive = || folder.display_archive(name);
    match classify(name, &folder.volume_stems()) {
        SidecarClass::Primary { .. } => {
            archive().map_or(Reading::Orphan, |archive| Reading::Primary { archive })
        }
        SidecarClass::Layer { id, .. } => {
            archive().map_or(Reading::Orphan, |archive| Reading::Layer {
                archive,
                id: id.into_owned(),
            })
        }
        SidecarClass::Orphan => Reading::Orphan,
    }
}

/// How a released reader's view of a name differs from rule 2's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    /// Rule 2 attributes the file; the reader calls it an orphan. Harmless: it just does
    /// not show it (respelling the file as its archive is spelled makes it visible).
    Unseen,
    /// The reader shows the file as a layer of one archive, rule 2 as the primary of
    /// another (a crafted or hand-made nested archive). Renaming that archive clears it.
    Misread,
}

/// One listed name released readers read differently from rule 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDiff<'a> {
    pub name: &'a str,
    pub rule2: Reading<'a>,
    pub released: Reading<'a>,
    /// The releases that read it so (`1.12 and earlier`).
    pub readers: &'static str,
}

impl LegacyDiff<'_> {
    pub fn kind(&self) -> DiffKind {
        if self.released == Reading::Orphan {
            DiffKind::Unseen
        } else {
            DiffKind::Misread
        }
    }
}

/// Every listed `.mokuro` of a folder whose listed files are `names` that a released
/// Mokuro Reader reads otherwise than rule 2, in listing order, once for all of them or
/// once for each way they read it (doctor: "Released readers read these differently").
pub fn released_differences<'a>(names: &[&'a str]) -> Vec<LegacyDiff<'a>> {
    let folder = Folder::new(names);
    let (r0, rule1) = (Released::R0, Released::Rule1);
    let (r0_archives, rule1_archives) = (r0.archives(names), rule1.archives(names));
    let mut out = Vec::new();
    for &name in names {
        if released_mokuro(name).is_none() && super::split_mokuro(name).is_none() {
            continue;
        }
        let rule2 = rule2_reading(name, &folder);
        let by_r0 = r0.reads(name, &r0_archives);
        let by_rule1 = rule1.reads(name, &rule1_archives);
        let read = if by_r0 == by_rule1 {
            vec![(by_r0, "1.12 and earlier")]
        } else {
            vec![(by_rule1, "1.11 and 1.12"), (by_r0, "1.10 and earlier")]
        };
        for (released, readers) in read {
            if !rule2.agrees(&released) {
                out.push(LegacyDiff {
                    name,
                    rule2: rule2.clone(),
                    released,
                    readers,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r0<'a>(name: &str, names: &[&'a str]) -> Reading<'a> {
        released_reading(Released::R0, name, names)
    }

    /// Mokuro Reader 1.11 and 1.12: stems NFC then lowercased, ids as written.
    #[test]
    fn rule_1_reads_as_released_readers_do() {
        let read = |name, names| released_reading(Released::Rule1, name, names);
        let v: &[&str] = &["V.cbz"];
        let layer = |id: &str| Reading::Layer {
            archive: "V.cbz",
            id: id.into(),
        };
        assert_eq!(read("v.MOKURO", v), Reading::Primary { archive: "V.cbz" });
        assert_eq!(read("v.gcv.mokuro.gz", v), layer("gcv"));
        assert_eq!(read("V.5.mokuro", v), layer("5"));
        assert_eq!(read("V.GCV.mokuro", v), Reading::Orphan);
        assert_eq!(
            read("Cafe\u{301}.mokuro", &["Caf\u{e9}.cbz"]),
            Reading::Primary {
                archive: "Caf\u{e9}.cbz"
            }
        );
        assert_eq!(
            read("STRASSE.mokuro", &["Stra\u{df}e.cbz"]),
            Reading::Orphan
        );
    }

    #[test]
    fn r0_reads_as_released_readers_do() {
        let v = ["Vol 1.cbz"];
        assert_eq!(
            r0("Vol 1.MOKURO", &v),
            Reading::Primary {
                archive: "Vol 1.cbz"
            }
        );
        // 1.10.0 lowercases ids, as rule 2 folds them.
        assert_eq!(
            r0("Vol 1.EDIT.mokuro", &v),
            Reading::Layer {
                archive: "Vol 1.cbz",
                id: "edit".into()
            }
        );
        assert_eq!(r0("Vol 1.Bad_Id.mokuro", &v), Reading::Orphan);
        assert_eq!(r0(".x.mokuro", &[".cbz"]), Reading::Orphan);
        // No NFC, no full case folding.
        assert_eq!(r0("STRASSE.mokuro", &["Stra\u{df}e.cbz"]), Reading::Orphan);
        assert_eq!(
            r0("Cafe\u{301}.mokuro", &["Caf\u{e9}.cbz"]),
            Reading::Orphan
        );
        // A suffix only its Unicode lowercase shows (a Kelvin sign) is still one.
        assert_eq!(
            r0("V.mo\u{212A}uro", &["V.cbz"]),
            Reading::Primary { archive: "V.cbz" }
        );
    }

    #[test]
    fn differences_are_unseen_files_and_misread_nested_pairs() {
        let listing = [
            "Stra\u{df}e.cbz",
            "STRASSE.mokuro",
            "Caf\u{e9}.cbz",
            "Cafe\u{301}.mokuro",
            "V.cbz",
            "V.mokuro",
            "V.EDIT.mokuro",
        ];
        let diffs = released_differences(&listing);
        let got: Vec<(&str, DiffKind, &str)> = diffs
            .iter()
            .map(|d| (d.name, d.kind(), d.readers))
            .collect();
        assert_eq!(
            got,
            [
                ("STRASSE.mokuro", DiffKind::Unseen, "1.12 and earlier"),
                ("Cafe\u{301}.mokuro", DiffKind::Unseen, "1.10 and earlier"),
                ("V.EDIT.mokuro", DiffKind::Unseen, "1.11 and 1.12"),
            ]
        );
        // A crafted nested archive: 1.10.0 shows its main as the other's layer.
        let listing = [
            "Caf\u{e9}.cbz",
            "Cafe\u{301}.fix.cbz",
            "Caf\u{e9}.fix.mokuro",
        ];
        let diffs = released_differences(&listing);
        assert_eq!(diffs.len(), 1);
        assert_eq!(
            (diffs[0].kind(), diffs[0].readers),
            (DiffKind::Misread, "1.10 and earlier")
        );
        assert_eq!(
            diffs[0].released,
            Reading::Layer {
                archive: "Caf\u{e9}.cbz",
                id: "fix".into()
            }
        );
        assert_eq!(
            diffs[0].rule2,
            Reading::Primary {
                archive: "Cafe\u{301}.fix.cbz"
            }
        );
    }

    /// Whenever a released reader attributes a file to an archive, rule 2 attributes it to the same
    /// archive (or its fold group), but for the documented nested pair, which
    /// [`released_differences`] reports as misread.
    #[test]
    fn rule_2_attributes_everything_released_readers_do() {
        let stems = [
            "V",
            "v",
            "Caf\u{e9}",
            "Cafe\u{301}",
            "Stra\u{df}e",
            "STRASSE",
            "\u{39f}\u{394}\u{39f}\u{3a3}",
            "\u{3bf}\u{3b4}\u{3bf}\u{3c2}",
            "\u{130}",
            "i\u{307}",
        ];
        let mut archives = Vec::new();
        let mut files = Vec::new();
        for stem in stems {
            for tail in ["", ".fix", ".5"] {
                archives.push(format!("{stem}{tail}.cbz"));
            }
            for tail in [".mokuro", ".fix.mokuro", ".FIX.mokuro", ".5.mokuro.gz"] {
                files.push(format!("{stem}{tail}"));
            }
        }
        let mut checked = 0;
        for (i, a) in archives.iter().enumerate() {
            for b in &archives[i..] {
                for file in &files {
                    let listing = [a.as_str(), b.as_str(), file.as_str()];
                    for rule in [Released::R0, Released::Rule1] {
                        let released = released_reading(rule, file, &listing);
                        if released == Reading::Orphan {
                            continue;
                        }
                        checked += 1;
                        let rule2 = rule2_reading(file, &Folder::new(&listing));
                        if rule2.agrees(&released) {
                            continue;
                        }
                        let (Reading::Layer { archive, id }, Reading::Primary { archive: nested }) =
                            (&released, &rule2)
                        else {
                            panic!("{file:?} in {listing:?}: {rule:?} {released:?}, {rule2:?}");
                        };
                        // `B`'s stem folds like `A`'s plus the id, and like the file's
                        // base, but does not compare like the file's base.
                        let base = super::super::cbz_stem(archive).unwrap();
                        let nested = super::super::cbz_stem(nested).unwrap();
                        let (file_base, _) = released_mokuro(file).unwrap();
                        assert_eq!(fold(nested), format!("{}.{id}", fold(base)));
                        assert_eq!(fold(nested), fold(file_base));
                        assert_ne!(rule.compared(nested), rule.compared(file_base));
                        assert!(released_differences(&listing).iter().any(|d| {
                            d.name == file
                                && d.kind() == DiffKind::Misread
                                && d.released == released
                        }));
                    }
                }
            }
        }
        assert!(checked > 2000, "{checked}");
    }
}
