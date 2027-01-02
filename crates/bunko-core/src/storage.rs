//! On-disk layout under `storage.base_path`, identical to 0.5.2.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLayout {
    pub base: PathBuf,
    /// The library lives in a cloud folder (`storage.library.backend` is not `local`):
    /// its root is a synthetic mount point that is never created on disk.
    cloud_library: bool,
    /// A cloud library's synthetic root, `<base>/cloud/<store-id>/library` (spec D2),
    /// once the server knows which store it opened.
    library_root: Option<PathBuf>,
}

/// The directory name under `cloud/` of a cloud library whose store is not known yet
/// (not connected, or its credentials are missing): nothing is created on disk for it.
pub const UNCONNECTED_STORE: &str = "unconnected";

impl StorageLayout {
    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self {
            base: base.into(),
            cloud_library: false,
            library_root: None,
        }
    }
    /// The same layout for a library in a cloud folder (`cloud`) or on this disk.
    pub fn with_cloud_library(mut self, cloud: bool) -> Self {
        self.cloud_library = cloud;
        self
    }
    /// A cloud library's synthetic root (the store's mount point). Ignored for a local
    /// library.
    pub fn with_library_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.library_root = Some(root.into());
        self
    }
    pub fn cloud_library(&self) -> bool {
        self.cloud_library
    }
    /// The shared manga library (served at the WebDAV root's `mokuro-reader/`).
    ///
    /// For a cloud library this is the store's synthetic root
    /// `<base>/cloud/<store-id>/library` ([`with_library_root`](Self::with_library_root)),
    /// or `<base>/cloud/unconnected/library` before a store is known. It never exists on
    /// disk: every access goes through the mounted store (spec D2).
    pub fn library(&self) -> PathBuf {
        if !self.cloud_library {
            return self.base.join("library");
        }
        match &self.library_root {
            Some(root) => root.clone(),
            None => self.cloud_dir().join(UNCONNECTED_STORE).join("library"),
        }
    }
    /// A cloud library's own local directory `<base>/cloud/<store-id>/` (index, state,
    /// caches, spool); `None` for a local library.
    pub fn cloud_store_dir(&self) -> Option<PathBuf> {
        if !self.cloud_library {
            return None;
        }
        self.library().parent().map(Path::to_path_buf)
    }
    pub fn inbox(&self) -> PathBuf {
        self.base.join("inbox")
    }
    pub fn users(&self) -> PathBuf {
        self.base.join("users")
    }
    pub fn database(&self) -> PathBuf {
        self.base.join("mokuro.db")
    }
    pub fn logs(&self) -> PathBuf {
        self.base.join("logs")
    }
    /// Downloaded ONNX models and runtimes (new in 0.7).
    pub fn models(&self) -> PathBuf {
        self.base.join("models")
    }
    /// A cloud library's local state: index, state, caches, spool, credentials (new in 0.8).
    pub fn cloud_dir(&self) -> PathBuf {
        self.base.join("cloud")
    }

    /// The directories the server needs. A cloud library gets no `library/` on disk. No
    /// folder is ever made inside the library (covers live beside their archives): a
    /// name Bunko made there could be a second spelling of a series folder.
    pub fn ensure_directories(&self) -> io::Result<()> {
        if self.cloud_library {
            std::fs::create_dir_all(&self.base)?;
            std::fs::create_dir_all(self.inbox())?;
            std::fs::create_dir_all(self.users())?;
            return Ok(());
        }
        std::fs::create_dir_all(self.library())?;
        std::fs::create_dir_all(self.inbox())?;
        std::fs::create_dir_all(self.users())?;
        self.drop_legacy_cover_folder();
        Ok(())
    }

    /// Every start before 0.8 made an empty `library/thumbnails/` (0.5.2's cover cache;
    /// covers have long lived beside their archives). Left alone it would be an empty
    /// series folder in every reader. The first start of 0.8 on this storage removes
    /// it when the library lists exactly that name and it is an empty folder; one
    /// holding anything, or any other spelling (a series `Thumbnails/`), is an ordinary
    /// folder and stays, and so does it while another spelling is listed beside it (a
    /// case-variant group is frozen, [`crate::fold_groups`]). Only that once (the marker [`Self::LEGACY_COVERS_CHECKED`] in the
    /// storage base): after it, `thumbnails` is a name like any other, and an empty
    /// series folder a user makes with that name stays, as it does in a cloud library.
    /// From the listing, never by opening the name, so every host answers alike.
    fn drop_legacy_cover_folder(&self) {
        let marker = self.base.join(Self::LEGACY_COVERS_CHECKED);
        if marker.exists() {
            return;
        }
        let library = self.library();
        let listed = std::fs::read_dir(&library).is_ok_and(|entries| {
            let spellings: Vec<(String, bool)> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().into_string().ok()?;
                    (crate::names::fold_name(&name) == "thumbnails")
                        .then(|| (name, e.file_type().is_ok_and(|t| t.is_dir())))
                })
                .collect();
            matches!(spellings.as_slice(), [(name, true)] if name == "thumbnails")
        });
        let folder = library.join("thumbnails");
        if listed && std::fs::read_dir(&folder).is_ok_and(|mut e| e.next().is_none()) {
            let _ = std::fs::remove_dir(&folder);
        }
        let _ = std::fs::write(&marker, b"");
    }

    /// The file in the storage base that says the 0.7 cover folder was looked for.
    pub const LEGACY_COVERS_CHECKED: &'static str = ".legacy-thumbnails-checked";

    /// Fail unless `path` is an existing directory where `probe` ([`probe_room`]) can
    /// create a file. `Ok(false)`: only room is missing (a full disk, or this user's quota
    /// on it is used up).
    pub fn assert_writable_dir(
        path: &Path,
        label: &str,
        probe: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<bool, String> {
        if !path.exists() {
            return Err(format!(
                "Required directory does not exist ({label}): {}",
                path.display()
            ));
        }
        if !path.is_dir() {
            return Err(format!(
                "Required path is not a directory ({label}): {}",
                path.display()
            ));
        }
        match probe(path) {
            Ok(()) => Ok(true),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                ) =>
            {
                Ok(false)
            }
            Err(_) => Err(format!(
                "Directory is not writable ({label}): {}",
                path.display()
            )),
        }
    }
}

