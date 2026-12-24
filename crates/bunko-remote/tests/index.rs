//! index.sqlite: NFC names, merged duplicates, case variants, effective mtimes, moves
//! and sweeps (plan M2 task 2, spec §5.1, §5.2, §5.9).

use bunko_remote::backend::{Backend, ChangeItem, ChangePage, OpCtx, RNode};
use bunko_remote::fake::FakeBackend;
use bunko_remote::index::{ConflictKind, Index, IndexChange, ROOT_EID, RelPath};
use bunko_remote::names::{effective_mtime_ns, fold, nfc};
use std::collections::HashSet;

const G_S: i64 = 1_000_000_000;
const G_MS: i64 = 1_000_000;

fn node(pid: &str, parent: &str, name: &str, is_dir: bool, created_ms: i64) -> RNode {
    RNode {
        pid: pid.into(),
        parent: Some(parent.into()),
        name_raw: name.as_bytes().to_vec(),
        is_dir,
        size: if is_dir { 0 } else { 100 },
        base_mtime_ms: 1_760_000_123_456,
        created_ms,
        version: format!("v-{pid}"),
        cver: format!("c-{pid}"),
        pin: None,
        hash: None,
        trashed: false,
    }
}

fn dir(pid: &str, parent: &str, name: &str, created_ms: i64) -> RNode {
    node(pid, parent, name, true, created_ms)
}

fn file(pid: &str, parent: &str, name: &str, created_ms: i64) -> RNode {
    node(pid, parent, name, false, created_ms)
}

fn rel(s: &str) -> RelPath {
    RelPath::parse(s).expect("a safe test path")
}

struct Fx {
    _dir: tempfile::TempDir,
    idx: Index,
}

/// An index with one root `R` (pid "root-1").
fn fx() -> Fx {
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    idx.set_roots(&[dir("root-1", "top", "mokuro-reader", 10)])
        .unwrap();
    Fx { _dir: d, idx }
}

impl Fx {
    fn up(&self, n: &RNode) -> Vec<IndexChange> {
        self.up_gen(n, self.idx.generation())
    }

    fn up_gen(&self, n: &RNode, generation: u64) -> Vec<IndexChange> {
        let tx = self.idx.begin().unwrap();
        let ch = self.idx.upsert(&tx, n, generation, G_S).unwrap();
        tx.commit().unwrap();
        ch
    }

    fn rm(&self, pid: &str) -> Vec<IndexChange> {
        let tx = self.idx.begin().unwrap();
        let ch = self.idx.remove(&tx, pid).unwrap();
        tx.commit().unwrap();
        ch
    }

    fn names(&self, path: &str) -> Vec<String> {
        let e = self.idx.lookup(&rel(path)).unwrap();
        self.idx
            .children(e.eid)
            .into_iter()
            .map(|c| c.name)
            .collect()
    }
}

#[test]
fn nfd_name_is_stored_nfc_with_raw_kept() {
    let f = fx();
    let nfd = "\u{30AB}\u{3099}".to_string(); // カ + combining dakuten
    assert_ne!(nfd, "ガ");
    let mut n = dir("d1", "root-1", &nfd, 20);
    n.name_raw = nfd.as_bytes().to_vec();
    let ch = f.up(&n);
    assert_eq!(
        ch,
        [IndexChange::Added {
            rel: rel("ガ"),
            is_dir: true
        }]
    );
    let e = f.idx.lookup(&rel("ガ")).expect("NFC lookup");
    assert_eq!(e.name, "ガ");
    // Lookup is byte-exact: the NFD spelling is not an index name.
    assert!(
        f.idx
            .lookup(&RelPath::from_segments([nfd.clone()]).unwrap())
            .is_none()
    );
    assert_eq!(f.idx.winner_node(e.eid).unwrap().name_raw, nfd.as_bytes());
    assert_eq!(nfc(nfd.as_bytes()), "ガ");
}

#[test]
fn duplicate_folders_are_one_entry_with_the_union_of_children() {
    let f = fx();
    f.up(&dir("s-new", "root-1", "Series", 300));
    f.up(&dir("s-old", "root-1", "Series", 200));
    let ch = f.up(&file("a", "s-new", "Vol 1.cbz", 400));
    assert_eq!(
        ch,
        [IndexChange::Added {
            rel: rel("Series/Vol 1.cbz"),
            is_dir: false
        }]
    );
    f.up(&file("b", "s-old", "Vol 2.cbz", 401));
    assert_eq!(f.names(""), ["Series"]);
    assert_eq!(f.names("Series"), ["Vol 1.cbz", "Vol 2.cbz"]);

    let e = f.idx.lookup(&rel("Series")).unwrap();
    assert_eq!(e.members, 2);
    assert_eq!(
        e.winner_pid.as_deref(),
        Some("s-old"),
        "oldest created wins"
    );
    assert_eq!(e.created_ms, 200);
    assert_eq!(f.idx.winner_node(e.eid).unwrap().pid, "s-old");
    assert_eq!(f.idx.entry_by_pid("s-new").unwrap().eid, e.eid);

    // Same age: the smallest pid wins.
    f.up(&dir("t-2", "root-1", "Tie", 500));
    f.up(&dir("t-1", "root-1", "Tie", 500));
    let t = f.idx.lookup(&rel("Tie")).unwrap();
    assert_eq!(t.winner_pid.as_deref(), Some("t-1"));

    // Losing one member drops only its children.
    let ch = f.rm("s-old");
    assert_eq!(
        ch,
        [IndexChange::Removed {
            rel: rel("Series/Vol 2.cbz"),
            is_dir: false
        }]
    );
    let e = f.idx.lookup(&rel("Series")).unwrap();
    assert_eq!((e.members, e.winner_pid.as_deref()), (1, Some("s-new")));
    assert_eq!(f.names("Series"), ["Vol 1.cbz"]);
}

