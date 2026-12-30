//! A `std::fs` mirror routed through the mount table: a path under a mounted store
//! goes to that store, any other path straight to `std::fs`.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub use crate::file::{DirEntry, File, OpenOptions, ReadDir};
use crate::meta::Meta;
use crate::mount::{has_remote, is_remote, route, same_store, store_for};
use crate::store::{FoldedChild, Published, WriteIntent, crosses_devices};

pub fn metadata(p: impl AsRef<Path>) -> io::Result<Meta> {
    let p = p.as_ref();
    route(p, |s| s.metadata(p), || std::fs::metadata(p).map(Meta::Std))
}

pub fn symlink_metadata(p: impl AsRef<Path>) -> io::Result<Meta> {
    let p = p.as_ref();
    route(
        p,
        |s| s.symlink_metadata(p),
        || std::fs::symlink_metadata(p).map(Meta::Std),
    )
}

pub fn read_dir(p: impl AsRef<Path>) -> io::Result<ReadDir> {
    let p = p.as_ref();
    route(
        p,
        |s| s.read_dir(p),
        || std::fs::read_dir(p).map(ReadDir::Std),
    )
}

/// Live folded-name lookup of one child under `parent` on the covering store, if supported.
pub fn folded_child(parent: impl AsRef<Path>, fold: &str, top_reserved: bool) -> FoldedChild {
    let p = parent.as_ref();
    route(
        p,
        |s| s.folded_child(p, fold, top_reserved),
        || FoldedChild::Fallback,
    )
}

pub fn canonicalize(p: impl AsRef<Path>) -> io::Result<PathBuf> {
    let p = p.as_ref();
    route(p, |s| s.canonicalize(p), || std::fs::canonicalize(p))
}

pub fn read_link(p: impl AsRef<Path>) -> io::Result<PathBuf> {
    let p = p.as_ref();
    route(p, |s| s.read_link(p), || std::fs::read_link(p))
}

/// `Path::exists`: follows symlinks; any error is `false`.
pub fn exists(p: impl AsRef<Path>) -> bool {
    metadata(p).is_ok()
}

/// `Path::try_exists`.
pub fn try_exists(p: impl AsRef<Path>) -> io::Result<bool> {
    match metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// `Path::is_file`.
pub fn is_file(p: impl AsRef<Path>) -> bool {
    metadata(p).is_ok_and(|m| m.is_file())
}

/// `Path::is_dir`.
pub fn is_dir(p: impl AsRef<Path>) -> bool {
    metadata(p).is_ok_and(|m| m.is_dir())
}

pub(crate) fn open(p: &Path) -> io::Result<File> {
    route(p, |s| s.open(p), || std::fs::File::open(p).map(File::Std))
}

pub(crate) fn open_with(p: &Path, o: &OpenOptions) -> io::Result<File> {
    route(
        p,
        |s| s.open_with(p, o),
        || o.to_std().open(p).map(File::Std),
    )
}

pub fn read(p: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let p = p.as_ref();
    if !has_remote() {
        return std::fs::read(p);
    }
    match store_for(p) {
        None => std::fs::read(p),
        Some(s) if !s.caps().remote => std::fs::read(p),
        Some(s) => {
            let mut v = Vec::new();
            let mut f = s.open(p)?;
            f.will_read(0, u64::MAX);
            f.read_to_end(&mut v)?;
            Ok(v)
        }
    }
}

pub fn read_to_string(p: impl AsRef<Path>) -> io::Result<String> {
    let p = p.as_ref();
    if !has_remote() {
        return std::fs::read_to_string(p);
    }
    match store_for(p) {
        None => std::fs::read_to_string(p),
        Some(s) if !s.caps().remote => std::fs::read_to_string(p),
        Some(s) => {
            let mut v = String::new();
            s.open(p)?.read_to_string(&mut v)?;
            Ok(v)
        }
    }
}

/// `std::fs::write`. On a remote store: one Sync publish through a staging file
/// (spec §3.4); nothing is ever published on drop.
pub fn write(p: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
    let p = p.as_ref();
    if !has_remote() {
        return std::fs::write(p, data);
    }
    match store_for(p) {
        None => std::fs::write(p, data),
        Some(s) if !s.caps().remote => std::fs::write(p, data),
        Some(s) => {
            let mut o = OpenOptions::new();
            o.write(true).create(true).truncate(true);
            let mut f = s.open_with(p, &o)?;
            f.write_all(data.as_ref())?;
            f.flush()?;
            drop(f);
            s.publish(p, p, &WriteIntent::default_publish()).map(|_| ())
        }
    }
}

pub fn create_dir(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    route(p, |s| s.create_dir(p), || std::fs::create_dir(p))
}

pub fn create_dir_all(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    route(p, |s| s.create_dir_all(p), || std::fs::create_dir_all(p))
}

pub fn remove_file(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    route(p, |s| s.remove_file(p), || std::fs::remove_file(p))
}

pub fn remove_dir(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    route(p, |s| s.remove_dir(p), || std::fs::remove_dir(p))
}

pub fn remove_dir_all(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    route(p, |s| s.remove_dir_all(p), || std::fs::remove_dir_all(p))
}

/// [`remove_dir_all`] of a folder in which the caller found these `archives`
/// ([`crate::LibraryStore::remove_dir_with`]).
pub fn remove_dir_with(p: impl AsRef<Path>, archives: &[PathBuf]) -> io::Result<()> {
    let p = p.as_ref();
    route(
        p,
        |s| s.remove_dir_with(p, archives),
        || std::fs::remove_dir_all(p),
    )
}

/// `std::fs::rename` (spec §3.4): within one store, the store's `rename`; from an
/// unmounted path into a store, `publish` with the default intent; between two
/// different stores, `CrossesDevices`.
///
/// A local rename between two names of one file (a case-only rename on a
/// case-insensitive disk) goes through a temporary name, see [`local_rename`].
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    if !has_remote() {
        return local_rename(from, to);
    }
    match (store_for(from), store_for(to)) {
        (None, None) => local_rename(from, to),
        (Some(a), Some(b)) if same_store(&a, &b) => a.rename(from, to),
        (None, Some(b)) => b
            .publish(from, to, &WriteIntent::default_publish())
            .map(|_| ()),
        (Some(a), None) if !a.caps().remote => local_rename(from, to),
        _ => Err(crosses_devices()),
    }
}

