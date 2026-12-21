//! Where a downloaded archive's bytes live while its claim is alive (spec
//! remote-processors §8.3, 0.5.2 `ArchiveSpool`).
//!
//! RAM when it fits the processor's budget (`processor.archive_memory_mb`, shared by
//! every session) and the machine — or its memory cgroup — keeps a gigabyte beside it;
//! otherwise a file under `<storage>/.processing/archives/`, when the disk keeps
//! 256 MiB beside it; otherwise the claim goes back as `no_room`. A placement reserves
//! its whole size up front, so two downloads placing at once can never overshoot the
//! budget, and releases it exactly once (on [`Placement::release`] or drop).
//!
//! RAM placements are Linux `memfd`s, read back by the in-process pipeline through
//! `/proc/self/fd/<n>` (the kernel frees them with the last handle, crash included).
//! Other platforms always use the disk (0.5.2: Windows has no `/dev/shm`).
//!
//! When the library takes work by volume it asks a processor to keep an archive after
//! its claim (`keep_archive`): the copy waits here, by archive path, size and strong
//! ETag, for the volume's next job ([`ArchiveSpool::keep`], [`ArchiveSpool::take_kept`]),
//! at most `keep_max` copies. The library may wait hours for that job (a storage hold,
//! a benchmark), and it says which copies it still wants on each volume op
//! ([`ArchiveSpool::retain_kept`]). A copy goes when the library stops naming it, when
//! a newer one pushes it past `keep_max`, when the connection ends, when a new download
//! has no room without it, or, as a backstop for a processor that gets no further op,
//! once it has waited [`KEPT_IDLE_LIMIT`].

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::fetch::FetchedArchive;

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;
/// What must stay available beside an archive placed in RAM.
pub const MEMORY_MARGIN: u64 = GIB;
/// What must stay free on storage beside an archive placed on disk.
pub const DISK_MARGIN: u64 = 256 * MIB;
/// A kept copy no op has asked about for this long goes ([`ArchiveSpool::expire_idle_kept`]):
/// the library names the copies it wants on every op, so only a processor that got no
/// further op (the queue drained, the volume finished elsewhere) still holds it then.
pub const KEPT_IDLE_LIMIT: Duration = Duration::from_secs(6 * 3600);

/// The disk fallback, under the processor's storage. Swept at start, which only the
/// storage lock's holder may do.
pub fn archives_dir(storage: &Path) -> PathBuf {
    storage.join(".processing").join("archives")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementKind {
    Memory,
    Disk,
}

impl PlacementKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PlacementKind::Memory => "memory",
            PlacementKind::Disk => "disk",
        }
    }
}

/// Why nothing could be placed (a `no_room` return), or a write failed.
#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("{0}")]
    NoRoom(String),
    /// A write hit ENOSPC/EDQUOT (the RAM copy re-places on disk; a disk copy is
    /// `no_room`).
    #[error("{0}")]
    Full(io::Error),
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// Why an archive could not be placed on disk.
enum DiskRefusal {
    /// Not enough free room: a kept disk copy may make it.
    Short(String),
    /// The storage cannot be used at all: no kept copy helps.
    Unusable(String),
    Io(io::Error),
}

type Headroom = dyn Fn() -> Option<u64> + Send + Sync;
type FreeBytes = dyn Fn(&Path) -> io::Result<u64> + Send + Sync;

struct Shared {
    in_memory: Mutex<u64>,
}

/// A finished claim's archive, kept for the volume's next job.
struct Kept {
    /// The op's `archive` (the URL path it was fetched from).
    url: String,
    size: u64,
    /// The strong ETag it was served with.
    etag: String,
    archive: FetchedArchive,
    /// When it was kept (each job of the volume keeps it again).
    since: Instant,
}

/// One processor's archive spool.
pub struct ArchiveSpool {
    storage: PathBuf,
    budget: u64,
    shared: Arc<Shared>,
    headroom: Box<Headroom>,
    free: Box<FreeBytes>,
    memory_enabled: bool,
    /// Oldest first. Never dropped while `shared.in_memory` is held (a placement's
    /// release takes it).
    kept: Mutex<VecDeque<Kept>>,
    keep_max: usize,
}

impl std::fmt::Debug for ArchiveSpool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveSpool")
            .field("storage", &self.storage)
            .field("budget", &self.budget)
            .finish()
    }
}

