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
//!   second of what the feed has yet to deliver. So a row goes when the index holds
//!   another version of the file or none, no op of the outbox names the file or the
//!   version, the feed has caught up since the store opened, and it is older than
//!   `prune_after` (a day): long enough for any write under way in the server that still
//!   has the version as its base. While the index may be incomplete (a full sync, removals
//!   on hold, an outage) nothing is pruned.
//! - `node` (in `index.sqlite`): a folder's removal leaves the rows of what was in it,
//!   without a place in the tree, for a folder that is told of after its files. A row
//!   still without its folder at the second look in a row, with at least one more round of
//!   the feed between them, goes. A folder that comes back is listed with its files.
//! - `conflict`: everything that reads conflicts reads the unresolved ones, so a resolved
//!   row goes (all but the newest, so that an id is never given out twice). An unresolved
//!   one is the only report of what happened and stays.
//! - `outbox`: how an op leaves is `outbox::exit`'s to say. What is looked for here is the
//!   two kinds that stay after their run: a refused cover or compiled file whose folder is
//!   gone, and a `series.json` that gave up once its report is settled. A file in `outbox/`
//!   without a row (it could not be deleted with its op) goes at the second look.
//! - `submission`: an answered row speaks for one version of one `series.json`: whether a
//!   compile may be written over it. It goes as a `ledger` row does, unless a report of the
//!   file is unsettled.
//! - `submissions/<id>.json`: the bytes are kept until the server has answered.
//!
//! **Files without a row**, once after a start: blobs of the small-file cache that a stop
//! left between the file and its row.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::backend::{Backend, Pid};
use crate::cache::now_ms;
use crate::feed::EngineState;
use crate::outbox::{Exit, Op, exit};
use crate::state::ConflictRow;
use crate::store::Core;

/// Rows looked at under one hold of the index lock.
const BATCH: usize = 256;

/// The defaults of `prune_every` and `prune_after`.
pub(crate) const PRUNE_EVERY: Duration = Duration::from_secs(3600);
pub(crate) const PRUNE_AFTER: Duration = Duration::from_secs(24 * 3600);

/// Where the outbox worker's housekeeping stands.
#[derive(Default)]
pub(crate) struct Pruned {
    /// The index's change count at the last look at the spool.
    spool_at: Option<u64>,
    rows_at: Option<tokio::time::Instant>,
    /// The nodes without a folder at the last look, and the feed's rounds by then.
    stranded: (HashSet<Pid>, u64),
    /// The outbox files without an op at the last look.
    strays: HashSet<OsString>,
    blobs_swept: bool,
}

/// Remove what a stop left of files that were being written: nothing resumes them. Only
/// before the store writes any.
pub(crate) fn sweep_unfinished(dir: &Path) {
    for (sub, part) in [("lease", false), ("submissions", true)] {
        let Ok(files) = std::fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for f in files.flatten() {
            let path = f.path();
            if (!part || path.extension().is_some_and(|e| e == "part")) && path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl<B: Backend> Core<B> {
    /// One look, between two ops of the worker.
    pub(crate) fn prune(&self, at: &mut Pruned) {
        self.prune_spool(at);
        let due = at.rows_at.is_none_or(|t| t.elapsed() >= self.prune_every);
        if due && self.feed_caught_up() {
            at.rows_at = Some(tokio::time::Instant::now());
            self.prune_stranded(&mut at.stranded);
            self.prune_rows();
            self.prune_strays(&mut at.strays);
            if !std::mem::replace(&mut at.blobs_swept, true) {
                self.blobs.sweep_strays();
            }
        }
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
    pub(crate) fn prune_rows(&self) {
        let cutoff = now_ms() - i64::try_from(self.prune_after.as_millis()).unwrap_or(i64::MAX);
        let ledger = self.prune_ledger(cutoff);
        let conflicts = self.state.conflicts_prune();
        let ops = self.prune_ops();
        let subs = self.prune_submissions(cutoff);
        let files = self.prune_submission_files();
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

    fn prune_ledger(&self, cutoff: i64) -> usize {
        let (pids, bases) = self.named_by_ops();
        let (mut after, mut gone) = (0, 0);
        loop {
            // The index lock over the look and the delete: no page brings a version back
            // in between.
            let idx = self.index.lock();
            let rows = self.state.ledger_older(cutoff, after, BATCH);
            let Some(last) = rows.last().map(|r| r.0) else {
                return gone;
            };
            after = last;
            let dead: Vec<(String, String)> = rows
                .into_iter()
                .filter(|(_, pid, cver)| {
                    !pids.contains(pid)
                        && !bases.contains(cver)
                        && idx
                            .version_of(pid)
                            .is_ok_and(|v| v.as_deref() != Some(cver.as_str()))
                })
                .map(|(_, pid, cver)| (pid, cver))
                .collect();
            gone += self.state.ledger_forget(&dead, cutoff);
        }
    }

    /// The ops that stay after their run and wait for nothing any more ([`exit`]).
    fn prune_ops(&self) -> usize {
        let stay: Vec<Op> = self
            .ops
            .lock()
            .values()
            .filter(|o| matches!(exit(o), Exit::Refused | Exit::Race))
            .cloned()
            .collect();
        let mut gone = 0;
        for op in stay {
            if exit(&op) == Exit::Race {
                if !self.race_open(&op) {
                    self.drop_op(&op, false);
                    gone += 1;
                }
            } else if self.parent_pid_of(&op.dest).is_none() {
                gone += self.drop_refused(|o| o.id == op.id);
            }
        }
        gone
    }

    fn prune_strays(&self, last: &mut HashSet<OsString>) {
        let Ok(dir) = std::fs::read_dir(self.outbox_dir()) else {
            return;
        };
        let names: Vec<OsString> = dir.flatten().map(|f| f.file_name()).collect();
        // Read after the folder: a file whose op ended in between is no stray yet.
        let known: HashSet<OsString> = self
            .ops
            .lock()
            .values()
            .filter_map(|o| o.staged.clone().map(OsString::from))
            .collect();
        let mut now: HashSet<OsString> = names.into_iter().filter(|n| !known.contains(n)).collect();
        // A file is there for a moment before its op is: only one seen twice.
        now.retain(|n| {
            !(last.contains(n) && std::fs::remove_file(self.outbox_dir().join(n)).is_ok())
        });
        *last = now;
    }

    fn prune_submissions(&self, cutoff: i64) -> usize {
        let (pids, _) = self.named_by_ops();
        let mut gone = 0;
        for (id, path, pid, cver) in self.state.submissions_answered(cutoff) {
            // The index lock over the look and the delete, as for the ledger.
            let idx = self.index.lock();
            let dead = !pids.contains(&pid)
                && idx
                    .version_of(&pid)
                    .is_ok_and(|v| v.as_deref() != Some(cver.as_str()))
                && !self.state.conflict_open(ConflictRow::LostWrite, &path);
            if dead {
                self.state.submission_delete(id);
                gone += 1;
            }
        }
        gone
    }

    /// The kept bytes of submissions that were answered, or whose row is gone (a version
    /// superseded before it was answered).
    pub(crate) fn prune_submission_files(&self) -> usize {
        let Ok(dir) = std::fs::read_dir(self.dir.join("submissions")) else {
            return 0;
        };
        let mut gone = 0;
        for f in dir.flatten() {
            let path = f.path();
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<i64>().ok())
            else {
                continue;
            };
            if self.state.submission_bytes_done(id) && std::fs::remove_file(&path).is_ok() {
                gone += 1;
            }
        }
        gone
    }
}