#[test]
fn duplicate_files_newest_write_time_wins_and_the_loser_is_reported() {
    let f = fx();
    let mut old = file("f-old", "root-1", "a.cbz", 200);
    old.size = 1;
    old.base_mtime_ms -= 10;
    // Created first, written last: the write time decides, not the age.
    let mut new = file("f-new", "root-1", "a.cbz", 100);
    new.size = 2;
    f.up(&new);
    let ch = f.up(&old);
    assert!(ch.is_empty(), "an older write changes nothing: {ch:?}");
    let e = f.idx.lookup(&rel("a.cbz")).unwrap();
    assert_eq!(e.winner_pid.as_deref(), Some("f-new"));
    assert_eq!(e.size, 2);
    assert_eq!(e.members, 2);
    let c = f.idx.conflicts();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].kind, ConflictKind::DupFile);
    assert_eq!(c[0].pid, "f-old");
    assert_eq!(c[0].rel, Some(rel("a.cbz")));
    assert_eq!(c[0].kind.as_str(), "dup-file");

    // The winner goes: the survivor takes over as a content change.
    let ch = f.rm("f-new");
    assert_eq!(ch, [IndexChange::ContentChanged { rel: rel("a.cbz") }]);
    let e = f.idx.lookup(&rel("a.cbz")).unwrap();
    assert_eq!((e.winner_pid.as_deref(), e.size), (Some("f-old"), 1));
    assert!(f.idx.conflicts().is_empty());

    // A newer write to the shadowed copy makes it the winner.
    f.up(&new);
    old.base_mtime_ms += 20;
    old.cver = "c-f-old-2".into();
    assert_eq!(
        f.up(&old),
        [IndexChange::ContentChanged { rel: rel("a.cbz") }]
    );
    let e = f.idx.lookup(&rel("a.cbz")).unwrap();
    assert_eq!(e.winner_pid.as_deref(), Some("f-old"));
}

#[test]
fn equal_write_times_go_to_the_canonical_parent_then_the_smallest_pid() {
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    // Canonical order as the backend hands it: "r-b" first despite its pid.
    idx.set_roots(&[
        dir("r-b", "top", "mokuro-reader", 10),
        dir("r-a", "top", "mokuro-reader", 20),
    ])
    .unwrap();
    let tx = idx.begin().unwrap();
    for n in [
        file("x-a", "r-a", "volume-data.json", 1),
        file("x-b", "r-b", "volume-data.json", 2),
        // Folder members: "s-z" is the older, so the canonical member.
        dir("s-a", "r-a", "S", 6),
        dir("s-z", "r-b", "S", 5),
        file("v-a", "s-a", "Vol 1.cbz", 7),
        file("v-z", "s-z", "Vol 1.cbz", 8),
        // One parent: the smallest pid.
        file("w-2", "s-z", "Vol 2.cbz", 9),
        file("w-1", "s-z", "Vol 2.cbz", 10),
    ] {
        idx.upsert(&tx, &n, 0, G_S).unwrap();
    }
    tx.commit().unwrap();
    let winner = |p: &str| idx.lookup(&rel(p)).unwrap().winner_pid.unwrap();
    assert_eq!(
        winner("volume-data.json"),
        "x-b",
        "roots()[0] holds the winner"
    );
    assert_eq!(winner("S"), "s-z");
    assert_eq!(winner("S/Vol 1.cbz"), "v-z", "the canonical member's copy");
    assert_eq!(winner("S/Vol 2.cbz"), "w-1");
}

#[test]
fn an_unknown_write_time_keeps_the_copy_a_duplicate_merge_keeps() {
    // The merge walks the members canonical first and replaces its copy only with a
    // strictly newer KNOWN write: the index shows that same copy.
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    idx.set_roots(&[
        dir("r-b", "top", "mokuro-reader", 10),
        dir("r-a", "top", "mokuro-reader", 20),
    ])
    .unwrap();
    let at = |mut n: RNode, ms: i64| {
        n.base_mtime_ms = ms;
        n
    };
    let tx = idx.begin().unwrap();
    for n in [
        // The canonical copy's time is unknown: a known time elsewhere never beats it.
        at(file("u-b", "r-b", "u.cbz", 1), 0),
        at(file("u-a", "r-a", "u.cbz", 2), 5),
        // Three members, oldest first: s1, s2, s3.
        dir("s1", "r-b", "S", 5),
        dir("s2", "r-a", "S", 6),
        dir("s3", "r-b", "S", 7),
        // Canonical unknown, then two known: the canonical copy stays.
        at(file("a1", "s1", "a.cbz", 1), 0),
        at(file("a2", "s2", "a.cbz", 2), 5),
        at(file("a3", "s3", "a.cbz", 3), 3),
        // Canonical known, an unknown one between, then a newer one: the newest.
        at(file("b1", "s1", "b.cbz", 1), 5),
        at(file("b2", "s2", "b.cbz", 2), 0),
        at(file("b3", "s3", "b.cbz", 3), 7),
        // No copy in the canonical member: the first member's copy starts the walk.
        at(file("c2", "s2", "c.cbz", 2), 0),
        at(file("c3", "s3", "c.cbz", 3), 9),
    ] {
        idx.upsert(&tx, &n, 0, G_S).unwrap();
    }
    tx.commit().unwrap();
    let winner = |p: &str| idx.lookup(&rel(p)).unwrap().winner_pid.unwrap();
    assert_eq!(winner("u.cbz"), "u-b");
    assert_eq!(winner("S/a.cbz"), "a1");
    assert_eq!(winner("S/b.cbz"), "b3");
    assert_eq!(winner("S/c.cbz"), "c2");
}

