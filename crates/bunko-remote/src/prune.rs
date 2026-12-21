//! What the store lets go of while it runs: spooled archives of files that are gone, and
//! the rows of `state.sqlite` nothing can need any more. The outbox's own rows settle in
//! `outbox.rs` (`settle_committed`).
//!
//! **Spool.** A spooled archive is found by the version the index holds, so one of a
//! version it no longer holds (the file was deleted, replaced or, with path ids, moved, or
//! its folder was deleted) can never be opened again. It goes as soon as nothing has it
//! open.
//!
//! **Rows**, at the first moment the feed has caught up after a start and then every
//! `prune_every`:
//!
//! - `ledger`: a row answers for one version of one file: that Bunko wrote it (it may be
//!   replaced or deleted for good), or that a change the feed brings is Bunko's own. The
//!   first is asked of the version the library holds, or of the base of a write; the
//!   second of what the feed has yet to deliver. So a row goes when every look for
//!   `prune_after` (a day) found that the index holds another version of the file or none
//!   and that no op of the outbox names the file or the version: long enough for any write
//!   under way in the server that still has the version as its base. The day counts from
//!   the first such look, not from the row's age, and starts over when the version is back
//!   (the `absent` table). While the index may be incomplete (a full sync, removals on
//!   hold, an outage) there is no look.
//! - `node` (in `index.sqlite`): a folder's removal leaves the rows of what was in it,
//!   without a place in the tree, for a folder that is told of after its files. A row
//!   still without its folder at the second look in a row, with at least one more round of
//!   the feed between them, goes. A folder that comes back is listed with its files.
//! - `conflict`: everything that reads conflicts reads the unresolved ones, so a resolved
//!   row goes (all but the newest, so that an id is never given out twice). An unresolved
//!   one is the only report of what happened and stays.
//! - `outbox`: how an op leaves is `outbox::exit`'s to say. What is looked for here is the
//!   two kinds that stay after their run: a refused cover or compiled file whose folder is
//!   gone at two looks in a row, and a `series.json` that gave up once its report is
//!   settled.
//! - `submission`: an answered row speaks for one version of one `series.json`: whether a
//!   compile may be written over it. It goes as a `ledger` row does, once its bytes went.
//!
//! **Files.** Only what this store is known to have made and to need no more: the exact
//! name it gives such a file, in the folder it makes it in, a plain file and never through
//! a link. Anything else in its folders stays.
//!
//! - `submissions/<id>.json`: the version of a `series.json` a reader wrote. It goes when it
//!   was merged, or refused and the admin has dismissed the report: until then this may be
//!   the only copy ([`StateDb::submission_bytes_done`](crate::state::StateDb)).
//! - `outbox/<id>`: a number the store gave out and no row names, not even one this build
//!   cannot read ([`Core::strays`]): what could not be deleted with its op, or a write that
//!   was never recorded and so never taken. At the start, and at the second look.
//! - Half-written files (`lease/`, `submissions/<id>.part`), at a start, and blobs of the
//!   small-file cache without a row, once after a start: [`STRAY_AFTER`] old at least.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::backend::{Backend, Pid};
use crate::cache::now_ms;
use crate::feed::EngineState;
use crate::index::Index;
use crate::outbox::{Exit, Op, exit};
use crate::store::Core;

/// Rows looked at under one hold of the index lock.
const BATCH: usize = 256;

/// The defaults of `prune_every` and `prune_after`.
pub(crate) const PRUNE_EVERY: Duration = Duration::from_secs(3600);
pub(crate) const PRUNE_AFTER: Duration = Duration::from_secs(24 * 3600);

/// How old a file must be to be what a stop left, not one on its way in.
pub(crate) const STRAY_AFTER: Duration = Duration::from_secs(3600);

/// Where the outbox worker's housekeeping stands.
#[derive(Default)]
pub(crate) struct Pruned {
    /// The index's change count at the last look at the spool.
    spool_at: Option<u64>,
    rows_at: Option<tokio::time::Instant>,
    /// The nodes without a folder at the last look, and the feed's rounds by then.
    stranded: (HashSet<Pid>, u64),
    /// The refused ops without a folder at the last look.
    homeless: HashSet<u64>,
    /// The outbox files without an op at the last look.
    strays: HashSet<OsString>,
    /// How many of the blob cache's folders were looked at since the start.
    blob_dirs: u16,
}

/// How often the housekeeping came round, and how often it looked at the rows (tests wait
/// for these).
#[derive(Default)]
pub(crate) struct Looks {
    pub rounds: AtomicU64,
    pub rows: AtomicU64,
}