/// Do `a` and `b` name one existing file or folder (Python `os.path.samefile`)? `false`
/// when either is missing.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (metadata(a), metadata(b)) {
        (Ok(x), Ok(y)) => match (x.dev().zip(x.ino()), y.dev().zip(y.ino())) {
            (Some(p), Some(q)) => p == q,
            // Windows: the final path of an open handle carries the on-disk spelling.
            _ => matches!(
                (canonicalize(a), canonicalize(b)),
                (Ok(x), Ok(y)) if x == y
            ),
        },
        _ => false,
    }
}

/// Was the file or folder `p` removed, and is it only listed still? A network share lists it until
/// nobody has it open any more, and nobody can open it then. `false`: it is not listed, there is
/// one, or nobody can say. Never in a connected storage, which lists what Bunko knows of it.
pub fn is_going(p: &Path) -> bool {
    let listed = |dir| read_dir(dir).is_ok_and(|mut l| l.any(|e| e.is_ok_and(|e| e.path() == p)));
    // Opened after it was listed: whatever has come to that name by then is there.
    !is_remote(p)
        && p.parent().is_some_and(listed)
        && match symlink_metadata(p) {
            // Its folder still knows this much. To open a pipe can wait without end.
            Ok(m) if m.is_file() || m.is_dir() => is_removed(p),
            answer => answer.is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
        }
}

/// Was the file `p` removed, whatever its folder still knows of it ([`is_going`])? Never in a
/// connected storage.
pub fn is_removed(p: &Path) -> bool {
    let not_found = |e: io::Error| e.kind() == io::ErrorKind::NotFound;
    !is_remote(p) && (open(p).is_err_and(not_found) || is_delete_pending(p))
}

/// Windows says "access denied" of such a file, as of a folder and of a file that Bunko may not
/// open. The status behind that error tells them apart.
#[cfg(windows)]
fn is_delete_pending(p: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    #[link(name = "ntdll")]
    unsafe extern "system" {
        safe fn RtlGetLastNtStatus() -> i32;
    }
    const STATUS_DELETE_PENDING: i32 = 0xC000_0056_u32 as i32;
    let opened = std::fs::OpenOptions::new().access_mode(0).open(p);
    opened.is_err() && RtlGetLastNtStatus() == STATUS_DELETE_PENDING
}

#[cfg(not(windows))]
fn is_delete_pending(_: &Path) -> bool {
    false
}

/// Is the folder `dir` a disk of its own, mounted there? `None`: this system does not tell.
pub fn is_mounted(dir: &Path) -> Option<bool> {
    let (its, around) = (symlink_metadata(dir).ok()?, dir.parent()?);
    if !its.is_dir() || its.dev()? != metadata(around).ok()?.dev()? {
        return Some(its.is_dir());
    }
    Some(mount_id(dir)? != mount_id(around)?)
}