impl ArchiveSpool {
    pub fn new(storage: &Path, memory_mb: u64) -> ArchiveSpool {
        ArchiveSpool {
            storage: storage.to_path_buf(),
            budget: memory_mb.saturating_mul(MIB),
            shared: Arc::new(Shared {
                in_memory: Mutex::new(0),
            }),
            headroom: Box::new(memory_headroom),
            free: Box::new(|p| fs4::available_space(p)),
            memory_enabled: memfd_supported(),
            kept: Mutex::new(VecDeque::new()),
            keep_max: 1,
        }
    }

    /// Keep at most `n` archives for later claims (one per session slot).
    pub fn keeping(mut self, n: usize) -> ArchiveSpool {
        self.keep_max = n;
        self
    }

    /// Keep a finished claim's archive for a later claim of the same `url`, size and
    /// `etag`: it replaces an older copy of that archive, and the oldest copy goes when
    /// more than `keep_max` are kept.
    pub fn keep(&self, url: &str, etag: String, archive: FetchedArchive) {
        let mut gone: Vec<Kept> = Vec::new();
        {
            let mut kept = self.kept.lock();
            if let Some(i) = kept.iter().position(|k| k.url == url) {
                gone.extend(kept.remove(i));
            }
            if self.keep_max > 0 {
                tracing::info!("keeping {url} for the volume's next job");
                kept.push_back(Kept {
                    url: url.to_string(),
                    size: archive.size,
                    etag,
                    archive,
                    since: Instant::now(),
                });
            }
            while kept.len() > self.keep_max {
                gone.extend(kept.pop_front());
            }
        }
        drop(gone);
    }

    /// The copy kept of `url`, when it is still the library's file: the same strong
    /// `etag` and (when given) `size`. A copy of another version is dropped.
    pub fn take_kept(
        &self,
        url: &str,
        size: Option<u64>,
        etag: Option<&str>,
    ) -> Option<FetchedArchive> {
        let mut gone: Vec<Kept> = Vec::new();
        let found = {
            let mut kept = self.kept.lock();
            match kept.iter().position(|k| k.url == url) {
                None => None,
                Some(i) => {
                    let k = kept.remove(i)?;
                    let same =
                        etag.is_some_and(|e| e == k.etag) && size.is_none_or(|s| s == k.size);
                    if same {
                        Some(k.archive)
                    } else {
                        tracing::debug!(
                            "the kept copy of {url} is not the library's file now ({:?}, {} bytes; asked {etag:?}, {size:?}): downloading again",
                            k.etag,
                            k.size
                        );
                        gone.push(k);
                        None
                    }
                }
            }
        };
        drop(gone);
        found
    }

    /// Keep only the copies of `urls`: the library no longer wants the others (it
    /// names every archive it still runs volumes of here on each volume op).
    pub fn retain_kept(&self, urls: &[String]) {
        let gone: Vec<Kept> = {
            let mut kept = self.kept.lock();
            let (keep, gone): (VecDeque<Kept>, VecDeque<Kept>) =
                kept.drain(..).partition(|k| urls.contains(&k.url));
            *kept = keep;
            gone.into()
        };
        for k in &gone {
            tracing::debug!(
                "dropping the copy kept of {}: the library no longer runs it here",
                k.url
            );
        }
        drop(gone);
    }

    /// Drop the copies kept longer than [`KEPT_IDLE_LIMIT`] (the processor's 1 s tick).
    pub fn expire_idle_kept(&self) {
        if let Some(cutoff) = Instant::now().checked_sub(KEPT_IDLE_LIMIT) {
            self.expire_kept_before(cutoff);
        }
    }

    /// Drop the copies kept before `cutoff`.
    pub fn expire_kept_before(&self, cutoff: Instant) {
        let gone: Vec<Kept> = {
            let mut kept = self.kept.lock();
            let (keep, gone): (VecDeque<Kept>, VecDeque<Kept>) =
                kept.drain(..).partition(|k| k.since >= cutoff);
            *kept = keep;
            gone.into()
        };
        for k in &gone {
            tracing::info!(
                "dropping the copy kept of {}: no job of it came for {} hours",
                k.url,
                KEPT_IDLE_LIMIT.as_secs() / 3600
            );
        }
        drop(gone);
    }

    /// Drop every kept copy (the connection ended).
    pub fn clear_kept(&self) {
        let gone: Vec<Kept> = self.kept.lock().drain(..).collect();
        drop(gone);
    }

    /// How many copies are kept now.
    pub fn kept_count(&self) -> usize {
        self.kept.lock().len()
    }

