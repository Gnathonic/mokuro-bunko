//! What the server knows of its OCR worker while none may be running: the report of the
//! last one that started (the packs it loaded, what its backend runs the recognizers
//! on, its Vulkan runtimes) and whether one runs now. The admin overview and the backend
//! removal read it instead of opening an OCR backend in the server.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bunko_processor::worker::WorkerEnd;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, RwLockWriteGuard, watch};

/// A worker's account of itself, sent in its `hello` (`report`): only what takes an
/// open OCR backend to know. The models are planned by the server itself, from its
/// configuration and the files as they are when it is asked.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerReport {
    /// The libtorch pack it opened (None: none, or none is installed).
    pub torch_pack: Option<LoadedPack>,
    /// The Vulkan pack it opened.
    pub vulkan_pack: Option<PathBuf>,
    /// Its Vulkan runtimes per GPU (`EnginePipeline::vulkan_report`).
    pub vulkan: Value,
    /// What its backend runs each recognizer's rows on (None: not known, a fake).
    pub packages: Option<crate::cmd::models::ReportedPackages>,
    /// The device preference it ran with (`ocr.backend`, or `serve --ocr`).
    pub backend: String,
    /// The packs installed when it started ([`installed_packs`]): a report whose packs
    /// have been removed or replaced since speaks for none of them.
    pub installed: Vec<InstalledPack>,
    /// It runs ONNX Runtime with a GPU execution provider.
    pub gpu_providers: bool,
    /// From its start to its `hello`.
    pub load_seconds: f64,
}

/// One installed backend pack, as a report saw it.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InstalledPack {
    pub dir: PathBuf,
    /// The release it belongs to (a new one in its place is another pack).
    pub version: String,
}

