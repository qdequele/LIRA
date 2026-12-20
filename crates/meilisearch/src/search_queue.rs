//! Bound the number of concurrent searches and the number waiting for a slot.
//!
//! Hold the permit until the search has freed its resources. Uncontended searches
//! take a slot immediately. Only requests that have to wait allocate a channel.
//! Free slots pass to the oldest waiter. A full queue still evicts a random
//! waiter to make room for a new request.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use meilisearch_types::milli::progress::Progress;
use meilisearch_types::milli::search::steps::TotalProcessingTimeStep;
use meilisearch_types::milli::SearchLoad;
use rand::rngs::StdRng;
use rand::RngExt as _;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

use crate::error::MeilisearchHttpError;

#[derive(Debug)]
pub struct SearchQueue {
    state: Arc<Mutex<State>>,
    capacity: usize,
    parallelism: NonZeroUsize,
    time_to_abort: Duration,
    batch_workers: Arc<Semaphore>,
}

/// A local batch has already acquired its request permit. Its blocking work
/// can wait only for the unused part of the queue timeout.
pub(crate) struct BatchBudget {
    workers: Arc<Semaphore>,
    remaining: Duration,
    capacity: usize,
}

impl BatchBudget {
    pub(crate) async fn acquire(
        self,
        progress: &Progress,
    ) -> Result<OwnedSemaphorePermit, MeilisearchHttpError> {
        let _step = progress.update_progress_scoped(TotalProcessingTimeStep::WaitInQueue);
        tokio::time::timeout(self.remaining, self.workers.acquire_owned())
            .await
            .map_err(|_| MeilisearchHttpError::TooManySearchRequests(self.capacity))?
            .map_err(|_| MeilisearchHttpError::SearchLimiterIsDown)
    }
}

/// Only slot accounting and waiter selection happen under the lock.
/// Never wait for a request or deliver a permit while holding it.
#[derive(Debug)]
struct State {
    running: usize,
    waiting: VecDeque<oneshot::Sender<Permit>>,
    rng: StdRng,
    search_load: Option<Arc<SearchLoad>>,
}

impl State {
    fn record_load(&self) {
        if let Some(load) = &self.search_load {
            load.record(self.running + self.waiting.len());
        }
    }

    fn release(&mut self) -> Option<oneshot::Sender<Permit>> {
        // Serving the oldest waiter bounds how often a queued request can
        // be overtaken when the instance stays saturated.
        let next = self.waiting.pop_front();
        // A handoff keeps the same slot occupied.
        if next.is_none() {
            self.running -= 1;
        }
        self.record_load();
        next
    }
}

/// Remove a request that was cancelled before it received a slot. Otherwise a
/// cancelled request could keep the queue full and displace another waiter.
struct WaitingSearch<'a> {
    state: &'a Mutex<State>,
    receiver: oneshot::Receiver<Permit>,
}

impl Drop for WaitingSearch<'_> {
    fn drop(&mut self) {
        // A completed handoff or eviction already removed the sender.
        if self.receiver.is_terminated() {
            return;
        }
        self.receiver.close();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.waiting.retain(|sender| !sender.is_closed());
        state.record_load();
        // If a concurrent handoff won the race, the receiver drops its permit
        // after this lock is released.
    }
}

/// A slot belongs to one permit until it is released or transferred.
#[must_use = "keep the permit alive until the search has finished"]
#[derive(Debug)]
pub struct Permit {
    state: Option<Arc<Mutex<State>>>,
}

impl Permit {
    /// Explicit release and cancellation use the same destructor.
    pub async fn drop(self) {
        drop(self);
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        while let Some(state) = self.state.take() {
            let next = state.lock().unwrap_or_else(PoisonError::into_inner).release();
            let Some(waiter) = next else { return };
            if let Err(mut undelivered) = waiter.send(Permit { state: Some(state) }) {
                // A cancelled receiver returns the permit. Retry without recursively
                // dropping a chain of permits if many waiters have gone away.
                self.state = undelivered.state.take();
            }
        }
    }
}