    /// Drop the oldest kept copy (of that kind only, when `only`): its room goes to a
    /// new placement. False when there was none.
    fn give_way(&self, only: Option<PlacementKind>) -> bool {
        let found = {
            let mut kept = self.kept.lock();
            let i = kept
                .iter()
                .position(|k| only.is_none_or(|kind| k.archive.placement.kind() == kind));
            i.and_then(|i| kept.remove(i))
        };
        let gave = found.is_some();
        drop(found);
        gave
    }

    /// Replace the probes (tests).
    pub fn with_probes(
        mut self,
        headroom: impl Fn() -> Option<u64> + Send + Sync + 'static,
        free: impl Fn(&Path) -> io::Result<u64> + Send + Sync + 'static,
    ) -> ArchiveSpool {
        self.headroom = Box::new(headroom);
        self.free = Box::new(free);
        self
    }

    pub fn disk_dir(&self) -> PathBuf {
        archives_dir(&self.storage)
    }

    /// RAM reserved right now by live memory placements.
    pub fn in_memory_bytes(&self) -> u64 {
        *self.shared.in_memory.lock()
    }

    /// A new, empty placement for an archive of `size` bytes: RAM if it fits (and
    /// `memory`), else disk, else [`SpoolError::NoRoom`]. A kept copy gives its room up
    /// only when the machine needs it: a RAM one when the machine is short of memory
    /// (not when the RAM budget is full: the new archive goes to disk then, which costs
    /// a local write where dropping the copy would cost the volume's download), and
    /// before the new archive would be refused for want of disk room, a disk one, or a
    /// RAM one when the new archive may go to RAM. Nothing gives way to a storage that
    /// cannot be used at all.
    pub fn place(&self, size: u64, memory: bool) -> Result<Placement, SpoolError> {
        // An archive larger than the whole budget never goes to RAM, and no kept RAM
        // copy is dropped for it.
        let ram_open = memory && self.memory_enabled && self.budget > 0 && size <= self.budget;
        loop {
            if ram_open {
                let mut in_memory = self.shared.in_memory.lock();
                let fits_budget = *in_memory + size <= self.budget;
                let memory_free = (self.headroom)().is_none_or(|h| h >= size + MEMORY_MARGIN);
                if fits_budget
                    && memory_free
                    && let Some((file, path)) = open_memfd()
                {
                    *in_memory += size;
                    return Ok(Placement {
                        shared: self.shared.clone(),
                        kind: PlacementKind::Memory,
                        size,
                        file: Some(file),
                        read_path: path,
                        named: None,
                        written: 0,
                        released: false,
                    });
                }
                drop(in_memory);
                if fits_budget && !memory_free && self.give_way(Some(PlacementKind::Memory)) {
                    continue;
                }
            }
            match self.place_on_disk(size) {
                Ok(placed) => return Ok(placed),
                Err(DiskRefusal::Short(why)) => {
                    // A kept disk copy frees disk room; a kept RAM copy only frees the
                    // RAM the next pass may place this archive in.
                    let only = (!ram_open).then_some(PlacementKind::Disk);
                    if self.give_way(only) {
                        continue;
                    }
                    return Err(SpoolError::NoRoom(why));
                }
                Err(DiskRefusal::Unusable(why)) => return Err(SpoolError::NoRoom(why)),
                Err(DiskRefusal::Io(e)) => return Err(SpoolError::Io(e)),
            }
        }
    }

