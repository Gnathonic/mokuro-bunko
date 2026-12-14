//! Host-side parallelism for per-crop preprocessing (resize, patchify, tables): a
//! persistent worker pool with panic-safe scoped dispatch, avoiding OS thread spawn/join
//! overhead on every batch while keeping results in the exact order of the serial loop.

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

/// Threads at most for a batch's preprocessing (batches are 12-16 crops).
const MAX_THREADS: usize = 8;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Pool {
    queue: Mutex<VecDeque<Job>>,
    cv: Condvar,
    size: usize,
}

impl Pool {
    fn global() -> &'static Self {
        static POOL: OnceLock<Pool> = OnceLock::new();
        POOL.get_or_init(|| {
            let size = std::thread::available_parallelism()
                .map_or(1, |p| p.get())
                .min(MAX_THREADS);
            Pool {
                queue: Mutex::new(VecDeque::new()),
                cv: Condvar::new(),
                size,
            }
        })
    }

    fn ensure_started(&'static self) {
        static STARTED: OnceLock<()> = OnceLock::new();
        STARTED.get_or_init(|| {
            for idx in 0..self.size {
                let _ = std::thread::Builder::new()
                    .name(format!("bunko-prep-{idx}"))
                    .spawn(move || {
                        loop {
                            let job = {
                                let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
                                while q.is_empty() {
                                    q = self.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                                }
                                q.pop_front()
                            };
                            if let Some(job) = job {
                                job();
                            }
                        }
                    });
            }
        });
    }

    fn submit(&'static self, job: Job) {
        self.ensure_started();
        let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.push_back(job);
        self.cv.notify_one();
    }
}

/// Tracks in-flight scoped jobs on the global pool and blocks in `Drop` until every
/// submitted job has completed, ensuring borrowed references remain valid even on panic.
struct ScopeState {
    remaining: AtomicUsize,
    done_mu: Mutex<()>,
    done_cv: Condvar,
    panic: Mutex<Option<Box<dyn Any + Send>>>,
}

impl ScopeState {
    fn new() -> Self {
        Self {
            remaining: AtomicUsize::new(0),
            done_mu: Mutex::new(()),
            done_cv: Condvar::new(),
            panic: Mutex::new(None),
        }
    }

    /// Submits a closure borrowing `'a` to the pool. Caller MUST keep `self` alive and
    /// call `wait()` (or drop a `ScopeGuard` holding `&self`) before `'a` ends.
    unsafe fn spawn<'a>(&'a self, f: impl FnOnce() + Send + 'a) {
        self.remaining.fetch_add(1, Ordering::Relaxed);
        let state_ptr = self as *const ScopeState as usize;
        let boxed: Box<dyn FnOnce() + Send + 'a> = Box::new(move || {
            let res = catch_unwind(AssertUnwindSafe(f));
            // SAFETY: `ScopeGuard::drop` guarantees `self` stays alive until `remaining`
            // reaches 0 and `done_cv.notify_one()` returns.
            let state = unsafe { &*(state_ptr as *const ScopeState) };
            if let Err(payload) = res {
                let mut slot = state.panic.lock().unwrap_or_else(|p| p.into_inner());
                if slot.is_none() {
                    *slot = Some(payload);
                }
            }
            if state.remaining.fetch_sub(1, Ordering::Release) == 1 {
                let _g = state.done_mu.lock().unwrap_or_else(|p| p.into_inner());
                state.done_cv.notify_one();
            }
        });
        // SAFETY: `ScopeGuard::drop` waits until this job completes before `'a` expires.
        let static_job: Job = unsafe { std::mem::transmute(boxed) };
        Pool::global().submit(static_job);
    }

    fn wait(&self) {
        if self.remaining.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut g = self.done_mu.lock().unwrap_or_else(|p| p.into_inner());
        while self.remaining.load(Ordering::Acquire) != 0 {
            g = self.done_cv.wait(g).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn take_panic(&self) -> Option<Box<dyn Any + Send>> {
        self.panic.lock().unwrap_or_else(|p| p.into_inner()).take()
    }
}

struct ScopeGuard<'a>(&'a ScopeState);

impl Drop for ScopeGuard<'_> {
    fn drop(&mut self) {
        self.0.wait();
    }
}