/// `path` is a plain file (no link) that has not changed for [`STRAY_AFTER`].
pub(crate) fn old_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.is_file()
            && m.modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= STRAY_AFTER)
    })
}

/// `s` is a number as `to_string` writes it.
pub(crate) fn number(s: &str) -> Option<u64> {
    s.parse::<u64>().ok().filter(|n| n.to_string() == s)
}

/// A marker on its way to the provider: `marker-<boot id>-<n>.json.tmp` (status.rs).
fn is_marker(name: &str) -> bool {
    name.strip_prefix("marker-")
        .and_then(|n| n.strip_suffix(".json.tmp"))
        .and_then(|n| n.rsplit_once('-'))
        .is_some_and(|(boot, n)| {
            boot.len() == 16
                && boot.bytes().all(|b| b.is_ascii_alphanumeric())
                && number(n).is_some()
        })
}

/// Remove what a stop left of files that were being written: nothing resumes them. Only
/// before the store writes any.
pub(crate) fn sweep_unfinished(dir: &Path) {
    let sweep = |sub: &str, ours: fn(&str) -> bool| {
        for f in std::fs::read_dir(dir.join(sub))
            .into_iter()
            .flatten()
            .flatten()
        {
            if f.file_name().to_str().is_some_and(ours) && old_file(&f.path()) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    };
    sweep("lease", is_marker);
    sweep("submissions", |n| {
        n.strip_suffix(".part").and_then(number).is_some()
    });
}

/// `(pid, cver)`.
type Version = (Pid, String);

impl<B: Backend> Core<B> {
    /// One look, between two ops of the worker.
    pub(crate) fn prune(&self, at: &mut Pruned) {
        self.prune_spool(at);
        let due = at.rows_at.is_none_or(|t| t.elapsed() >= self.prune_every);
        if due && self.feed_caught_up() {
            at.rows_at = Some(tokio::time::Instant::now());
            self.prune_stranded(&mut at.stranded);
            self.prune_rows(&mut at.homeless);
            self.prune_strays(&mut at.strays);
            self.looks.rows.fetch_add(1, Ordering::AcqRel);
        }
        // One folder a round: the worker is never held up for long.
        if let Ok(n) = u8::try_from(at.blob_dirs) {
            self.blobs.sweep_strays(n);
            at.blob_dirs += 1;
        }
        self.looks.rounds.fetch_add(1, Ordering::AcqRel);
    }

    fn prune_stranded(&self, last: &mut (HashSet<Pid>, u64)) {
        // Read before the rows: a round that ends in between counts for the next look.
        let rounds = self.feed.rounds();
        let idx = self.index.lock();
        let Ok(mut now) = idx.stranded() else { return };
        // Fewer rounds: a full sync began since.
        if rounds > last.1 {
            let both: HashSet<Pid> = now.intersection(&last.0).cloned().collect();
            if !both.is_empty() && idx.forget_stranded(&both).is_ok() {
                tracing::debug!(
                    rows = both.len(),
                    "index: forgot what was in deleted folders"
                );
                now.retain(|p| !both.contains(p));
            }
            *last = (now, rounds);
        } else if rounds < last.1 {
            *last = (now, rounds);
        }
    }

    /// The index is the library as the provider has it, as far as the feed can tell.
    fn feed_caught_up(&self) -> bool {
        self.feed.rounds() > 0
            && self.feed.state() == EngineState::Steady
            && self.gov.health().is_none()
            && !self.crashed.load(Ordering::Acquire)
    }

    fn prune_spool(&self, at: &mut Pruned) {
        let now = self.index.lock().conn().total_changes();
        if at.spool_at == Some(now) {
            return;
        }
        let left = self.spool.evict_gone(|pid, cver| {
            // A read that failed says nothing: the archive stays.
            self.index
                .lock()
                .placed_version(pid)
                .is_ok_and(|v| v.as_deref() != Some(cver))
        });
        // One still open is looked at again until it is closed.
        at.spool_at = (!left).then_some(now);
    }

    /// The rows and files the module docs name.
    fn prune_rows(&self, homeless: &mut HashSet<u64>) {
        let cutoff = now_ms() - i64::try_from(self.prune_after.as_millis()).unwrap_or(i64::MAX);
        let ledger = self.prune_ledger(cutoff);
        let conflicts = self.state.conflicts_prune();
        let ops = self.prune_ops(homeless);
        let files = self.prune_submission_files();
        let subs = self.prune_submissions(cutoff);
        self.state.absent_prune();
        if ledger + conflicts + ops + subs + files > 0 {
            tracing::debug!(ledger, conflicts, ops, subs, files, "state: pruned");
        }
    }

    /// The files and versions the outbox's ops name.
    fn named_by_ops(&self) -> (HashSet<Pid>, HashSet<String>) {
        let (mut pids, mut bases) = (HashSet::new(), HashSet::new());
        for o in self.ops.lock().values() {
            pids.extend(
                [&o.result_pid, &o.target_pid, &o.superseded_pid]
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            if let bunko_store::Mode::Replace { base: Some(b) } = &o.mode {
                bases.insert(b.as_str().to_string());
            }
        }
        (pids, bases)
    }

    /// Of `rows`, the versions that have been gone from the library at every look since
    /// `cutoff`. The caller holds the index lock over this and its delete: no page brings
    /// a version back in between.
    fn long_gone(&self, idx: &Index, rows: &[Version], cutoff: i64) -> Vec<Version> {
        let (pids, bases) = self.named_by_ops();
        let (mut gone, mut here) = (Vec::new(), Vec::new());
        for k in rows {
            if pids.contains(&k.0) || bases.contains(&k.1) {
                here.push(k.clone());
                continue;
            }
            match idx.version_of(&k.0) {
                Ok(v) if v.as_deref() == Some(k.1.as_str()) => here.push(k.clone()),
                Ok(_) => gone.push(k.clone()),
                // A read that failed says nothing.
                Err(_) => {}
            }
        }
        self.state.absent(&gone, &here, cutoff)
    }

    fn prune_ledger(&self, cutoff: i64) -> usize {
        let (mut after, mut gone) = (0, 0);
        loop {
            let idx = self.index.lock();
            let page = self.state.ledger_page(after, BATCH);
            let Some(last) = page.last().map(|r| r.0) else {
                return gone;
            };
            after = last;
            let rows: Vec<Version> = page.into_iter().map(|r| r.1).collect();
            let dead = self.long_gone(&idx, &rows, cutoff);
            gone += self.state.ledger_forget(&dead, cutoff);
        }
    }

    /// The ops that stay after their run and wait for nothing any more ([`exit`]).
    fn prune_ops(&self, homeless: &mut HashSet<u64>) -> usize {
        let stay: Vec<Op> = self
            .ops
            .lock()
            .values()
            .filter(|o| matches!(exit(o), Exit::Refused | Exit::Race))
            .cloned()
            .collect();
        let mut gone = 0;
        let last = std::mem::take(homeless);
        for op in stay {
            if exit(&op) == Exit::Race {
                if !self.race_open(&op) {
                    self.drop_op(&op, false);
                    gone += 1;
                }
            } else if self.parent_pid_of(&op.dest).is_none() {
                if last.contains(&op.id) {
                    gone += self.drop_refused(|o| o.id == op.id);
                } else {
                    homeless.insert(op.id);
                }
            }
        }
        gone
    }

    fn prune_strays(&self, last: &mut HashSet<OsString>) {
        // A file is there for a moment before its op is: only one seen twice.
        *last = self
            .strays()
            .into_iter()
            .filter(|n| {
                !(last.contains(n) && std::fs::remove_file(self.outbox_dir().join(n)).is_ok())
            })
            .collect();
    }

    fn prune_submissions(&self, cutoff: i64) -> usize {
        let idx = self.index.lock();
        let rows = self.state.submissions_answered();
        let keys: Vec<Version> = rows.iter().map(|r| r.1.clone()).collect();
        let dead: HashSet<Version> = self.long_gone(&idx, &keys, cutoff).into_iter().collect();
        let mut gone = 0;
        for (id, key) in rows {
            // The row is what says the bytes have served, so it goes after them.
            if dead.contains(&key) && !self.submission_file(id).exists() {
                self.state.submission_delete(id);
                gone += 1;
            }
        }
        gone
    }

    /// The kept bytes of submissions that have served.
    fn prune_submission_files(&self) -> usize {
        let Ok(dir) = std::fs::read_dir(self.dir.join("submissions")) else {
            return 0;
        };
        let mut gone = 0;
        for f in dir.flatten() {
            let id = f
                .file_name()
                .to_str()
                .and_then(|n| number(n.strip_suffix(".json")?))
                .and_then(|n| i64::try_from(n).ok());
            if f.file_type().is_ok_and(|t| t.is_file())
                && id.is_some_and(|id| self.state.submission_bytes_done(id))
                && std::fs::remove_file(f.path()).is_ok()
            {
                gone += 1;
            }
        }
        gone
    }
}
