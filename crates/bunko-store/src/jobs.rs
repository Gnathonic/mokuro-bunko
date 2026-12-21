//! Library file work of requests on the blocking pool, a bounded number at once.
//!
//! A library on a network mount can hang: every file call then blocks its thread until
//! the mount answers. Without a bound, abandoned requests would take every thread of
//! the request runtime's pool, and each further one would leave a closure in tokio's
//! queue, which has no limit and drops nothing. So a request takes a slot first, and
//! the slot goes with the work until it is done: a request given up while it waits
//! leaves nothing behind, and accounts, logins and the admin page always have threads.

use std::io;
use std::time::Duration;

use tokio::sync::Semaphore;

/// Library jobs running at once: fewer than the request runtime's 64 blocking threads.
pub const LIBRARY_JOBS: usize = 48;

/// How long a request waits for a slot before it is refused (503 with `Retry-After`).
/// An ordinary burst (a page of covers) is through in a moment; only a library that
/// does not answer keeps every slot this long.
pub const LIBRARY_WAIT: Duration = Duration::from_secs(30);

static LIBRARY: Slots = Slots::new(LIBRARY_JOBS, LIBRARY_WAIT);

struct Slots {
    free: Semaphore,
    wait: Duration,
}

impl Slots {
    const fn new(jobs: usize, wait: Duration) -> Self {
        Self {
            free: Semaphore::const_new(jobs),
            wait,
        }
    }

    async fn run<T: Send + 'static>(
        &'static self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let slot = match self.free.try_acquire() {
            Ok(slot) => slot,
            Err(_) => match tokio::time::timeout(self.wait, self.free.acquire()).await {
                Ok(Ok(slot)) => slot,
                _ => {
                    return Err(crate::unavailable_for(
                        "the library's files are not answering",
                        self.wait,
                    ));
                }
            },
        };
        bunko_core::mem::spawn_blocking(move || {
            let _slot = slot;
            f()
        })
        .await
        .map_err(io::Error::other)
    }
}

/// Run a request's library file work off the async workers, in one of
/// [`LIBRARY_JOBS`] slots. `Err`: no slot came free in [`LIBRARY_WAIT`] (an
/// [`ErrorClass::Unavailable`](crate::ErrorClass)), or `f` panicked.
pub async fn library_job<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    LIBRARY.run(f).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A library that hangs: requests over the slots wait, those given up leave
    /// nothing queued, those that wait it out are refused, other work still has
    /// threads, and once the library answers every slot is free again.
    #[test]
    fn a_hung_library_keeps_its_slots_and_nothing_else() {
        static HERE: Slots = Slots::new(4, Duration::from_millis(300));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(6)
            .enable_all()
            .build()
            .unwrap();
        let (open, door) = std::sync::mpsc::channel::<()>();
        let door = Arc::new(std::sync::Mutex::new(door));
        let started = Arc::new(AtomicUsize::new(0));
        // One reference per piece of work that still exists, running or queued.
        let work = Arc::new(());
        let look_up = {
            let (door, started) = (door.clone(), started.clone());
            let work = work.clone();
            move || {
                let (door, started) = (door.clone(), started.clone());
                let work = work.clone();
                HERE.run(move || {
                    let _work = work;
                    started.fetch_add(1, Ordering::SeqCst);
                    let _ = door.lock().unwrap().recv();
                })
            }
        };
        rt.block_on(async {
            let stuck: Vec<_> = (0..4).map(|_| tokio::spawn(look_up())).collect();
            while started.load(Ordering::SeqCst) < 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Clients that leave while they wait.
            for round in [50, 150] {
                let gone: Vec<_> = (0..round).map(|_| tokio::spawn(look_up())).collect();
                tokio::time::sleep(Duration::from_millis(50)).await;
                for g in &gone {
                    g.abort();
                }
                for g in gone {
                    assert!(g.await.unwrap_err().is_cancelled());
                }
                // Their work is gone too, not queued: only the stuck ones' is left.
                assert_eq!(Arc::strong_count(&work), 2 + 4);
            }
            // One that waits it out.
            let e = look_up().await.unwrap_err();
            assert!(crate::is_unavailable(&e), "{e}");
            assert!(crate::retry_after(&e).is_some());
            // Other blocking work still runs.
            assert_eq!(
                bunko_core::mem::spawn_blocking(|| 7).await.unwrap(),
                7,
                "no thread left"
            );
            assert_eq!(started.load(Ordering::SeqCst), 4);
            drop(open);
            for s in stuck {
                s.await.unwrap().unwrap();
            }
        });
        assert_eq!(HERE.free.available_permits(), 4);
    }
}