/// A folder of the same disk can be mounted, too: the device does not show that.
#[cfg(target_os = "linux")]
fn mount_id(dir: &Path) -> Option<String> {
    use std::os::fd::AsRawFd;
    let dir = std::fs::File::open(dir).ok()?;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd())).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"));
    id.map(str::to_string)
}

#[cfg(not(target_os = "linux"))]
fn mount_id(_: &Path) -> Option<String> {
    None
}

/// The prefix of the temporary name a case-only rename passes through.
pub const CASE_RENAME_PREFIX: &str = ".bunko-case-";

/// `std::fs::rename`, except between two names of one file. POSIX makes that a no-op
/// (Linux casefold, hard links), while APFS and NTFS rename. Bunko behaves the same on
/// every host: when `from` and `to` differ but [`same_file`] holds, a plain rename is
/// tried first and its result read back from the listing (never a probe of the host);
/// when `to` is not listed yet, or `from` still is, the entry goes through a hidden
/// `.bunko-case-<random>-<to's name>` (`.bunko-case-<random>` when that would be too
/// long a name) in `from`'s folder, then to `to`. When the second step fails the first
/// is undone and its error returned. A crash between the two leaves the temporary name
/// behind (doctor reports it). Two hard links of one file end as the one name `to`.
pub(crate) fn local_rename(from: &Path, to: &Path) -> io::Result<()> {
    if from == to || !same_file(from, to) {
        return std::fs::rename(from, to);
    }
    let (Some(parent), Some(from_name), Some(name)) =
        (from.parent(), from.file_name(), to.file_name())
    else {
        return std::fs::rename(from, to);
    };
    let to_parent = to.parent().unwrap_or(parent);
    std::fs::rename(from, to)?;
    if listed(to_parent, name) && !listed(parent, from_name) {
        return Ok(());
    }
    let mut temp_name = format!("{CASE_RENAME_PREFIX}{}", temp_token());
    let full = format!("{temp_name}-{}", name.to_string_lossy());
    // 255 bytes is the longest name APFS, ext4 and NTFS (in UTF-16 units) take.
    if full.len() <= 255 {
        temp_name = full;
    }
    let temp = parent.join(temp_name);
    std::fs::rename(from, &temp)?;
    if let Err(e) = std::fs::rename(&temp, to) {
        if let Err(back) = std::fs::rename(&temp, from) {
            tracing::error!(
                temp = %temp.display(),
                from = %from.display(),
                error = %back,
                "a case-only rename failed and could not be undone: rename the temporary name back by hand"
            );
        }
        return Err(e);
    }
    // Hard links: the second step was itself a rename between two names of one file.
    if listed(parent, temp.file_name().unwrap_or_default()) && same_file(&temp, to) {
        std::fs::remove_file(&temp)?;
    }
    Ok(())
}

/// `dir` lists exactly `name`.
fn listed(dir: &Path, name: &std::ffi::OsStr) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| entries.flatten().any(|e| e.file_name() == name))
}

/// A short token unique enough for a temporary name in one folder.
fn temp_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:x}{:x}", std::process::id(), nanos, n)
}

/// `std::fs::copy`, routed by the destination's store.
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    let (from, to) = (from.as_ref(), to.as_ref());
    if !has_remote() {
        return std::fs::copy(from, to);
    }
    match (store_for(from), store_for(to)) {
        (_, Some(s)) => s.copy(from, to),
        (None, None) => std::fs::copy(from, to),
        (Some(s), None) if !s.caps().remote => std::fs::copy(from, to),
        (Some(s), None) => {
            let mut src = s.open(from)?;
            src.will_read(0, u64::MAX);
            let mut dst = std::fs::File::create(to)?;
            io::copy(&mut src, &mut dst)
        }
    }
}

/// Commit a staged file as `dest` (spec D1). For an unmounted destination, a rename.
/// [`LibraryStore::writable`] of the store holding `p` (unmounted: `Ok`).
///
/// [`LibraryStore::writable`]: crate::LibraryStore::writable
pub fn writable(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    if !has_remote() {
        return Ok(());
    }
    match store_for(p) {
        Some(s) => s.writable(p),
        None => Ok(()),
    }
}

/// [`LibraryStore::takes_name`] of the store holding `p` (unmounted: `Ok`).
///
/// [`LibraryStore::takes_name`]: crate::LibraryStore::takes_name
pub fn takes_name(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    if !has_remote() {
        return Ok(());
    }
    match store_for(p) {
        Some(s) => s.takes_name(p),
        None => Ok(()),
    }
}

