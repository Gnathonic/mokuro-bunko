//! Test helpers for the pipelines: a clock the test moves, a stage that holds each
//! item until the test lets it go, a bounded wait for a condition, a count of the
//! pipeline threads a test started, and a check that a set of threads has settled.
//! Nothing here sleeps: every wait is on a condition, and the wall-clock limit is
//! only a watchdog that turns a hang into a failure.

// Some helpers serve only the tests that read `/proc` (Linux).
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::stages::{Clock, StageFn};

/// How long a test waits for something that should happen at once.
pub const WATCHDOG: Duration = Duration::from_secs(10);

/// A clock that moves only when the test says.
pub struct FakeClock {
    nanos: AtomicU64,
}

impl FakeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            nanos: AtomicU64::new(0),
        })
    }

    pub fn advance(&self, d: Duration) {
        self.nanos.fetch_add(d.as_nanos() as u64, Ordering::SeqCst);
    }

    pub fn secs(&self, s: f64) {
        self.advance(Duration::from_secs_f64(s));
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        Duration::from_nanos(self.nanos.load(Ordering::SeqCst))
    }
}

/// Spin (yielding) until `cond` holds; panic after [`WATCHDOG`].
pub fn within(mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WATCHDOG;
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a condition"
        );
        std::thread::yield_now();
    }
}

#[derive(Default)]
struct GateState {
    entered: u64,
    released: u64,
    /// Items that have left the stage function.
    left: u64,
    /// An item waited past the watchdog and was let through.
    timed_out: bool,
}

/// A stage that numbers the items entering it (1, 2, ...) and holds each until the
/// test has released that many.
#[derive(Clone, Default)]
pub struct Gate {
    state: Arc<(Mutex<GateState>, Condvar)>,
}

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hold the calling thread as the next entrant; returns once released.
    pub fn pass(&self) {
        let (m, cv) = &*self.state;
        let mut s = m.lock();
        s.entered += 1;
        let ticket = s.entered;
        cv.notify_all();
        let deadline = Instant::now() + WATCHDOG;
        while s.released < ticket {
            if cv.wait_until(&mut s, deadline).timed_out() {
                // Never hang a test: let the item through, and fail the test when its
                // `OpenOnDrop` goes (or at `assert_no_timeout`).
                s.timed_out = true;
                break;
            }
        }
        s.left += 1;
        cv.notify_all();
    }

    /// The identity stage function behind this gate.
    pub fn stage<T: Send + 'static>(&self) -> StageFn<T> {
        let gate = self.clone();
        Arc::new(move |x| {
            gate.pass();
            x
        })
    }

    pub fn release(&self, n: u64) {
        let (m, cv) = &*self.state;
        let mut s = m.lock();
        s.released = s.released.saturating_add(n);
        cv.notify_all();
    }

    /// Let everything through from now on.
    pub fn open(&self) {
        self.release(u64::MAX / 2);
    }

    pub fn entered(&self) -> u64 {
        self.state.0.lock().entered
    }

    fn wait_for(&self, what: &str, mut cond: impl FnMut(&GateState) -> bool) {
        let (m, cv) = &*self.state;
        let mut s = m.lock();
        let deadline = Instant::now() + WATCHDOG;
        while !cond(&s) {
            assert!(
                !cv.wait_until(&mut s, deadline).timed_out(),
                "timed out waiting for {what}"
            );
        }
    }

    /// Wait until `n` items in total have entered the stage.
    pub fn wait_entered(&self, n: u64) {
        self.wait_for("items to enter the gate", |s| s.entered >= n);
    }

    /// Fails if an item ever waited past the watchdog here.
    pub fn assert_no_timeout(&self) {
        assert!(
            !self.state.0.lock().timed_out,
            "an item waited past the watchdog in a gate"
        );
    }
}

/// Opens the gate when dropped, so a failing test never leaves workers stuck in it
/// while the pipeline joins them.
pub struct OpenOnDrop(pub Gate);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
        if !std::thread::panicking() {
            self.0.assert_no_timeout();
        }
    }
}

/// Run `f` on its own thread and fail if it does not return within [`WATCHDOG`]: for
/// a blocking call (a `take`, a `join`) that would otherwise hang the test.
pub fn bounded<R: Send + 'static>(what: &str, f: impl FnOnce() -> R + Send + 'static) -> R {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(WATCHDOG) {
        Ok(r) => r,
        Err(_) => panic!("timed out waiting for {what}"),
    }
}