#[test]
fn set_roots_keeps_the_given_order_and_the_first_is_the_root_winner() {
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    // A newer top-level root, then an older one nested in an ordinary folder
    // (`Backup/mokuro-reader`): both are read, the top-level one is written.
    let top = dir("r-top", "top", "mokuro-reader", 50);
    let nested = dir("r-backup", "backup", "mokuro-reader", 10);
    idx.set_roots(&[top.clone(), nested.clone(), top.clone()])
        .unwrap();
    assert_eq!(idx.roots(), ["r-top", "r-backup"]);
    let root = idx.entry(ROOT_EID).unwrap();
    assert_eq!(root.winner_pid.as_deref(), Some("r-top"));
    assert_eq!(idx.winner_node(ROOT_EID).unwrap().pid, "r-top");
    let members: Vec<_> = idx.members(ROOT_EID).into_iter().map(|n| n.pid).collect();
    assert_eq!(members, ["r-top", "r-backup"]);
    // A root's own upsert keeps the order.
    let tx = idx.begin().unwrap();
    idx.upsert(&tx, &nested, 0, G_S).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        idx.entry(ROOT_EID).unwrap().winner_pid.as_deref(),
        Some("r-top")
    );
    // The canonical root goes: the next one takes over.
    let tx = idx.begin().unwrap();
    idx.remove(&tx, "r-top").unwrap();
    tx.commit().unwrap();
    assert_eq!(idx.roots(), ["r-backup"]);
    assert_eq!(
        idx.entry(ROOT_EID).unwrap().winner_pid.as_deref(),
        Some("r-backup")
    );
}

