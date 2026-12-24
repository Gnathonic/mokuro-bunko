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
/// rule 2 gives the hidden `kingdom.cbz` (`KıNgdom.cbZ` is its group's byte-smallest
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

/// The files of a hidden archive are hidden however their own suffix is spelled in the
/// listing: the cover and the no-cover marker of a shadowed `kingdom.cbz` too.
#[test]
fn a_hidden_archives_cover_and_marker_are_hidden_in_every_spelling() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("kingdom");
    let own = [
        "kingdom.web\u{200B}p",
        "kingdom.no\u{200B}cover",
        "kingdom.mo\u{200B}kuro",
    ];
    let names = [&["KIngdom.cbZ", "kingdom.cbz"][..], &own[..]].concat();
    if create(
        &dir,
        &names
            .iter()
            .map(|n| (n.to_string(), false))
            .collect::<Vec<_>>(),
    ) > 0
    {
        eprintln!("this file system files the two archive spellings as one: nothing to check");
        return;
    }
    for name in own {
        for top in [false, true] {
            assert_eq!(on_disk_name(&dir, name, top), None, "{name:?} top={top}");
        }
    }
}

pub(crate) static TEST_MOUNT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Dummy remote store mounted on an unrelated path so `mount::route` dispatches to our
/// scripted local store (`caps().remote == false`) while `mount::is_remote(dir)` stays false.
struct ScriptDummyRemote(std::path::PathBuf);

