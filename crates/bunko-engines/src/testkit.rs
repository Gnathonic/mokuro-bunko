//! Test helpers for the pipelines: a clock the test moves, a stage that holds each
//! item until the test lets it go, and a bounded wait for a condition. Nothing here
//! sleeps: every wait is on a condition, and the wall-clock limit is only a watchdog
//! that turns a hang into a failure.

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
                // Never hang a test: let the item through and let the test fail.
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
}

/// Opens the gate when dropped, so a failing test never leaves workers stuck in it
/// while the pipeline joins them.
pub struct OpenOnDrop(pub Gate);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}