#[test]
fn dup_member_groups_are_same_name_same_parent_canonical_first() {
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    idx.set_roots(&[
        dir("r-1", "top", "mokuro-reader", 10),
        dir("r-2", "top", "mokuro-reader", 20),
        dir("r-3", "backup", "mokuro-reader", 5),
    ])
    .unwrap();
    let tx = idx.begin().unwrap();
    for n in [
        // One entry, two parents: no group (different parents never merge).
        dir("a-1", "r-1", "A", 3),
        dir("a-2", "r-2", "A", 2),
        // Same parent: a group, oldest first.
        dir("b-new", "r-1", "B", 9),
        dir("b-old", "r-1", "B", 8),
        dir("c-1", "b-old", "C", 1),
        dir("c-2", "b-old", "C", 1),
        // Same-name files are not groups.
        file("f-1", "r-1", "x.cbz", 1),
        file("f-2", "r-1", "x.cbz", 2),
    ] {
        idx.upsert(&tx, &n, 0, G_S).unwrap();
    }
    tx.commit().unwrap();
    let groups = idx.dup_member_groups();
    let got: Vec<(Option<String>, usize, Vec<String>)> = groups
        .iter()
        .map(|g| {
            (
                g.parent_pid.clone(),
                g.depth,
                g.members.iter().map(|n| n.pid.clone()).collect(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (Some("top".into()), 0, vec!["r-1".into(), "r-2".into()]),
            (Some("r-1".into()), 1, vec!["b-old".into(), "b-new".into()]),
            (Some("b-old".into()), 2, vec!["c-1".into(), "c-2".into()]),
        ]
    );
    assert_eq!(groups[0].eid, ROOT_EID);
    assert_eq!(groups[1].eid, idx.lookup(&rel("B")).unwrap().eid);
}

#[test]
fn dup_member_groups_split_nfc_equal_names_by_exact_spelling() {
    // The reader groups by the exact name: an NFC and an NFD spelling are one index
    // entry (the union) but never one duplicate group.
    let f = fx();
    let nfd = "\u{30AB}\u{3099}";
    let spelled = |pid: &str, name: &str, created: i64| {
        let mut n = dir(pid, "root-1", name, created);
        n.name_raw = name.as_bytes().to_vec();
        n
    };
    f.up(&spelled("c-1", "ガ", 1));
    f.up(&spelled("d-1", nfd, 2));
    assert!(f.idx.dup_member_groups().is_empty(), "one of each spelling");
    f.up(&spelled("c-2", "ガ", 3));
    f.up(&spelled("d-2", nfd, 4));
    let got: Vec<Vec<String>> = f
        .idx
        .dup_member_groups()
        .iter()
        .map(|g| g.members.iter().map(|n| n.pid.clone()).collect())
        .collect();
    assert_eq!(got, [vec!["c-1", "c-2"], vec!["d-1", "d-2"]]);
}

#[test]
fn a_move_between_merged_members_keeps_the_path() {
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    idx.set_roots(&[
        dir("r-a", "top", "mokuro-reader", 10),
        dir("r-b", "top", "mokuro-reader", 20),
    ])
    .unwrap();
    let up = |n: &RNode| {
        let tx = idx.begin().unwrap();
        let ch = idx.upsert(&tx, n, 0, G_S).unwrap();
        tx.commit().unwrap();
        ch
    };
    up(&dir("s-a", "r-a", "S", 1));
    up(&dir("t", "r-b", "T", 2));
    up(&file("v", "t", "v.cbz", 3));
    up(&dir("s-b", "r-b", "S", 4));
    up(&file("w", "s-b", "w.cbz", 5));
    // The reader merges B into A: T and B's S move over, then B's file into A's S.
    let eid_t = idx.lookup(&rel("T")).unwrap().eid;
    assert_eq!(up(&dir("t", "r-a", "T", 2)), []);
    assert_eq!(up(&dir("s-b", "r-a", "S", 4)), []);
    assert_eq!(up(&file("w", "s-a", "w.cbz", 5)), []);
    assert_eq!(idx.lookup(&rel("T")).unwrap().eid, eid_t, "the same entry");
    assert!(idx.lookup(&rel("T/v.cbz")).is_some());
    assert_eq!(idx.lookup(&rel("S")).unwrap().members, 2);
    assert_eq!(idx.node("w").unwrap().parent.as_deref(), Some("s-a"));
    // Into another folder it is still a move.
    assert_eq!(
        up(&file("w", "t", "w.cbz", 5)),
        [IndexChange::Moved {
            from: rel("S/w.cbz"),
            to: rel("T/w.cbz"),
            is_dir: false
        }]
    );
}

/// What a sweep on a path-id provider asks the provider about: the top of each
/// subtree nothing stands in for.
#[test]
fn removal_tops_skip_what_went_with_a_folder_and_what_another_spelling_keeps() {
    let f = fx();
    // Path ids: a case-only rename of `S` made new pids; `Vol 2` did not survive it.
    f.up(&dir("S", "root-1", "S", 1));
    f.up(&file("S/Vol 1.cbz", "S", "Vol 1.cbz", 2));
    f.up(&file("S/Vol 2.cbz", "S", "Vol 2.cbz", 3));
    f.up(&dir("s", "root-1", "s", 4));
    f.up(&file("s/Vol 1.cbz", "s", "Vol 1.cbz", 5));
    f.up(&dir("T", "root-1", "T", 6));
    f.up(&dir("T/a", "T", "a", 7));
    f.up(&file("T/a/x.cbz", "T/a", "x.cbz", 8));
    f.up(&file("T/keep.cbz", "T", "keep.cbz", 9));
    let set = |pids: &[&str]| -> HashSet<String> { pids.iter().map(|p| p.to_string()).collect() };
    // The old spelling answers on a server that folds case: it is not asked about.
    assert_eq!(
        f.idx
            .removal_tops(&set(&["S", "S/Vol 1.cbz", "S/Vol 2.cbz"])),
        ["S/Vol 2.cbz"]
    );
    // A removed folder speaks for what was in it.
    assert_eq!(
        f.idx
            .removal_tops(&set(&["T/a", "T/a/x.cbz", "T/keep.cbz", "nope"])),
        ["T/a", "T/keep.cbz"]
    );
    assert_eq!(f.idx.removal_tops(&HashSet::new()), Vec::<String>::new());
}

#[test]
fn subtree_loss_counts_only_what_no_other_node_keeps_visible() {
    let f = fx();
    f.up(&dir("s-1", "root-1", "S", 1));
    f.up(&dir("s-2", "root-1", "S", 2));
    f.up(&file("v1-1", "s-1", "Vol 1.cbz", 3));
    f.up(&file("v1-2", "s-2", "Vol 1.cbz", 4));
    f.up(&file("v2", "s-2", "Vol 2.cbz", 5));
    f.up(&file("v3", "s-2", "Vol 3.cbz", 6));
    let none = HashSet::new();
    assert_eq!(f.idx.subtree_loss("v1-2", &none), 0, "a shadowed copy");
    assert_eq!(f.idx.subtree_loss("v1-1", &none), 0, "its twin stays");
    // s-2 keeps two unique files; s-2 itself is a member of S, which s-1 keeps.
    assert_eq!(f.idx.subtree_loss("s-2", &none), 2);
    assert_eq!(f.idx.subtree_size("s-2"), 4);
    // Both copies going in one batch is a loss.
    let both: HashSet<String> = ["v1-1".to_string()].into();
    assert_eq!(f.idx.subtree_loss("v1-2", &both), 1);
    assert_eq!(f.idx.subtree_loss("nope", &none), 0);
}

#[test]
fn root_vacated_only_when_every_child_moved_or_is_superseded() {
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    idx.set_roots(&[
        dir("r-a", "top", "mokuro-reader", 10),
        dir("r-b", "top", "mokuro-reader", 20),
    ])
    .unwrap();
    let up = |n: &RNode| {
        let tx = idx.begin().unwrap();
        idx.upsert(&tx, n, 0, G_S).unwrap();
        tx.commit().unwrap();
    };
    up(&file("x-a", "r-a", "x.cbz", 1));
    up(&file("x-b", "r-b", "x.cbz", 2));
    up(&file("u", "r-b", "unique.cbz", 3));
    up(&file("m-b", "r-b", ".mokuro-bunko.json", 4));
    let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<HashSet<String>>();

    // A unique child still parented there.
    assert!(!idx.root_vacated("r-b", &set(&["r-b", "x-b"])));
    // Removed with the root, with no other copy: a loss.
    assert!(!idx.root_vacated("r-b", &set(&["r-b", "x-b", "u"])));
    // The unique child moved to the canonical root; the duplicate goes with B; the
    // marker is Bunko's own status file (rewritten into roots()[0]).
    up(&file("u", "r-a", "unique.cbz", 3));
    assert!(!idx.root_vacated("r-b", &set(&["r-b"])), "x-b still there");
    assert!(idx.root_vacated("r-b", &set(&["r-b", "x-b", "m-b"])));
    // Both copies of x go: B's is no longer superseded.
    assert!(!idx.root_vacated("r-b", &set(&["r-b", "x-b", "x-a", "m-b"])));
    // Not a root, or the last root standing.
    assert!(!idx.root_vacated("x-a", &set(&["x-a"])));
    assert!(!idx.root_vacated("r-b", &set(&["r-a", "r-b", "x-b", "m-b"])));
    let tx = idx.begin().unwrap();
    idx.remove(&tx, "x-b").unwrap();
    idx.remove(&tx, "m-b").unwrap();
    idx.remove(&tx, "r-a").unwrap();
    tx.commit().unwrap();
    assert!(!idx.root_vacated("r-b", &set(&["r-b"])), "the last root");
}

#[test]
fn an_index_from_the_old_winner_rule_is_recomputed_once() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("index.sqlite");
    {
        let idx = Index::open(&path).unwrap();
        idx.set_roots(&[dir("root-1", "top", "mokuro-reader", 10)])
            .unwrap();
        let mut older_write = file("f-new", "root-1", "a.cbz", 200);
        older_write.base_mtime_ms -= 1000;
        let tx = idx.begin().unwrap();
        idx.upsert(&tx, &file("f-old", "root-1", "a.cbz", 100), 0, G_S)
            .unwrap();
        idx.upsert(&tx, &older_write, 0, G_S).unwrap();
        tx.commit().unwrap();
        assert_eq!(idx.meta_get("winner_rule").as_deref(), Some("2"));
    }
    // What an index built by the old rule (newest created wins) looks like.
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(
        "UPDATE node SET role = 2 WHERE pid = 'f-old'; UPDATE node SET role = 0 WHERE pid = 'f-new'; \
         UPDATE entry SET winner_pid = 'f-new' WHERE name = 'a.cbz'; \
         DELETE FROM meta WHERE k = 'winner_rule';",
    )
    .unwrap();
    drop(c);
    let idx = Index::open(&path).unwrap();
    let e = idx.lookup(&rel("a.cbz")).unwrap();
    assert_eq!(e.winner_pid.as_deref(), Some("f-old"), "newest write wins");
    assert_eq!(idx.meta_get("winner_rule").as_deref(), Some("2"));
    assert_eq!(idx.conflicts()[0].pid, "f-new");
}

#[test]
fn folder_beats_file_of_the_same_name() {
    let f = fx();
    f.up(&file("f", "root-1", "X", 100));
    let ch = f.up(&dir("d", "root-1", "X", 200));
    assert_eq!(
        ch,
        [
            IndexChange::Removed {
                rel: rel("X"),
                is_dir: false
            },
            IndexChange::Added {
                rel: rel("X"),
                is_dir: true
            }
        ]
    );
    assert!(f.idx.lookup(&rel("X")).unwrap().is_dir);
    let c = f.idx.conflicts();
    assert_eq!(
        (c[0].kind, c[0].pid.as_str()),
        (ConflictKind::FileVsDir, "f")
    );
    assert_eq!(c[0].kind.as_str(), "file-vs-dir");
    // The folder goes: the file is visible again.
    f.rm("d");
    assert!(!f.idx.lookup(&rel("X")).unwrap().is_dir);
}

#[test]
fn case_variants_are_distinct_and_variants_lists_oldest_first() {
    let f = fx();
    f.up(&dir("k-upper", "root-1", "Kingdom", 200));
    f.up(&dir("k-lower", "root-1", "kingdom", 100));
    f.up(&dir("k-mixed", "root-1", "KINGDOM", 300));
    f.up(&file("v", "k-upper", "Vol 1.cbz", 400));
    assert_eq!(f.names(""), ["KINGDOM", "Kingdom", "kingdom"]);
    assert!(f.idx.lookup(&rel("kingdom/Vol 1.cbz")).is_none());
    assert!(f.idx.lookup(&rel("Kingdom/Vol 1.cbz")).is_some());
    let v: Vec<String> = f
        .idx
        .variants(ROOT_EID, &fold("Kingdom"))
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(v, ["kingdom", "Kingdom", "KINGDOM"]);
    assert_eq!(fold("ＫiNGDOM"), "ｋingdom");
    assert_eq!(fold("Kingdom"), "kingdom");
}

#[test]
fn effective_mtime_is_deterministic_and_keeps_the_listed_seconds() {
    let base = 1_760_000_123_456; // ms
    let a = effective_mtime_ns(base, G_S, "pid-1", "c1");
    assert_eq!(a, effective_mtime_ns(base, G_S, "pid-1", "c1"));
    assert_ne!(a, effective_mtime_ns(base, G_S, "pid-1", "c2"));
    assert_ne!(a, effective_mtime_ns(base, G_S, "pid-2", "c1"));
    // int(mtime) is the listed seconds; the salt stays below G.
    assert_eq!(a.div_euclid(1_000_000_000), (base / 1000) as i128);
    let ms = effective_mtime_ns(base, G_MS, "pid-1", "c1");
    assert_eq!(ms.div_euclid(1_000_000), base as i128);
    assert_eq!(ms.div_euclid(1_000_000_000), (base / 1000) as i128);
    // The salt is H(pid‖cver) mod G with H the first 8 bytes of sha256(pid 0x00 cver).
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(b"pid-1\0c1");
    let h = u64::from_be_bytes(h[..8].try_into().unwrap());
    assert_eq!(
        a - 1_760_000_000_000_000_000,
        (h % 1_000_000_000) as i128 + 123_000_000_000
    );

    // The index stores exactly that, and a rebuild gives the same value.
    let f = fx();
    let n = file("p", "root-1", "a.cbz", 1);
    f.up(&n);
    let e = f.idx.lookup(&rel("a.cbz")).unwrap();
    assert_eq!(
        e.mtime_ns,
        effective_mtime_ns(n.base_mtime_ms, G_S, &n.pid, &n.cver)
    );
    let g = fx();
    g.up(&n);
    assert_eq!(g.idx.lookup(&rel("a.cbz")).unwrap().mtime_ns, e.mtime_ns);
}

#[test]
fn folder_mtime_bumps_on_child_add_remove_rename() {
    let f = fx();
    let generation = f.idx.bump_generation().unwrap();
    f.up_gen(&dir("s", "root-1", "Series", 1), generation);
    f.up_gen(&file("a", "s", "a.cbz", 2), generation);
    let first = f.idx.lookup(&rel("Series")).unwrap().mtime_ns;
    let d = dir("s", "root-1", "Series", 1);
    assert_eq!(
        first,
        effective_mtime_ns(d.base_mtime_ms, G_S, &d.pid, &d.cver),
        "a folder filled during its own first sync keeps its listed mtime"
    );
    let tx = f.idx.begin().unwrap();
    f.idx.sweep_older_than(&tx, generation, &|_| false).unwrap();
    tx.commit().unwrap();

    let mtime = || f.idx.lookup(&rel("Series")).unwrap().mtime_ns;
    let m0 = mtime();
    f.up(&file("b", "s", "b.cbz", 3));
    let m1 = mtime();
    assert!(m1 >= m0 + 1000, "add bumps");
    f.up(&file("b", "s", "c.cbz", 3));
    let m2 = mtime();
    assert!(m2 >= m1 + 1000, "rename bumps");
    f.rm("b");
    let m3 = mtime();
    assert!(m3 >= m2 + 1000, "remove bumps");
    // A content change of a child is not a folder change.
    let mut a2 = file("a", "s", "a.cbz", 2);
    a2.cver = "c-new".into();
    assert_eq!(
        f.up(&a2),
        [IndexChange::ContentChanged {
            rel: rel("Series/a.cbz")
        }]
    );
    assert_eq!(mtime(), m3);
}

#[test]
fn move_by_pid_emits_moved() {
    let f = fx();
    f.up(&dir("A", "root-1", "A", 1));
    f.up(&dir("B", "root-1", "B", 2));
    f.up(&file("x", "A", "x.cbz", 3));
    let ch = f.up(&file("x", "B", "y.cbz", 3));
    assert_eq!(
        ch,
        [IndexChange::Moved {
            from: rel("A/x.cbz"),
            to: rel("B/y.cbz"),
            is_dir: false
        }]
    );
    // A folder rename carries its subtree.
    let ch = f.up(&dir("B", "root-1", "C", 2));
    assert_eq!(
        ch,
        [IndexChange::Moved {
            from: rel("B"),
            to: rel("C"),
            is_dir: true
        }]
    );
    let x = f.idx.entry_by_pid("x").unwrap();
    assert_eq!(f.idx.path_of(x.eid).unwrap(), rel("C/y.cbz"));
    assert_eq!(f.idx.lookup(&rel("C/y.cbz")).unwrap().eid, x.eid);

    // Moving a folder onto an NFC-equal one merges them.
    f.up(&file("z", "A", "z.cbz", 4));
    let ch = f.up(&dir("A", "root-1", "C", 1));
    assert!(ch.contains(&IndexChange::Removed {
        rel: rel("A"),
        is_dir: true
    }));
    assert!(ch.contains(&IndexChange::Added {
        rel: rel("C/z.cbz"),
        is_dir: false
    }));
    assert_eq!(f.names("C"), ["y.cbz", "z.cbz"]);
    assert_eq!(f.idx.lookup(&rel("C")).unwrap().members, 2);
}

#[test]
fn children_before_parents_are_placed_when_the_parent_arrives() {
    let f = fx();
    assert!(f.up(&file("v", "s", "Vol 1.cbz", 2)).is_empty());
    assert!(f.idx.lookup(&rel("Series")).is_none());
    let ch = f.up(&dir("s", "root-1", "Series", 1));
    assert_eq!(
        ch,
        [
            IndexChange::Added {
                rel: rel("Series"),
                is_dir: true
            },
            IndexChange::Added {
                rel: rel("Series/Vol 1.cbz"),
                is_dir: false
            }
        ]
    );
    // A trashed folder hides its subtree; untrashing brings it back.
    let mut t = dir("s", "root-1", "Series", 1);
    t.trashed = true;
    let ch = f.up(&t);
    assert_eq!(
        ch,
        [
            IndexChange::Removed {
                rel: rel("Series/Vol 1.cbz"),
                is_dir: false
            },
            IndexChange::Removed {
                rel: rel("Series"),
                is_dir: true
            }
        ]
    );
    t.trashed = false;
    assert_eq!(f.up(&t).len(), 2);
    assert!(f.idx.lookup(&rel("Series/Vol 1.cbz")).is_some());
}

#[test]
fn duplicate_deliveries_change_nothing() {
    let f = fx();
    let n = file("a", "root-1", "a.cbz", 1);
    assert_eq!(f.up(&n).len(), 1);
    assert!(f.up(&n).is_empty());
}

#[test]
fn sweep_removes_only_older_generations_and_respects_keep() {
    let f = fx();
    let g1 = f.idx.bump_generation().unwrap();
    for (pid, name) in [("a", "a.cbz"), ("b", "b.cbz"), ("c", "c.cbz")] {
        f.up_gen(&file(pid, "root-1", name, 1), g1);
    }
    let g2 = f.idx.bump_generation().unwrap();
    assert_eq!(g2, g1 + 1);
    f.up_gen(&file("a", "root-1", "a.cbz", 1), g2);
    let tx = f.idx.begin().unwrap();
    let ch = f.idx.sweep_older_than(&tx, g2, &|pid| pid == "c").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        ch,
        [IndexChange::Removed {
            rel: rel("b.cbz"),
            is_dir: false
        }]
    );
    assert_eq!(f.names(""), ["a.cbz", "c.cbz"]);
    // The roots are never swept.
    assert!(f.idx.lookup(&rel("")).is_some());
    assert_eq!(f.idx.roots(), ["root-1"]);
}

