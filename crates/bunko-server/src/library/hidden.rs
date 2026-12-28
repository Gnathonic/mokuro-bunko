//! Hidden volumes: the ones Bunko has a record of and the library does not list now. Bunko
//! does not guess why (a disk that is away, or a file removed by hand), so nobody is told
//! that such a volume was deleted, and nothing of it is forgotten. This is the only place
//! that decides it.

use std::collections::HashSet;
use std::path::Path;

use bunko_core::sidecar_names::fold;
use bunko_db::Database;
use bunko_library::fsutil::{ListedPath, ListedWalk};
use tracing::warn;

/// The volumes at or below `rel` (an archive, its sidecar, or a folder) that Bunko has a
/// record of and the library does not list, each once, by key. `None`: nobody can say now.
///
/// Names are compared by the filename fold, and a folder that cannot be read lists nothing.
/// A volume whose id another archive has that is listed now was only renamed: it is not
/// hidden. Blocking.
pub fn hidden_volumes(db: &Database, library: &Path, rel: &str) -> Option<Vec<String>> {
    let mut hidden = not_listed(db, library, rel, true)?;
    let mut seen = HashSet::new();
    hidden.retain(|key| seen.insert(fold(key)));
    Some(hidden)
}

/// [`hidden_volumes`] for who may do what: every spelling, and an id says nothing, as any
/// account can send a text with that id. Blocking.
pub fn volumes_out_of_sight(db: &Database, library: &Path, rel: &str) -> Option<Vec<String>> {
    not_listed(db, library, rel, false)
}

fn not_listed(db: &Database, library: &Path, rel: &str, by_id: bool) -> Option<Vec<String>> {
    if let Err(e) = bunko_store::fs::read_dir(library) {
        warn!("[LIBRARY] the library folder cannot be listed: {e}");
        return None;
    }
    let asked = |e: bunko_db::DbError| warn!("[LIBRARY] the known volumes of {rel}: {e}");
    let known = db.known_volumes(rel).map_err(asked).ok()?;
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
            Some(id) if by_id => db.volumes_with_uuid(id).map_err(asked).ok()?,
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

// The fixtures play the disk: std::fs on purpose.
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
}
