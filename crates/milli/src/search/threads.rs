use std::fmt;
use std::num::NonZeroUsize;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Threads that search requests share to run their independent parts at the same time.
///
/// One `SearchThreads` is shared by every search request of the process. The thread that
/// runs a search keeps doing its share of the work: [`map`](Self::map) works through the
/// items on the calling thread and lets idle pool threads help, and work given to
/// [`offer`](Self::offer) runs on the calling thread when no pool thread has started it by
/// the time its result is needed. A search is therefore never slower to start than without
/// threads.
///
/// The pool threads are a process-wide budget: a piece of work is offered to the pool, and a
/// multi-search query runs beside the others, only while the budget has a thread for it. An
/// offered piece therefore starts at once, and the extra CPU that searches use is bounded by
/// the size of the pool.
///
/// Work is never offered from a pool thread: a pool thread that waited for the pool would run
/// other requests' work while it waits, and its own request would wait for that work.
#[derive(Clone)]
pub struct SearchThreads {
    inner: Arc<Inner>,
}

struct Inner {
    pool: rayon::ThreadPool,
    /// Number of pool threads not yet promised to a piece of work or to a query.
    idle_helpers: AtomicUsize,
}

impl SearchThreads {
    /// Builds a pool of `threads` threads.
    pub fn new(threads: NonZeroUsize) -> Result<Self, rayon::ThreadPoolBuildError> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.get())
            .thread_name(|index| format!("search-{index}"))
            .build()?;
        Ok(Self { inner: Arc::new(Inner { pool, idle_helpers: AtomicUsize::new(threads.get()) }) })
    }

    /// The number of threads in the pool.
    pub fn threads(&self) -> usize {
        self.inner.pool.current_num_threads()
    }

    /// Reserves the right to run one more query of a multi-search at the same time as the
    /// others, if the budget of the pool allows it.
    ///
    /// The query runs outside of the pool, but takes a thread from its budget. The
    /// reservation is released when the returned value is dropped.
    pub fn try_reserve_query(&self) -> Option<QueryReservation> {
        take_one(&self.inner.idle_helpers).then(|| QueryReservation {
            _reservation: Reservation { inner: Arc::clone(&self.inner) },
        })
    }

    fn try_reserve_helper(&self) -> Option<Reservation> {
        // A pool thread does not offer work: see the type's documentation.
        if self.inner.pool.current_thread_index().is_some() {
            return None;
        }
        take_one(&self.inner.idle_helpers).then(|| Reservation { inner: Arc::clone(&self.inner) })
    }

    /// Offers `job` to the pool, which starts it at once if the budget has a thread for it.
    ///
    /// `job` owns its data, so the pool can finish it after the returned [`Offered`] is
    /// dropped: dropping it cancels the job if it has not started, and leaves it to finish
    /// alone otherwise. [`Offered::wait`] runs the job on the calling thread if no pool thread
    /// started it.
    pub fn offer<R, J>(&self, job: J) -> Offered<R>
    where
        R: Send + 'static,
        J: FnOnce() -> R + Send + 'static,
    {
        let shared = Arc::new(OfferedState {
            state: Mutex::new(JobState::Pending(Box::new(job))),
            done: Condvar::new(),
        });
        if let Some(helper) = self.try_reserve_helper() {
            let shared = Arc::clone(&shared);
            let span = tracing::Span::current();
            self.inner.pool.spawn(move || {
                let job = {
                    let mut state = lock(&shared.state);
                    match std::mem::replace(&mut *state, JobState::Running) {
                        JobState::Pending(job) => job,
                        // the caller took the job back or dropped it
                        other => {
                            *state = other;
                            return;
                        }
                    }
                };
                let result = {
                    let _entered = span.enter();
                    // A panic must not unwind out of a spawned job: rayon aborts the process then.
                    panic::catch_unwind(AssertUnwindSafe(job))
                };
                // give the thread back before the caller can see the result
                drop(helper);
                *lock(&shared.state) = JobState::Done(result);
                shared.done.notify_all();
            });
        }
        Offered { shared: Some(shared) }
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
        // set when an item panicked, so that the other threads stop taking items
        let failed = AtomicBool::new(false);
        let work = || loop {
            if failed.load(Ordering::Relaxed) {
                break;
            }
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = pending.get(index) else { break };
            let item = item.take_now();
            if let Some(item) = item {
                let guard = FailOnUnwind(&failed);
                let result = f(item);
                std::mem::forget(guard);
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
    _reservation: Reservation,
}

/// A thread of the budget, given back when dropped.
struct Reservation {
    inner: Arc<Inner>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.inner.idle_helpers.fetch_add(1, Ordering::Release);
    }
}

/// Sets the flag if dropped while unwinding: `forget` it once the work returned.
struct FailOnUnwind<'a>(&'a AtomicBool);