/// Where ids are paths, a folder that is removed takes the nodes below it along: another
/// one at that path starts empty. Ids that only begin alike stay, and so does the other
/// member of a merged folder with what is in it. Any other id is the node's own: a folder
/// that comes back (an untrash) has its children again.
#[test]
fn a_removed_folder_takes_what_is_below_it_along_where_ids_are_paths() {
    for path_ids in [true, false] {
        let f = fx();
        f.idx.set_path_ids(path_ids);
        let put = |pid: &str, is_dir: bool| {
            let (parent, name) = pid.rsplit_once('/').unwrap_or(("root-1", pid));
            f.up(&node(pid, parent, name, is_dir, 1));
        };
        for d in [
            "Caf\u{e9}",
            "Caf\u{e9}/sub",
            "Cafe\u{301}",
            "Caf\u{e9} 2",
            "caf\u{e9}",
        ] {
            put(d, true);
        }
        for v in [
            "Caf\u{e9}/a",
            "Caf\u{e9}/sub/b",
            "Cafe\u{301}/other",
            "Caf\u{e9} 2/c",
            "caf\u{e9}/d",
        ] {
            put(v, false);
        }
        // Two spellings of one name are one folder here.
        assert_eq!(f.names("Caf\u{e9}"), ["a", "other", "sub"]);
        f.rm("Caf\u{e9}");
        assert_eq!(f.names("Caf\u{e9}"), ["other"]);
        put("Caf\u{e9}", true);
        let kept: &[&str] = if path_ids {
            &["other"]
        } else {
            &["a", "other", "sub"]
        };
        assert_eq!(f.names("Caf\u{e9}"), kept, "path ids: {path_ids}");
        assert_eq!(f.idx.node("Caf\u{e9}/sub/b").is_none(), path_ids);
        assert_eq!(f.names("Caf\u{e9} 2"), ["c"]);
        assert_eq!(f.names("caf\u{e9}"), ["d"]);
    }
}

