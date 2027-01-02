//! Per-path write locks (0.5.2 batch 5 `_PathWriteLocks`, spec §8.7).
//!
//! Asking for a lock never blocks: a PUT that finds its path (or an ancestor or
//! descendant of it) held fails at once with 423. Only while another request is making a series
//! folder it waits for that, and asks once more. A DELETE, MKCOL, COPY or MOVE asks
//! again for a while first ([`PathWriteLocks::wait`]): Bunko's own writers hold a
//! volume's names for a moment only. Keys are the folded components of the
//! resolved path (the one filename fold, `bunko_core::names::fold_name`), so `Series/Vol.CBZ`
//! conflicts with `series/vol.cbz`, and a decomposed spelling with the composed one: one
//! name is one entry on every host. Reads never take these locks: they see the old file until the atomic
//! rename.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

type Key = Vec<String>;

/// How long a request waits for the locks of another write, all its waits together.
const WAIT: Duration = Duration::from_secs(5);
/// How often it asks again meanwhile.
const ASK_AGAIN: Duration = Duration::from_millis(50);

#[derive(Debug, Default, Clone)]
pub struct PathWriteLocks {
    held: Arc<Mutex<Vec<Key>>>,
    waits: Arc<Waits>,
}

#[derive(Debug)]
struct Waits {
    limit: Mutex<Duration>,
    waiting: AtomicUsize,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            limit: Mutex::new(WAIT),
            waiting: AtomicUsize::new(0),
        }
    }
}

/// Counts one waiting request while it lives.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The locks of one operation, read from the disk once ([`resolved`]).
#[derive(Debug, Clone)]
pub(crate) struct LockKeys(Vec<Key>);

impl LockKeys {
    pub(crate) fn of(paths: &[&Path]) -> Self {
        let mut keys: Vec<Key> = paths.iter().map(|p| key_of(p)).collect();
        keys.sort();
        // A rename that only changes case names one entry twice, and the keys are
        // case-folded: lock it once, or it conflicts with itself (0.5.2 answered 423;
        // 0.5.3 `_try_acquire_all`).
        keys.dedup();
        Self(keys)
    }

    /// Two of them conflict with each other (a MOVE onto its own ancestor): nobody ever
    /// gets them all (0.5.2 failed it too).
    fn clash(&self) -> bool {
        (1..self.0.len()).any(|i| self.0[..i].iter().any(|k| conflicts(k, &self.0[i])))
    }
}

/// Holds the locks of one operation; released on drop.
#[derive(Debug)]
pub struct WriteLockGuard {
    locks: PathWriteLocks,
    keys: Vec<Key>,
}

impl WriteLockGuard {
    pub(crate) fn is_of(&self, keys: &LockKeys) -> bool {
        self.keys == keys.0
    }
}

impl Drop for WriteLockGuard {
    fn drop(&mut self) {
        let mut held = self.locks.held.lock();
        for key in &self.keys {
            if let Some(pos) = held.iter().position(|k| k == key) {
                held.swap_remove(pos);
            }
        }
    }
}

fn key_of(path: &Path) -> Key {
    resolved(path)
        .components()
        .map(|c| crate::fold_name(&c.as_os_str().to_string_lossy()))
        .collect()
}

/// `path` with its deepest existing ancestor resolved (symlinks, `/var` vs
/// `/private/var` on macOS, a storage path under a symlinked mount), so every writer's
/// spelling of one file is one key: the DAV layer resolves its roots, other writers (an
/// OCR install, an upgrade swap) name the configured path. The last component is kept
/// as given: a symlink there is the entry a write replaces. A path with no existing
/// ancestor is kept whole.
fn resolved(path: &Path) -> PathBuf {
    let Some(name) = path.file_name() else {
        return path.to_path_buf();
    };
    let mut tail = vec![name.to_os_string()];
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d.as_os_str().is_empty() {
            break;
        }
        if let Ok(real) = bunko_store::fs::canonicalize(d) {
            let mut out = real;
            out.extend(tail.iter().rev());
            return out;
        }
        match d.file_name() {
            Some(n) => tail.push(n.to_os_string()),
            None => break,
        }
        dir = d.parent();
    }
    path.to_path_buf()
}

