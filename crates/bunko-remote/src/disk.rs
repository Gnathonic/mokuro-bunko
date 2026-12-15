//! The size and free space of the filesystem a store's folder lives on.
//!
//! [`DiskProbe`] asks the operating system (`statvfs` on Linux and macOS,
//! `GetDiskFreeSpaceExW` on Windows, both through `fs4`); tests inject a
//! [`DiskSpace`] of their own so no test depends on the real disk.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

/// One reading of a filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// Its whole size, bytes.
    pub total: u64,
    /// What this process may still write, bytes.
    pub available: u64,
}

/// Where readings come from.
pub trait DiskSpace: Send + Sync {
    /// The filesystem that holds `dir`.
    fn space(&self, dir: &Path) -> io::Result<Space>;
}

/// The operating system's answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsDisk;

impl DiskSpace for OsDisk {
    fn space(&self, dir: &Path) -> io::Result<Space> {
        let s = fs4::statvfs(dir)?;
        Ok(Space {
            total: s.total_space(),
            available: s.available_space(),
        })
    }
}

/// The [`DiskSpace`] a store uses ([`OsDisk`] unless a test sets another).
#[derive(Clone)]
pub struct DiskProbe(Arc<dyn DiskSpace>);

impl DiskProbe {
    pub fn new(d: impl DiskSpace + 'static) -> DiskProbe {
        DiskProbe(Arc::new(d))
    }

    pub fn space(&self, dir: &Path) -> io::Result<Space> {
        self.0.space(dir)
    }
}

impl Default for DiskProbe {
    fn default() -> DiskProbe {
        DiskProbe::new(OsDisk)
    }
}

impl fmt::Debug for DiskProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DiskProbe")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_os_reports_a_filesystem_with_room_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let s = OsDisk.space(dir.path()).unwrap();
        assert!(s.total > 0, "{s:?}");
        assert!(s.available <= s.total, "{s:?}");
    }
}