/// Whether this user can create files in `dir`: creates and removes a probe file.
/// The probe is created exclusively under a fresh name (`create_new` never follows a
/// symlink planted at that name nor overwrites an existing file).
pub fn probe_writable(dir: &Path) -> std::io::Result<()> {
    probe_with(dir, |_| Ok(()))
}

/// [`probe_writable`] with data in the file: a full disk may still take an empty one.
pub fn probe_room(dir: &Path) -> std::io::Result<()> {
    probe_with(dir, |file| file.write_all(&[0; 4096]))
}

/// A test file that cannot be removed is reported before what became of its data.
fn probe_with(
    dir: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let probe = dir.join(format!(
        ".mokuro-write-test-{}-{nanos:x}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    let written = write(&mut file);
    drop(file);
    std::fs::remove_file(&probe).and(written)
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        env_path("USERPROFILE").unwrap_or_else(|| PathBuf::from("."))
    }
    #[cfg(not(windows))]
    {
        env_path("HOME").unwrap_or_else(|| PathBuf::from("."))
    }
}

/// The Windows portable zip: `PORTABLE.txt` next to `exe_dir`'s program means its
/// defaults live in `<exe_dir>\data`.
pub fn portable_data_in(exe_dir: &Path) -> Option<PathBuf> {
    exe_dir
        .join("PORTABLE.txt")
        .is_file()
        .then(|| exe_dir.join("data"))
}

/// The `data\` folder of a Windows portable copy (`PORTABLE.txt` next to the running
/// program), the same folder `_env.cmd` points `run.bat` and `doctor.bat` at, so a
/// command typed in that folder (`mokuro-bunko.exe install-ocr`, as its README.txt
/// says) uses the portable data too. Never on other platforms.
pub fn portable_data_dir() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    portable_data_in(exe.parent()?)
}

/// `~/.local/share/mokuro-bunko` (XDG_DATA_HOME), or `%LOCALAPPDATA%\mokuro-bunko`
/// (a portable copy's `data\` folder: [`portable_data_dir`]).
pub fn default_storage_path() -> PathBuf {
    if let Some(data) = portable_data_dir() {
        return data;
    }
    if cfg!(windows) {
        env_path("LOCALAPPDATA")
            .unwrap_or_else(|| home_dir().join("AppData").join("Local"))
            .join("mokuro-bunko")
    } else {
        env_path("XDG_DATA_HOME")
            .unwrap_or_else(|| home_dir().join(".local").join("share"))
            .join("mokuro-bunko")
    }
}

