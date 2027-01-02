//! Hidden volumes: the ones Bunko has a record of and the library does not list now. One is
//! gone only when the rest of the library shows that its place is there ([`is_gone`]): whoever
//! deletes it is told so, and what a connected storage lists no more is forgotten. Otherwise
//! its disk can be away: a delete is an error, and nothing is forgotten. This is the only place
//! that decides both.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use bunko_core::sidecar_names::fold;
use bunko_db::{AuditEvent, AuditQuery, Database, sidecar_volumes};
use bunko_library::fsutil::{ListedPath, ListedWalk, list_dir};
use bunko_store::Health;
use serde_json::Value;
use tracing::warn;

use super::owners::holds_an_archive;
use crate::auth::paths;

/// The volumes at or below `rel` (an archive, its sidecar, or a folder) that Bunko has a
/// record of and the library does not list, each once, by key. `None`: nobody can say now.
///
/// Names are compared by the filename fold, those in the records too, and a folder that cannot
/// be read lists nothing. A volume whose id another archive has that is listed now was only
/// renamed: it is not hidden. Blocking.
pub fn hidden_volumes(db: &Database, library: &Path, rel: &str) -> Option<Vec<String>> {
    hidden_among(db, library, in_any_spelling(db, rel)?)
}

/// [`hidden_volumes`] for who may do what: with every spelling of a volume, and an id says
/// nothing, as any account can send a text with that id. Blocking.
pub fn volumes_out_of_sight(db: &Database, library: &Path, rel: &str) -> Option<Vec<String>> {
    out_of_sight_among(db, library, in_any_spelling(db, rel)?)
}

/// Is each of `archives`, in any spelling, the name of a volume out of sight, or can nobody
/// say? Blocking.
pub fn are_out_of_sight(db: &Database, library: &Path, archives: &[String]) -> Vec<bool> {
    let known = || {
        let mut known = known_as(db, archives.iter().map(|rel| fold(rel)).collect())?;
        for rel in archives.iter().filter(|rel| !rel.contains('/')) {
            known.extend(as_spelled(db, rel)?);
        }
        out_of_sight_among(db, library, known)
    };
    let away = known().map(|keys| keys.iter().map(|key| fold(key)).collect::<HashSet<_>>());
    let is_away = |rel: &String| away.as_ref().is_none_or(|away| away.contains(&fold(rel)));
    archives.iter().map(is_away).collect()
}

/// What is left of `rels`, archives and folders that were deleted: the volumes at or below them
/// that Bunko still knows, by whatever spelling, but for one that is listed, or that cannot be
/// looked for. When another file has the name of a deleted archive by now, that name is listed
/// and its other spellings are not. What was moved in the storage and is known by its former
/// name yet ([`bunko_store::moving`]) goes by the one it has now. Blocking.
pub fn left_of(db: &Database, library: &Path, rels: &[String]) -> Vec<String> {
    let walk = ListedWalk::new(library);
    let known = known_as(db, rels.iter().map(|rel| fold(rel)).collect());
    let mut left = Vec::from_iter(known.unwrap_or_default().into_keys());
    left.retain(|key| match walk.walk(key) {
        Ok(ListedPath::Missing) => true,
        Ok(ListedPath::Reaches(at)) => at != *key && rels.contains(&at),
        _ => false,
    });
    let moving = bunko_store::moving(library);
    let deleted = |p: PathBuf| rels.iter().any(|rel| p.starts_with(library.join(rel)));
    left.retain(|key| {
        let key = library.join(key);
        let now = |p: &Path| Some(moving.get(p)?.join(key.strip_prefix(p).ok()?));
        key.ancestors().find_map(now).is_none_or(deleted)
    });
    left
}