/// Every pipeline thread starts through `stages::spawn_thread`, which asks here first.
/// A test that calls [`spawns::track`] sees how many threads its code started and how
/// many are still running, and can make the start after the first `n` fail.
pub mod spawns {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    pub struct Threads {
        started: AtomicUsize,
        running: AtomicUsize,
        /// While set, a thread whose body has returned waits here before it exits.
        exits: parking_lot::Mutex<Exits>,
        exits_cv: parking_lot::Condvar,
    }

    #[derive(Default)]
    struct Exits {
        hold: bool,
        held: usize,
    }

    impl Threads {
        pub fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        /// Threads whose body has not returned yet (a joined thread has returned).
        pub fn running(&self) -> usize {
            self.running.load(Ordering::SeqCst)
        }

        /// From now on every thread holds at its exit until [`Threads::release`].
        pub fn hold_exits(&self) {
            self.exits.lock().hold = true;
        }

        /// Threads holding at their exit.
        pub fn held(&self) -> usize {
            self.exits.lock().held
        }

        pub fn release(&self) {
            self.exits.lock().hold = false;
            self.exits_cv.notify_all();
        }
    }

    /// Held by a running thread; dropped as its body returns.
    pub struct Running(Option<Arc<Threads>>);

    impl Drop for Running {
        fn drop(&mut self) {
            if let Some(t) = &self.0 {
                {
                    let mut e = t.exits.lock();
                    if e.hold {
                        e.held += 1;
                        let deadline = std::time::Instant::now() + super::WATCHDOG;
                        while e.hold && !t.exits_cv.wait_until(&mut e, deadline).timed_out() {}
                        e.held -= 1;
                    }
                }
                t.running.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    struct Tracking {
        threads: Arc<Threads>,
        fail_after: std::cell::Cell<Option<usize>>,
    }

    thread_local! {
        static TRACKING: RefCell<Option<Tracking>> = const { RefCell::new(None) };
    }

    /// Called by `spawn_thread` on the starting thread.
    pub(crate) fn starting() -> std::io::Result<Running> {
        TRACKING.with(|t| match &*t.borrow() {
            None => Ok(Running(None)),
            Some(tr) => {
                if tr.fail_after.get() == Some(tr.threads.started()) {
                    // One refusal: a fallback that starts other threads then runs.
                    tr.fail_after.set(None);
                    return Err(std::io::Error::other("thread start refused by the test"));
                }
                tr.threads.started.fetch_add(1, Ordering::SeqCst);
                tr.threads.running.fetch_add(1, Ordering::SeqCst);
                Ok(Running(Some(tr.threads.clone())))
            }
        })
    }

    /// Run `f`, counting the pipeline threads it starts on this thread; with
    /// `fail_after: Some(n)`, the start after the first `n` fails (once).
    pub fn track<R>(fail_after: Option<usize>, f: impl FnOnce() -> R) -> (R, Arc<Threads>) {
        let threads = Arc::new(Threads::default());
        let r = track_into(threads.clone(), fail_after, f);
        (r, threads)
    }

    /// [`track`] into a given count.
    pub fn track_into<R>(
        threads: Arc<Threads>,
        fail_after: Option<usize>,
        f: impl FnOnce() -> R,
    ) -> R {
        TRACKING.with(|t| {
            *t.borrow_mut() = Some(Tracking {
                threads: threads.clone(),
                fail_after: std::cell::Cell::new(fail_after),
            })
        });
        let r = f();
        TRACKING.with(|t| *t.borrow_mut() = None);
        r
    }

    /// Run `f` on a thread named `name` while every thread counted in `threads`
    /// holds at its exit, and require `f` not to return before all `expect` of them
    /// have reached their exit: a call that joins its threads is still inside then
    /// (asleep in a join), one that detached them has already returned. Then let
    /// them go and return what `f` returned. No timing decides it: the threads
    /// cannot finish exiting until the check is made.
    #[cfg(target_os = "linux")]
    pub fn joins<R: Send + 'static>(
        name: &str,
        threads: &Arc<Threads>,
        expect: usize,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> R {
        threads.hold_exits();
        let caller = std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .unwrap();
        super::within(|| threads.held() == expect);
        super::within(|| caller.is_finished() || super::quiet(name, 1));
        // With nothing started there is nothing to join.
        let returned_early = expect > 0 && caller.is_finished();
        threads.release();
        let r = caller.join().unwrap();
        assert!(!returned_early, "{name} returned before its threads exited");
        r
    }
}

/// A stand-in for `std::time::Instant` on a process-wide fake clock, for the trunk's
/// own pipeline file (`trunk_fixture.rs`), which reads time only through `Instant`.
/// The fake time is global: a test using it holds [`FakeInstant::control`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FakeInstant(Duration);

static FAKE_NANOS: AtomicU64 = AtomicU64::new(0);
static FAKE_CONTROL: Mutex<()> = Mutex::new(());
/// A one-shot pause: the next clock read by a thread whose name starts with the
/// prefix waits at the gate first.
static FAKE_PAUSE: Mutex<Option<(String, Gate)>> = Mutex::new(None);

/// Every read of the global fake time, from either clock, comes through here.
fn fake_now() -> Duration {
    let gate = {
        let mut pause = FAKE_PAUSE.lock();
        let mine = pause.as_ref().is_some_and(|(prefix, _)| {
            std::thread::current()
                .name()
                .is_some_and(|n| n.starts_with(prefix.as_str()))
        });
        if mine {
            pause.take().map(|(_, g)| g)
        } else {
            None
        }
    };
    if let Some(g) = gate {
        g.pass();
    }
    Duration::from_nanos(FAKE_NANOS.load(Ordering::SeqCst))
}

impl FakeInstant {
    pub fn now() -> Self {
        Self(fake_now())
    }

    pub fn elapsed(&self) -> Duration {
        Self::now().0.saturating_sub(self.0)
    }

    pub fn duration_since(&self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    /// Take the global fake clock, reset to zero, for the life of the guard.
    pub fn control() -> parking_lot::MutexGuard<'static, ()> {
        let g = FAKE_CONTROL.lock();
        FAKE_NANOS.store(0, Ordering::SeqCst);
        g
    }

    pub fn advance(d: Duration) {
        FAKE_NANOS.fetch_add(d.as_nanos() as u64, Ordering::SeqCst);
    }

    /// Hold the next thread named `prefix*` to read the clock, at that read, until
    /// the returned gate releases it. The same point in both pipelines: each reads
    /// the clock inside a queue's lock as it counts depth, so a thread held there
    /// holds that lock.
    pub fn pause_next_read(prefix: &str) -> Gate {
        let gate = Gate::new();
        *FAKE_PAUSE.lock() = Some((prefix.to_string(), gate.clone()));
        gate
    }
}

/// The same global fake time, as a [`Clock`] for this crate's pipelines.
pub struct GlobalFakeClock;

impl Clock for GlobalFakeClock {
    fn now(&self) -> Duration {
        fake_now()
    }
}

/// Wait until exactly `count` threads whose name starts with `prefix` exist and all
/// of them are asleep with nothing pending: two scans of `/proc/self/task`, every
/// such thread sleeping in both with an unchanged context-switch count. A thread
/// that was woken between the scans is runnable or has switched, so the instant
/// between the scans had every one of them blocked; with the test thread idle,
/// nothing can wake them, and the set stays as it is until the test acts.
#[cfg(target_os = "linux")]
pub fn settled(prefix: &str, count: usize) {
    let deadline = Instant::now() + WATCHDOG;
    loop {
        if quiet(prefix, count) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{count} threads named {prefix}* never settled"
        );
        std::thread::yield_now();
    }
}

/// One check of [`settled`]: exactly `count` threads named `prefix*`, all asleep in
/// two scans with unchanged context-switch counts.
#[cfg(target_os = "linux")]
pub fn quiet(prefix: &str, count: usize) -> bool {
    fn scan(prefix: &str) -> Option<Vec<(String, u64)>> {
        let mut out = Vec::new();
        for task in std::fs::read_dir("/proc/self/task").ok()? {
            let dir = task.ok()?.path();
            let Ok(comm) = std::fs::read_to_string(dir.join("comm")) else {
                continue;
            };
            if !comm.trim_end().starts_with(prefix) {
                continue;
            }
            let status = std::fs::read_to_string(dir.join("status")).ok()?;
            let field = |name: &str| {
                status
                    .lines()
                    .find_map(|l| l.strip_prefix(name))
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_string()
            };
            let state = field("State:");
            let switches = field("voluntary_ctxt_switches:").parse::<u64>().ok()?
                + field("nonvoluntary_ctxt_switches:").parse::<u64>().ok()?;
            if !state.starts_with('S') {
                return None;
            }
            out.push((dir.display().to_string(), switches));
        }
        out.sort();
        Some(out)
    }
    scan(prefix)
        .filter(|s| s.len() == count)
        .is_some_and(|first| scan(prefix).is_some_and(|second| second == first))
}