/// A move to a path below which the index still knows nodes without showing them (they
/// came without their folder): they were in an earlier folder, and the moved one shows
/// its own.
#[test]
fn a_path_id_move_replaces_what_was_known_below_the_new_path() {
    let f = fx();
    f.up(&dir("S", "root-1", "S", 1));
    f.up(&file("S/v", "S", "v", 1));
    f.up(&file("T/v", "T", "v", 1));
    f.up(&file("T/w", "T", "w", 1));
    f.up(&file("T 2/w", "T 2", "w", 1));
    let tx = f.idx.begin().unwrap();
    f.idx.rebase_pids(&tx, "S", "T").unwrap();
    f.idx
        .upsert(&tx, &dir("T", "root-1", "T", 1), f.idx.generation(), G_S)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(f.names("T"), ["v"]);
    assert!(f.idx.lookup(&rel("S")).is_none());
    assert!(f.idx.node("T 2/w").is_some());
}

#[test]
fn merged_roots_and_nested_roots() {
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    let newer = dir("r-new", "top", "mokuro-reader", 50);
    let older = dir("r-old", "top", "mokuro-reader", 40);
    let nested = dir("r-nested", "r-new", "mokuro-reader", 60);
    // Callers pass canonical order (top-level, oldest, pid); a candidate inside
    // another is nested whatever its place.
    idx.set_roots(&[older, newer, nested.clone()]).unwrap();
    assert_eq!(idx.roots(), ["r-old", "r-new"], "oldest root first");
    let root = idx.lookup(&rel("")).unwrap();
    assert_eq!(root.eid, ROOT_EID);
    assert_eq!(
        idx.winner_node(ROOT_EID).unwrap().pid,
        "r-old",
        "target = oldest"
    );
    let tx = idx.begin().unwrap();
    idx.upsert(&tx, &file("a", "r-new", "a.cbz", 1), 0, G_S)
        .unwrap();
    idx.upsert(&tx, &file("b", "r-old", "b.cbz", 1), 0, G_S)
        .unwrap();
    // The nested root is an ordinary folder of the tree.
    idx.upsert(&tx, &nested, 0, G_S).unwrap();
    idx.upsert(&tx, &file("c", "r-nested", "c.cbz", 1), 0, G_S)
        .unwrap();
    tx.commit().unwrap();
    let names: Vec<_> = idx.children(ROOT_EID).into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["a.cbz", "b.cbz", "mokuro-reader"]);
    assert!(idx.lookup(&rel("mokuro-reader/c.cbz")).is_some());
    let c = idx.conflicts();
    assert_eq!(c.len(), 1);
    assert_eq!(
        (c[0].kind, c[0].pid.as_str()),
        (ConflictKind::NestedRoot, "r-nested")
    );
    assert_eq!(c[0].rel, Some(rel("mokuro-reader")));
    drop(idx);

    // Generation, meta and roots survive a reopen.
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    assert_eq!(idx.roots(), ["r-old", "r-new"]);
    idx.meta_set("cursor", "42").unwrap();
    let g = idx.bump_generation().unwrap();
    drop(idx);
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    assert_eq!(idx.meta_get("cursor").as_deref(), Some("42"));
    assert_eq!(idx.generation(), g);
    assert!(idx.lookup(&rel("mokuro-reader/c.cbz")).is_some());
}