/// Are the files `left` what a delete of the archive `rel` left there (one by `user`), each of
/// them unchanged since? By the audit event of a delete that broke off, and only while no
/// volume of that name is known: another one can have come and gone since. Blocking.
pub fn left_by_a_delete(
    db: &Database,
    library: &Path,
    rel: &str,
    left: &[PathBuf],
    user: Option<&str>,
) -> bool {
    let now = bunko_dav::left_versions(left);
    let query = AuditQuery {
        actor: user.map(str::to_string),
        actions: vec!["delete".into()],
        search: Some("\"left\"".into()),
        limit: 200,
        ..AuditQuery::default()
    };
    let is_its = |e: &AuditEvent| {
        let path = e.target_path.as_deref().and_then(paths::library_rel);
        let details = e.details.as_deref().unwrap_or_default();
        let details: Value = serde_json::from_str(details).unwrap_or_default();
        path.is_some_and(|path| fold(&path) == fold(rel))
            && now
                .iter()
                .all(|(name, version)| details["left"].get(name) == Some(version))
    };
    now.len() == left.len()
        && volumes_out_of_sight(db, library, rel) == Some(Vec::new())
        && db
            .query_audit_events(&query)
            .inspect_err(|e| warn!("[LIBRARY] the deletes that broke off: {e}"))
            .is_ok_and(|page| page.events.iter().any(is_its))
}

/// Volumes that Bunko has a record of, each with its id.
pub(super) type Known = BTreeMap<String, Option<String>>;

/// Those at or below `rel` whose records spell it so. `None`: nobody can say.
pub(super) fn as_spelled(db: &Database, rel: &str) -> Option<Known> {
    db.known_volumes(rel)
        .inspect_err(|e| warn!("[LIBRARY] the known volumes of {rel}: {e}"))
        .ok()
        .map(Known::from_iter)
}

/// Those at or below `rel`, by the filename fold: a volume or its series can have been renamed
/// to another letter case or Unicode form outside Bunko. A file beside the series is known by
/// its own spelling only.
fn in_any_spelling(db: &Database, rel: &str) -> Option<Known> {
    let asked = fold(rel.trim_matches('/'));
    let volumes = sidecar_volumes(&asked).into_iter().flatten();
    let mut known = known_as(db, volumes.chain([asked.clone()]).collect())?;
    known.extend(as_spelled(db, rel)?);
    Some(known)
}

/// The volumes in a series that fold to one of `names`, or are below one. The known series are
/// read once, and each that is asked for once. `None`: nobody can say.
fn known_as(db: &Database, names: HashSet<String>) -> Option<Known> {
    let top = |name: &str| name.split('/').next().unwrap_or_default().to_string();
    let series: HashSet<String> = names.iter().map(|name| top(name)).collect();
    let mut known = db
        .known_series()
        .inspect_err(|e| warn!("[LIBRARY] the known series: {e}"))
        .ok()?;
    known.retain(|name| series.contains(&fold(name)));
    let mut out = Known::new();
    for name in known {
        out.extend(as_spelled(db, &name)?.into_iter().filter(|(key, _)| {
            let key = fold(key);
            let folders = key.match_indices('/').map(|(at, _)| &key[..at]);
            folders
                .chain([key.as_str()])
                .any(|name| names.contains(name))
        }));
    }
    Some(out)
}

/// The hidden ones of `known` ([`hidden_volumes`]).
pub(super) fn hidden_among(db: &Database, library: &Path, known: Known) -> Option<Vec<String>> {
    let mut hidden = not_listed(db, library, known, true)?;
    let mut seen = HashSet::new();
    hidden.retain(|key| seen.insert(fold(key)));
    Some(hidden)
}

/// Those of `known` that are out of sight ([`volumes_out_of_sight`]).
pub(super) fn out_of_sight_among(
    db: &Database,
    library: &Path,
    known: Known,
) -> Option<Vec<String>> {
    not_listed(db, library, known, false)
}

fn not_listed(db: &Database, library: &Path, known: Known, by_id: bool) -> Option<Vec<String>> {
    if let Err(e) = bunko_store::fs::read_dir(library) {
        warn!("[LIBRARY] the library folder cannot be listed: {e}");
        return None;
    }
    let walk = ListedWalk::new(library);
    let mut hidden = Vec::new();
    for (key, id) in known {
        if matches!(
            walk.walk(&key),
            Ok(ListedPath::Reaches(_) | ListedPath::Shadowed)
        ) {
            continue;
        }
        let same = match &id {
            Some(id) if by_id => db
                .volumes_with_uuid(id)
                .inspect_err(|e| warn!("[LIBRARY] the volumes with the id of {key}: {e}"))
                .ok()?,
            _ => Vec::new(),
        };
        let renamed = same
            .iter()
            .any(|other| *other != key && matches!(walk.walk(other), Ok(ListedPath::Reaches(_))));
        if !renamed {
            hidden.push(key);
        }
    }
    Some(hidden)
}