/// [`LibraryStore::still_there`] of the store holding `p` (unmounted: `Ok`).
///
/// [`LibraryStore::still_there`]: crate::LibraryStore::still_there
pub fn still_there(p: impl AsRef<Path>) -> io::Result<()> {
    let p = p.as_ref();
    if !has_remote() {
        return Ok(());
    }
    match store_for(p) {
        Some(s) => s.still_there(p),
        None => Ok(()),
    }
}

/// [`LibraryStore::has_any`] of the store holding `paths`, all of one library (unmounted: no).
///
/// [`LibraryStore::has_any`]: crate::LibraryStore::has_any
pub fn has_any(paths: &[PathBuf]) -> io::Result<bool> {
    match paths.first().and_then(|p| store_for(p)) {
        Some(s) => s.has_any(paths),
        None => Ok(false),
    }
}

/// [`LibraryStore::room_for`] of the store holding `p` (unmounted: `Ok`).
///
/// [`LibraryStore::room_for`]: crate::LibraryStore::room_for
pub fn room_for(p: impl AsRef<Path>, len: u64) -> io::Result<()> {
    let p = p.as_ref();
    if !has_remote() {
        return Ok(());
    }
    match store_for(p) {
        Some(s) => s.room_for(p, len),
        None => Ok(()),
    }
}

pub fn publish(
    staged: impl AsRef<Path>,
    dest: impl AsRef<Path>,
    w: &WriteIntent,
) -> io::Result<Published> {
    let (staged, dest) = (staged.as_ref(), dest.as_ref());
    if !has_remote() {
        return std::fs::rename(staged, dest).map(|_| Published::default());
    }
    match store_for(dest) {
        Some(s) => s.publish(staged, dest, w),
        None => std::fs::rename(staged, dest).map(|_| Published::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_file_that_nobody_can_open_and_its_folder_lists_is_going() {
        let d = tempfile::tempdir().unwrap();
        let v = d.path().join("V.cbz");
        assert!(!is_going(&v), "it was never there");
        std::fs::write(&v, b"x").unwrap();
        assert!(!is_going(&v), "it can be opened");
        #[cfg(unix)]
        {
            let link = d.path().join("W.cbz");
            std::os::unix::fs::symlink(d.path().join("nothing"), &link).unwrap();
            assert!(!is_going(&link), "a link to nothing is a file of its own");
        }
        assert!(!is_going(d.path()), "a folder");
    }

    /// To open a pipe that nobody writes to would wait without end.
    #[cfg(unix)]
    #[test]
    fn a_pipe_is_there_and_never_opened() {
        let d = tempfile::tempdir().unwrap();
        let pipe = d.path().join("V.mokuro");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || answer.send(is_going(&pipe)));
        let answer = answered.recv_timeout(std::time::Duration::from_secs(30));
        assert_eq!(answer, Ok(false));
    }

    /// As a network share answers while somebody reads a file that was removed.
    #[cfg(windows)]
    #[test]
    fn what_goes_when_nobody_has_it_open_is_going() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const DELETE: u32 = 0x0001_0000;
        let d = tempfile::tempdir().unwrap();
        let (v, z) = (d.path().join("V.cbz"), d.path().join("Z"));
        std::fs::write(&v, b"x").unwrap();
        std::fs::create_dir(&z).unwrap();
        for p in [&v, &z] {
            let open = |access, flags| {
                let mut options = std::fs::OpenOptions::new();
                let options = options.access_mode(access);
                let flags = flags | FILE_FLAG_BACKUP_SEMANTICS;
                options.custom_flags(flags).open(p).unwrap()
            };
            let reader = open(1, 0);
            assert!(!is_going(p), "{p:?}");
            drop(open(DELETE, FILE_FLAG_DELETE_ON_CLOSE));
            assert!(is_going(p), "{p:?}");
            drop(reader);
            assert!(!is_going(p) && !p.exists(), "{p:?}");
        }
        // One that is there and that nobody else may open.
        std::fs::write(&v, b"x").unwrap();
        let _alone = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&v)
            .unwrap();
        assert!(File::open(&v).is_err() && !is_going(&v));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_with_a_disk_of_its_own_is_mounted() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("a")).unwrap();
        let link = d.path().join("proc");
        std::os::unix::fs::symlink("/proc", &link).unwrap();
        assert_eq!(is_mounted(Path::new("/proc")), Some(true));
        assert_eq!(is_mounted(Path::new("/proc/self/task")), Some(false));
        assert_eq!(is_mounted(&d.path().join("a")), Some(false));
        assert_eq!(is_mounted(&link), Some(false), "a link to one");
        assert_eq!(is_mounted(&d.path().join("b")), None, "nothing");
    }
}
