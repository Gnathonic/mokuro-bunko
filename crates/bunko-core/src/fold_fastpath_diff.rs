//! Differential tests: the allocation-free fold fast paths ([`FoldKey`],
//! [`has_fold_collision`], the ASCII paths of [`is_fixed_name`] and the per-user root
//! names) against the real [`fold_name`] on generated names. The generator is seeded
//! (xorshift), so a failure names a reproducible case.
//!
//! Case counts scale with `BUNKO_DIFF_CASES` (a multiplier, default 1); the default run
//! stays well under a second in release.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::names::{FoldKey, fold_name, has_fold_collision, is_fixed_name};
use crate::reader_tree::{self, PER_USER_DIRS, PER_USER_FILES, PerUser};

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
}

pub(crate) fn scale() -> usize {
    std::env::var("BUNKO_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// Spelling classes: every member of a class is meant to fold like the others (the
/// oracle is still [`fold_name`]; the classes only make equal pairs common). Mixed ASCII
/// and non-ASCII on purpose: an ASCII name can be one entry with a non-ASCII one.
pub(crate) const CLASSES: &[&[&str]] = &[
    &["k", "K", "\u{212A}"],
    &["s", "S", "\u{17F}"],
    &["ss", "SS", "Ss", "\u{DF}", "\u{1E9E}"],
    &["fi", "FI", "Fi", "\u{FB01}"],
    &["ff", "FF", "\u{FB00}"],
    &["st", "ST", "\u{FB06}", "\u{FB05}"],
    &["i", "I", "\u{131}"],
    &["\u{130}", "i\u{307}", "I\u{307}"],
    &["\u{E9}", "e\u{301}", "\u{C9}", "E\u{301}"],
    &["\u{3C3}", "\u{3C2}", "\u{3A3}"],
    &["\u{E5}", "\u{212B}", "\u{C5}", "a\u{30A}"],
    &["\u{3C9}", "\u{3A9}", "\u{2126}"],
    &[
        "",
        "\u{200B}",
        "\u{AD}",
        "\u{FE0F}",
        "\u{200D}",
        "\u{2060}",
        "\u{E0041}",
    ],
    &["a", "A"],
    &["v", "V"],
    &["o", "O"],
    &["l", "L"],
    &["1"],
    &["0"],
    &[" "],
    &["."],
    &["-"],
    &["_"],
    &["\u{65E5}\u{672C}"],
    &["\u{1F600}"],
    &["\u{1C6}", "\u{1C5}", "\u{1C4}"],
    &["\u{FF21}", "\u{FF41}"],
    &["\u{3B9}", "\u{345}", "\u{399}", "\u{1FBE}"],
    &["\u{1E9B}\u{323}", "\u{1E69}", "s\u{323}\u{307}"],
    &[".cbz", ".CBZ", ".Cbz"],
    &[".mokuro", ".MOKURO"],
    &[".json", ".JSON"],
];

/// A skeleton: one class index per position.
pub(crate) fn skeleton(rng: &mut Rng, len: usize) -> Vec<usize> {
    (0..len).map(|_| rng.below(CLASSES.len())).collect()
}

pub(crate) fn spell(rng: &mut Rng, skel: &[usize]) -> String {
    let mut s = String::new();
    for &c in skel {
        s.push_str(rng.pick(CLASSES[c]));
    }
    s
}

/// A name whose byte length is near `target`: ASCII padding around a few random atoms.
fn long_name(rng: &mut Rng, target: usize) -> String {
    let mut s = String::new();
    let atoms = rng.below(3);
    for _ in 0..atoms {
        let skel = skeleton(rng, 1);
        s.push_str(&spell(rng, &skel));
    }
    while s.len() < target {
        s.push(*rng.pick(&['a', 'A', 'k', 'K', 's', 'S', 'b']));
    }
    s
}

/// Two names: often spellings of one skeleton, sometimes unrelated, sometimes near the
/// 256-byte boundary of the stack path (ASCII and non-ASCII whose fold is ASCII).
pub(crate) fn name_pair(rng: &mut Rng) -> (String, String) {
    match rng.below(8) {
        0..=3 => {
            let len = rng.below(8);
            let skel = skeleton(rng, len);
            (spell(rng, &skel), spell(rng, &skel))
        }
        4 => {
            let (la, lb) = (rng.below(6), rng.below(6));
            let (sa, sb) = (skeleton(rng, la), skeleton(rng, lb));
            (spell(rng, &sa), spell(rng, &sb))
        }
        5 => {
            // Around the stack limit: the same padding, one side with a non-ASCII letter
            // that folds to ASCII (`ſ`, `K`) or an ignorable.
            let target = 250 + rng.below(11);
            let base: String = (0..target)
                .map(|_| *rng.pick(&['a', 'A', 's', 'S', 'k', 'K']))
                .collect();
            let mut other = String::with_capacity(base.len() + 4);
            for ch in base.chars() {
                let swap = rng.below(64) == 0;
                match (swap, ch) {
                    (true, 's' | 'S') => other.push('\u{17F}'),
                    (true, 'k' | 'K') => other.push('\u{212A}'),
                    (true, c) => {
                        other.push(c.to_ascii_uppercase());
                        other.push('\u{200B}');
                    }
                    (false, c) => other.push(if rng.below(2) == 0 {
                        c.to_ascii_lowercase()
                    } else {
                        c.to_ascii_uppercase()
                    }),
                }
            }
            (base, other)
        }
        6 => {
            let target = rng.below(301);
            (long_name(rng, target), long_name(rng, target))
        }
        _ => {
            // ASCII only, either side of 256 bytes, differing in case or by one byte.
            let target = 254 + rng.below(5);
            let base: String = (0..target)
                .map(|_| *rng.pick(&['x', 'X', '.', ' ']))
                .collect();
            let mut other = base.to_ascii_uppercase();
            if rng.below(3) == 0 {
                other.push('x');
            }
            (base, other)
        }
    }
}

fn hash_of(k: &FoldKey<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    k.hash(&mut h);
    h.finish()
}

/// One part of the `FoldKey` comparison: `100_000 * scale()` pairs from `seed`. The four
/// tests below run four seeds (400,000 pairs in all) so no single test runs long.
fn fold_key_pairs(seed: u64) {
    let cases = 100_000 * scale();
    let mut rng = Rng::new(seed);
    let (mut equal, mut long_equal_mixed) = (0usize, 0usize);
    for case in 0..cases {
        let (a, b) = name_pair(&mut rng);
        let (ka, kb) = (FoldKey::new(&a), FoldKey::new(&b));
        let want = fold_name(&a) == fold_name(&b);
        assert_eq!(ka == kb, want, "case {case}: {a:?} vs {b:?}");
        assert_eq!(kb == ka, want, "case {case} (swapped): {a:?} vs {b:?}");
        assert!(ka == ka.clone(), "case {case}: not reflexive {a:?}");
        if want {
            equal += 1;
            if a.is_ascii() != b.is_ascii() && a.len().max(b.len()) >= 250 {
                long_equal_mixed += 1;
            }
            assert_eq!(
                hash_of(&ka),
                hash_of(&kb),
                "case {case}: hash {a:?} vs {b:?}"
            );
        }
    }
    eprintln!(
        "fold_key: {cases} pairs, {equal} fold-equal, {long_equal_mixed} of them ASCII vs non-ASCII at >= 250 bytes"
    );
    assert!(equal > cases / 4, "generator too weak: {equal} equal pairs");
    assert!(
        long_equal_mixed > 25,
        "boundary cases too rare: {long_equal_mixed}"
    );
}

#[test]
fn fold_key_eq_and_hash_agree_with_fold_name_1() {
    fold_key_pairs(0x5EED_F01D);
}

#[test]
fn fold_key_eq_and_hash_agree_with_fold_name_2() {
    fold_key_pairs(0x5EED_F01E);
}

#[test]
fn fold_key_eq_and_hash_agree_with_fold_name_3() {
    fold_key_pairs(0x5EED_F01F);
}

#[test]
fn fold_key_eq_and_hash_agree_with_fold_name_4() {
    fold_key_pairs(0x5EED_F020);
}

#[test]
fn has_fold_collision_agrees_with_fold_name() {
    let cases = 100_000 * scale();
    let mut rng = Rng::new(0xC0_11_1D_E5);
    let mut collisions = 0usize;
    for case in 0..cases {
        // A small pool of skeletons, so a listing often holds two spellings of one name.
        let pool: Vec<Vec<usize>> = (0..1 + rng.below(6))
            .map(|_| {
                let len = rng.below(5);
                skeleton(&mut rng, len)
            })
            .collect();
        let count = rng.below(12);
        let mut names: Vec<String> = (0..count)
            .map(|_| {
                let skel = rng.pick(&pool).clone();
                spell(&mut rng, &skel)
            })
            .collect();
        if rng.below(10) == 0 {
            let (a, b) = name_pair(&mut rng);
            names.push(a);
            names.push(b);
        }
        let mut seen = HashSet::new();
        let want = !names.iter().all(|n| seen.insert(fold_name(n)));
        let got = has_fold_collision(names.iter().map(String::as_str));
        assert_eq!(got, want, "case {case}: {names:?}");
        collisions += usize::from(want);
    }
    eprintln!("has_fold_collision: {cases} listings, {collisions} with a collision");
    assert!(collisions > cases / 5 && collisions < cases * 4 / 5);
}

const FIXED: &[&str] = &[
    "series.json",
    "catalog.json",
    ".mokuro-series-queue.json",
    "volume-data.json",
    "profiles.json",
    "goals.json",
    "positions.json",
    "history",
];

/// `name` respelled char by char through the classes it belongs to.
fn respell(rng: &mut Rng, name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        let s = ch.to_string();
        let class = CLASSES
            .iter()
            .find(|class| class.len() > 1 && class.contains(&s.as_str()));
        match class {
            Some(class) if rng.below(3) == 0 => out.push_str(rng.pick(class)),
            _ => out.push(ch),
        }
        if rng.below(40) == 0 {
            out.push(*rng.pick(&['\u{200B}', '\u{AD}', 'x', '.']));
        }
    }
    out
}

#[test]
fn is_fixed_name_agrees_with_fold_name() {
    let cases = 200_000 * scale();
    let mut rng = Rng::new(0xF1_7ED);
    let mut matched = 0usize;
    for case in 0..cases {
        let (name, fixed) = match rng.below(3) {
            0 => {
                let fixed = rng.pick(FIXED).to_string();
                (respell(&mut rng, &fixed), fixed)
            }
            1 => {
                let fixed = rng.pick(FIXED).to_string();
                let name = respell(&mut rng, &fixed);
                (fixed, name)
            }
            _ => name_pair(&mut rng),
        };
        let want = fold_name(&name) == fold_name(&fixed);
        assert_eq!(
            is_fixed_name(&name, &fixed),
            want,
            "case {case}: {name:?} vs {fixed:?}"
        );
        matched += usize::from(want);
    }
    eprintln!("is_fixed_name: {cases} pairs, {matched} matched");
    assert!(matched > cases / 10);
}

/// `reader_tree::root_name` as it was before the ASCII fast path (a8150c0f).
fn old_root_name(name: &str) -> Option<&'static str> {
    let folded = fold_name(name);
    PER_USER_FILES
        .iter()
        .chain(PER_USER_DIRS.iter())
        .find(|n| **n == folded)
        .copied()
}