    fn place_on_disk(&self, size: u64) -> Result<Placement, DiskRefusal> {
        let dir = self.disk_dir();
        let unusable = |e: io::Error| {
            DiskRefusal::Unusable(format!("the processor's storage is unusable: {e}"))
        };
        std::fs::create_dir_all(&dir).map_err(unusable)?;
        let free = (self.free)(&dir).map_err(unusable)?;
        if free < size + DISK_MARGIN {
            return Err(DiskRefusal::Short(format!(
                "no room for a {:.1} MB archive: not in memory, and {} has {:.0} MB free",
                size as f64 / MIB as f64,
                dir.display(),
                free as f64 / MIB as f64
            )));
        }
        let path = dir.join(format!("{}.cbz", uuid::Uuid::new_v4().simple()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(DiskRefusal::Io)?;
        Ok(Placement {
            shared: self.shared.clone(),
            kind: PlacementKind::Disk,
            size,
            file: Some(file),
            read_path: path.clone(),
            named: Some(path),
            written: 0,
            released: false,
        })
    }

    /// Empty the disk fallback directory: leftovers of an earlier run. Only at start,
    /// under the storage lock.
    pub fn sweep(&self) {
        let Ok(entries) = std::fs::read_dir(self.disk_dir()) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let _ = if is_dir {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

/// One archive's bytes: the file, its reservation, nothing else. Released once.
pub struct Placement {
    shared: Arc<Shared>,
    kind: PlacementKind,
    size: u64,
    file: Option<File>,
    read_path: PathBuf,
    named: Option<PathBuf>,
    written: u64,
    released: bool,
}

impl std::fmt::Debug for Placement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Placement")
            .field("kind", &self.kind)
            .field("size", &self.size)
            .field("path", &self.read_path)
            .field("written", &self.written)
            .finish()
    }
}

impl Placement {
    pub fn kind(&self) -> PlacementKind {
        self.kind
    }

    /// The size reserved for it.
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    /// A path this process can open read-only (with its own offset).
    pub fn path(&self) -> &Path {
        &self.read_path
    }

    /// Append `data`. [`SpoolError::Full`] on ENOSPC/EDQUOT.
    pub fn write(&mut self, data: &[u8]) -> Result<(), SpoolError> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| SpoolError::Io(io::Error::other("placement released")))?;
        match file.write_all(data) {
            Ok(()) => {
                self.written += data.len() as u64;
                Ok(())
            }
            Err(e) if is_full(&e) => Err(SpoolError::Full(e)),
            Err(e) => Err(SpoolError::Io(e)),
        }
    }

    /// Empty the file for a download that starts over from byte 0.
    pub fn reset(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
        }
        self.written = 0;
        Ok(())
    }

    /// Give back this placement's reservation and file. Idempotent.
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if self.kind == PlacementKind::Memory {
            let mut in_memory = self.shared.in_memory.lock();
            *in_memory = in_memory.saturating_sub(self.size);
        }
        self.file = None;
        if let Some(path) = self.named.take() {
            // On Windows a file still open elsewhere cannot be deleted; the next
            // start's sweep takes it.
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for Placement {
    fn drop(&mut self) {
        self.release();
    }
}

fn is_full(e: &io::Error) -> bool {
    #[cfg(target_os = "linux")]
    {
        matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT))
    }
    #[cfg(not(target_os = "linux"))]
    {
        e.kind() == io::ErrorKind::StorageFull
    }
}

#[cfg(target_os = "linux")]
fn memfd_supported() -> bool {
    Path::new("/proc/self/fd").is_dir()
}

#[cfg(not(target_os = "linux"))]
fn memfd_supported() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn open_memfd() -> Option<(File, PathBuf)> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: the name is a valid NUL-terminated C string and the flags are a valid
    // combination; memfd_create returns a new descriptor or -1 and touches no memory
    // of ours.
    let fd = unsafe { libc::memfd_create(c"mokuro-archive".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was just created by memfd_create and is owned by nobody else.
    let file = unsafe { File::from_raw_fd(fd) };
    let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    Some((file, path))
}

#[cfg(not(target_os = "linux"))]
fn open_memfd() -> Option<(File, PathBuf)> {
    None
}

// --- memory headroom --------------------------------------------------------------------

fn read_int(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text == "max" {
        return None;
    }
    text.parse().ok()
}

/// `MemAvailable` in bytes.
pub fn mem_available() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    line.split_whitespace()
        .nth(1)?
        .parse::<u64>()
        .ok()
        .map(|kib| kib * 1024)
}

/// What this process's memory cgroup still allows (the smallest `max - current` over
/// it and its ancestors); None for no limit.
pub fn cgroup_headroom() -> Option<u64> {
    let (proc_cgroup, root) = own_cgroup();
    cgroup_headroom_at(proc_cgroup, root)
}

/// The memory this process's cgroup may use at all (the smallest limit over its
/// ancestors); None for no limit.
pub fn cgroup_limit() -> Option<u64> {
    let (proc_cgroup, root) = own_cgroup();
    cgroup_limit_at(proc_cgroup, root)
}

fn own_cgroup() -> (&'static Path, &'static Path) {
    (Path::new("/proc/self/cgroup"), Path::new("/sys/fs/cgroup"))
}

fn cgroup_headroom_at(proc_cgroup: &Path, root: &Path) -> Option<u64> {
    smallest_of_cgroups(proc_cgroup, root, |limit, usage| {
        Some(limit.saturating_sub(usage?))
    })
}