/// Is `rel`, which the library does not list, gone, and not on a disk that is away? Yes only
/// when what the library lists at this moment shows that its place is there:
///
/// - Its series folder is listed, and an archive in it still. The library folder lists another
///   series that Bunko knows, too, if it knows any.
/// - Its series folder is not listed, and at least half of the other series that Bunko knows
///   are, and at least one.
///
/// A series folder without an archive is no proof, whatever else is in it: it can be where a
/// disk belongs. Nor is a connected storage that is not online, or a folder that cannot be
/// read. Names are compared by the filename fold. Blocking.
pub fn is_gone(db: &Database, library: &Path, rel: &str) -> bool {
    // Bunko's index of a storage that does not answer is of an earlier look.
    if bunko_store::store_for(library).is_some_and(|store| store.health() != Health::Online) {
        return false;
    }
    let (Ok(listed), Ok(known)) = (list_dir(library), db.known_series()) else {
        return false;
    };
    let asked = fold(rel.split('/').next().unwrap_or_default());
    let mut others: HashSet<String> = known.iter().map(|name| fold(name)).collect();
    others.remove(&asked);
    let (its, listed): (Vec<_>, Vec<_>) = listed
        .into_iter()
        .map(|(name, _)| (fold(&name), name))
        .partition(|(folded, _)| *folded == asked);
    let enough = if its.is_empty() {
        others.len().div_ceil(2).max(1)
    } else if its.iter().any(|(_, name)| holds_an_archive(library, name)) {
        others.len().min(1)
    } else {
        return false;
    };
    let there: HashSet<String> = listed.into_iter().map(|(folded, _)| folded).collect();
    others.intersection(&there).count() >= enough
}