impl Drop for FailOnUnwind<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

type Job<R> = Box<dyn FnOnce() -> R + Send>;

enum JobState<R> {
    Pending(Job<R>),
    Running,
    Done(std::thread::Result<R>),
    Taken,
}

struct OfferedState<R> {
    state: Mutex<JobState<R>>,
    done: Condvar,
}

/// A job given to [`SearchThreads::offer`].
pub struct Offered<R> {
    shared: Option<Arc<OfferedState<R>>>,
}

impl<R> Offered<R> {
    /// Returns the result of the job: runs it on the calling thread if no pool thread started
    /// it, or waits for the pool thread that runs it. A panic of the job resumes here.
    pub fn wait(mut self) -> R {
        let shared = self.shared.take().expect("an offered job is waited for once");
        let mut state = lock(&shared.state);
        loop {
            match std::mem::replace(&mut *state, JobState::Taken) {
                JobState::Pending(job) => {
                    drop(state);
                    return job();
                }
                JobState::Running => {
                    *state = JobState::Running;
                    state = shared.done.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                JobState::Done(Ok(result)) => return result,
                JobState::Done(Err(payload)) => panic::resume_unwind(payload),
                JobState::Taken => unreachable!("an offered job is taken once"),
            }
        }
    }
}

impl<R> Drop for Offered<R> {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            let mut state = lock(&shared.state);
            // cancel the job if it has not started; a running job finishes alone
            if matches!(*state, JobState::Pending(_)) {
                *state = JobState::Taken;
            }
        }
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
    use std::sync::Arc;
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
            let inner = threads.offer(move || (0..n).map(|m| m * 2).sum::<usize>());
            let a = threads.map((0..n).collect(), |m| m + 1).into_iter().sum::<usize>();
            a + inner.wait()
        });
        let expected: Vec<usize> = (0..16)
            .map(|n: usize| (1..=n).sum::<usize>() + (0..n).map(|m| m * 2).sum::<usize>())
            .collect();
        assert_eq!(sums, expected);
        assert_eq!(threads.inner.idle_helpers.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a_pool_thread_offers_nothing() {
        let threads = threads(2);
        let all_on_one_thread = threads.inner.pool.install(|| {
            let me = std::thread::current().id();
            let ran_on = threads.map((0..8).collect(), |_: usize| std::thread::current().id());
            let offered = threads.offer(|| std::thread::current().id());
            ran_on.iter().all(|id| *id == me) && offered.wait() == me
        });
        assert!(all_on_one_thread);
    }

    #[test]
    fn a_busy_pool_runs_everything_on_the_caller() {
        let threads = threads(1);
        let release = Arc::new(AtomicBool::new(false));
        let busy = Arc::new(AtomicBool::new(false));
        // Keep the only pool thread busy.
        let blocker = threads.offer({
            let (busy, release) = (Arc::clone(&busy), Arc::clone(&release));
            move || {
                busy.store(true, Ordering::Release);
                while !release.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }
        });
        while !busy.load(Ordering::Acquire) {
            std::thread::yield_now();
        }

        let caller = std::thread::current().id();
        let ran_on = threads.map((0..4).collect(), |_: usize| std::thread::current().id());
        assert!(ran_on.iter().all(|id| *id == caller));
        let offered = threads.offer(|| std::thread::current().id());
        assert_eq!(offered.wait(), caller);

        release.store(true, Ordering::Release);
        blocker.wait();
    }

    #[test]
    fn an_offered_job_is_cancelled_or_left_to_finish() {
        let threads = threads(2);
        let finished = Arc::new(AtomicUsize::new(0));
        for _ in 0..50 {
            let job = threads.offer({
                let finished = Arc::clone(&finished);
                move || {
                    std::thread::sleep(Duration::from_millis(1));
                    finished.fetch_add(1, Ordering::Relaxed);
                }
            });
            drop(job);
        }
        // the dropped jobs that started finish alone and give their thread back
        while threads.inner.idle_helpers.load(Ordering::Acquire) != 2 {
            std::thread::yield_now();
        }
        assert!(finished.load(Ordering::Relaxed) <= 50);

        let job = threads.offer(|| 2);
        assert_eq!(job.wait(), 2);
    }

    #[test]
    #[should_panic(expected = "offered boom")]
    fn a_panic_in_an_offered_job_reaches_the_caller() {
        let threads = threads(2);
        let job = threads.offer(|| -> usize { panic!("offered boom") });
        std::thread::sleep(Duration::from_millis(10));
        job.wait();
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