/// `~/.config/mokuro-bunko/config.yaml` (XDG_CONFIG_HOME), or `%LOCALAPPDATA%\mokuro-bunko\config.yaml`
/// (a portable copy's `data\config.yaml`: [`portable_data_dir`]).
pub fn default_config_path() -> PathBuf {
    if let Some(data) = portable_data_dir() {
        return data.join("config.yaml");
    }
    let base = if cfg!(windows) {
        env_path("LOCALAPPDATA").unwrap_or_else(|| home_dir().join("AppData").join("Local"))
    } else {
        env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home_dir().join(".config"))
    };
    base.join("mokuro-bunko").join("config.yaml")
}

/// Python's `Path.expanduser()` for a leading `~` / `~/`.
pub fn expand_user(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return home_dir();
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `PORTABLE.txt` next to the program puts the defaults in its `data\` folder.
    #[test]
    fn portable_data_needs_the_marker_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(portable_data_in(dir.path()), None);
        std::fs::create_dir(dir.path().join("PORTABLE.txt")).unwrap();
        assert_eq!(
            portable_data_in(dir.path()),
            None,
            "a folder is not the marker"
        );
        std::fs::remove_dir(dir.path().join("PORTABLE.txt")).unwrap();
        std::fs::write(dir.path().join("PORTABLE.txt"), "").unwrap();
        assert_eq!(portable_data_in(dir.path()), Some(dir.path().join("data")));
        // The test binary itself is no portable copy.
        assert_eq!(portable_data_dir(), None);
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    /// A local library gets `library/`, and nothing inside it: no `thumbnails/` (0.5.2
    /// made one; a series `Thumbnails/` would have gained a second spelling).
    #[test]
    fn local_layout_creates_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let layout = StorageLayout::new(dir.path().join("data"));
        assert!(!layout.cloud_library());
        layout.ensure_directories().unwrap();
        assert_eq!(
            names(&layout.base),
            [
                StorageLayout::LEGACY_COVERS_CHECKED,
                "inbox",
                "library",
                "users"
            ]
        );
        assert!(names(&layout.library()).is_empty());
        std::fs::create_dir_all(layout.library().join("Thumbnails")).unwrap();
        layout.ensure_directories().unwrap();
        assert_eq!(names(&layout.library()), ["Thumbnails"]);
    }

    /// The first 0.8 start removes 0.7's empty `thumbnails/`; one that holds anything,
    /// or a series spelled otherwise, stays (an ordinary folder). After that first start
    /// `thumbnails` is a name like any other: an empty series folder of that name stays,
    /// as in a cloud library.
    #[test]
    fn an_empty_legacy_cover_folder_goes_at_the_first_start_only() {
        let first = |prepare: &dyn Fn(&Path)| {
            let dir = tempfile::tempdir().unwrap();
            let layout = StorageLayout::new(dir.path().join("data"));
            prepare(&layout.library());
            layout.ensure_directories().unwrap();
            (names(&layout.library()), dir, layout)
        };
        let (left, _dir, layout) = first(&|lib| {
            std::fs::create_dir_all(lib.join("thumbnails")).unwrap();
            std::fs::create_dir_all(lib.join("Empty")).unwrap();
        });
        assert_eq!(left, ["Empty"]);
        // A user's own empty `thumbnails/` series, made after that start, stays.
        std::fs::create_dir_all(layout.library().join("thumbnails")).unwrap();
        layout.ensure_directories().unwrap();
        assert_eq!(names(&layout.library()), ["Empty", "thumbnails"]);
        let (left, _dir, _) = first(&|lib| {
            std::fs::create_dir_all(lib.join("thumbnails")).unwrap();
            std::fs::write(lib.join("thumbnails/v.cbz"), b"x").unwrap();
        });
        assert_eq!(left, ["thumbnails"]);
        let (left, _dir, _) = first(&|lib| {
            std::fs::create_dir_all(lib.join("Thumbnails")).unwrap();
        });
        assert_eq!(left, ["Thumbnails"]);
        // Beside another spelling (only a case-sensitive disk lists both): a frozen
        // case-variant group, left as it is.
        let (left, _dir, _) = first(&|lib| {
            std::fs::create_dir_all(lib.join("thumbnails")).unwrap();
            let _ = std::fs::create_dir(lib.join("Thumb\u{200B}nails"));
        });
        if left.len() == 2 {
            assert_eq!(left, ["Thumb\u{200B}nails", "thumbnails"]);
        } else {
            assert_eq!(left, Vec::<String>::new());
        }
    }

    /// A cloud library never gets `library/` on disk; the rest is still created.
    #[test]
    fn cloud_layout_skips_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let layout = StorageLayout::new(dir.path().join("data")).with_cloud_library(true);
        assert!(layout.cloud_library());
        layout.ensure_directories().unwrap();
        assert_eq!(names(&layout.base), ["inbox", "users"]);
        assert_eq!(layout.cloud_dir(), layout.base.join("cloud"));
        // The library root is a synthetic mount point under the store's directory.
        assert_eq!(
            layout.library(),
            layout.base.join("cloud/unconnected/library")
        );
        let root = layout.base.join("cloud/0123456789abcdef/library");
        let layout = layout.with_library_root(root);
        assert_eq!(
            layout.library(),
            layout.base.join("cloud/0123456789abcdef/library")
        );
        assert_eq!(
            layout.cloud_store_dir(),
            Some(layout.base.join("cloud/0123456789abcdef"))
        );
        layout.ensure_directories().unwrap();
        assert_eq!(names(&layout.base), ["inbox", "users"]);
        // A local layout ignores the root.
        let local = StorageLayout::new(dir.path().join("data")).with_library_root("/elsewhere");
        assert_eq!(local.library(), local.base.join("library"));
        assert_eq!(local.cloud_store_dir(), None);
    }

    /// A folder where only room is missing passes, and says so; any other failure is a
    /// refusal, as is a folder that is not there.
    #[test]
    fn a_full_disk_is_no_unwritable_folder() {
        use io::ErrorKind as K;
        let dir = tempfile::tempdir().unwrap();
        let check = |at: &Path, e: Option<K>| {
            StorageLayout::assert_writable_dir(at, "storage.base_path", |_| {
                e.map_or(Ok(()), |k| Err(k.into()))
            })
        };
        assert_eq!(check(dir.path(), None), Ok(true));
        assert_eq!(check(dir.path(), Some(K::StorageFull)), Ok(false));
        assert_eq!(check(dir.path(), Some(K::QuotaExceeded)), Ok(false));
        for other in [K::PermissionDenied, K::ReadOnlyFilesystem, K::Other] {
            assert_eq!(
                check(dir.path(), Some(other)),
                Err(format!(
                    "Directory is not writable (storage.base_path): {}",
                    dir.path().display()
                ))
            );
        }
        assert!(check(&dir.path().join("gone"), Some(K::StorageFull)).is_err());
    }

    /// A write test that finds no room says so and leaves nothing behind. One whose file
    /// cannot be removed refuses the folder, on a full disk too.
    #[test]
    fn a_test_file_that_stays_refuses_the_folder_on_a_full_disk_too() {
        use io::ErrorKind as K;
        let dir = tempfile::tempdir().unwrap();
        let full = |_: &mut std::fs::File| Err(K::StorageFull.into());
        let check = |probe: &dyn Fn(&Path) -> io::Result<()>| {
            StorageLayout::assert_writable_dir(dir.path(), "storage.base_path", probe)
        };
        assert_eq!(
            probe_with(dir.path(), full).unwrap_err().kind(),
            K::StorageFull
        );
        assert_eq!(check(&|p| probe_with(p, full)), Ok(false));
        assert!(names(dir.path()).is_empty());
        // The removal fails: the file is gone already.
        let gone = |p: &Path| {
            probe_with(p, |file| {
                std::fs::remove_file(p.join(&names(p)[0])).unwrap();
                full(file)
            })
        };
        assert_eq!(gone(dir.path()).unwrap_err().kind(), K::NotFound);
        assert!(check(&gone).is_err());
    }

    /// The probe leaves nothing behind, never touches an existing file, and fails
    /// in a folder this user cannot write.
    #[test]
    fn probe_writable_is_exclusive_and_clean() {
        let dir = tempfile::tempdir().unwrap();
        let keep = dir.path().join(".mokuro-write-test");
        std::fs::write(&keep, b"mine").unwrap();
        probe_writable(dir.path()).unwrap();
        probe_room(dir.path()).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(".mokuro-write-test")]);
        assert_eq!(std::fs::read(&keep).unwrap(), b"mine");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = dir.path().join("ro");
            std::fs::create_dir(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            // root ignores permissions; the check only means something for a user.
            if probe_writable(&ro).is_ok() {
                return;
            }
            assert!(probe_writable(&ro).is_err());
        }
    }
}