impl bunko_store::LibraryStore for ScriptDummyRemote {
    fn root(&self) -> &Path {
        &self.0
    }
    fn caps(&self) -> bunko_store::Caps {
        bunko_store::Caps {
            remote: true,
            ..bunko_store::LocalStore::new(&self.0).caps()
        }
    }
    fn canonicalize(&self, _: &Path) -> std::io::Result<std::path::PathBuf> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn read_link(&self, _: &Path) -> std::io::Result<std::path::PathBuf> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn local_path(
        &self,
        _: &Path,
        _: Option<&bunko_store::Version>,
    ) -> std::io::Result<bunko_store::LocalPath> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn copy(&self, _: &Path, _: &Path) -> std::io::Result<u64> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn metadata(&self, _: &Path) -> std::io::Result<bunko_store::Meta> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn symlink_metadata(&self, _: &Path) -> std::io::Result<bunko_store::Meta> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn read_dir(&self, _: &Path) -> std::io::Result<bunko_store::fs::ReadDir> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn open(&self, _: &Path) -> std::io::Result<bunko_store::File> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn open_with(
        &self,
        _: &Path,
        _: &bunko_store::OpenOptions,
    ) -> std::io::Result<bunko_store::File> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn publish(
        &self,
        _: &Path,
        _: &Path,
        _: &bunko_store::WriteIntent,
    ) -> std::io::Result<bunko_store::Published> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn remove_file(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn remove_dir(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn remove_dir_all(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn create_dir(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn watch(&self, _: bunko_store::WatchSink) -> std::io::Result<bunko_store::WatchGuard> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

type ScriptedScan = Vec<Result<(String, bool), std::io::ErrorKind>>;

/// Local (`caps().remote == false`) store that serves scripted `read_dir` sequences so
/// tests can deterministically exercise concurrent insertions, mid-scan iterator errors,
/// and directories larger than `FOLD_CACHE_MAX_ENTRIES`.
struct ScriptedLocalStore {
    root: std::path::PathBuf,
    scans: parking_lot::Mutex<std::collections::VecDeque<ScriptedScan>>,
    fallback_scan: parking_lot::Mutex<ScriptedScan>,
}

impl ScriptedLocalStore {
    fn new(root: std::path::PathBuf, default_scan: ScriptedScan) -> Self {
        Self {
            root,
            scans: parking_lot::Mutex::new(std::collections::VecDeque::new()),
            fallback_scan: parking_lot::Mutex::new(default_scan),
        }
    }

    fn push_scan(&self, scan: ScriptedScan) {
        self.scans.lock().push_back(scan);
    }

    fn set_default(&self, scan: ScriptedScan) {
        *self.fallback_scan.lock() = scan;
    }

    fn make_entry(parent: &Path, name: String, is_dir: bool) -> bunko_store::fs::DirEntry {
        bunko_store::fs::DirEntry::Remote(bunko_store::RemoteEntry {
            path: parent.join(&name),
            name: std::ffi::OsString::from(name),
            meta: bunko_store::Meta::Remote(bunko_store::RemoteMeta {
                size: 0,
                mtime_ns: 0,
                ctime_s: 0,
                is_dir,
                dev: 1,
                ino: 1,
                cver: None,
                own: false,
                sha256: None,
            }),
        })
    }
}

impl bunko_store::LibraryStore for ScriptedLocalStore {
    fn root(&self) -> &Path {
        &self.root
    }
    fn caps(&self) -> bunko_store::Caps {
        bunko_store::LocalStore::new(&self.root).caps()
    }
    fn canonicalize(&self, _: &Path) -> std::io::Result<std::path::PathBuf> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn read_link(&self, _: &Path) -> std::io::Result<std::path::PathBuf> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn local_path(
        &self,
        _: &Path,
        _: Option<&bunko_store::Version>,
    ) -> std::io::Result<bunko_store::LocalPath> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn copy(&self, _: &Path, _: &Path) -> std::io::Result<u64> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn metadata(&self, _: &Path) -> std::io::Result<bunko_store::Meta> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn symlink_metadata(&self, _: &Path) -> std::io::Result<bunko_store::Meta> {
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    }
    fn read_dir(&self, p: &Path) -> std::io::Result<bunko_store::fs::ReadDir> {
        let scan = self
            .scans
            .lock()
            .pop_front()
            .unwrap_or_else(|| self.fallback_scan.lock().clone());
        let out: Vec<std::io::Result<bunko_store::fs::DirEntry>> = scan
            .into_iter()
            .map(|item| match item {
                Ok((name, is_dir)) => Ok(Self::make_entry(p, name, is_dir)),
                Err(kind) => Err(std::io::Error::from(kind)),
            })
            .collect();
        Ok(bunko_store::fs::ReadDir::Remote(out.into_iter()))
    }
    fn open(&self, _: &Path) -> std::io::Result<bunko_store::File> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn open_with(
        &self,
        _: &Path,
        _: &bunko_store::OpenOptions,
    ) -> std::io::Result<bunko_store::File> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn publish(
        &self,
        _: &Path,
        _: &Path,
        _: &bunko_store::WriteIntent,
    ) -> std::io::Result<bunko_store::Published> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn remove_file(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn remove_dir(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn remove_dir_all(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn create_dir(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn watch(&self, _: bunko_store::WatchSink) -> std::io::Result<bunko_store::WatchGuard> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

fn non_ascii_base_entries(n: usize) -> ScriptedScan {
    (0..n).map(|i| Ok((format!("漫画_{i:04}"), true))).collect()
}

/// C2: Both Promote and Ready states must take a fresh second `listing(parent, top)` for
/// a possible hidden sidecar in a folder with an archive (and on iterator errors), just as
/// trunk's `on_disk_name` does.
#[test]
fn warm_local_lookup_takes_fresh_listing_for_sidecar_and_fault_in_promote_and_ready() {
    let _serial = TEST_MOUNT_LOCK.blocking_lock();
    let _remote = bunko_store::mount(std::sync::Arc::new(ScriptDummyRemote(
        std::path::PathBuf::from("/unrelated-remote-c2"),
    )));

    let make_old = || {
        let mut s = non_ascii_base_entries(10);
        s.push(Ok(("v.cbz".into(), false)));
        s.push(Ok(("v.webp".into(), false)));
        s
    };
    let make_with_winner = || {
        let mut s = make_old();
        s.push(Ok(("V.cbz".into(), false)));
        s
    };
    let make_fault = || {
        let mut s = make_old();
        s.push(Err(std::io::ErrorKind::Other));
        s
    };

    for (label, warm_calls, use_fault) in [
        ("promote_race", 1usize, false),
        ("ready_race", 2, false),
        ("promote_fault", 1, true),
        ("ready_fault", 2, true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(label);
        let store = std::sync::Arc::new(ScriptedLocalStore::new(dir.clone(), make_old()));
        let _local = bunko_store::mount(store.clone());

        // Warm to `Seen` (1 call -> next is Promote) or `Ready` (2 calls -> next is Ready).
        for _ in 0..warm_calls {
            assert_eq!(
                on_disk_name(&dir, "漫画_0000", false).as_deref(),
                Some("漫画_0000")
            );
        }

        // First scan of the target lookup sees either the old listing (race) or an
        // iterator error in place of `V.cbz` (fault); the second scan sees `V.cbz`,
        // which wins over `v.cbz` and hides `v.webp`.
        if use_fault {
            store.push_scan(make_fault());
        } else {
            store.push_scan(make_old());
        }
        store.push_scan(make_with_winner());

        assert_eq!(
            on_disk_name(&dir, "v.webp", false),
            None,
            "{label}: warm local lookup must take fresh listing and hide shadowed v.webp"
        );
    }
}

/// I4: Local fold caching must not call `file_type()` on non-matching entries in a folder
/// without archives (avoiding per-entry metadata round trips on DT_UNKNOWN mounts), and
/// growing past `FOLD_CACHE_MAX_ENTRIES` must stop collecting and evict the stale slot.
#[test]
fn warm_local_fold_cache_skips_non_matching_file_type_and_evicts_over_cap() {
    let _serial = TEST_MOUNT_LOCK.blocking_lock();

    // Part 1: real local directory with 20 non-ASCII subdirectories and no archives.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("non_ascii_dirs");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..20 {
        std::fs::create_dir(dir.join(format!("シリーズ_{i:02}"))).unwrap();
    }

    // Cold (Miss), Promote (2nd lookup), and Ready (3rd+ lookup): never call `file_type()`
    // on non-matching non-archive entries (0 calls on miss, <=1 call on unique match).
    for (stage, query, max_calls) in [
        ("miss_absent", "absent", 0usize),
        ("promote_absent", "absent", 0),
        ("ready_absent", "absent", 0),
        ("ready_present", "シリーズ_07", 1),
    ] {
        super::reset_file_type_calls();
        let got = on_disk_name(&dir, query, false);
        let calls = super::file_type_calls();
        assert!(
            calls <= max_calls,
            "{stage}: expected <= {max_calls} file_type() calls, got {calls} (result={got:?})"
        );
    }

    // Part 2: growing a warmed directory past FOLD_CACHE_MAX_ENTRIES evicts the stale slot.
    let _remote = bunko_store::mount(std::sync::Arc::new(ScriptDummyRemote(
        std::path::PathBuf::from("/unrelated-remote-i4"),
    )));
    let over_dir = tmp.path().join("over_cap");
    let store = std::sync::Arc::new(ScriptedLocalStore::new(
        over_dir.clone(),
        non_ascii_base_entries(16),
    ));
    let _local = bunko_store::mount(store.clone());

    // Two lookups promote the folder to Ready.
    assert_eq!(
        on_disk_name(&over_dir, "漫画_0001", false).as_deref(),
        Some("漫画_0001")
    );
    assert_eq!(
        on_disk_name(&over_dir, "漫画_0002", false).as_deref(),
        Some("漫画_0002")
    );
    assert!(matches!(
        super::lookup_fold_dir_cache(&over_dir, false),
        super::CacheLookup::Ready(_)
    ));

    // Grow past FOLD_CACHE_MAX_ENTRIES (50_000) and perform a lookup.
    store.set_default(non_ascii_base_entries(super::FOLD_CACHE_MAX_ENTRIES + 1));
    super::reset_file_type_calls();
    assert_eq!(on_disk_name(&over_dir, "missing_over_cap", false), None);
    assert_eq!(
        super::file_type_calls(),
        0,
        "over-cap scan must not call file_type() on non-matching entries"
    );
    assert!(
        matches!(
            super::lookup_fold_dir_cache(&over_dir, false),
            super::CacheLookup::Miss
        ),
        "stale Ready slot must be evicted when directory grows past FOLD_CACHE_MAX_ENTRIES"
    );
}

/// Local (`caps().remote == false`) store backed by real `std::fs::read_dir` that injects
/// `EMFILE` whenever a second directory handle is opened while an earlier `ReadDir::Std`
/// handle for the same directory is still open in `/proc/self/fd` (Linux).
#[cfg(target_os = "linux")]
struct SingleDirHandleStore {
    root: std::path::PathBuf,
    emfile_hits: std::sync::atomic::AtomicUsize,
}

#[cfg(target_os = "linux")]
impl SingleDirHandleStore {
    fn open_fds_for(dir: &Path) -> std::io::Result<usize> {
        let target = std::fs::canonicalize(dir)?;
        let fds = std::fs::read_dir("/proc/self/fd")?;
        let mut count = 0usize;
        for entry in fds {
            let entry = entry?;
            if let Ok(link) = std::fs::read_link(entry.path())
                && link == target
            {
                count += 1;
            }
        }
        Ok(count)
    }
}

#[cfg(target_os = "linux")]
impl bunko_store::LibraryStore for SingleDirHandleStore {
    fn root(&self) -> &Path {
        &self.root
    }
    fn caps(&self) -> bunko_store::Caps {
        bunko_store::LocalStore::new(&self.root).caps()
    }
    fn metadata(&self, p: &Path) -> std::io::Result<bunko_store::Meta> {
        bunko_store::LocalStore::new(&self.root).metadata(p)
    }
    fn symlink_metadata(&self, p: &Path) -> std::io::Result<bunko_store::Meta> {
        bunko_store::LocalStore::new(&self.root).symlink_metadata(p)
    }
    fn read_dir(&self, p: &Path) -> std::io::Result<bunko_store::fs::ReadDir> {
        let open = Self::open_fds_for(p).expect(
            "SingleDirHandleStore requires readable /proc/self/fd to inject overlap EMFILE",
        );
        if open > 0 {
            self.emfile_hits
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(std::io::Error::from_raw_os_error(24));
        }
        std::fs::read_dir(p).map(bunko_store::fs::ReadDir::Std)
    }
    fn canonicalize(&self, p: &Path) -> std::io::Result<std::path::PathBuf> {
        std::fs::canonicalize(p)
    }
    fn read_link(&self, p: &Path) -> std::io::Result<std::path::PathBuf> {
        std::fs::read_link(p)
    }
    fn open(&self, p: &Path) -> std::io::Result<bunko_store::File> {
        bunko_store::LocalStore::new(&self.root).open(p)
    }
    fn local_path(
        &self,
        p: &Path,
        v: Option<&bunko_store::Version>,
    ) -> std::io::Result<bunko_store::LocalPath> {
        bunko_store::LocalStore::new(&self.root).local_path(p, v)
    }
    fn open_with(
        &self,
        p: &Path,
        o: &bunko_store::OpenOptions,
    ) -> std::io::Result<bunko_store::File> {
        bunko_store::LocalStore::new(&self.root).open_with(p, o)
    }
    fn publish(
        &self,
        s: &Path,
        d: &Path,
        w: &bunko_store::WriteIntent,
    ) -> std::io::Result<bunko_store::Published> {
        bunko_store::LocalStore::new(&self.root).publish(s, d, w)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        bunko_store::LocalStore::new(&self.root).rename(from, to)
    }
    fn copy(&self, from: &Path, to: &Path) -> std::io::Result<u64> {
        bunko_store::LocalStore::new(&self.root).copy(from, to)
    }
    fn remove_file(&self, p: &Path) -> std::io::Result<()> {
        bunko_store::LocalStore::new(&self.root).remove_file(p)
    }
    fn remove_dir(&self, p: &Path) -> std::io::Result<()> {
        bunko_store::LocalStore::new(&self.root).remove_dir(p)
    }
    fn remove_dir_all(&self, p: &Path) -> std::io::Result<()> {
        bunko_store::LocalStore::new(&self.root).remove_dir_all(p)
    }
    fn create_dir(&self, p: &Path) -> std::io::Result<()> {
        bunko_store::LocalStore::new(&self.root).create_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
        bunko_store::LocalStore::new(&self.root).create_dir_all(p)
    }
    fn watch(&self, sink: bunko_store::WatchSink) -> std::io::Result<bunko_store::WatchGuard> {
        bunko_store::LocalStore::new(&self.root).watch(sink)
    }
}

/// I5: A warmed (`Ready`) local lookup that needs a second `listing(parent, top)` (both
/// visible sidecars beside an archive and multi-variant collisions) must drop its first
/// `ReadDir` handle before opening the second one, so one spare descriptor suffices just
/// as on a cold lookup.
#[cfg(target_os = "linux")]
#[test]
fn warm_local_lookup_drops_first_dir_handle_before_second_listing() {
    let _serial = TEST_MOUNT_LOCK.blocking_lock();
    let _remote = bunko_store::mount(std::sync::Arc::new(ScriptDummyRemote(
        std::path::PathBuf::from("/unrelated-remote-i5"),
    )));

    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(SingleDirHandleStore {
        root: tmp.path().to_path_buf(),
        emfile_hits: std::sync::atomic::AtomicUsize::new(0),
    });
    let _local = bunko_store::mount(store.clone());

    // 1. Visible cover beside its archive (`FoldSlot::One` sidecar fallback).
    let cover_dir = tmp.path().join("cover_series");
    std::fs::create_dir_all(&cover_dir).unwrap();
    for i in 0..10 {
        std::fs::create_dir(cover_dir.join(format!("巻_{i:02}"))).unwrap();
    }
    std::fs::write(cover_dir.join("v.cbz"), b"archive").unwrap();
    std::fs::write(cover_dir.join("v.webp"), b"cover").unwrap();

    // Self-check the /proc/self/fd probe: holding a real ReadDir open on `cover_dir` must
    // be detected and trigger the injected EMFILE, proving the test cannot pass silently.
    {
        let _held = std::fs::read_dir(&cover_dir).unwrap();
        let open = SingleDirHandleStore::open_fds_for(&cover_dir)
            .expect("/proc/self/fd must be readable to verify single-descriptor behavior");
        assert!(
            open >= 1,
            "expected /proc/self/fd probe to detect held ReadDir on {}, got {open}",
            cover_dir.display()
        );
        let injected = bunko_store::LibraryStore::read_dir(store.as_ref(), &cover_dir);
        assert!(
            injected.is_err(),
            "expected SingleDirHandleStore to inject EMFILE while a ReadDir is held open"
        );
        assert_eq!(
            store
                .emfile_hits
                .swap(0, std::sync::atomic::Ordering::SeqCst),
            1
        );
    }
    assert_eq!(
        SingleDirHandleStore::open_fds_for(&cover_dir).unwrap(),
        0,
        "dropped ReadDir handle must disappear from /proc/self/fd before testing lookups"
    );

    // Cold (Miss) and Promote succeed with a single directory descriptor at a time.
    assert_eq!(
        on_disk_name(&cover_dir, "v.webp", false).as_deref(),
        Some("v.webp")
    );
    assert_eq!(
        on_disk_name(&cover_dir, "巻_00", false).as_deref(),
        Some("巻_00")
    );
    assert!(matches!(
        super::lookup_fold_dir_cache(&cover_dir, false),
        super::CacheLookup::Ready(_)
    ));
    // Ready lookup of `v.webp` must drop the first ReadDir before reopening for `listing`.
    assert_eq!(
        on_disk_name(&cover_dir, "v.webp", false).as_deref(),
        Some("v.webp"),
        "Ready cover lookup must succeed with one spare directory handle"
    );
    assert_eq!(
        store.emfile_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "first directory handle was still open when second listing opened"
    );

    // 2. Multi-variant collision (`FoldSlot::Many` fallback).
    let coll_dir = tmp.path().join("coll_series");
    std::fs::create_dir_all(&coll_dir).unwrap();
    for i in 0..10 {
        std::fs::create_dir(coll_dir.join(format!("巻_{i:02}"))).unwrap();
    }
    if create(
        &coll_dir,
        &[("V.cbz".into(), false), ("v.cbz".into(), false)],
    ) == 0
    {
        assert_eq!(
            on_disk_name(&coll_dir, "巻_00", false).as_deref(),
            Some("巻_00")
        );
        assert_eq!(
            on_disk_name(&coll_dir, "巻_01", false).as_deref(),
            Some("巻_01")
        );
        assert!(matches!(
            super::lookup_fold_dir_cache(&coll_dir, false),
            super::CacheLookup::Ready(_)
        ));
        assert_eq!(
            on_disk_name(&coll_dir, "v.cbz", false).as_deref(),
            Some("V.cbz"),
            "Ready collision lookup must drop first handle before second listing"
        );
        assert_eq!(
            store.emfile_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "first directory handle was still open on Ready collision fallback"
        );
    }
}

/// M5 / M7: Looking up a large group of case variants (with interleaved unrelated names)
/// on a Ready local directory must advance through the ascending index list in O(1) per
/// entry rather than O(N^2) via `contains`, verified by deterministic probe count.
#[test]
fn warm_local_many_variants_lookup_stays_linear_and_exact() {
    let _serial = TEST_MOUNT_LOCK.blocking_lock();
    let _remote = bunko_store::mount(std::sync::Arc::new(ScriptDummyRemote(
        std::path::PathBuf::from("/unrelated-remote-m5"),
    )));

    // 512 (2^9) case permutations of "漫abcdefghi" interleaved with 512 unrelated
    // non-ASCII entries to exercise gaps in the ascending variant index list.
    let base_letters = b"abcdefghi";
    let variants_count = 1usize << base_letters.len();
    let mut scan: ScriptedScan = Vec::with_capacity(variants_count * 2);
    for mask in 0u32..(variants_count as u32) {
        scan.push(Ok((format!("別_{mask:04}"), true)));
        let mut s = String::with_capacity(3 + base_letters.len());
        s.push('漫');
        for (bit, &ch) in base_letters.iter().enumerate() {
            let c = if (mask & (1 << bit)) != 0 {
                ch.to_ascii_lowercase()
            } else {
                ch.to_ascii_uppercase()
            };
            s.push(c as char);
        }
        scan.push(Ok((s, true)));
    }
    let total_entries = scan.len();

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("many_variants");
    let store = std::sync::Arc::new(ScriptedLocalStore::new(dir.clone(), scan.clone()));
    let _local = bunko_store::mount(store.clone());

    // Two lookups warm `Miss` -> `Seen` -> `Ready`.
    assert_eq!(on_disk_name(&dir, "absent", false), None);
    assert_eq!(on_disk_name(&dir, "absent", false), None);
    assert!(matches!(
        super::lookup_fold_dir_cache(&dir, false),
        super::CacheLookup::Ready(_)
    ));

    // On a Ready hit over `total_entries` interleaved names, the ascending-cursor check
    // must do exactly one candidate-index probe per verified entry (never O(N^2)).
    super::reset_variant_index_probes();
    let got = on_disk_name(&dir, "漫abcdefghi", false);
    let probes = super::variant_index_probes();
    assert_eq!(got.as_deref(), Some("漫ABCDEFGHI"));
    assert_eq!(
        probes, total_entries,
        "expected exactly 1 candidate-index probe per verified entry ({total_entries}), got {probes}"
    );

    // Also verify mid-stream divergence still carries forward matched `many_variants`
    // accurately across interleaved gaps when an entry changes partway through the scan.
    let mut diverged = scan[..100].to_vec();
    diverged.push(Ok(("別フォルダ".into(), true)));
    store.push_scan(diverged.clone());
    store.push_scan(diverged);
    super::reset_variant_index_probes();
    assert_eq!(
        on_disk_name(&dir, "漫abcdefghi", false).as_deref(),
        Some("漫ABCDEFGHI")
    );
    assert_eq!(
        super::variant_index_probes(),
        100,
        "diverged prefix of 100 entries should perform exactly 100 probes"
    );
}
