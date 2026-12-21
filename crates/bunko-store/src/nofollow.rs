//! Folders of this disk read without ever following a link, for a walk that must stay
//! below where it began while others change the tree. A Windows junction is a link here.
//! It goes past the mount table: a mounted store has no links.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// An open folder. What is opened through it is the folder's own, whatever its path has
/// come to name since.
pub struct Folder(sys::Folder);

/// What the listing calls an entry; it may be another by the time it is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File,
    Other,
}

impl Folder {
    /// The folder at `path`; an error when `path` itself is a link.
    pub fn open(path: &Path) -> io::Result<Folder> {
        // Rebuilt without a trailing separator, which would have the link followed.
        let path: PathBuf = path.components().collect();
        sys::Folder::open(&path).map(Folder)
    }

    /// The folder `name` in this one; an error when it is something else, or a link.
    pub fn folder(&self, name: &OsStr) -> io::Result<Folder> {
        self.0.folder(name).map(Folder)
    }

    pub fn entries(&self) -> io::Result<Vec<io::Result<(OsString, Kind)>>> {
        self.0.entries()
    }

    /// The size and the modification time of the file `name` in this folder; `None` when
    /// it is not a regular file.
    pub fn file(&self, name: &OsStr) -> io::Result<Option<(u64, SystemTime)>> {
        self.0.file(name)
    }
}

fn a_link() -> io::Error {
    io::Error::other("it is a link, and links are not followed")
}

#[cfg(unix)]
mod sys {
    use super::{Kind, a_link};
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, openat, statat};

    pub(super) struct Folder(OwnedFd);

    fn stat(at: BorrowedFd<'_>, name: &OsStr) -> io::Result<Stat> {
        Ok(statat(at, name, AtFlags::SYMLINK_NOFOLLOW)?)
    }

    fn open(at: BorrowedFd<'_>, name: &OsStr) -> io::Result<Folder> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        openat(at, name, flags, Mode::empty())
            .map(Folder)
            .map_err(|e| match stat(at, name) {
                Ok(s) if FileType::from_raw_mode(s.st_mode).is_symlink() => a_link(),
                _ => e.into(),
            })
    }

    impl Folder {
        pub(super) fn open(path: &Path) -> io::Result<Folder> {
            open(CWD, path.as_os_str())
        }

        pub(super) fn folder(&self, name: &OsStr) -> io::Result<Folder> {
            open(self.0.as_fd(), name)
        }

        pub(super) fn entries(&self) -> io::Result<Vec<io::Result<(OsString, Kind)>>> {
            let mut out = Vec::new();
            for entry in Dir::read_from(&self.0)? {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        out.push(Err(e.into()));
                        continue;
                    }
                };
                let name = entry.file_name().to_bytes();
                if matches!(name, b"." | b"..") {
                    continue;
                }
                // Some file systems leave the type out of the listing.
                let kind = match entry.file_type() {
                    FileType::Unknown => match stat(self.0.as_fd(), OsStr::from_bytes(name)) {
                        Ok(s) => FileType::from_raw_mode(s.st_mode),
                        Err(e) => {
                            out.push(Err(e));
                            continue;
                        }
                    },
                    known => known,
                };
                let kind = match kind {
                    FileType::Directory => Kind::Folder,
                    FileType::RegularFile => Kind::File,
                    _ => Kind::Other,
                };
                out.push(Ok((OsString::from_vec(name.to_vec()), kind)));
            }
            Ok(out)
        }

        pub(super) fn file(&self, name: &OsStr) -> io::Result<Option<(u64, SystemTime)>> {
            let s = stat(self.0.as_fd(), name)?;
            if !FileType::from_raw_mode(s.st_mode).is_file() {
                return Ok(None);
            }
            let secs = u64::try_from(s.st_mtime).unwrap_or(0);
            let nanos = u32::try_from(s.st_mtime_nsec).unwrap_or(0);
            let modified = SystemTime::UNIX_EPOCH + Duration::new(secs, nanos);
            Ok(Some((u64::try_from(s.st_size).unwrap_or(0), modified)))
        }
    }
}

#[cfg(windows)]
mod sys {
    use super::{Kind, a_link};
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFinalPathNameByHandleW, VOLUME_NAME_NT,
    };

    /// Windows opens by path only (short of its native interface), so what is opened is
    /// asked where it really is.
    pub(super) struct Folder {
        path: PathBuf,
        /// Where the open folder is, on its volume.
        place: Vec<u16>,
        /// Kept open: Windows then lets nobody rename the folders above it.
        _open: File,
    }

    /// The entry itself, a link included.
    fn open(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    fn place(file: &File) -> io::Result<Vec<u16>> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: the handle is open for the duration of the call, and `buf` is
            // writable for the length given.
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle() as _,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_NT,
                )
            } as usize;
            if n == 0 {
                return Err(io::Error::last_os_error());
            }
            let fits = n < buf.len();
            buf.resize(n, 0);
            if fits {
                return Ok(buf);
            }
        }
    }

    impl Folder {
        fn of(path: PathBuf, open: File) -> io::Result<Folder> {
            let kind = open.metadata()?.file_type();
            if kind.is_symlink() {
                return Err(a_link());
            }
            if !kind.is_dir() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            Ok(Folder {
                path,
                place: place(&open)?,
                _open: open,
            })
        }

        pub(super) fn open(path: &Path) -> io::Result<Folder> {
            Folder::of(path.to_path_buf(), open(path)?)
        }

        /// The entry `name`, if it is this folder's: the path may lead elsewhere by now,
        /// and what is there was never in this folder.
        fn own(&self, name: &OsStr) -> io::Result<File> {
            const SEPARATOR: u16 = b'\\' as u16;
            let file = open(&self.path.join(name))?;
            let found = place(&file)?;
            let parent = found.iter().rposition(|&c| c == SEPARATOR);
            let mut here = &self.place[..];
            // The top of a volume.
            if let Some((&SEPARATOR, rest)) = here.split_last() {
                here = rest;
            }
            match parent {
                Some(end) if found[..end] == *here => Ok(file),
                _ => Err(io::ErrorKind::NotFound.into()),
            }
        }

        pub(super) fn folder(&self, name: &OsStr) -> io::Result<Folder> {
            Folder::of(self.path.join(name), self.own(name)?)
        }

        pub(super) fn entries(&self) -> io::Result<Vec<io::Result<(OsString, Kind)>>> {
            let entries = std::fs::read_dir(&self.path)?;
            let kind = |entry: std::fs::DirEntry| {
                let kind = match entry.file_type()? {
                    t if t.is_dir() => Kind::Folder,
                    t if t.is_file() => Kind::File,
                    _ => Kind::Other,
                };
                Ok((entry.file_name(), kind))
            };
            Ok(entries.map(|entry| entry.and_then(kind)).collect())
        }

        pub(super) fn file(&self, name: &OsStr) -> io::Result<Option<(u64, SystemTime)>> {
            // The file's own word: on Windows a listing's size can be behind it.
            let meta = self.own(name)?.metadata()?;
            if !meta.is_file() {
                return Ok(None);
            }
            Ok(Some((meta.len(), meta.modified()?)))
        }
    }
}