#[test]
fn per_user_root_names_agree_with_the_old_lookup() {
    let cases = 200_000 * scale();
    let mut rng = Rng::new(0x0005_E125);
    let mut reserved = 0usize;
    for case in 0..cases {
        let name = match rng.below(3) {
            0 | 1 => {
                let base = *rng.pick(
                    &PER_USER_FILES
                        .iter()
                        .chain(PER_USER_DIRS.iter())
                        .collect::<Vec<_>>(),
                );
                respell(&mut rng, base)
            }
            _ => name_pair(&mut rng).0,
        };
        if name.contains('/') {
            continue;
        }
        let want = old_root_name(&name);
        assert_eq!(
            reader_tree::is_per_user_root_name(&name),
            want.is_some(),
            "case {case}: {name:?}"
        );
        let got = match reader_tree::per_user(&name) {
            Some(PerUser::File(n)) | Some(PerUser::Dir(n)) => Some(n),
            Some(PerUser::InDir { .. }) => panic!("case {case}: {name:?} has no rest"),
            None => None,
        };
        assert_eq!(got, want, "case {case}: {name:?}");
        reserved += usize::from(want.is_some());
    }
    eprintln!("per_user root names: {cases} names, {reserved} reserved");
    assert!(reserved > cases / 10);
}