/// Apply every pending change page of `b` to `idx`, one transaction per page.
async fn apply_feed(b: &FakeBackend, idx: &Index, mut c: bunko_remote::Cursor) -> Vec<IndexChange> {
    let g = b.caps().mtime_granularity_ns;
    let mut all = Vec::new();
    loop {
        let ChangePage::Page { items, next, more } = b.changes(&c).await.unwrap() else {
            panic!("cursor lost");
        };
        let tx = idx.begin().unwrap();
        for item in &items {
            all.extend(match item {
                ChangeItem::Upsert(n) => idx.upsert(&tx, n, idx.generation(), g).unwrap(),
                ChangeItem::Removed { pid } => idx.remove(&tx, pid).unwrap(),
            });
        }
        idx.meta_set("cursor", &next.0).unwrap();
        tx.commit().unwrap();
        c = next;
        if !more {
            return all;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn fake_feed_drives_the_index_on_every_profile() {
    for b in [
        FakeBackend::drive_like(),
        FakeBackend::webdav_cas(),
        FakeBackend::webdav_plain(),
        FakeBackend::onedrive_like(),
        FakeBackend::mega_like(),
        FakeBackend::folder_like(),
        FakeBackend::folder_like_ci(),
    ] {
        let label = b.account().await.unwrap().label;
        b.reader_put("mokuro-reader/Series/Vol 1.cbz", b"zip");
        b.reader_put("mokuro-reader/Series/Vol 1.mokuro", b"{}");
        let d = tempfile::tempdir().unwrap();
        let idx = Index::open(&d.path().join("index.sqlite")).unwrap();

        // Full sync: cursor first, then enumerate, then sweep.
        idx.set_roots(&b.locate_roots("mokuro-reader").await.unwrap())
            .unwrap();
        let cursor = b.start_cursor().await.unwrap();
        let generation = idx.bump_generation().unwrap();
        let mut nodes = Vec::new();
        b.list_all(&idx.roots(), &mut |n| nodes.push(n))
            .await
            .unwrap();
        let tx = idx.begin().unwrap();
        let mut added = Vec::new();
        for n in &nodes {
            added.extend(
                idx.upsert(&tx, n, generation, b.caps().mtime_granularity_ns)
                    .unwrap(),
            );
        }
        idx.sweep_older_than(&tx, generation, &|_| false).unwrap();
        tx.commit().unwrap();
        assert_eq!(added.len(), 3, "{label}: {added:?}");

        b.reader_rename("mokuro-reader/Series", "mokuro-reader/Renamed");
        b.reader_put("mokuro-reader/Renamed/Vol 2.cbz", b"zip2");
        b.reader_delete("mokuro-reader/Renamed/Vol 1.mokuro");
        b.reader_put("mokuro-reader/Renamed/Vol 1.cbz", b"zip, edited");
        let changes = apply_feed(&b, &idx, cursor).await;

        assert!(idx.lookup(&rel("Series")).is_none(), "{label}");
        let names: Vec<_> = idx
            .children(idx.lookup(&rel("Renamed")).unwrap().eid)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["Vol 1.cbz", "Vol 2.cbz"], "{label}: {changes:?}");
        let v1 = idx.lookup(&rel("Renamed/Vol 1.cbz")).unwrap();
        assert_eq!(v1.size, 11, "{label}");
        let w = idx.winner_node(v1.eid).unwrap();
        assert_eq!(b.content(&w.pid).unwrap(), b"zip, edited", "{label}");
        if b.caps().path_ids {
            assert!(changes.contains(&IndexChange::Removed {
                rel: rel("Series"),
                is_dir: true
            }));
        } else {
            assert!(changes.contains(&IndexChange::Moved {
                from: rel("Series"),
                to: rel("Renamed"),
                is_dir: true
            }));
        }
    }

    // Drive: a duplicate folder from a racing tab merges into the same entry.
    let b = FakeBackend::drive_like();
    b.reader_put("mokuro-reader/Series/Vol 1.cbz", b"zip");
    let d = tempfile::tempdir().unwrap();
    let idx = Index::open(&d.path().join("index.sqlite")).unwrap();
    let roots = b.locate_roots("mokuro-reader").await.unwrap();
    idx.set_roots(&roots).unwrap();
    let cursor = b.start_cursor().await.unwrap();
    let mut nodes = Vec::new();
    b.list_all(&idx.roots(), &mut |n| nodes.push(n))
        .await
        .unwrap();
    let tx = idx.begin().unwrap();
    for n in &nodes {
        idx.upsert(&tx, n, 0, b.caps().mtime_granularity_ns)
            .unwrap();
    }
    tx.commit().unwrap();
    let dup = b
        .mkdir(&roots[0].pid, "Series", &OpCtx::default())
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("v2");
    std::fs::write(&src, b"zip2").unwrap();
    use sha2::Digest;
    b.upload(
        bunko_remote::UploadTarget::New {
            parent: &dup.pid,
            name: "Vol 2.cbz",
        },
        bunko_remote::UploadSource::File {
            path: &src,
            size: 4,
            sha256: sha2::Sha256::digest(b"zip2").into(),
        },
        &mut OpCtx::default(),
    )
    .await
    .unwrap();
    let changes = apply_feed(&b, &idx, cursor).await;
    assert_eq!(
        changes,
        [IndexChange::Added {
            rel: rel("Series/Vol 2.cbz"),
            is_dir: false
        }]
    );
    let s = idx.lookup(&rel("Series")).unwrap();
    assert_eq!(s.members, 2);
    assert_ne!(
        s.winner_pid.as_deref(),
        Some(dup.pid.as_str()),
        "the older folder wins"
    );
}

/// Case variants are found by the one filename fold, full Unicode case folding
/// included (`Straße` and `STRASSE` are one name, as on Linux casefold), and an index
/// written under the older fold (lowercase) is refolded when it is opened.
#[test]
fn variants_fold_fully_and_an_older_index_is_refolded() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("index.sqlite");
    {
        let idx = Index::open(&path).unwrap();
        idx.set_roots(&[dir("root-1", "top", "mokuro-reader", 10)])
            .unwrap();
        let f = Fx {
            _dir: tempfile::tempdir().unwrap(),
            idx,
        };
        f.up(&dir("a", "root-1", "Stra\u{df}e", 100));
        f.up(&dir("b", "root-1", "STRASSE", 200));
        let v: Vec<String> = f
            .idx
            .variants(ROOT_EID, &fold("strasse"))
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(v, ["Stra\u{df}e", "STRASSE"]);
    }
    // As an index from before the full fold left it.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE entry SET fold = lower(name) WHERE parent_eid IS NOT NULL",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE entry SET fold = 'stra\u{df}e' WHERE name = 'Stra\u{df}e'",
        [],
    )
    .unwrap();
    conn.execute("DELETE FROM meta WHERE k = 'fold_rule'", [])
        .unwrap();
    drop(conn);
    let idx = Index::open(&path).unwrap();
    let v: Vec<String> = idx
        .variants(ROOT_EID, &fold("STRASSE"))
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(v, ["Stra\u{df}e", "STRASSE"]);
}