// The fixtures play the disk: std::fs on purpose.
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use bunko_db::{AuditDetails, NewAuditEvent};

    struct Library {
        dir: tempfile::TempDir,
        db: Database,
    }

    impl Library {
        /// A library that lists `volumes`, each recorded as uploaded.
        fn new(volumes: &[&str]) -> Library {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(dir.path().join("mokuro.db")).unwrap();
            let library = Library { dir, db };
            std::fs::create_dir(library.root()).unwrap();
            for volume in volumes {
                library.put(volume);
                library.db.record_volume_upload(volume, "alice").unwrap();
            }
            library
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("library")
        }

        fn put(&self, rel: &str) {
            let path = self.root().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }

        fn remove(&self, rel: &str) {
            std::fs::remove_file(self.root().join(rel)).unwrap();
        }

        fn hidden(&self, rel: &str) -> Option<Vec<String>> {
            hidden_volumes(&self.db, &self.root(), rel)
        }
    }

    fn some(volumes: &[&str]) -> Option<Vec<String>> {
        Some(volumes.iter().map(|v| v.to_string()).collect())
    }

    #[test]
    fn a_recorded_volume_that_is_not_listed_is_hidden() {
        let library = Library::new(&["S/V1.cbz", "S/V2.cbz", "S 2/V1.cbz", "S/sub/V3.cbz"]);
        for rel in ["S", "S/V1.cbz", "S/V1.mokuro", "S/never.cbz", "Other"] {
            assert_eq!(library.hidden(rel), some(&[]), "{rel}");
        }
        library.remove("S/V1.cbz");
        library.remove("S/sub/V3.cbz");
        assert_eq!(library.hidden("S"), some(&["S/V1.cbz", "S/sub/V3.cbz"]));
        assert_eq!(library.hidden("S/V1.webp"), some(&["S/V1.cbz"]));
        assert_eq!(library.hidden("S/V2.cbz"), some(&[]));
        // The whole folder is away, and then all folders.
        std::fs::remove_dir_all(library.root().join("S 2")).unwrap();
        assert_eq!(library.hidden("S 2"), some(&["S 2/V1.cbz"]));
        std::fs::remove_dir_all(library.root()).unwrap();
        std::fs::create_dir(library.root()).unwrap();
        assert_eq!(library.hidden("S").unwrap().len(), 3);
        assert_eq!(library.hidden("Other"), some(&[]));
    }

    /// What a delete left is known by its audit event: each file of it, of that volume alone,
    /// and as long as no volume of the name is known.
    #[test]
    fn what_a_delete_left_is_known_by_its_audit_event() {
        let library = Library::new(&["S/V2.cbz"]);
        let left = ["S/V1.curated.mokuro", "S/V1.edit.mokuro"].map(|rel| {
            library.put(rel);
            library.root().join(rel)
        });
        let versions = [("left", bunko_dav::left_versions(&left))];
        let event = NewAuditEvent::new("delete")
            .actor(Some("alice"))
            .target_path("/mokuro-reader/S/V1.cbz")
            .details(AuditDetails::from_iter(versions));
        library.db.log_audit_event(&event).unwrap();
        let its = |rel: &str, left: &[PathBuf], user: Option<&str>| {
            left_by_a_delete(&library.db, &library.root(), rel, left, user)
        };
        assert!(its("S/V1.cbz", &left, None));
        assert!(its("s/v1.CBZ", &left[..1], Some("alice")));
        assert!(!its("S/V1.cbz", &left, Some("bob")));
        assert!(!its("S/V2.cbz", &left, None));
        library.remove("S/V1.edit.mokuro");
        assert!(!its("S/V1.cbz", &left, None), "one is not there");
        library.db.record_volume_upload("S/V1.cbz", "bob").unwrap();
        assert!(!its("S/V1.cbz", &left[..1], None), "another one came");
    }

    /// Without the library folder, or without the records, nobody can say.
    #[test]
    fn without_the_library_folder_nobody_can_say() {
        let library = Library::new(&["S/V1.cbz"]);
        std::fs::remove_dir_all(library.root()).unwrap();
        assert_eq!(library.hidden("S"), None);
        assert_eq!(library.hidden("Never heard of"), None);

        let library = Library::new(&["S/V1.cbz"]);
        let drop = |c: &rusqlite::Connection| c.execute("DROP TABLE volume_uploads", []);
        library.db.with_writer_connection(drop).unwrap();
        assert_eq!(library.hidden("S"), None);
    }

    /// What a folder holds that cannot be read is not listed.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_hides_its_volumes() {
        use std::os::unix::fs::PermissionsExt;
        let library = Library::new(&["S/V1.cbz"]);
        let series = library.root().join("S");
        let mode = |bits| {
            std::fs::set_permissions(&series, std::fs::Permissions::from_mode(bits)).unwrap()
        };
        mode(0o000);
        if std::fs::read_dir(&series).is_ok() {
            eprintln!("skipped: this user (root) reads every folder");
            return;
        }
        assert_eq!(library.hidden("S"), some(&["S/V1.cbz"]));
        mode(0o755);
        assert_eq!(library.hidden("S"), some(&[]));
    }

    /// An id that a listed archive has: the volume was renamed, also when the row of its old
    /// name was left behind. Two copies of one volume that are both away are both hidden.
    #[test]
    fn a_renamed_volume_is_not_hidden_and_two_copies_that_are_away_are() {
        let library = Library::new(&["S/A.cbz", "S/B.cbz"]);
        for volume in ["S/A.cbz", "S/B.cbz", "S/A before.cbz"] {
            library.db.remember_volume_uuid(volume, "u1").unwrap();
        }
        assert_eq!(library.hidden("S"), some(&[]));
        library.remove("S/A.cbz");
        assert_eq!(library.hidden("S"), some(&[]), "a copy of it is listed");
        // For who may do what, an id says nothing.
        let away = volumes_out_of_sight(&library.db, &library.root(), "S");
        assert_eq!(away, some(&["S/A before.cbz", "S/A.cbz"]));
        library.remove("S/B.cbz");
        assert_eq!(
            library.hidden("S"),
            some(&["S/A before.cbz", "S/A.cbz", "S/B.cbz"])
        );
    }

    /// A volume and its folder in another letter case are the same volume, and a volume with
    /// rows in two spellings is one.
    #[test]
    fn another_letter_case_is_listed() {
        let library = Library::new(&[]);
        library.put("SERIES/VOL 1.CBZ");
        for spelling in ["Series/Vol 1.cbz", "Series/vol 1.cbz"] {
            library.db.record_volume_upload(spelling, "alice").unwrap();
        }
        assert_eq!(library.hidden("Series"), some(&[]));
        library.remove("SERIES/VOL 1.CBZ");
        assert_eq!(library.hidden("Series").unwrap().len(), 1);
    }

    /// A volume is known by any spelling of its name, its folder's and its series', as the
    /// files that belong to it are: another letter case, and the letters apart from their marks.
    #[test]
    fn a_volume_is_known_by_any_spelling() {
        let (one, deep) = ("S\u{e9}rie/Vol 1.cbz", "S\u{e9}rie/Extra/Vol 2.cbz");
        let library = Library::new(&[one, deep, "S\u{e9}rie 2/Vol 1.cbz", "Serie/Vol 1.cbz"]);
        for series in ["S\u{e9}rie", "S\u{e9}rie 2", "Serie"] {
            std::fs::remove_dir_all(library.root().join(series)).unwrap();
        }
        let sight = |rel: &str| volumes_out_of_sight(&library.db, &library.root(), rel);
        for series in ["S\u{e9}rie", "s\u{e9}rie", "Se\u{301}rie", "SE\u{301}RIE"] {
            for (rel, volumes) in [
                ("", &[deep, one][..]),
                ("/vol 1.CBZ", &[one]),
                ("/VOL 1.mokuro", &[one]),
                ("/vol 1.hayai.mokuro.gz", &[one]),
                ("/Vol 1.webp", &[one]),
                ("/EXTRA", &[deep]),
                ("/extra/vol 2.cbz", &[deep]),
                ("/Vol 2.cbz", &[]),
                ("/Vol 1", &[]),
            ] {
                let rel = format!("{series}{rel}");
                assert_eq!(library.hidden(&rel), some(volumes), "{rel}");
                assert_eq!(sight(&rel), some(volumes), "{rel}");
            }
        }
        // A text whose name has a dot more is of either volume.
        let dotted = "S\u{e9}rie/Vol 1.digital.cbz";
        library.db.record_volume_upload(dotted, "alice").unwrap();
        for (name, volumes) in [
            ("Vol 1.digital.cbz", &[dotted][..]),
            ("VOL 1.Digital.mokuro", &[one, dotted]),
            ("vol 1.digital.mokuro.gz", &[one, dotted]),
            ("vol 1.digital.webp", &[dotted]),
            ("Vol 1.cbz", &[one]),
            ("vol 1.mokuro", &[one]),
            ("vol 1.hayai.mokuro", &[one]),
        ] {
            let rel = format!("s\u{e9}rie/{name}");
            assert_eq!(library.hidden(&rel), some(volumes), "{rel}");
            assert_eq!(sight(&rel), some(volumes), "{rel}");
        }
        // Two records of one volume.
        let again = "s\u{e9}rie/vol 1.cbz";
        library.db.record_volume_upload(again, "bob").unwrap();
        assert_eq!(library.hidden(again), some(&[one]));
        assert_eq!(sight(again), some(&[one, again]));
    }

    /// A volume directly in the library folder is known like any other, by its own name.
    #[test]
    fn a_volume_beside_the_series_is_hidden_when_it_is_not_listed() {
        let library = Library::new(&["loose.cbz", "S/V1.cbz"]);
        let asked = ["loose.cbz", "S/V1.cbz", "never.cbz"].map(String::from);
        let away = || are_out_of_sight(&library.db, &library.root(), &asked);
        assert_eq!(away(), [false; 3]);
        assert_eq!(library.hidden("loose.cbz"), some(&[]));
        library.remove("loose.cbz");
        assert_eq!(away(), [true, false, false]);
        for rel in ["loose.cbz", "loose.mokuro"] {
            assert_eq!(library.hidden(rel), some(&["loose.cbz"]), "{rel}");
            let sight = volumes_out_of_sight(&library.db, &library.root(), rel);
            assert_eq!(sight, some(&["loose.cbz"]), "{rel}");
        }
    }

    /// Without the library folder, or without the records, every name can be that of a volume
    /// which is away.
    #[test]
    fn a_name_can_be_any_volumes_when_nobody_can_say() {
        let asked = ["S/V1.cbz", "S/never.cbz"].map(String::from);
        let away = |library: &Library| are_out_of_sight(&library.db, &library.root(), &asked);
        let library = Library::new(&["S/V1.cbz"]);
        assert_eq!(away(&library), [false; 2]);
        std::fs::remove_dir_all(library.root()).unwrap();
        assert_eq!(away(&library), [true; 2], "no library folder");

        let library = Library::new(&["S/V1.cbz"]);
        let drop = |c: &rusqlite::Connection| c.execute("DROP TABLE volume_uploads", []);
        library.db.with_writer_connection(drop).unwrap();
        assert_eq!(away(&library), [true; 2], "no records");
    }

    /// Of volumes that were deleted, what Bunko still knows is forgotten. Not of one that is
    /// listed, nor while a folder on the way to it cannot be read.
    #[test]
    fn what_cannot_be_looked_for_is_not_left_of_a_deleted_volume() {
        let library = Library::new(&["S/V1.cbz", "S/v2.cbz", "T/V1.cbz"]);
        let rels = ["S/V1.cbz", "S/V2.cbz", "T"].map(String::from);
        let left = || left_of(&library.db, &library.root(), &rels);
        library.remove("S/V1.cbz");
        remove_folder(&library, "T");
        assert_eq!(left(), ["S/V1.cbz", "T/V1.cbz"]);

        let (root, away) = (library.root(), library.dir.path().join("away"));
        std::fs::rename(&root, &away).unwrap();
        assert_eq!(left(), [""; 0], "no library folder");
        std::fs::rename(&away, &root).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let series = root.join("S");
            let mode = |bits| {
                std::fs::set_permissions(&series, std::fs::Permissions::from_mode(bits)).unwrap()
            };
            mode(0o000);
            let read = std::fs::read_dir(&series).is_ok();
            let kept = left();
            mode(0o755);
            if read {
                eprintln!("skipped: this user (root) reads every folder");
            } else {
                assert_eq!(kept, ["T/V1.cbz"], "a series that cannot be read");
            }
        }
        assert_eq!(left(), ["S/V1.cbz", "T/V1.cbz"]);
    }

    /// The library with some of it removed: is `rel` gone?
    fn gone(library: &Library, rel: &str) -> bool {
        is_gone(&library.db, &library.root(), rel)
    }

    fn remove_folder(library: &Library, rel: &str) {
        std::fs::remove_dir_all(library.root().join(rel)).unwrap();
    }

    #[test]
    fn a_volume_is_gone_while_its_series_lists_another() {
        let library = Library::new(&["S/V1.cbz", "S/V2.cbz", "S/sub/V3.cbz", "T/V1.cbz"]);
        library.remove("S/V1.cbz");
        library.remove("S/sub/V3.cbz");
        for rel in ["S/V1.cbz", "S/V1.mokuro", "S/sub/V3.cbz", "s/v1.CBZ", "S"] {
            assert!(gone(&library, rel), "{rel}");
        }
        // One in a folder in the series counts as another, too.
        library.put("S/sub/V3.cbz");
        library.remove("S/V2.cbz");
        assert!(gone(&library, "S/V2.cbz"));
    }

    /// It can be where a disk belongs.
    #[test]
    fn a_series_folder_without_an_archive_says_nothing() {
        for left in [
            None,
            Some(".DS_Store"),
            Some("V1.mokuro"),
            Some("sub/a.txt"),
        ] {
            let library = Library::new(&["S/V1.cbz", "T/V1.cbz", "U/V1.cbz"]);
            library.remove("S/V1.cbz");
            if let Some(left) = left {
                library.put(&format!("S/{left}"));
            }
            for rel in ["S/V1.cbz", "S"] {
                assert!(!gone(&library, rel), "{rel}, {left:?} left");
            }
            remove_folder(&library, "S");
            for rel in ["S/V1.cbz", "S"] {
                assert!(gone(&library, rel), "{rel}, no folder left");
            }
        }
    }

    /// A series folder that is not listed is gone while at least half of the others are listed.
    #[test]
    fn a_series_is_gone_while_half_of_the_others_are_listed() {
        for (others, enough) in [(4, 2), (5, 3), (2, 1), (1, 1)] {
            let series: Vec<String> = (0..others).map(|n| format!("T{n}")).collect();
            let mut volumes: Vec<String> = series.iter().map(|s| format!("{s}/V.cbz")).collect();
            volumes.push("S/V1.cbz".into());
            let volumes: Vec<&str> = volumes.iter().map(String::as_str).collect();
            let library = Library::new(&volumes);
            remove_folder(&library, "S");
            for left in (0..=others).rev() {
                let what = format!("{left} of {others}");
                for rel in ["S/V1.cbz", "S"] {
                    assert_eq!(gone(&library, rel), left >= enough, "{what}: {rel}");
                }
                if left > 0 {
                    remove_folder(&library, &series[left - 1]);
                    // A folder that Bunko knows no volume in says nothing.
                    std::fs::create_dir(library.root().join(format!("New {left}"))).unwrap();
                }
            }
        }
    }

    #[test]
    fn without_the_library_folder_nothing_is_gone() {
        let library = Library::new(&["S/V1.cbz", "S/V2.cbz", "T/V1.cbz"]);
        remove_folder(&library, "");
        for rel in ["S/V1.cbz", "S", "Never heard of/V1.cbz"] {
            assert!(!gone(&library, rel), "{rel}, no folder");
        }
        std::fs::create_dir(library.root()).unwrap();
        for rel in ["S/V1.cbz", "S", "Never heard of/V1.cbz"] {
            assert!(!gone(&library, rel), "{rel}, an empty folder");
        }
        // Something is sent into the series meanwhile.
        library.put("S/V3.cbz");
        for rel in ["S/V1.cbz", "S"] {
            assert!(!gone(&library, rel), "{rel}, the others are missing");
        }

        // Nor without the records.
        let library = Library::new(&["S/V1.cbz", "S/V2.cbz", "T/V1.cbz"]);
        library.remove("S/V1.cbz");
        assert!(gone(&library, "S/V1.cbz"));
        let drop = |c: &rusqlite::Connection| c.execute("DROP TABLE volume_uploads", []);
        library.db.with_writer_connection(drop).unwrap();
        assert!(!gone(&library, "S/V1.cbz"));
    }

    #[test]
    fn in_a_library_of_one_series_only_a_volume_beside_another_is_gone() {
        let library = Library::new(&["S/V1.cbz", "S/V2.cbz"]);
        library.remove("S/V1.cbz");
        assert!(gone(&library, "S/V1.cbz"));
        library.remove("S/V2.cbz");
        assert!(!gone(&library, "S/V1.cbz"));
        remove_folder(&library, "S");
        assert!(!gone(&library, "S/V1.cbz") && !gone(&library, "S"));
    }

    /// Folders in another letter case than their records are the same folders.
    #[test]
    fn folders_in_another_letter_case_show_that_a_volume_is_gone() {
        let library = Library::new(&["Series/V1.cbz", "Series/V2.cbz", "Other/V1.cbz"]);
        for (from, to) in [("Series", "SERIES"), ("Other", "other")] {
            let from = library.root().join(from);
            std::fs::rename(from, library.root().join(to)).unwrap();
        }
        library.remove("SERIES/V1.cbz");
        assert!(gone(&library, "Series/V1.cbz") && gone(&library, "series/v1.cbz"));
        remove_folder(&library, "SERIES");
        assert!(gone(&library, "Series"));
        remove_folder(&library, "other");
        assert!(!gone(&library, "Series"));
    }

    #[cfg(unix)]
    #[test]
    fn a_series_folder_that_cannot_be_read_says_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let library = Library::new(&["S/V1.cbz", "S/V2.cbz", "T/V1.cbz"]);
        library.remove("S/V1.cbz");
        let series = library.root().join("S");
        let mode = |bits| {
            std::fs::set_permissions(&series, std::fs::Permissions::from_mode(bits)).unwrap()
        };
        mode(0o000);
        let read = std::fs::read_dir(&series).is_ok();
        let says = gone(&library, "S/V1.cbz");
        mode(0o755);
        if read {
            eprintln!("skipped: this user (root) reads every folder");
            return;
        }
        assert!(!says);
        assert!(gone(&library, "S/V1.cbz"));
    }
}
