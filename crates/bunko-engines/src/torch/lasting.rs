//! Threads that outlive the OCR sessions, for the calls into a CUDA backend pack.
//!
//! libtorch keeps the convolutions it has prepared for cuDNN (about 25 KB each, some 50
//! for a page) in a cache per thread, and on purpose never frees a finished thread's. A
//! session's stages run on threads of their own, so every session that ran a convolution
//! left about 1 MB behind, and prepared the same convolutions again. The calls run here
//! instead: on the thread used last, or on a new one when all are busy, so there are never
//! more of them than calls at one time.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};

use parking_lot::Mutex;

type Job = Box<dyn FnOnce() + Send>;

/// The threads not running a call, the one used last at the end.
static IDLE: Mutex<Vec<Sender<Job>>> = Mutex::new(Vec::new());

/// Runs `f` on a lasting thread and waits for it. A panic in `f` goes on in the caller.
pub(super) fn run<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    let idle = IDLE.lock().pop();
    let thread = match idle {
        Some(t) => t,
        None => match spawn() {
            Ok(t) => t,
            // No thread to be had: call here, as before.
            Err(_) => return f(),
        },
    };
    let (done, wait) = channel();
    let job: Box<dyn FnOnce() + Send + '_> = Box::new(move || {
        let _ = done.send(catch_unwind(AssertUnwindSafe(f)));
    });
    // SAFETY: only the lifetime changes. The job borrows from the caller, which stays in
    // this function until the job has run or was dropped unrun: `recv` returns only once
    // `done`, which the job owns, was used or dropped.
    let job = unsafe { std::mem::transmute::<Box<dyn FnOnce() + Send + '_>, Job>(job) };
    let sent = thread.send(job).is_ok();
    let result = wait.recv();
    if sent {
        IDLE.lock().push(thread);
    }
    match result {
        Ok(Ok(r)) => r,
        Ok(Err(panic)) => resume_unwind(panic),
        Err(_) => unreachable!("a lasting thread ends only with the process"),
    }
}

fn spawn() -> std::io::Result<Sender<Job>> {
    let (tx, rx): (Sender<Job>, Receiver<Job>) = channel();
    std::thread::Builder::new()
        .name("ocr-gpu".into())
        .spawn(move || {
            for job in rx {
                job();
            }
        })?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Barrier;

    /// Sessions one after another, each on a thread of its own, call on the same threads:
    /// as many as call at one time. (The set is the process's, so another test of this
    /// binary must not use it; none loads a CUDA pack without being asked to.)
    #[test]
    fn calls_from_new_threads_share_the_lasting_ones() {
        let mut seen = HashSet::new();
        for _ in 0..50 {
            let both = Barrier::new(2);
            let call = || {
                super::run(|| {
                    both.wait();
                    std::thread::current().id()
                })
            };
            std::thread::scope(|s| {
                let (a, b) = (s.spawn(call), s.spawn(call));
                let (a, b) = (a.join().unwrap(), b.join().unwrap());
                assert_ne!(a, b);
                seen.extend([a, b]);
            });
            let panicked = std::panic::catch_unwind(|| super::run(|| panic!("in a call")));
            assert!(panicked.is_err());
        }
        assert_eq!(seen.len(), 2);
    }
}