/// The packs installed in `dirs` (the role's backends directories), sorted.
pub fn installed_packs(dirs: &[PathBuf]) -> Vec<InstalledPack> {
    let mut out: Vec<InstalledPack> = dirs
        .iter()
        .flat_map(|d| bunko_update::backend::installed(d))
        .map(|(dir, man)| InstalledPack {
            dir,
            version: man.bunko_version,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The last worker's `hello`: its report, when, and which process said it.
#[derive(Debug, Clone)]
pub struct LastHello {
    pub report: WorkerReport,
    pub at: Instant,
    pub pid: u32,
}

impl LastHello {
    pub fn age(&self) -> Duration {
        self.at.elapsed()
    }
}

/// A libtorch pack a worker loaded.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoadedPack {
    pub dir: PathBuf,
    pub variant: String,
    /// The release the pack belongs to.
    pub bunko_version: String,
}

/// The most workers whose start order is kept until their end is told.
const MAX_STARTS_KEPT: usize = 64;

/// Shared by the factory, its spawner and the admin overview.
#[derive(Debug)]
pub struct WorkerState {
    report: Mutex<Option<LastHello>>,
    /// Every worker process alive now, oldest first: two may be, briefly (one leaving
    /// while the next starts), and the pack is in use until both are gone.
    running: watch::Sender<Vec<u32>>,
    /// The newest worker's end so far, and that worker's place in the start order
    /// (None: not known).
    last_exit: Mutex<Option<(WorkerEnd, Option<u64>)>>,
    /// The start order: the last number given, and the number of each worker spawned
    /// whose end is not told yet (by pid).
    starts: Mutex<(u64, HashMap<u32, u64>)>,
    /// A spawn holds it shared from before its process starts until it counts as
    /// running; a switch of the OCR backend (an update, a removal) holds it whole, so no
    /// worker starts between "none runs" and the switch ([`Self::lock_out_when_gone`]).
    spawns: Arc<RwLock<()>>,
}

impl Default for WorkerState {
    fn default() -> Self {
        WorkerState {
            report: Mutex::new(None),
            running: watch::channel(Vec::new()).0,
            last_exit: Mutex::new(None),
            starts: Mutex::new((0, HashMap::new())),
            spawns: Arc::new(RwLock::new(())),
        }
    }
}

// What the admin overview, the backend removal and the updater read of the worker.
impl WorkerState {
    pub fn new() -> WorkerState {
        WorkerState::default()
    }

    /// The last worker's report (None: no worker said hello yet, or the packs it
    /// spoke of were removed since).
    pub fn report(&self) -> Option<LastHello> {
        self.report.lock().clone()
    }

    /// Forget the last report: the packs it spoke of are gone.
    pub fn clear_report(&self) {
        *self.report.lock() = None;
    }

    /// The pid of the newest worker process alive now: from its spawn until the OS says
    /// it exited (a worker still loading its backend counts). None: none is.
    pub fn running(&self) -> Option<u32> {
        self.running.borrow().last().copied()
    }

    /// Process `pid` is a worker alive now.
    pub fn is_running(&self, pid: u32) -> bool {
        self.running.borrow().contains(&pid)
    }

    /// Wait (at most `wait`) until no worker runs: true when none does.
    pub async fn wait_gone(&self, wait: Duration) -> bool {
        let mut rx = self.running.subscribe();
        tokio::time::timeout(wait, rx.wait_for(Vec::is_empty))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    /// [`Self::wait_gone`] from a thread that may block (no runtime needed).
    pub fn wait_gone_blocking(&self, wait: Duration) -> bool {
        let end = Instant::now() + wait;
        loop {
            if self.running().is_none() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// What a spawn holds while it starts its process ([`Self::spawned`] counts it
    /// running before the permit goes): it waits while a backend switch holds the lock.
    pub async fn spawn_permit(&self) -> OwnedRwLockReadGuard<()> {
        self.spawns.clone().read_owned().await
    }

    /// Wait (at most `wait`) until no worker runs, then keep any from starting until
    /// the guard returned is dropped: what a switch of the OCR backend (the update's,
    /// the removal's) holds while it moves the packs. None: one still runs after `wait`.
    pub async fn lock_out_when_gone(&self, wait: Duration) -> Option<OwnedRwLockWriteGuard<()>> {
        let end = tokio::time::Instant::now() + wait;
        loop {
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            if !self.wait_gone(left).await {
                return None;
            }
            // A spawn under way holds a permit: this waits for it, then sees its worker.
            let locked = self.spawns.clone().write_owned().await;
            if self.running().is_none() {
                return Some(locked);
            }
        }
    }

    /// [`Self::lock_out_when_gone`] from a thread that may block (not a runtime's).
    pub fn lock_out_when_gone_blocking(&self, wait: Duration) -> Option<RwLockWriteGuard<'_, ()>> {
        let end = Instant::now() + wait;
        loop {
            if !self.wait_gone_blocking(end.saturating_duration_since(Instant::now())) {
                return None;
            }
            let locked = self.spawns.blocking_write();
            if self.running().is_none() {
                return Some(locked);
            }
        }
    }

    /// How the last worker ended and who ended it: of the workers that ended, the one
    /// started last (None: none ended yet; the admin overview says it).
    pub fn last_exit(&self) -> Option<WorkerEnd> {
        self.last_exit.lock().as_ref().map(|(end, _)| end.clone())
    }

    /// Worker `pid` said hello with this report (a report that does not parse is kept
    /// as the default, so its age still says a worker started).
    pub(crate) fn hello(&self, pid: u32, report: &Value) {
        let report = serde_json::from_value(report.clone()).unwrap_or_default();
        *self.report.lock() = Some(LastHello {
            report,
            at: Instant::now(),
            pid,
        });
    }

    /// The host saw a worker end. A killed worker that lingered is told only once it
    /// has exited, maybe after a newer one ended: an end of a worker started before the
    /// one recorded is not kept. One whose start is not known is kept.
    pub(crate) fn ended(&self, end: &WorkerEnd) {
        let order = end.pid.and_then(|pid| self.starts.lock().1.remove(&pid));
        let mut last = self.last_exit.lock();
        let older = matches!((&*last, order), (Some((_, Some(kept))), Some(n)) if n < *kept);
        if !older {
            *last = Some((end.clone(), order));
        }
    }

    /// The spawner started process `pid`.
    pub(crate) fn spawned(&self, pid: u32) {
        {
            let mut starts = self.starts.lock();
            starts.0 += 1;
            let n = starts.0;
            starts.1.insert(pid, n);
            // Bounded: an end never told (none should be) is forgotten.
            if starts.1.len() > MAX_STARTS_KEPT
                && let Some(oldest) = starts.1.iter().min_by_key(|(_, n)| **n).map(|(p, _)| *p)
            {
                starts.1.remove(&oldest);
            }
        }
        self.running.send_modify(|now| {
            if !now.contains(&pid) {
                now.push(pid);
            }
        });
    }

    /// Process `pid` exited (and was reaped).
    pub(crate) fn exited(&self, pid: u32) {
        self.running.send_if_modified(|now| {
            let before = now.len();
            now.retain(|p| *p != pid);
            now.len() != before
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_follows_the_process() {
        let s = WorkerState::new();
        assert_eq!(s.running(), None);
        s.spawned(7);
        assert_eq!(s.running(), Some(7));
        // An older process's end does not clear a newer one.
        s.exited(6);
        assert_eq!(s.running(), Some(7));
        s.exited(7);
        assert_eq!(s.running(), None);
    }

    /// Two workers alive at once (one leaving, one started by a start called off as its
    /// hello won): the first one's end does not make "no worker runs" true while the
    /// other still has the pack open.
    #[test]
    fn every_live_worker_counts_until_it_exits() {
        let s = WorkerState::new();
        s.spawned(7);
        s.spawned(8);
        assert!(s.is_running(7) && s.is_running(8));
        s.exited(8);
        assert_eq!(s.running(), Some(7));
        assert!(!s.wait_gone_blocking(Duration::from_millis(20)));
        assert!(
            s.lock_out_when_gone_blocking(Duration::from_millis(20))
                .is_none()
        );
        s.exited(7);
        assert_eq!(s.running(), None);
        assert!(s.wait_gone_blocking(Duration::from_millis(20)));
    }

    #[test]
    fn the_report_round_trips_and_a_bad_one_is_the_default() {
        let s = WorkerState::new();
        assert!(s.report().is_none());
        let report = WorkerReport {
            torch_pack: Some(LoadedPack {
                dir: PathBuf::from("backends/cpu"),
                variant: "cpu".into(),
                bunko_version: "0.8.0".into(),
            }),
            gpu_providers: true,
            load_seconds: 1.5,
            ..WorkerReport::default()
        };
        s.hello(9, &serde_json::to_value(&report).unwrap());
        let last = s.report().unwrap();
        assert_eq!((last.report, last.pid), (report, 9));
        s.hello(10, &serde_json::json!("not a report"));
        assert_eq!(s.report().unwrap().report, WorkerReport::default());
        s.clear_report();
        assert!(s.report().is_none());
    }

    #[test]
    fn wait_gone_blocking_waits_for_the_exit() {
        let s = std::sync::Arc::new(WorkerState::new());
        assert!(s.wait_gone_blocking(Duration::from_millis(10)));
        s.spawned(3);
        assert!(!s.wait_gone_blocking(Duration::from_millis(30)));
        let s2 = s.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            s2.exited(3);
        });
        assert!(s.wait_gone_blocking(Duration::from_secs(5)));
        t.join().unwrap();
    }

    /// A lock-out waits for the worker to be gone and keeps any other from starting
    /// until it is let go; past its bound it gives up.
    #[tokio::test]
    async fn a_lock_out_waits_for_the_worker_and_holds_off_spawns() {
        let s = std::sync::Arc::new(WorkerState::new());
        s.spawned(3);
        assert!(
            s.lock_out_when_gone(Duration::from_millis(50))
                .await
                .is_none()
        );
        let s2 = s.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            s2.exited(3);
        });
        let out = s
            .lock_out_when_gone(Duration::from_secs(5))
            .await
            .expect("gone");
        let permit = s.spawn_permit();
        tokio::pin!(permit);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut permit)
                .await
                .is_err(),
            "a spawn waits while locked out"
        );
        drop(out);
        let held = permit.await;
        // A spawn under way (it holds a permit) is waited for by the next lock-out.
        let s3 = s.clone();
        let out = tokio::spawn(async move {
            s3.lock_out_when_gone(Duration::from_secs(5))
                .await
                .is_some()
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        s.spawned(4);
        drop(held);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!out.is_finished(), "the worker that started is waited for");
        s.exited(4);
        assert!(out.await.unwrap());
    }

    #[test]
    fn a_blocking_lock_out_waits_for_the_worker() {
        let s = std::sync::Arc::new(WorkerState::new());
        s.spawned(5);
        assert!(
            s.lock_out_when_gone_blocking(Duration::from_millis(30))
                .is_none()
        );
        let s2 = s.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            s2.exited(5);
        });
        assert!(
            s.lock_out_when_gone_blocking(Duration::from_secs(5))
                .is_some()
        );
        t.join().unwrap();
    }

    /// A killed worker that lingers is told ended only once it has exited, which may be
    /// after a newer one already ended: the record stays the newest worker's end, so
    /// the overview never shows an older worker's end over it.
    #[test]
    fn the_last_end_is_the_newest_workers_that_ended() {
        use bunko_processor::worker::{EndedBy, ExitInfo};
        let end = |pid, by, status| WorkerEnd {
            by,
            status,
            pid: Some(pid),
        };
        let s = WorkerState::new();
        s.spawned(7);
        s.exited(7);
        s.spawned(8);
        s.ended(&end(8, EndedBy::Leaving, ExitInfo::code(0)));
        assert_eq!(s.last_exit().unwrap().pid, Some(8));
        // 7's late end: older than 8, so 8's stays.
        s.ended(&end(
            7,
            EndedBy::Host("it said hello twice".into()),
            ExitInfo::signal(9),
        ));
        let last = s.last_exit().unwrap();
        assert_eq!(
            (last.pid, last.by, last.status),
            (Some(8), EndedBy::Leaving, ExitInfo::code(0))
        );
        // A newer one's end is recorded.
        s.spawned(9);
        s.ended(&end(9, EndedBy::Itself, ExitInfo::signal(11)));
        assert_eq!(s.last_exit().unwrap().pid, Some(9));
    }

    #[tokio::test]
    async fn wait_gone_waits_for_the_exit() {
        let s = std::sync::Arc::new(WorkerState::new());
        assert!(s.wait_gone(Duration::from_millis(10)).await);
        s.spawned(3);
        assert!(!s.wait_gone(Duration::from_millis(20)).await);
        let s2 = s.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            s2.exited(3);
        });
        assert!(s.wait_gone(Duration::from_secs(5)).await);
    }
}
