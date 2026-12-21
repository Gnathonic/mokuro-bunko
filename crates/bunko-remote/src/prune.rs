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
//! - `outbox`: a CONFLICT op gave up, its bytes are gone and the `conflict` table says why.
//!   Its row is read for one purpose, telling a harmless series.json race from a lost
//!   write (`StateDb::resolve_series_create_races`), and goes after `prune_after` when
//!   there is no such report left to settle.
//! - `submissions/<id>.json`: the bytes are kept until the server has answered. An applied
//!   version's are merged; a refused one's stay (they were not).

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::backend::{Backend, Pid};
use crate::cache::now_ms;
use crate::feed::EngineState;
use crate::outbox::{Op, OpState};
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
        let ops = self.prune_conflict_ops(cutoff);
        let files = self.prune_submission_files();
        if ledger + conflicts + ops + files > 0 {
            tracing::debug!(ledger, conflicts, ops, files, "state: pruned");
        }
    }

    fn prune_ledger(&self, cutoff: i64) -> usize {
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

    fn prune_conflict_ops(&self, cutoff: i64) -> usize {
        let open: HashSet<String> = self
            .state
            .conflicts()
            .into_iter()
            .filter(|(kind, _, _)| kind == ConflictRow::LostWrite.as_str())
            .map(|(_, path, _)| path)
            .collect();
        let dead: Vec<Op> = self
            .ops
            .lock()
            .values()
            .filter(|o| {
                o.state == OpState::Conflict
                    && o.group.is_none()
                    && o.created_at < cutoff
                    && !(o.series_compile() && open.contains(&o.dest.to_string()))
            })
            .cloned()
            .collect();
        for op in &dead {
            self.drop_op(op, false);
        }
        dead.len()
    }

    /// The kept bytes of submissions that were applied, or whose row is gone (a version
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
