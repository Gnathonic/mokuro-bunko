//! The process mount table: a path under a mounted store's root goes to that store.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use parking_lot::RwLock;

use crate::store::{Activity, LibraryStore};

struct Mount {
    id: u64,
    remote: bool,
    /// The root's bytes, for a cheap prefix test on every call.
    root: Vec<u8>,
    store: Arc<dyn LibraryStore>,
}

static MOUNTS: RwLock<Vec<Mount>> = RwLock::new(Vec::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);
static REMOTE_COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The store stays mounted while this lives.
#[must_use = "dropping the guard unmounts the store"]
pub struct MountGuard(u64);

impl Drop for MountGuard {
    fn drop(&mut self) {
        let mut m = MOUNTS.write();
        m.retain(|mount| mount.id != self.0);
        COUNT.store(m.len(), Ordering::Release);
        REMOTE_COUNT.store(m.iter().filter(|x| x.remote).count(), Ordering::Release);
    }
}

/// Whether any remote (`caps().remote == true`) store is currently mounted.
#[inline]
pub fn has_remote() -> bool {
    REMOTE_COUNT.load(Ordering::Acquire) != 0
}

/// Whether `p` is covered by a mounted remote store.
#[inline]
pub fn is_remote(p: &Path) -> bool {
    if !has_remote() {
        return false;
    }
    let bytes = path_bytes(p);
    let m = MOUNTS.read_recursive();
    m.iter()
        .filter(|mount| under(bytes, &mount.root))
        .max_by_key(|mount| mount.root.len())
        .is_some_and(|mount| mount.remote)
}

fn path_bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_encoded_bytes()
}

fn is_separator(b: u8) -> bool {
    b == b'/' || (cfg!(windows) && b == b'\\')
}

/// `p` is `root` or lies under it: a byte prefix that ends at a separator.
fn under(p: &[u8], root: &[u8]) -> bool {
    let root = match root.last() {
        Some(&last) if root.len() > 1 && is_separator(last) => &root[..root.len() - 1],
        _ => root,
    };
    p.len() >= root.len()
        && &p[..root.len()] == root
        && (p.len() == root.len()
            || root.last().is_some_and(|&b| is_separator(b))
            || is_separator(p[root.len()]))
}

/// Mount `store` at `store.root()`.
pub fn mount(store: Arc<dyn LibraryStore>) -> MountGuard {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let remote = store.caps().remote;
    let root = path_bytes(store.root()).to_vec();
    let mut m = MOUNTS.write();
    m.push(Mount {
        id,
        remote,
        root,
        store,
    });
    COUNT.store(m.len(), Ordering::Release);
    REMOTE_COUNT.store(m.iter().filter(|x| x.remote).count(), Ordering::Release);
    MountGuard(id)
}

/// Run `found` with the store whose root is the longest prefix of `p`, or `none`
/// when no remote store covers it (`LocalStore` forwards every fs op directly to
/// `std::fs`, so when no remote store is mounted we skip locking `MOUNTS`).
pub(crate) fn route<R>(
    p: &Path,
    found: impl FnOnce(&dyn LibraryStore) -> R,
    none: impl FnOnce() -> R,
) -> R {
    if !has_remote() {
        return none();
    }
    let bytes = path_bytes(p);
    let m = MOUNTS.read_recursive();
    match m
        .iter()
        .filter(|mount| under(bytes, &mount.root))
        .max_by_key(|mount| mount.root.len())
    {
        Some(mount) => found(mount.store.as_ref()),
        None => {
            drop(m);
            none()
        }
    }
}

/// The store whose root is the longest prefix of `p` (lexical, case-exact), if any.
pub fn store_for(p: &Path) -> Option<Arc<dyn LibraryStore>> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    let bytes = path_bytes(p);
    let m = MOUNTS.read_recursive();
    m.iter()
        .filter(|mount| under(bytes, &mount.root))
        .max_by_key(|mount| mount.root.len())
        .map(|mount| Arc::clone(&mount.store))
}

/// Tell the store that covers `p` (if any) that `why` keeps it busy
/// ([`LibraryStore::note_activity`]). No store covers it: nothing.
pub fn note_activity(p: &Path, why: Activity) {
    route(p, |s| s.note_activity(why), || ());
}

/// Have the store that covers `p` (if any) look for changes soon
/// ([`LibraryStore::look_again`]).
pub fn look_again(p: &Path) {
    route(p, |s| s.look_again(), || ());
}

/// What the store that covers `p` (if any) says is being moved ([`LibraryStore::moving`]).
/// Asked after the library was listed: what is listed no more is in here until its records
/// have followed.
pub fn moving(p: &Path) -> HashMap<PathBuf, PathBuf> {
    route(p, |s| s.moving(), HashMap::new)
}

/// The former names of what is [`moving`] and was in the folder `dir`, but for what has the
/// name `now` there.
pub fn moving_in(dir: &Path, now: &str) -> Vec<String> {
    let now = dir.join(now);
    let others = moving(dir).into_iter();
    let others = others.filter(|(from, to)| from.parent() == Some(dir) && *to != now);
    let names = others.filter_map(|(from, _)| from.file_name()?.to_str().map(str::to_string));
    names.collect()
}

/// Whether two handles are the same mounted store.
pub fn same_store(a: &Arc<dyn LibraryStore>, b: &Arc<dyn LibraryStore>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

#[cfg(test)]
mod tests {
    use super::under;

    #[test]
    fn prefix_must_end_at_a_separator() {
        assert!(under(b"/data/library", b"/data/library"));
        assert!(under(b"/data/library/a.cbz", b"/data/library"));
        assert!(under(b"/data/library/a.cbz", b"/data/library/"));
        assert!(!under(b"/data/library2/a.cbz", b"/data/library"));
        assert!(!under(b"/data/lib", b"/data/library"));
        assert!(under(b"/x", b"/"));
    }
}
