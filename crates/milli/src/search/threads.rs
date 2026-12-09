use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Threads that search requests share to run their independent parts at the same time.
///
/// One `SearchThreads` is shared by every search request of the process. The thread that
/// runs a search keeps doing its share of the work: [`join`](Self::join) and
/// [`map`](Self::map) run their first piece on the calling thread and offer the others to
/// the pool. A piece the pool has not started by the time the calling thread gets to it
/// runs on the calling thread. A search is therefore never slower to start than without
/// threads, and the extra CPU it can use is bounded by the size of the pool for the whole
/// process.
///
/// A piece is offered to the pool only while the pool has an idle thread for it, so an
/// offered piece starts at once or is taken back by the caller.
#[derive(Clone)]
pub struct SearchThreads {
    inner: Arc<Inner>,
}

struct Inner {
    pool: rayon::ThreadPool,
    /// Number of pool threads not yet promised to an offered piece.
    idle_helpers: AtomicUsize,
    /// Number of extra queries that multi-search requests can still run at the same time.
    free_query_slots: AtomicUsize,
}

impl SearchThreads {
    /// Builds a pool of `threads` threads.
    pub fn new(threads: NonZeroUsize) -> Result<Self, rayon::ThreadPoolBuildError> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.get())
            .thread_name(|index| format!("search-{index}"))
            .build()?;
        Ok(Self {
            inner: Arc::new(Inner {
                pool,
                idle_helpers: AtomicUsize::new(threads.get()),
                free_query_slots: AtomicUsize::new(threads.get()),
            }),
        })
    }

    /// The number of threads in the pool.
    pub fn threads(&self) -> usize {
        self.inner.pool.current_num_threads()
    }

    /// Reserves the right to run one more query of a multi-search at the same time as the
    /// others, if the process-wide budget allows it.
    ///
    /// The budget is the number of threads of the pool. The reservation is released when the
    /// returned value is dropped.
    pub fn try_reserve_query(&self) -> Option<QueryReservation> {
        take_one(&self.inner.free_query_slots)
            .then(|| QueryReservation { inner: Arc::clone(&self.inner) })
    }

    fn try_reserve_helper(&self) -> Option<HelperReservation<'_>> {
        take_one(&self.inner.idle_helpers).then(|| HelperReservation { inner: &self.inner })
    }

    /// Runs `a` and `b` at the same time and returns both results.
    ///
    /// `a` runs on the calling thread, `b` on the pool or, if no pool thread is idle, on the
    /// calling thread after `a`.
    pub fn join<A, B, RA, RB>(&self, a: A, b: B) -> (RA, RB)
    where
        A: FnOnce() -> RA,
        B: FnOnce() -> RB + Send,
        RB: Send,
    {
        let (ra, rb) = self.join_speculative(a, |_abandoned| b(), |_| true);
        (ra, rb.expect("`b` is run when it is always needed"))
    }

    /// Runs `a` and `b` at the same time, where `b` is only needed when `needs_b(&a's result)`.
    ///
    /// `a` runs on the calling thread. `b` is offered to the pool. Once `a` is done:
    /// - if `b` has not started, it runs on the calling thread when `needs_b` returns `true`
    ///   and is dropped otherwise;
    /// - if `b` has started and is not needed, the flag passed to `b` is set so that it can
    ///   stop early; the call still waits for `b` to return, because `b` may borrow from the
    ///   caller.
    ///
    /// Returns `None` for `b` when it did not run.
    pub fn join_speculative<A, B, N, RA, RB>(&self, a: A, b: B, needs_b: N) -> (RA, Option<RB>)
    where
        A: FnOnce() -> RA,
        B: FnOnce(&AtomicBool) -> RB + Send,
        N: FnOnce(&RA) -> bool,
        RB: Send,
    {
        let abandoned = AtomicBool::new(false);
        let Some(helper) = self.try_reserve_helper() else {
            let ra = a();
            let rb = needs_b(&ra).then(|| b(&abandoned));
            return (ra, rb);
        };

        let pending_b = Mutex::new(Some(b));
        let result_b = Mutex::new(None);
        let span = tracing::Span::current();

        let ra = self.inner.pool.in_place_scope(|scope| {
            scope.spawn(|_| {
                let _helper = helper;
                let b = pending_b.take_now();
                if let Some(b) = b {
                    let _entered = span.enter();
                    let rb = b(&abandoned);
                    *lock(&result_b) = Some(rb);
                }
            });

            let ra = a();
            let b = pending_b.take_now();
            let needed = needs_b(&ra);
            match b {
                Some(b) if needed => {
                    let rb = b(&abandoned);
                    *lock(&result_b) = Some(rb);
                }
                Some(_) => (),
                None if !needed => abandoned.store(true, Ordering::Relaxed),
                None => (),
            }
            ra
        });

        (ra, result_b.into_inner().unwrap_or_else(|e| e.into_inner()))
    }

    /// Applies `f` to every item, several items at the same time, and returns the results in
    /// the order of `items`.
    ///
    /// The calling thread works through the items in order; idle pool threads help it.
    pub fn map<T, R, F>(&self, items: Vec<T>, f: F) -> Vec<R>
    where
        T: Send,
        R: Send,
        F: Fn(T) -> R + Sync,
    {
        let len = items.len();
        if len <= 1 {
            return items.into_iter().map(f).collect();
        }

        let pending: Vec<_> = items.into_iter().map(|item| Mutex::new(Some(item))).collect();
        let results: Vec<Mutex<Option<R>>> = (0..len).map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        let work = || loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = pending.get(index) else { break };
            let item = item.take_now();
            if let Some(item) = item {
                let result = f(item);
                *lock(&results[index]) = Some(result);
            }
        };

        let span = tracing::Span::current();
        self.inner.pool.in_place_scope(|scope| {
            for _ in 1..len {
                let Some(helper) = self.try_reserve_helper() else { break };
                let (work, span) = (&work, &span);
                scope.spawn(move |_| {
                    let _helper = helper;
                    let _entered = span.enter();
                    work();
                });
            }
            work();
        });

        results
            .into_iter()
            .map(|result| {
                result
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                    .expect("every item was processed")
            })
            .collect()
    }
}

