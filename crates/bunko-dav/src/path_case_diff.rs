//! Differential tests: the lookups of [`super`] against their a8150c0f versions (kept
//! here as `old_*`), on generated folders that hold several spellings of one name, files
//! and folders, archives and their sidecars, fixed and per-user names. Every folder is
//! created several times in different orders, so the listing order differs (checked:
//! the test counts the folders whose copies list in different orders), and every answer
//! must be the same for every copy, old and new alike.

// Fixtures are written with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::collections::HashSet;
use std::path::Path;

use bunko_core::reader_tree;

use super::{groups_in, hidden, hidden_in, listing, on_disk_name, reachable_in, spelled_otherwise};
use crate::diff_gen::{self, Rng, TEMPLATES};

/// `reachable_in` at a8150c0f.
fn old_reachable_in(parent: &Path, entries: &[(String, bool)], name: &str) -> Option<String> {
    let target = super::fold_name(name);
    let variants: Vec<&str> = entries
        .iter()
        .map(|(n, _)| n.as_str())
        .filter(|n| *n == name || super::fold_name(n) == target)
        .collect();
    if variants.is_empty() {
        return None;
    }
    let hidden = old_hidden_in(parent, entries);
    variants
        .into_iter()
        .filter(|n| !hidden.contains(*n))
        .min()
        .map(str::to_string)
}

/// `hidden_in` at a8150c0f.
fn old_hidden_in(parent: &Path, entries: &[(String, bool)]) -> HashSet<String> {
    groups_in(parent, entries).hidden().clone()
}

/// `on_disk_name` at a8150c0f.
fn old_on_disk_name(parent: &Path, name: &str, top: bool) -> Option<String> {
    if top && reader_tree::is_per_user_root_name(name) {
        return None;
    }
    let entries = listing(parent, top)?;
    old_reachable_in(parent, &entries, name)
}

/// `spelled_otherwise` at a8150c0f.
fn old_spelled_otherwise(parent: &Path, name: &str, top: bool) -> bool {
    if top && reader_tree::is_per_user_root_name(name) {
        return false;
    }
    let Some(entries) = listing(parent, top) else {
        return false;
    };
    let target = super::fold_name(name);
    let any = entries
        .iter()
        .any(|(n, _)| n == name || super::fold_name(n) == target);
    any && old_reachable_in(parent, &entries, name).as_deref() != Some(name)
}

/// Creates the entries; how many the host refused as already there (see
/// [`diff_gen::make_entry`]).
fn create(dir: &Path, entries: &[(String, bool)]) -> usize {
    std::fs::create_dir_all(dir).unwrap();
    entries
        .iter()
        .filter(|(name, is_dir)| !diff_gen::make_entry(dir, name, *is_dir))
        .count()
}