fn cgroup_limit_at(proc_cgroup: &Path, root: &Path) -> Option<u64> {
    smallest_of_cgroups(proc_cgroup, root, |limit, _| Some(limit))
}

/// The smallest `value(limit, usage)` over the limited memory cgroups of a process.
fn smallest_of_cgroups(
    proc_cgroup: &Path,
    root: &Path,
    value: impl Fn(u64, Option<u64>) -> Option<u64>,
) -> Option<u64> {
    const UNLIMITED: u64 = 1 << 60;
    let text = std::fs::read_to_string(proc_cgroup).ok()?;
    let mut best: Option<u64> = None;
    let mut consider = |node: &Path, limit: Option<u64>, usage: &str| {
        let found = limit
            .filter(|&limit| limit < UNLIMITED)
            .and_then(|limit| value(limit, read_int(&node.join(usage))));
        if let Some(v) = found {
            best = Some(best.map_or(v, |b| b.min(v)));
        }
    };
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(hierarchy), Some(controllers), Some(path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let relative = path.trim().trim_start_matches('/');
        let v2 = hierarchy == "0" && controllers.is_empty();
        if !v2 && !controllers.split(',').any(|c| c == "memory") {
            continue;
        }
        let top = if v2 {
            root.to_path_buf()
        } else {
            root.join("memory")
        };
        // A limit holds for everything below it, so every ancestor counts. (A container
        // sees its own group as the top, whatever path it is said to be at.)
        let own = top.join(relative);
        for node in own.ancestors().take_while(|node| node.starts_with(&top)) {
            if v2 {
                consider(node, read_int(&node.join("memory.max")), "memory.current");
                continue;
            }
            let limit = read_int(&node.join("memory.limit_in_bytes"));
            consider(node, limit, "memory.usage_in_bytes");
            // The limits above the top it sees, which it cannot read there.
            consider(node, hierarchical_limit(node), "memory.usage_in_bytes");
        }
    }
    best
}

/// The smallest limit of a cgroup v1 memory group and of those above it, as its
/// `memory.stat` says it.
fn hierarchical_limit(node: &Path) -> Option<u64> {
    let stat = std::fs::read_to_string(node.join("memory.stat")).ok()?;
    stat.lines()
        .find_map(|l| l.strip_prefix("hierarchical_memory_limit "))?
        .trim()
        .parse()
        .ok()
}