fn conflicts(a: &Key, b: &Key) -> bool {
    let n = a.len().min(b.len());
    a[..n] == b[..n]
}

impl PathWriteLocks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquire `path`, or `None` when it conflicts with a held lock.
    pub fn try_lock(&self, path: &Path) -> Option<WriteLockGuard> {
        self.try_lock_all(&[path])
    }

    /// Acquire every path or none (deterministic order, as 0.5.2 `_try_acquire_all`).
    pub fn try_lock_all(&self, paths: &[&Path]) -> Option<WriteLockGuard> {
        self.try_keys(&LockKeys::of(paths))
    }

    pub(crate) fn try_keys(&self, keys: &LockKeys) -> Option<WriteLockGuard> {
        let mut held = self.held.lock();
        if keys.clash() || keys.0.iter().any(|k| held.iter().any(|h| conflicts(h, k))) {
            return None;
        }
        held.extend(keys.0.iter().cloned());
        drop(held);
        Some(WriteLockGuard {
            locks: self.clone(),
            keys: keys.0.clone(),
        })
    }

    /// Ask for `keys` again until the time to wait, counted from `since`, is over; `None`
    /// when another write holds one of them all along. Nothing is held meanwhile, no lock
    /// and no thread, and dropping the future ends the wait.
    pub(crate) async fn wait(&self, keys: &LockKeys, since: Instant) -> Option<WriteLockGuard> {
        let _waiting = Waiting::new(&self.waits.waiting);
        while !keys.clash() {
            let limit = *self.waits.limit.lock();
            let left = limit
                .checked_sub(since.elapsed())
                .filter(|d| !d.is_zero())?;
            tokio::time::sleep(left.min(ASK_AGAIN)).await;
            if let Some(guard) = self.try_keys(keys) {
                return Some(guard);
            }
        }
        None
    }

    /// How long a request waits for its locks, all its waits together (tests).
    pub fn set_wait(&self, limit: Duration) {
        *self.waits.limit.lock() = limit;
    }

    /// Number of requests waiting for a lock (tests).
    pub fn waiting_count(&self) -> usize {
        self.waits.waiting.load(Ordering::SeqCst)
    }

    /// Number of held locks (tests).
    pub fn held_count(&self) -> usize {
        self.held.lock().len()
    }
}

/// One reading-history writer per account at a time. A history PUT measures the
/// account's tree to know the room it has left, so another PUT of the same account
/// must not measure until the first has landed: two files written side by side would
/// each fit in that room and together overrun the cap. Waits, unlike for its path lock:
/// the reader writes its history one file after another, and a second device of the
/// same account only queues behind the first.
#[derive(Debug, Default, Clone)]
pub struct AccountWriteLocks {
    held: Arc<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>,
}

/// Holds an account's history; released (and forgotten when nobody waits) on drop.
#[derive(Debug)]
pub struct AccountWriteGuard {
    locks: AccountWriteLocks,
    key: PathBuf,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for AccountWriteGuard {
    fn drop(&mut self) {
        let mut held = self.locks.held.lock();
        self.guard.take();
        // Only the map's own handle left: nobody holds or waits for this account.
        if held
            .get(&self.key)
            .is_some_and(|m| Arc::strong_count(m) == 1)
        {
            held.remove(&self.key);
        }
    }
}

impl AccountWriteLocks {
    /// Wait for the account whose per-user tree is `base`.
    pub async fn lock(&self, base: PathBuf) -> AccountWriteGuard {
        let mutex = self.held.lock().entry(base.clone()).or_default().clone();
        let guard = mutex.lock_owned().await;
        AccountWriteGuard {
            locks: self.clone(),
            key: base,
            guard: Some(guard),
        }
    }

