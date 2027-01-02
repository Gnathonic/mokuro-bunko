//! Host-side parallelism for per-crop preprocessing (resize, patchify, tables): scoped
//! threads over contiguous groups, so results land exactly where the serial loop put
//! them. Scoped threads (not a persistent pool) because the jobs borrow the caller's
//! data: `std::thread::scope` joins every one before that data can go away, panic or
//! not, and a spawn costs microseconds against a batch that takes far longer.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

/// Threads at most for a batch's preprocessing (batches are 12-16 crops).
const MAX_THREADS: usize = 8;

fn threads_for(n: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(1, |p| p.get())
        .min(MAX_THREADS)
        .min(n)
}

/// Runs `f` on every item, spread over up to [`MAX_THREADS`] scoped threads (the calling
/// thread takes one group). Order of side effects between items is unspecified; each
/// item must only write its own data.
pub fn for_each<T: Send>(items: Vec<T>, f: impl Fn(T) + Sync) {
    let n = items.len();
    let threads = threads_for(n);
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
    let f = &f;
    std::thread::scope(|scope| {
        let mut rest = groups.into_iter();
        let first = rest.next();
        for g in rest {
            scope.spawn(move || g.into_iter().for_each(f));
        }
        if let Some(g) = first {
            g.into_iter().for_each(f);
        }
    });
}

/// Maps `f` over `items` on up to `max_threads` helper threads (and [`MAX_THREADS`])
/// and hands the results to `consume` in item order as soon as each is ready, so the
/// consumer (device work) overlaps with the preparation of later items. At most
/// `2 * workers` results are made and not yet consumed (host memory stays bounded).
/// Stops at the first error of `consume`; a panic in `f` reaches the caller once every
/// helper has stopped.
pub fn map_ordered<T: Sync, R: Send, E>(
    items: &[T],
    max_threads: usize,
    f: impl Fn(&T) -> R + Sync,
    mut consume: impl FnMut(usize, R) -> Result<(), E>,
) -> Result<(), E> {
    let n = items.len();
    let workers = threads_for(n).min(max_threads);
    if workers == 0 || n <= 1 {
        for (i, it) in items.iter().enumerate() {
            consume(i, f(it))?;
        }
        return Ok(());
    }
    let window = (workers * 2).min(n);
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<(usize, std::thread::Result<R>)>();
    // One permit per item made ahead of the consumer; it hands one back per item it
    // takes. Dropping the sender stops the helpers.
    let (permits, permit_rx) = mpsc::channel::<()>();
    for _ in 0..window {
        let _ = permits.send(());
    }
    let permit_rx = Mutex::new(permit_rx);
    let (f, next, permit_rx) = (&f, &next, &permit_rx);
    let mut panicked = None;
    let result = std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            scope.spawn(move || {
                loop {
                    let permit = permit_rx.lock().unwrap_or_else(|p| p.into_inner()).recv();
                    if permit.is_err() {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let r = catch_unwind(AssertUnwindSafe(|| f(&items[i])));
                    let failed = r.is_err();
                    if tx.send((i, r)).is_err() || failed {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let mut held = BTreeMap::new();
        let mut out = Ok(());
        'items: for want in 0..n {
            while !held.contains_key(&want) {
                match rx.recv() {
                    Ok((i, Ok(r))) => {
                        held.insert(i, r);
                    }
                    Ok((_, Err(payload))) => {
                        panicked = Some(payload);
                        break 'items;
                    }
                    Err(_) => break 'items,
                }
            }
            let Some(r) = held.remove(&want) else { break };
            let _ = permits.send(());
            if let Err(e) = consume(want, r) {
                out = Err(e);
                break;
            }
        }
        // Let the helpers stop at their current item.
        next.store(n, Ordering::Relaxed);
        drop(permits);
        out
    });
    if let Some(payload) = panicked {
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

    /// Runs `body` on its own thread; fails (instead of hanging the suite) when it has
    /// not finished in 30 s. The panic payload's message, if it panicked.
    fn within_30s(body: impl FnOnce() + Send + 'static) -> Option<String> {
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
            let _ = done.send(r.err().map(|p| {
                p.downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_default()
            }));
        });
        wait.recv_timeout(std::time::Duration::from_secs(30))
            .expect("hung: a panicking job must not leave the caller waiting")
    }

    /// 4 items on 2 helpers, one panics at once while the others take 50 ms: the caller
    /// gets the panic, no hang, and only once no job is running any more (the scope
    /// joined them): `running` is read where the panic reaches the caller.
    #[test]
    fn a_panicking_item_reaches_the_caller() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for bad in [0usize, 1, 2, 3] {
            let msg = within_30s(move || {
                let items: Vec<usize> = (0..4).collect();
                let running = AtomicUsize::new(0);
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    super::map_ordered(
                        &items,
                        2,
                        |i| {
                            assert!(*i != bad, "item {bad} failed");
                            running.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(50));
                            running.fetch_sub(1, Ordering::SeqCst);
                            *i
                        },
                        |_, _| -> Result<(), ()> { Ok(()) },
                    )
                }));
                let still = running.load(Ordering::SeqCst);
                assert_eq!(
                    still, 0,
                    "{still} jobs running when the panic reached the caller"
                );
                std::panic::resume_unwind(caught.expect_err("the panic reaches the caller"));
            });
            assert_eq!(msg.as_deref(), Some(format!("item {bad} failed").as_str()));
        }
        let msg = within_30s(|| {
            let items: Vec<usize> = (0..16).collect();
            super::for_each(items, |i| assert!(i != 9, "item 9 failed"));
        });
        assert!(msg.is_some());
    }

    /// No more than `2 * workers` results are made ahead of the consumer.
    #[test]
    fn results_made_ahead_stay_bounded() {
        let items: Vec<usize> = (0..64).collect();
        let made = std::sync::atomic::AtomicUsize::new(0);
        let mut most = 0;
        super::map_ordered(
            &items,
            2,
            |i| {
                made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *i
            },
            |k, _| -> Result<(), ()> {
                std::thread::sleep(std::time::Duration::from_millis(1));
                let ahead = made.load(std::sync::atomic::Ordering::SeqCst) - k;
                most = most.max(ahead);
                Ok(())
            },
        )
        .unwrap();
        // The consumer hands a permit back before it consumes: one more may be in flight.
        assert!(most <= 2 * 2 + 1, "{most} made ahead");
    }
}