impl SearchQueue {
    pub fn new(capacity: usize, parallelism: NonZeroUsize) -> Self {
        Self::with_search_load(capacity, parallelism, None)
    }

    /// Also records the number of running and queued requests for adaptive indexing.
    pub fn with_search_load(
        capacity: usize,
        parallelism: NonZeroUsize,
        search_load: Option<Arc<SearchLoad>>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                running: 0,
                waiting: VecDeque::new(),
                rng: rand::make_rng(),
                search_load,
            })),
            capacity,
            parallelism,
            time_to_abort: Duration::from_secs(60),
            // Several requests per CPU can overlap I/O. Running as many CPU-only
            // batches at once makes their slowest queries wait for many timeslices.
            batch_workers: Arc::new(Semaphore::new(
                std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN).get(),
            )),
        }
    }

    pub fn with_time_to_abort(self, time_to_abort: Duration) -> Self {
        Self { time_to_abort, ..self }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn searches_running(&self) -> usize {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).running
    }

    pub fn searches_waiting(&self) -> usize {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).waiting.len()
    }

    /// Keep the returned permit for the lifetime of the search.
    pub async fn try_get_search_permit(
        &self,
        progress: &Progress,
    ) -> Result<Permit, MeilisearchHttpError> {
        let _step = progress.update_progress_scoped(TotalProcessingTimeStep::WaitInQueue);
        let now = Instant::now();
        let (receiver, evicted) = {
            let mut state =
                self.state.lock().map_err(|_| MeilisearchHttpError::SearchLimiterIsDown)?;
            if state.running < self.parallelism.get() {
                state.running += 1;
                state.record_load();
                (None, None)
            } else if self.capacity == 0 {
                return Err(MeilisearchHttpError::TooManySearchRequests(self.capacity));
            } else {
                let evicted = if state.waiting.len() == self.capacity {
                    let i = state.rng.random_range(0..self.capacity);
                    // Preserve the arrival order of the surviving waiters.
                    state.waiting.remove(i)
                } else {
                    None
                };
                let (sender, receiver) = oneshot::channel();
                state.waiting.push_back(sender);
                state.record_load();
                (Some(receiver), evicted)
            }
        };
        // Wake a displaced waiter after unlocking the queue.
        drop(evicted);
        let permit = match receiver {
            None => Permit { state: Some(Arc::clone(&self.state)) },
            Some(receiver) => {
                let mut waiting = WaitingSearch { state: &self.state, receiver };
                // Expire even if no running search releases a slot. Dropping
                // WaitingSearch also removes this request from the queue.
                let remaining = self.time_to_abort.saturating_sub(now.elapsed());
                tokio::time::timeout(remaining, &mut waiting.receiver)
                    .await
                    .map_err(|_| MeilisearchHttpError::TooManySearchRequests(self.capacity))?
                    .map_err(|_| MeilisearchHttpError::TooManySearchRequests(self.capacity))?
            }
        };

        // Do not start a search if it has waited beyond the configured deadline.
        if now.elapsed() > self.time_to_abort {
            Err(MeilisearchHttpError::TooManySearchRequests(self.capacity))
        } else {
            Ok(permit)
        }
    }

    pub(crate) async fn try_get_multi_search_permit(
        &self,
        progress: &Progress,
    ) -> Result<(Permit, BatchBudget), MeilisearchHttpError> {
        let start = Instant::now();
        let permit = self.try_get_search_permit(progress).await?;
        let budget = BatchBudget {
            workers: Arc::clone(&self.batch_workers),
            remaining: self.time_to_abort.saturating_sub(start.elapsed()),
            capacity: self.capacity,
        };
        Ok((permit, budget))
    }

    pub fn health(&self) -> Result<(), MeilisearchHttpError> {
        if self.state.is_poisoned() {
            Err(MeilisearchHttpError::SearchLimiterIsDown)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::time::Duration;

    use meili_snap::snapshot;
    use meilisearch_types::milli::progress::Progress;
    use meilisearch_types::milli::SearchLoad;

    use super::SearchQueue;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_handoffs_respect_the_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let queue = Arc::new(SearchQueue::new(32, NonZeroUsize::new(4).unwrap()));
        // Each wave holds all four slots until the whole wave has been admitted.
        let barrier = Arc::new(tokio::sync::Barrier::new(4));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let jobs = (0..32).map(|i| {
            let queue = queue.clone();
            let barrier = barrier.clone();
            let running = running.clone();
            let peak = peak.clone();
            tokio::spawn(async move {
                let permit = queue.try_get_search_permit(&Progress::quiet()).await.unwrap();
                let count = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(count, Ordering::SeqCst);
                barrier.wait().await;
                running.fetch_sub(1, Ordering::SeqCst);
                if i % 2 == 0 {
                    permit.drop().await;
                }
            })
        });
        tokio::time::timeout(Duration::from_secs(5), futures::future::try_join_all(jobs))
            .await
            .unwrap()
            .unwrap();
        meili_snap::snapshot!(peak.load(Ordering::SeqCst), @"4");
    }

    #[actix_rt::test]
    async fn local_batches_bound_cpu_work_without_occupying_every_request_slot() {
        use futures::FutureExt as _;

        let mut queue = SearchQueue::new(0, NonZeroUsize::new(3).unwrap());
        queue.batch_workers = Arc::new(tokio::sync::Semaphore::new(1));
        let progress = Progress::quiet();
        let (first, budget) = queue.try_get_multi_search_permit(&progress).await.unwrap();
        let worker = budget.acquire(&progress).await.unwrap();
        let (second, budget) = queue.try_get_multi_search_permit(&progress).await.unwrap();
        let mut next = Box::pin(budget.acquire(&progress));
        snapshot!(next.as_mut().now_or_never().is_none(), @"true");
        let single = queue.try_get_search_permit(&progress).await.unwrap();
        snapshot!(queue.searches_running(), @"3");
        let extra = queue.try_get_search_permit(&progress).await;
        snapshot!(extra.is_err(), @"true");

        // A cancelled request frees its admission permit. The in-flight
        // blocking query still owns the worker until that query returns.
        drop(first);
        snapshot!(next.as_mut().now_or_never().is_none(), @"true");
        drop(worker);
        let replacement = next.await.unwrap();
        drop((single, second, replacement));
        snapshot!(queue.searches_running(), @"0");
        snapshot!(queue.batch_workers.available_permits(), @"1");
    }

    #[actix_rt::test]
    async fn cancelled_and_expired_batches_release_their_place() {
        use futures::FutureExt as _;

        let mut queue = SearchQueue::new(0, NonZeroUsize::new(2).unwrap());
        queue.batch_workers = Arc::new(tokio::sync::Semaphore::new(1));
        let progress = Progress::quiet();
        let blocker = queue.batch_workers.acquire().await.unwrap();
        let (permit, budget) = queue.try_get_multi_search_permit(&progress).await.unwrap();
        snapshot!(budget.acquire(&progress).now_or_never().is_none(), @"true");
        drop(permit);
        let (permit, mut budget) = queue.try_get_multi_search_permit(&progress).await.unwrap();
        budget.remaining = Duration::ZERO;
        let expired = budget.acquire(&progress).await;
        snapshot!(expired.is_err(), @"true");
        drop((permit, blocker));
        snapshot!(queue.batch_workers.available_permits(), @"1");
        snapshot!(queue.searches_running(), @"0");
    }

    #[actix_rt::test]
    async fn explicit_release_returns_only_one_slot() {
        let queue = SearchQueue::new(0, NonZeroUsize::new(2).unwrap());
        let progress = Progress::quiet();
        let first = queue.try_get_search_permit(&progress).await.unwrap();
        let second = queue.try_get_search_permit(&progress).await.unwrap();
        first.drop().await;
        let replacement = queue.try_get_search_permit(&progress).await.unwrap();
        let extra = queue.try_get_search_permit(&progress).await;
        snapshot!(extra.is_err(), @"true");
        drop((second, replacement));
        snapshot!(queue.searches_running(), @"0");
    }

    #[actix_rt::test]
    async fn surviving_waiters_receive_slots_in_arrival_order() {
        use futures::FutureExt as _;

        let queue = SearchQueue::new(8, NonZeroUsize::MIN);
        let progress = Progress::quiet();
        let first = queue.try_get_search_permit(&progress).await.unwrap();
        let mut requests = Vec::new();
        for i in 0..10 {
            let mut request = Box::pin(queue.try_get_search_permit(&progress));
            assert!(futures::poll!(&mut request).is_pending());
            requests.push(request);
            if i == 6 {
                drop(requests.remove(2));
            }
        }

        // One request was cancelled and the last arrival evicted one random
        // waiter. Each survivor must be ready as soon as its predecessor exits.
        drop(first);
        let mut evicted = 0;
        for request in requests {
            match request.now_or_never().expect("an older waiter was skipped") {
                Ok(permit) => drop(permit),
                Err(super::MeilisearchHttpError::TooManySearchRequests(8)) => evicted += 1,
                Err(other) => panic!("unexpected admission error: {other}"),
            }
        }
        snapshot!(evicted, @"1");
        snapshot!(queue.searches_running(), @"0");
        snapshot!(queue.searches_waiting(), @"0");
    }

    #[actix_rt::test]
    async fn handoff_keeps_the_slot_occupied_and_records_load() {
        let load = Arc::new(SearchLoad::new());
        let queue = SearchQueue::with_search_load(1, NonZeroUsize::MIN, Some(load.clone()));
        let progress = Progress::quiet();
        let first = queue.try_get_search_permit(&progress).await.unwrap();
        snapshot!(queue.searches_running(), @"1");
        let mut next = Box::pin(queue.try_get_search_permit(&progress));
        assert!(futures::poll!(&mut next).is_pending());
        snapshot!(queue.searches_waiting(), @"1");
        snapshot!(load.peak(), @"2");
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(2), next).await.unwrap().unwrap();
        snapshot!(queue.searches_running(), @"1");
        snapshot!(queue.searches_waiting(), @"0");
        let mut next = Box::pin(queue.try_get_search_permit(&progress));
        assert!(futures::poll!(&mut next).is_pending());
        second.drop().await;
        drop(tokio::time::timeout(Duration::from_secs(2), next).await.unwrap().unwrap());
        snapshot!(queue.searches_running(), @"0");
    }

    #[actix_rt::test]
    async fn cancelled_waiters_do_not_leak_a_slot() {
        let queue = SearchQueue::new(2, NonZeroUsize::MIN);
        let progress = Progress::quiet();
        let first = queue.try_get_search_permit(&progress).await.unwrap();
        let mut cancelled = Box::pin(queue.try_get_search_permit(&progress));
        assert!(futures::poll!(&mut cancelled).is_pending());
        let mut next = Box::pin(queue.try_get_search_permit(&progress));
        assert!(futures::poll!(&mut next).is_pending());
        snapshot!(queue.searches_waiting(), @"2");
        drop(cancelled);
        snapshot!(queue.searches_waiting(), @"1");
        snapshot!(queue.searches_running(), @"1");
        drop(first);
        // Cancel after the handoff but before the request polls the receiver.
        drop(next);
        snapshot!(queue.searches_running(), @"0");
        snapshot!(queue.searches_waiting(), @"0");
    }

    #[actix_rt::test]
    async fn cancellation_racing_a_handoff_returns_the_slot() {
        let queue = SearchQueue::new(1, NonZeroUsize::MIN);
        let first = queue.try_get_search_permit(&Progress::quiet()).await.unwrap();
        // Recreate the race where the receiver has closed but its cancellation
        // guard has not yet acquired the lock to remove the sender.
        let (sender, receiver) = tokio::sync::oneshot::channel();
        queue.state.lock().unwrap().waiting.push_back(sender);
        drop(receiver);
        drop(first);
        snapshot!(queue.searches_running(), @"0");
        snapshot!(queue.searches_waiting(), @"0");
    }

    #[actix_rt::test]
    async fn replacing_a_waiter_keeps_the_running_permit() {
        let queue = SearchQueue::new(1, NonZeroUsize::MIN);
        let progress = Progress::quiet();
        let first = queue.try_get_search_permit(&progress).await.unwrap();
        let mut evicted = Box::pin(queue.try_get_search_permit(&progress));
        assert!(futures::poll!(&mut evicted).is_pending());
        let mut next = Box::pin(queue.try_get_search_permit(&progress));
        assert!(futures::poll!(&mut next).is_pending());
        let result = tokio::time::timeout(Duration::from_secs(2), evicted).await.unwrap();
        snapshot!(result.is_err(), @"true");
        snapshot!(queue.searches_waiting(), @"1");
        drop(first);
        drop(tokio::time::timeout(Duration::from_secs(2), next).await.unwrap().unwrap());
        snapshot!(queue.searches_running(), @"0");
    }

    #[actix_rt::test]
    async fn expired_search_returns_its_slot() {
        let queue = SearchQueue::new(1, NonZeroUsize::MIN);
        let progress = Progress::quiet();
        let first = queue.try_get_search_permit(&progress).await.unwrap();
        let queue = queue.with_time_to_abort(Duration::ZERO);
        let mut expired = Box::pin(queue.try_get_search_permit(&progress));
        assert!(futures::poll!(&mut expired).is_pending());
        drop(first);
        let result = tokio::time::timeout(Duration::from_secs(2), expired).await.unwrap();
        snapshot!(result.is_err(), @"true");
        snapshot!(queue.searches_running(), @"0");
    }

    #[actix_rt::test]
    async fn permit_can_outlive_the_queue_and_the_runtime() {
        let queue = SearchQueue::new(1, NonZeroUsize::MIN);
        let permit = queue.try_get_search_permit(&Progress::quiet()).await.unwrap();
        drop(queue);
        std::thread::spawn(move || drop(permit)).join().unwrap();
    }

    #[actix_rt::test]
    async fn search_queue_records_the_search_load() {
        let progress = Progress::quiet();
        let search_load = Arc::new(SearchLoad::new());
        let queue = SearchQueue::with_search_load(
            4,
            NonZeroUsize::new(2).unwrap(),
            Some(search_load.clone()),
        );
        assert_eq!(search_load.peak(), 0);

        let permit1 =
            tokio::time::timeout(Duration::from_secs(1), queue.try_get_search_permit(&progress))
                .await
                .unwrap()
                .unwrap();
        let permit2 =
            tokio::time::timeout(Duration::from_secs(1), queue.try_get_search_permit(&progress))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(search_load.peak(), 2);

        permit1.drop().await;
        permit2.drop().await;
        snapshot!(queue.searches_running(), @"0");
        // The peak of the last 60 seconds is still two.
        assert_eq!(search_load.peak(), 2);
    }

    #[actix_rt::test]
    async fn waiter_expires_before_slot_release() {
        let queue = SearchQueue::new(1, NonZeroUsize::MIN);
        let progress = Progress::quiet();
        let hold = queue.try_get_search_permit(&progress).await.unwrap();
        let queue = queue.with_time_to_abort(Duration::from_millis(20));
        let result = tokio::time::timeout(
            Duration::from_millis(200),
            queue.try_get_search_permit(&progress),
        )
        .await
        .expect("a queued search should expire even before a permit is released");
        assert!(matches!(result, Err(super::MeilisearchHttpError::TooManySearchRequests(_))));
        snapshot!(queue.searches_waiting(), @"0");
        snapshot!(queue.searches_running(), @"1");
        drop(hold);
        snapshot!(queue.searches_running(), @"0");
    }
}