    /// Number of accounts held or waited for (tests).
    pub fn held_count(&self) -> usize {
        self.held.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_account_lock_waits_and_is_forgotten_when_free() {
        let locks = AccountWriteLocks::default();
        let reader = PathBuf::from("/users/reader");
        let first = locks.lock(reader.clone()).await;
        let other = locks.lock(PathBuf::from("/users/other")).await;
        let second = tokio::spawn({
            let locks = locks.clone();
            let reader = reader.clone();
            async move { locks.lock(reader).await }
        });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        drop(other);
        assert_eq!(locks.held_count(), 1);
        drop(first);
        let second = second.await.unwrap();
        assert_eq!(locks.held_count(), 1);
        drop(second);
        assert_eq!(locks.held_count(), 0);
    }

    #[test]
    fn same_ancestor_descendant_and_case() {
        let locks = PathWriteLocks::new();
        let a = PathBuf::from("/lib/Series/Vol.cbz");
        let g = locks.try_lock(&a).unwrap();
        assert!(locks.try_lock(&a).is_none());
        assert!(locks.try_lock(Path::new("/lib/series/vol.CBZ")).is_none());
        assert!(locks.try_lock(Path::new("/lib/Series")).is_none());
        assert!(locks.try_lock(Path::new("/lib/Other/Vol.cbz")).is_some());
        drop(g);
        let folder = locks.try_lock(Path::new("/lib/Series")).unwrap();
        assert!(locks.try_lock(&a).is_none());
        drop(folder);
        assert!(locks.try_lock(&a).is_some());
        assert_eq!(locks.held_count(), 0);
    }

    #[test]
    fn a_decomposed_spelling_is_the_same_lock() {
        let locks = PathWriteLocks::new();
        let _g = locks
            .try_lock(Path::new("/lib/Pok\u{e9}mon/v.cbz"))
            .unwrap();
        assert!(
            locks
                .try_lock(Path::new("/lib/POKE\u{301}MON/V.cbz"))
                .is_none()
        );
    }

    #[test]
    fn a_case_only_rename_locks_its_entry_once() {
        let locks = PathWriteLocks::new();
        let both = locks
            .try_lock_all(&[Path::new("/lib/kingdom"), Path::new("/lib/Kingdom")])
            .expect("a case-only rename does not conflict with itself");
        assert_eq!(locks.held_count(), 1);
        assert!(locks.try_lock(Path::new("/lib/KINGDOM/v.cbz")).is_none());
        drop(both);
        assert_eq!(locks.held_count(), 0);
        // An ancestor and its descendant in one operation still conflict.
        assert!(
            locks
                .try_lock_all(&[Path::new("/lib/a"), Path::new("/lib/A/b")])
                .is_none()
        );
    }

    #[test]
    fn two_spellings_through_a_symlinked_folder_are_one_lock() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        bunko_store::fs::create_dir_all(real.join("Series")).unwrap();
        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(not(unix))]
        return;
        let locks = PathWriteLocks::new();
        let _g = locks
            .try_lock(&real.join("Series/Vol 1.mokuro"))
            .expect("free");
        assert!(
            locks.try_lock(&link.join("Series/Vol 1.mokuro")).is_none(),
            "the same file through the symlinked folder"
        );
        let _new = locks
            .try_lock(&real.join("Series/New/Vol 2.mokuro"))
            .expect("free");
        assert!(
            locks
                .try_lock(&link.join("Series/New/Vol 2.mokuro"))
                .is_none(),
            "a path that does not exist yet still resolves its existing ancestor"
        );
        assert!(locks.try_lock(&link.join("Other/Vol 1.mokuro")).is_some());
    }

    #[test]
    fn all_or_none() {
        let locks = PathWriteLocks::new();
        let _held = locks.try_lock(Path::new("/lib/b")).unwrap();
        assert!(
            locks
                .try_lock_all(&[Path::new("/lib/a"), Path::new("/lib/b")])
                .is_none()
        );
        assert_eq!(locks.held_count(), 1);
        let both = locks
            .try_lock_all(&[Path::new("/lib/a"), Path::new("/lib/c")])
            .unwrap();
        assert_eq!(locks.held_count(), 3);
        drop(both);
        assert_eq!(locks.held_count(), 1);
    }
}
