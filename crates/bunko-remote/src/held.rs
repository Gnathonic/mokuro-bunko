//! Removals of what no listing has shown, for the drivers that find changes by comparing
//! listings (WebDAV, a local folder).
//!
//! Such a driver reports as removed what its last snapshot holds and the listing does not.
//! A file Bunko wrote gets into the index at once and into the snapshot only with the next
//! listing: one that is gone again by then would never be missed. So the feed tells the
//! driver what the index holds ([`Backend::held`](crate::backend::Backend::held)), and
//! before the next comparison that goes into the snapshot, under a version no listing
//! gives:
//! - an entry the snapshot does not have, as never listed. The listing that shows it
//!   brings it as a change, as before; one that does not makes the driver ask for it, and
//!   it counts as removed only if it is gone. If it is there all the same (some servers
//!   hide names), the listing was not cut short for that;
//! - a file the snapshot has in another version, as changed.
//!
//! The other way round, what Bunko removed or moved away is gone from the index at once and
//! still in the snapshot. The driver is told of that too ([`Backend::removed`](crate::backend::Backend::removed)),
//! and whatever the snapshot has at or below it counts as changed: put back as it was, it
//! is brought again.

use std::collections::{BTreeMap, BTreeSet};

use parking_lot::Mutex;

use crate::backend::{Held, Pid};

/// pid → (version, is_dir).
pub(crate) type Entries = BTreeMap<Pid, (String, bool)>;

/// The version of an entry no listing has shown. No server and no filesystem gives one
/// that starts like it.
const NEVER: &str = "\0";
/// Before the version of an entry that changed since the listing.
const CHANGED: &str = "\0\0";

/// Is `version` that of an entry no listing has shown?
pub(crate) fn never_listed(version: &str) -> bool {
    version == NEVER
}

/// The entry `pid` of `entries` counts as changed since the listing.
pub(crate) fn outdate(entries: &mut Entries, pid: &str) {
    if let Some((v, _)) = entries.get_mut(pid)
        && !v.starts_with(NEVER)
    {
        v.insert_str(0, CHANGED);
    }
}

/// Everything of `entries` at or below the path `pid` counts as changed.
fn outdate_from(entries: &mut Entries, pid: &str) {
    outdate(entries, pid);
    let below = format!("{pid}/");
    let pids: Vec<Pid> = entries
        .range(below.clone()..)
        .map(|(p, _)| p)
        .take_while(|p| p.starts_with(&below))
        .cloned()
        .collect();
    for p in pids {
        outdate(entries, &p);
    }
}

/// What the driver was told since the last comparison.
#[derive(Default)]
pub(crate) struct Told {
    held: Mutex<BTreeMap<Pid, Held>>,
    removed: Mutex<BTreeSet<Pid>>,
}

impl Told {
    pub fn tell(&self, nodes: Vec<Held>) {
        self.held
            .lock()
            .extend(nodes.into_iter().map(|n| (n.pid.clone(), n)));
    }

    /// Bunko removed `pid` or moved it away, with everything below it.
    pub fn removed(&self, pid: &str) {
        self.removed.lock().insert(pid.to_string());
    }

    /// Take it into `base` (of what the index holds, only what `covers` says the listing
    /// would show) and return what Bunko removed and what `base` did not have, or had in
    /// another version. A folder it has stays as it is: a write in a folder may change its
    /// version.
    pub fn take_into(&self, base: &mut Entries, covers: impl Fn(&str) -> bool) -> Vec<Pid> {
        let mut news = Vec::new();
        for (pid, n) in std::mem::take(&mut *self.held.lock()) {
            if !covers(&pid) {
                continue;
            }
            match base.get_mut(&pid) {
                None => {
                    base.insert(pid.clone(), (NEVER.to_string(), n.is_dir));
                }
                Some((v, is_dir)) => {
                    if *is_dir == n.is_dir && (n.is_dir || *v == n.version) {
                        continue;
                    }
                    *is_dir = n.is_dir;
                    outdate(base, &pid);
                }
            }
            news.push(pid);
        }
        for pid in std::mem::take(&mut *self.removed.lock()) {
            outdate_from(base, &pid);
            news.push(pid);
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(pid: &str, version: &str, is_dir: bool) -> Held {
        Held {
            pid: pid.into(),
            version: version.into(),
            is_dir,
        }
    }

    #[test]
    fn what_is_told_goes_into_the_snapshot_once() {
        let mut base = Entries::new();
        for (pid, v, d) in [
            ("", "r1", true),
            ("S", "d1", true),
            ("S/same", "v1", false),
            ("S/changed", "v1", false),
        ] {
            base.insert(pid.into(), (v.into(), d));
        }
        let told = Told::default();
        told.tell(vec![
            held("S", "d2", true),
            held("S/same", "v1", false),
            held("S/changed", "v2", false),
            held("S/new", "v1", false),
            held("T", "d1", true),
            held("elsewhere/x", "v1", false),
        ]);
        let news = told.take_into(&mut base, |p| !p.starts_with("elsewhere"));
        assert_eq!(news, ["S/changed", "S/new", "T"]);
        let version = |b: &Entries, p: &str| b.get(p).map(|e| e.0.clone());
        assert_eq!(version(&base, "S").unwrap(), "d1");
        assert_eq!(version(&base, "S/same").unwrap(), "v1");
        assert_eq!(version(&base, "S/changed").unwrap(), "\0\0v1");
        assert!(never_listed(&version(&base, "S/new").unwrap()));
        assert!(never_listed(&version(&base, "T").unwrap()));
        assert!(!never_listed(&version(&base, "S/changed").unwrap()));
        assert_eq!(version(&base, "elsewhere/x"), None);
        // Told again, it says nothing else; and nothing is told twice.
        told.tell(vec![
            held("S/changed", "v2", false),
            held("S/new", "v1", false),
        ]);
        let before = base.clone();
        told.take_into(&mut base, |_| true);
        assert_eq!(base, before);
        assert!(told.take_into(&mut base, |_| true).is_empty());
        // A snapshot is kept as JSON.
        let kept: Entries = serde_json::from_str(&serde_json::to_string(&base).unwrap()).unwrap();
        assert_eq!(kept, base);
    }

    /// What Bunko removed counts as changed with everything below it, and what no listing
    /// has shown goes on counting as that.
    #[test]
    fn what_bunko_removed_is_outdated_with_all_below_it() {
        let mut base = Entries::new();
        for (pid, d) in [
            ("S", true),
            ("S 2/a", false),
            ("S/a", false),
            ("S/b/c", false),
        ] {
            base.insert(pid.into(), ("v1".into(), d));
        }
        let told = Told::default();
        told.tell(vec![held("S/new", "v1", false)]);
        told.removed("S");
        assert_eq!(told.take_into(&mut base, |_| true), ["S/new", "S"]);
        for pid in ["S", "S/a", "S/b/c"] {
            assert_eq!(base[pid].0, "\0\0v1", "{pid}");
        }
        assert!(never_listed(&base["S/new"].0));
        assert_eq!(base["S 2/a"].0, "v1");
        assert!(told.take_into(&mut base, |_| true).is_empty());
    }
}