fn read_order(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// Every name worth asking a folder for: its own names, other spellings of them and of
/// the templates, and a few that name nothing.
fn queries(rng: &mut Rng, entries: &[(String, bool)]) -> Vec<String> {
    let mut out: Vec<String> = entries.iter().map(|(n, _)| n.clone()).collect();
    for (n, _) in entries {
        out.push(diff_gen::respell(rng, n));
        out.push(n.to_uppercase());
        out.push(n.to_lowercase());
    }
    for _ in 0..4 {
        let t = *rng.pick(TEMPLATES);
        out.push(diff_gen::respell(rng, t));
    }
    out.push("nothing here".into());
    out.retain(|q| !q.is_empty() && !q.contains('/') && q != "." && q != "..");
    out
}

#[test]
fn lookups_match_the_old_code_in_every_listing_order() {
    const COPIES: usize = 3;
    let folders = diff_gen::cases(1500);
    let tmp = tempfile::tempdir().unwrap();
    let host = diff_gen::Host::probe(tmp.path());
    let (mut dropped, mut refused) = (0usize, 0usize);
    let mut rng = Rng::new(0xD15C_0A5E);
    let (mut lookups, mut reordered, mut grouped, mut found, mut fast, mut hidden_only) =
        (0, 0, 0, 0, 0, 0);
    let mut disagreements: Vec<String> = Vec::new();
    for folder in 0..folders {
        let generated = diff_gen::listing(&mut rng);
        // Only the names this file system can hold as separate entries.
        let entries = host.expressible(&generated);
        dropped += generated.len() - entries.len();
        if entries.is_empty() {
            continue;
        }
        let mut copies = Vec::new();
        let mut orders = HashSet::new();
        let mut refused_here = 0usize;
        for copy in 0..COPIES {
            let mut shuffled = entries.clone();
            rng.shuffle(&mut shuffled);
            let dir = tmp.path().join(format!("f{folder}-{copy}"));
            refused_here += create(&dir, &shuffled);
            orders.insert(read_order(&dir));
            copies.push(dir);
        }
        if refused_here > 0 {
            // The host filed two of the names as one. Which of them it kept follows
            // the order they were created in, so the copies are not the same folder
            // and cannot be compared with each other.
            refused += refused_here;
            continue;
        }
        reordered += usize::from(orders.len() > 1);
        let qs = queries(&mut rng, &entries);
        for top in [false, true] {
            let first = listing(&copies[0], top).unwrap();
            grouped += usize::from(!groups_in(&copies[0], &first).groups().is_empty());
            let mut answers: Option<Vec<(Option<String>, bool)>> = None;
            for dir in &copies {
                let listed = listing(dir, top).unwrap();
                // hidden / hidden_in: the same set, old and new.
                let old_hidden = old_hidden_in(dir, &listed);
                if hidden_in(dir, &listed) != old_hidden || hidden(dir, &listed) != old_hidden {
                    disagreements.push(format!("hidden_in {listed:?} top={top}"));
                }
                let mut these = Vec::new();
                for q in &qs {
                    lookups += 1;
                    let old = old_on_disk_name(dir, q, top);
                    let new = on_disk_name(dir, q, top);
                    if old != new {
                        disagreements.push(format!(
                            "on_disk_name({q:?}, top={top}) in {:?}: old {old:?}, new {new:?}",
                            read_order(dir)
                        ));
                    }
                    let old_r = old_reachable_in(dir, &listed, q);
                    let new_r = reachable_in(dir, &listed, q);
                    if old_r != new_r {
                        disagreements.push(format!(
                            "reachable_in({q:?}) in {listed:?}: old {old_r:?}, new {new_r:?}"
                        ));
                    }
                    let old_s = old_spelled_otherwise(dir, q, top);
                    let new_s = spelled_otherwise(dir, q, top);
                    if old_s != new_s {
                        disagreements.push(format!(
                            "spelled_otherwise({q:?}, top={top}) in {listed:?}: old {old_s}, new {new_s}"
                        ));
                    }
                    found += usize::from(new.is_some());
                    // The new code's no-table answer: one variant that is a folder, or
                    // a file in a folder with no archive.
                    let variants = listed
                        .iter()
                        .filter(|(n, _)| super::fold_name(n) == super::fold_name(q))
                        .count();
                    fast += usize::from(variants == 1);
                    // Something folds like it, yet nothing is reached: a hidden entry.
                    hidden_only += usize::from(variants > 0 && old.is_none());
                    these.push((new, new_s));
                }
                match &answers {
                    None => answers = Some(these),
                    Some(prev) if *prev != these => disagreements.push(format!(
                        "answers differ between listing orders of {entries:?} (top={top})"
                    )),
                    Some(_) => {}
                }
            }
        }
        if disagreements.len() > 20 {
            break;
        }
    }
    eprintln!(
        "path_case: {folders} folders x {COPIES} orders, {reordered} folders listed in more than one order, \
         {grouped} (folder, top) listings with a fold group, {lookups} lookups ({found} found, {fast} with one variant, {hidden_only} reaching only hidden entries)"
    );
    eprintln!(
        "path_case host: {}; {dropped} generated entries dropped as colliding here, {refused} refused by the file system",
        host.describe()
    );
    assert!(disagreements.is_empty(), "{disagreements:#?}");
    // Where creation order sets the listing order (tmpfs), most folders must have been
    // seen in more than one order. A file system that lists by a hash of the name
    // (ext4, APFS) gives every copy the same order: the old-against-new comparison
    // above still ran, the order half did not, and the line above says so.
    assert!(
        reordered == 0 || reordered > folders / 2,
        "listing order varied for only {reordered} of {folders} folders"
    );
    assert!(
        hidden_only > 0 && grouped > 0,
        "no hidden entries generated"
    );
}

/// The rows the root fast path could get wrong if it answered on the first match: every
/// folder in every creation order (all permutations), old and new must agree, and the
/// answer is the one written here.
#[test]
fn ambiguous_rows_answer_the_same_in_every_order() {
    // (entries, query, top, expected)
    type Row<'a> = (&'a [(&'a str, bool)], &'a str, bool, Option<&'a str>);
    let rows: &[Row<'_>] = &[
        // Two spellings of one series folder: the byte-smallest, whatever is asked.
        (
            &[("Kingdom", true), ("kingdom", true)],
            "kingdom",
            true,
            Some("Kingdom"),
        ),
        (
            &[("Kingdom", true), ("kingdom", true)],
            "KINGDOM",
            true,
            Some("Kingdom"),
        ),
        (
            &[("kingdom", true), ("KINGDOM", true), ("Kingdom", true)],
            "kingdom",
            true,
            Some("KINGDOM"),
        ),
        // A folder and a file spelled alike.
        (
            &[("Kingdom", true), ("kingdom", false)],
            "kingdom",
            true,
            Some("Kingdom"),
        ),
        (
            &[("kingdom", true), ("Kingdom", false)],
            "kingdom",
            true,
            Some("Kingdom"),
        ),
        // ASCII and non-ASCII spellings of one name.
        (
            &[("Stra\u{DF}e", true), ("STRASSE", true)],
            "strasse",
            true,
            Some("STRASSE"),
        ),
        (&[("k", true), ("\u{212A}", true)], "K", true, Some("k")),
        (
            &[("Vol1", true), ("Vol\u{200B}1", true)],
            "vol1",
            true,
            Some("Vol1"),
        ),
        // One folder variant beside an archive: the folder.
        (
            &[("Kingdom", true), ("Kingdom.cbz", false)],
            "KINGDOM",
            true,
            Some("Kingdom"),
        ),
        // A sidecar of a hidden archive is hidden, though it is the only spelling of its
        // own name (the archive's case variant wins).
        (
            &[
                ("VOL 1.cbz", false),
                ("Vol 1.cbz", false),
                ("Vol 1.mokuro", false),
            ],
            "vol 1.mokuro",
            false,
            None,
        ),
        (
            &[
                ("VOL 1.cbz", false),
                ("Vol 1.cbz", false),
                ("Vol 1.mokuro", false),
            ],
            "Vol 1.cbz",
            false,
            Some("VOL 1.cbz"),
        ),
        // The same at the library root (archives there are unusual, the rule is not).
        (
            &[
                ("VOL 1.cbz", false),
                ("Vol 1.cbz", false),
                ("Vol 1.mokuro", false),
            ],
            "vol 1.mokuro",
            true,
            None,
        ),
        // A per-user name at the root is never a library entry; below it, it is.
        (
            &[("History", true), ("history", true)],
            "history",
            true,
            None,
        ),
        (&[("History", true)], "HISTORY", false, Some("History")),
        // Exact spelling listed after another spelling.
        (&[("ab", true), ("AB", true)], "ab", true, Some("AB")),
        (&[("ab", false), ("AB", false)], "ab", true, Some("AB")),
    ];
    let tmp = tempfile::tempdir().unwrap();
    let host = diff_gen::Host::probe(tmp.path());
    let mut n = 0usize;
    let mut skipped = 0usize;
    // Rows whose entries were seen in more than one listing order (see the note in
    // `lookups_match_the_old_code_in_every_listing_order`: only where creation order
    // sets the listing order).
    let mut varied = 0;
    for (row, (entries, query, top, expected)) in rows.iter().enumerate() {
        // A row is about names that differ only by case or spelling: where this file
        // system would make one entry of them, the row cannot be written down.
        let owned: Vec<(String, bool)> = entries.iter().map(|(n, d)| (n.to_string(), *d)).collect();
        if host.expressible(&owned).len() != owned.len() {
            skipped += 1;
            continue;
        }
        let mut order: Vec<usize> = (0..entries.len()).collect();
        let mut orders_seen = HashSet::new();
        // Every permutation (Heap's algorithm is overkill for <= 3 entries: rotate and
        // swap).
        let mut perms: Vec<Vec<usize>> = Vec::new();
        for _ in 0..order.len() {
            order.rotate_left(1);
            perms.push(order.clone());
            let mut swapped = order.clone();
            if swapped.len() > 1 {
                swapped.swap(0, 1);
            }
            perms.push(swapped);
        }
        let mut refused_row = false;
        for perm in perms {
            let dir = tmp.path().join(format!("row{row}-{n}"));
            n += 1;
            let ordered: Vec<(String, bool)> = perm
                .iter()
                .map(|&i| (entries[i].0.to_string(), entries[i].1))
                .collect();
            if create(&dir, &ordered) > 0 {
                // The host made one entry of two the probe took for distinct: the row
                // cannot be written down here either.
                refused_row = true;
                break;
            }
            orders_seen.insert(read_order(&dir));
            let want = expected.map(str::to_string);
            assert_eq!(
                old_on_disk_name(&dir, query, *top),
                want,
                "old, row {row} {ordered:?}"
            );
            assert_eq!(
                on_disk_name(&dir, query, *top),
                want,
                "new, row {row} {ordered:?}"
            );
        }
        if refused_row {
            skipped += 1;
            continue;
        }
        if entries.len() > 1 && orders_seen.len() > 1 {
            varied += 1;
        }
    }
    if skipped > 0 {
        eprintln!(
            "path_case rows: {skipped} of {} skipped, this file system folds case or spelling ({})",
            rows.len(),
            host.describe()
        );
    }
    eprintln!(
        "path_case rows: {varied} of {} listed in more than one order",
        rows.len()
    );
    eprintln!(
        "path_case rows: {} of {} ran",
        rows.len() - skipped,
        rows.len()
    );
}

/// [`old_on_disk_name`] for the allocation comparison in `propfind_diff.rs`.
pub(crate) fn old_on_disk_name_for_measure(parent: &Path, name: &str, top: bool) -> Option<String> {
    old_on_disk_name(parent, name, top)
}

/// A request may spell a sidecar's suffix with a character the filename fold joins to
/// it (`.mo\u{212A}uro`, a Kelvin sign): it still reaches `kingdom.edit.mokuro`, which
/// rule v1 gives the hidden `kingdom.cbz` (`KıNgdom.cbZ` is its group's byte-smallest
/// winner), so it must be hidden for that spelling too, not only for `.mokuro` (seen on
/// macOS, where the generated listings differ from Linux).
#[test]
fn a_sidecar_suffix_spelled_by_the_fold_is_still_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("kingdom");
    let names = ["KıNgdom.cbZ", "kingdom.cbz", "kingdom.edit.mokuro"];
    if create(&dir, &names.map(|n| (n.to_string(), false))) > 0 {
        eprintln!("this file system files the two archive spellings as one: nothing to check");
        return;
    }
    for q in [
        "kingdom.edit.mokuro",
        "kingdom.eDit.moKuro",
        "kingdom.edit.mo\u{212A}uro",
    ] {
        for top in [false, true] {
            assert_eq!(old_on_disk_name(&dir, q, top), None, "{q:?} top={top}");
            assert_eq!(on_disk_name(&dir, q, top), None, "{q:?} top={top}");
        }
    }
    // The winner's own spelling is reached, Kelvin sign or not.
    assert_eq!(
        on_disk_name(&dir, "\u{212A}ıngdom.cbz", false).as_deref(),
        Some("KıNgdom.cbZ")
    );
}