/// `min(MemAvailable, cgroup headroom)` over whichever can be read.
pub fn memory_headroom() -> Option<u64> {
    match (mem_available(), cgroup_headroom()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spool(dir: &Path, mb: u64, headroom: Option<u64>, free: u64) -> ArchiveSpool {
        ArchiveSpool::new(dir, mb).with_probes(move || headroom, move |_| Ok(free))
    }

    /// A finished archive of `size` bytes as the fetcher hands it over.
    fn archive(s: &ArchiveSpool, size: u64) -> FetchedArchive {
        let mut placement = s.place(size, true).unwrap();
        placement.write(&vec![7u8; size as usize]).unwrap();
        FetchedArchive::for_tests(placement, size)
    }

    #[test]
    fn take_kept_matches_url_size_and_etag() {
        let dir = tempfile::tempdir().unwrap();
        let s = spool(dir.path(), 0, None, 10 * GIB).keeping(2);
        let a = archive(&s, 10);
        let kept_path = a.path().to_path_buf();
        s.keep("/lib/A.cbz", "\"1-10\"".into(), a);
        assert_eq!(s.kept_count(), 1);
        assert!(
            s.take_kept("/lib/B.cbz", Some(10), Some("\"1-10\""))
                .is_none()
        );
        assert!(
            s.take_kept("/lib/A.cbz", Some(10), None).is_none(),
            "no ETag asked: nothing proves the copy is the library's file"
        );
        assert_eq!(s.kept_count(), 0, "an unproven copy is dropped");
        assert!(!kept_path.exists());

        s.keep("/lib/A.cbz", "\"1-10\"".into(), archive(&s, 10));
        let back = s
            .take_kept("/lib/A.cbz", Some(10), Some("\"1-10\""))
            .unwrap();
        assert_eq!(std::fs::read(back.path()).unwrap(), vec![7u8; 10]);
        assert_eq!(s.kept_count(), 0, "taken, not copied");

        s.keep("/lib/A.cbz", "\"1-10\"".into(), back);
        assert!(
            s.take_kept("/lib/A.cbz", Some(11), Some("\"1-10\""))
                .is_none()
        );
        s.keep("/lib/A.cbz", "\"1-10\"".into(), archive(&s, 10));
        assert!(
            s.take_kept("/lib/A.cbz", Some(10), Some("\"2-10\""))
                .is_none()
        );
        assert_eq!(s.kept_count(), 0, "a copy of another version is dropped");

        // At most `keep_max`, oldest out first; one copy per archive.
        s.keep("/lib/A.cbz", "\"a\"".into(), archive(&s, 10));
        s.keep("/lib/A.cbz", "\"a2\"".into(), archive(&s, 10));
        assert_eq!(s.kept_count(), 1);
        s.keep("/lib/B.cbz", "\"b\"".into(), archive(&s, 10));
        s.keep("/lib/C.cbz", "\"c\"".into(), archive(&s, 10));
        assert_eq!(s.kept_count(), 2);
        assert!(s.take_kept("/lib/A.cbz", None, Some("\"a2\"")).is_none());
        assert!(s.take_kept("/lib/C.cbz", None, Some("\"c\"")).is_some());
        s.clear_kept();
        assert_eq!(s.kept_count(), 0);
        assert_eq!(std::fs::read_dir(s.disk_dir()).unwrap().count(), 0);
    }

    /// Finding: a kept copy expired after 10 minutes while the library could keep its
    /// volume for hours (a storage hold). It now goes only when the library stops
    /// naming it.
    #[test]
    fn kept_archives_wait_until_the_library_lets_them_go() {
        let dir = tempfile::tempdir().unwrap();
        let s = spool(dir.path(), 0, None, 10 * GIB).keeping(4);
        s.keep("/lib/A.cbz", "\"a\"".into(), archive(&s, 10));
        s.keep("/lib/B.cbz", "\"b\"".into(), archive(&s, 10));
        s.retain_kept(&["/lib/A.cbz".into(), "/lib/B.cbz".into()]);
        assert_eq!(s.kept_count(), 2);
        s.retain_kept(&["/lib/B.cbz".into(), "/lib/C.cbz".into()]);
        assert_eq!(s.kept_count(), 1);
        assert!(s.take_kept("/lib/A.cbz", None, Some("\"a\"")).is_none());
        assert!(s.take_kept("/lib/B.cbz", None, Some("\"b\"")).is_some());
        assert_eq!(std::fs::read_dir(s.disk_dir()).unwrap().count(), 0);
    }

    #[test]
    fn kept_archives_give_way_to_new_placements() {
        let dir = tempfile::tempdir().unwrap();

        // A disk with room for one archive: the kept copy gives its room up.
        let free = Arc::new(Mutex::new(10 * GIB));
        let probe = free.clone();
        let s = ArchiveSpool::new(dir.path(), 0)
            .with_probes(|| None, move |_| Ok(*probe.lock()))
            .keeping(4);
        s.keep("/lib/A.cbz", "\"a\"".into(), archive(&s, 10));
        *free.lock() = DISK_MARGIN;
        // The probe cannot see the kept copy go, so the placement is still refused,
        // but only after the kept copy gave way.
        assert!(matches!(s.place(10, true), Err(SpoolError::NoRoom(_))));
        assert_eq!(s.kept_count(), 0);
        *free.lock() = 10 * GIB;

        if memfd_supported() {
            // Finding: a full RAM budget dropped a kept RAM copy so a new archive could
            // go to RAM instead of disk, trading a local write for the kept volume's
            // download. The new archive goes to disk; the copy stays.
            let s = spool(dir.path(), 1, Some(100 * GIB), 10 * GIB).keeping(4);
            let mut p = s.place(MIB, true).unwrap();
            assert_eq!(p.kind(), PlacementKind::Memory);
            p.write(b"x").unwrap();
            s.keep(
                "/lib/A.cbz",
                "\"a\"".into(),
                FetchedArchive::for_tests(p, 1),
            );
            assert_eq!(s.in_memory_bytes(), MIB);
            let next = s.place(MIB, true).unwrap();
            assert_eq!(next.kind(), PlacementKind::Disk);
            assert_eq!(s.kept_count(), 1);
            drop(next);

            // Finding: an archive larger than the whole budget dropped every kept RAM
            // copy, one per pass, before it went to disk anyway.
            let big = s.place(2 * MIB, true).unwrap();
            assert_eq!(big.kind(), PlacementKind::Disk);
            assert_eq!(s.kept_count(), 1);
            drop(big);

            // The machine short of memory (not the budget): the kept RAM copy goes.
            let headroom = Arc::new(Mutex::new(100 * GIB));
            let probe = headroom.clone();
            let s = ArchiveSpool::new(dir.path(), 4)
                .with_probes(move || Some(*probe.lock()), |_| Ok(10 * GIB))
                .keeping(4);
            let mut p = s.place(MIB, true).unwrap();
            assert_eq!(p.kind(), PlacementKind::Memory);
            p.write(b"x").unwrap();
            s.keep(
                "/lib/A.cbz",
                "\"a\"".into(),
                FetchedArchive::for_tests(p, 1),
            );
            *headroom.lock() = MEMORY_MARGIN;
            let next = s.place(MIB, true).unwrap();
            assert_eq!(next.kind(), PlacementKind::Disk);
            assert_eq!(s.kept_count(), 0, "the RAM copy gave its memory up");
        }
    }

    /// Finding: a new archive that could not go to RAM dropped a kept RAM copy to make
    /// room on disk, which frees none (that volume was then downloaded again), and a
    /// storage that could not be used at all dropped every kept copy for nothing.
    #[test]
    fn only_what_frees_the_room_gives_way() {
        if !memfd_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // None: the storage cannot be used (its free space cannot be read).
        let free: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(Some(10 * GIB)));
        let probe = free.clone();
        let s = ArchiveSpool::new(dir.path(), 1)
            .with_probes(
                || Some(100 * GIB),
                move |_| (*probe.lock()).ok_or_else(|| io::Error::other("gone")),
            )
            .keeping(4);
        let mut ram = s.place(MIB, true).unwrap();
        assert_eq!(ram.kind(), PlacementKind::Memory);
        ram.write(b"a").unwrap();
        s.keep(
            "/lib/A.cbz",
            "\"a\"".into(),
            FetchedArchive::for_tests(ram, 1),
        );
        let mut disk = s.place(MIB, false).unwrap();
        assert_eq!(disk.kind(), PlacementKind::Disk);
        disk.write(b"b").unwrap();
        s.keep(
            "/lib/B.cbz",
            "\"b\"".into(),
            FetchedArchive::for_tests(disk, 1),
        );

        // The storage is unusable: nothing a kept copy holds would help.
        *free.lock() = None;
        assert!(matches!(s.place(MIB, false), Err(SpoolError::NoRoom(_))));
        assert_eq!(s.kept_count(), 2, "no copy dropped for an unusable storage");

        // The disk is full and the new archive cannot go to RAM: only the disk copy
        // gives way (the probe cannot see it go, so the placement is still refused).
        *free.lock() = Some(DISK_MARGIN);
        assert!(matches!(s.place(MIB, false), Err(SpoolError::NoRoom(_))));
        assert_eq!(s.kept_count(), 1);
        assert!(s.take_kept("/lib/B.cbz", None, Some("\"b\"")).is_none());
        let a = s.take_kept("/lib/A.cbz", None, Some("\"a\"")).unwrap();
        s.keep("/lib/A.cbz", "\"a\"".into(), a);

        // It could go to RAM but the budget is full and the disk too: the RAM copy
        // gives its room up, and the archive goes to RAM.
        let placed = s.place(MIB, true).unwrap();
        assert_eq!(placed.kind(), PlacementKind::Memory);
        assert_eq!(s.kept_count(), 0);
    }

    /// The backstop: a copy the library never asked about again (a processor that got
    /// no further op) goes after [`KEPT_IDLE_LIMIT`].
    #[test]
    fn a_copy_nobody_asks_about_goes_after_the_idle_limit() {
        let dir = tempfile::tempdir().unwrap();
        let s = spool(dir.path(), 0, None, 10 * GIB).keeping(4);
        s.keep("/lib/A.cbz", "\"a\"".into(), archive(&s, 10));
        s.expire_kept_before(Instant::now() - KEPT_IDLE_LIMIT);
        assert_eq!(s.kept_count(), 1);
        s.expire_kept_before(Instant::now() + Duration::from_secs(1));
        assert_eq!(s.kept_count(), 0);
        assert_eq!(std::fs::read_dir(s.disk_dir()).unwrap().count(), 0);
        s.keep("/lib/A.cbz", "\"a\"".into(), archive(&s, 10));
        s.expire_idle_kept();
        assert_eq!(s.kept_count(), 1, "a fresh copy stays");
    }

    #[test]
    fn memory_within_budget_then_disk_then_no_room() {
        let dir = tempfile::tempdir().unwrap();
        let s = spool(dir.path(), 1, Some(100 * GIB), 10 * GIB);
        let mut a = s.place(MIB / 2, true).unwrap();
        if memfd_supported() {
            assert_eq!(a.kind(), PlacementKind::Memory);
            assert_eq!(s.in_memory_bytes(), MIB / 2);
        }
        // Over budget: disk.
        let b = s.place(MIB, true).unwrap();
        assert_eq!(b.kind(), PlacementKind::Disk);
        assert!(b.path().starts_with(s.disk_dir()));
        a.write(b"hello").unwrap();
        assert_eq!(std::fs::read(a.path()).unwrap(), b"hello");
        a.reset().unwrap();
        assert_eq!(std::fs::read(a.path()).unwrap(), b"");
        a.release();
        a.release();
        assert_eq!(s.in_memory_bytes(), 0);
        let named = b.path().to_path_buf();
        drop(b);
        assert!(!named.exists());

        let tight = spool(dir.path(), 0, None, DISK_MARGIN);
        match tight.place(10, true) {
            Err(SpoolError::NoRoom(msg)) => assert!(msg.contains("no room"), "{msg}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn memory_needs_machine_headroom() {
        let dir = tempfile::tempdir().unwrap();
        let s = spool(dir.path(), 2048, Some(GIB), 10 * GIB);
        assert_eq!(s.place(MIB, true).unwrap().kind(), PlacementKind::Disk);
    }

    #[test]
    fn sweep_empties_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let s = spool(dir.path(), 0, None, 10 * GIB);
        std::fs::create_dir_all(s.disk_dir().join("sub")).unwrap();
        std::fs::write(s.disk_dir().join("old.cbz"), b"x").unwrap();
        s.sweep();
        assert_eq!(std::fs::read_dir(s.disk_dir()).unwrap().count(), 0);
    }

    #[test]
    fn cgroup_v2_walks_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cg");
        let leaf = root.join("a/b");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join("memory.max"), "max\n").unwrap();
        std::fs::write(leaf.join("memory.current"), "10\n").unwrap();
        std::fs::write(root.join("a/memory.max"), "1000\n").unwrap();
        std::fs::write(root.join("a/memory.current"), "400\n").unwrap();
        let proc = dir.path().join("cgroup");
        std::fs::write(&proc, "0::/a/b\n").unwrap();
        assert_eq!(cgroup_headroom_at(&proc, &root), Some(600));
        assert_eq!(cgroup_limit_at(&proc, &root), Some(1000));
        std::fs::write(root.join("a/memory.max"), "max\n").unwrap();
        assert_eq!(cgroup_limit_at(&proc, &root), None, "no limit anywhere");
        let _ = memory_headroom();
    }

    /// Under cgroup v1 too the group a process is in may have no limit of its own while
    /// one above it has (a container started inside a limited one).
    #[test]
    fn cgroup_v1_walks_ancestors() {
        const NO_LIMIT: &str = "9223372036854771712\n";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cg");
        let group = |path: &str, limit: &str, usage: &str| {
            let node = root.join("memory").join(path);
            std::fs::create_dir_all(&node).unwrap();
            std::fs::write(node.join("memory.limit_in_bytes"), limit).unwrap();
            std::fs::write(node.join("memory.usage_in_bytes"), usage).unwrap();
            node
        };
        let leaf = group("a/b", NO_LIMIT, "10\n");
        group("a", "1000\n", "400\n");
        group("", NO_LIMIT, "5000\n");
        let proc = dir.path().join("cgroup");
        std::fs::write(&proc, "5:cpu,cpuacct:/x\n4:memory:/a/b\n").unwrap();
        assert_eq!(cgroup_limit_at(&proc, &root), Some(1000));
        assert_eq!(cgroup_headroom_at(&proc, &root), Some(600));
        // One above what the container sees: only its own `memory.stat` knows it.
        group("a", NO_LIMIT, "400\n");
        assert_eq!(cgroup_limit_at(&proc, &root), None);
        let stat = "cache 0\nhierarchical_memory_limit 700\nhierarchical_memsw_limit 900\n";
        std::fs::write(leaf.join("memory.stat"), stat).unwrap();
        assert_eq!(cgroup_limit_at(&proc, &root), Some(700));
        // A container's group is the top it sees, not the path it is said to be at.
        std::fs::write(&proc, "4:memory:/docker/0123abcd\n").unwrap();
        group("", "800\n", "300\n");
        assert_eq!(cgroup_limit_at(&proc, &root), Some(800));
    }
}