/// Runs `f` on every item, spread over up to [`MAX_THREADS`] persistent pool workers (the
/// calling thread takes one group). Order of side effects between items is unspecified;
/// each item must only write its own data.
pub fn for_each<T: Send>(items: Vec<T>, f: impl Fn(T) + Sync) {
    let n = items.len();
    let threads = Pool::global().size.min(n);
    if threads <= 1 {
        items.into_iter().for_each(f);
        return;
    }
    let per = n.div_ceil(threads);
    let mut groups: Vec<Vec<T>> = Vec::with_capacity(threads);
    let mut it = items.into_iter();
    loop {
        let g: Vec<T> = it.by_ref().take(per).collect();
        if g.is_empty() {
            break;
        }
        groups.push(g);
    }
    let state = ScopeState::new();
    let guard = ScopeGuard(&state);
    let f_ref = &f;
    let mut rest = groups.into_iter();
    let first = rest.next();
    for g in rest {
        // SAFETY: `guard` waits for all jobs to finish before `state` and `f_ref` drop.
        unsafe {
            state.spawn(move || g.into_iter().for_each(f_ref));
        }
    }
    if let Some(g) = first {
        g.into_iter().for_each(f_ref);
    }
    drop(guard);
    if let Some(payload) = state.take_panic() {
        resume_unwind(payload);
    }
}

/// Maps `f` over `items` on up to `max_threads` persistent pool workers (and
/// [`MAX_THREADS`]) with a bounded sliding window (at most `2 * workers` items in flight
/// to cap host memory), handing results to `consume` in item order as soon as each is
/// ready. Stops at the first error of `consume`.
pub fn map_ordered<T: Sync, R: Send, E>(
    items: &[T],
    max_threads: usize,
    f: impl Fn(&T) -> R + Sync,
    mut consume: impl FnMut(usize, R) -> Result<(), E>,
) -> Result<(), E> {
    let n = items.len();
    let workers = Pool::global().size.min(max_threads).min(n);
    if workers == 0 || n <= 1 {
        for (i, it) in items.iter().enumerate() {
            consume(i, f(it))?;
        }
        return Ok(());
    }
    let window = (workers * 2).min(n);
    let (tx, rx) = std::sync::mpsc::channel::<(usize, R)>();
    let state = ScopeState::new();
    let guard = ScopeGuard(&state);
    let f_ref = &f;
    let submit_one = |i: usize| {
        let tx = tx.clone();
        // SAFETY: `guard` waits until every submitted job completes before `items` and
        // `f_ref` go out of scope; `tx.send` never blocks (unbounded channel bounded by
        // the caller's `window` admission control).
        unsafe {
            state.spawn(move || {
                let r = f_ref(&items[i]);
                let _ = tx.send((i, r));
            });
        }
    };
    let mut submitted = 0usize;
    while submitted < window {
        submit_one(submitted);
        submitted += 1;
    }
    let mut held = BTreeMap::new();
    let mut result = Ok(());
    for want in 0..n {
        while !held.contains_key(&want) {
            match rx.recv() {
                Ok((i, r)) => {
                    held.insert(i, r);
                }
                Err(_) => break,
            }
        }
        let Some(r) = held.remove(&want) else {
            break;
        };
        // Admit the next item before consuming so pool workers overlap with device work.
        if submitted < n {
            submit_one(submitted);
            submitted += 1;
        }
        if let Err(e) = consume(want, r) {
            result = Err(e);
            break;
        }
    }
    drop(tx);
    drop(rx);
    drop(guard);
    if let Some(payload) = state.take_panic() {
        resume_unwind(payload);
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn ordered_results_and_early_stop() {
        let items: Vec<usize> = (0..37).collect();
        let mut seen = Vec::new();
        super::map_ordered(
            &items,
            8,
            |i| i * i,
            |k, r| -> Result<(), ()> {
                seen.push((k, r));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, (0..37).map(|i| (i, i * i)).collect::<Vec<_>>());
        let mut count = 0;
        let r = super::map_ordered(
            &items,
            3,
            |i| *i,
            |k, _| {
                count += 1;
                if k == 5 { Err("stop") } else { Ok(()) }
            },
        );
        assert_eq!((r, count), (Err("stop"), 6));
    }

    #[test]
    fn every_item_once_in_place() {
        for n in [0usize, 1, 3, 16, 17] {
            let mut out = vec![0usize; n];
            let items: Vec<(usize, &mut usize)> = out.iter_mut().enumerate().collect();
            super::for_each(items, |(i, o)| *o = i * 2 + 1);
            assert_eq!(out, (0..n).map(|i| i * 2 + 1).collect::<Vec<_>>());
        }
    }
}