/// The fold drops the default-ignorable code points (`Vol\u{200B}1` is `Vol1`, as on
/// Linux casefold), and an index folded under rule 2 (which kept them) is refolded when
/// it is opened, so the two names are one entry's variants.
#[test]
fn an_index_from_before_the_ignorable_fold_is_refolded() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("index.sqlite");
    {
        let idx = Index::open(&path).unwrap();
        idx.set_roots(&[dir("root-1", "top", "mokuro-reader", 10)])
            .unwrap();
        let f = Fx {
            _dir: tempfile::tempdir().unwrap(),
            idx,
        };
        f.up(&dir("a", "root-1", "Vol1", 100));
        f.up(&dir("b", "root-1", "Vol\u{200B}1", 200));
    }
    // As rule 2 stored it: the zero width space kept.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE entry SET fold = 'vol\u{200B}1' WHERE name = 'Vol\u{200B}1'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE meta SET v = '2' WHERE k = 'fold_rule'", [])
        .unwrap();
    drop(conn);
    let idx = Index::open(&path).unwrap();
    let v: Vec<String> = idx
        .variants(ROOT_EID, &fold("VOL1"))
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(v, ["Vol1", "Vol\u{200B}1"]);
}

/// Fold v2 (rule 4) replaced the UCD 15 tables and the runtime uppercase step: an index
/// folded under rule 3 is refolded when it is opened, whatever its stored folds say.
#[test]
fn an_index_from_fold_rule_3_is_refolded() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("index.sqlite");
    {
        let idx = Index::open(&path).unwrap();
        idx.set_roots(&[dir("root-1", "top", "mokuro-reader", 10)])
            .unwrap();
        let f = Fx {
            _dir: tempfile::tempdir().unwrap(),
            idx,
        };
        f.up(&dir("a", "root-1", "Caf\u{e9}", 100));
        f.up(&dir("b", "root-1", "CAF\u{c9}", 200));
    }
    // As some older table left them: two folds, under rule 3.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE entry SET fold = 'stale' WHERE name = 'CAF\u{c9}'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE meta SET v = '3' WHERE k = 'fold_rule'", [])
        .unwrap();
    drop(conn);
    let idx = Index::open(&path).unwrap();
    let v: Vec<String> = idx
        .variants(ROOT_EID, &fold("caf\u{e9}"))
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(v, ["Caf\u{e9}", "CAF\u{c9}"]);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let rule: String = conn
        .query_row("SELECT v FROM meta WHERE k = 'fold_rule'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rule, "4");
}