impl fmt::Debug for SearchThreads {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchThreads").field("threads", &self.threads()).finish()
    }
}

/// The right to run one more query of a multi-search at the same time as the others.
pub struct QueryReservation {
    inner: Arc<Inner>,
}

impl Drop for QueryReservation {
    fn drop(&mut self) {
        self.inner.free_query_slots.fetch_add(1, Ordering::Release);
    }
}

/// A pool thread promised to an offered piece of work, given back when the piece is done.
struct HelperReservation<'a> {
    inner: &'a Inner,
}

impl Drop for HelperReservation<'_> {
    fn drop(&mut self) {
        self.inner.idle_helpers.fetch_add(1, Ordering::Release);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

trait TakeNow<T> {
    /// Takes the value out, releasing the lock before returning.
    fn take_now(&self) -> Option<T>;
}

impl<T> TakeNow<T> for Mutex<Option<T>> {
    fn take_now(&self) -> Option<T> {
        lock(self).take()
    }
}

/// Decrements `counter` if it is not zero, and returns whether it did.
fn take_one(counter: &AtomicUsize) -> bool {
    counter.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1)).is_ok()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::SearchThreads;

    fn threads(n: usize) -> SearchThreads {
        SearchThreads::new(NonZeroUsize::new(n).unwrap()).unwrap()
    }

    #[test]
    fn map_keeps_the_order() {
        let threads = threads(4);
        let items: Vec<usize> = (0..1000).collect();
        let doubled = threads.map(items, |n| {
            if n % 97 == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            n * 2
        });
        assert_eq!(doubled, (0..1000).map(|n| n * 2).collect::<Vec<_>>());
    }

    #[test]
    fn nested_calls_finish_and_give_the_threads_back() {
        let threads = threads(2);
        let sums = threads.map((0..16).collect(), |n: usize| {
            let (a, b) = threads.join(
                || threads.map((0..n).collect(), |m| m + 1).into_iter().sum::<usize>(),
                || threads.map((0..n).collect(), |m| m * 2).into_iter().sum::<usize>(),
            );
            a + b
        });
        let expected: Vec<usize> = (0..16)
            .map(|n: usize| (1..=n).sum::<usize>() + (0..n).map(|m| m * 2).sum::<usize>())
            .collect();
        assert_eq!(sums, expected);
        assert_eq!(threads.inner.idle_helpers.load(Ordering::Acquire), 2);
        assert_eq!(threads.inner.free_query_slots.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a_busy_pool_runs_everything_on_the_caller() {
        let threads = threads(1);
        let release = AtomicBool::new(false);
        let busy = AtomicBool::new(false);
        std::thread::scope(|s| {
            // Keep the only pool thread busy: the caller waits until `b` started on the pool.
            let blocker = s.spawn(|| {
                threads.join(
                    || {
                        while !busy.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                    },
                    || {
                        busy.store(true, Ordering::Release);
                        while !release.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                    },
                )
            });
            while !busy.load(Ordering::Acquire) {
                std::thread::yield_now();
            }

            let caller = std::thread::current().id();
            let ran_on = threads.map((0..4).collect(), |_: usize| std::thread::current().id());
            assert!(ran_on.iter().all(|id| *id == caller));

            release.store(true, Ordering::Release);
            blocker.join().unwrap();
        });
    }

    #[test]
    fn speculative_work_is_skipped_or_abandoned() {
        let threads = threads(2);
        let started = AtomicUsize::new(0);
        for _ in 0..50 {
            let (a, b) = threads.join_speculative(
                || 1,
                |abandoned| {
                    started.fetch_add(1, Ordering::Relaxed);
                    while !abandoned.load(Ordering::Relaxed) {
                        std::thread::yield_now();
                    }
                    2
                },
                |_| false,
            );
            assert_eq!(a, 1);
            // either the caller dropped `b` before it started, or `b` saw the flag and stopped
            assert!(b.is_none() || b == Some(2));
        }

        let (a, b) = threads.join_speculative(|| 1, |_| 2, |_| true);
        assert_eq!((a, b), (1, Some(2)));
    }

    #[test]
    #[should_panic(expected = "boom")]
    fn a_panic_in_a_helper_reaches_the_caller() {
        let threads = threads(2);
        threads.map((0..64).collect(), |n: usize| {
            if n == 40 {
                panic!("boom");
            }
            std::thread::sleep(Duration::from_millis(1));
        });
    }
}
