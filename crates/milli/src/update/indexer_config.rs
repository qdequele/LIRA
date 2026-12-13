use std::num::NonZeroUsize;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use either::Either;
use grenad::CompressionType;
use serde::{Deserialize, Serialize};

use super::GrenadParameters;
use crate::thread_pool_no_abort::ThreadPoolNoAbort;
use crate::{EmbedderFailureModes, SearchLoad, ThreadPoolNoAbortBuilder};

#[derive(Debug)]
pub struct StaticIndexerConfig {
    pub log_every_n: Option<usize>,
    pub max_nb_chunks: Option<usize>,
    pub documents_chunk_size: Option<usize>,
    pub max_memory: Option<usize>,
    pub max_threads: Option<usize>,
    pub chunk_compression_type: CompressionType,
    pub chunk_compression_level: Option<u32>,
    pub thread_pool: ThreadPoolNoAbort,
    pub max_positions_per_attributes: Option<u32>,
    pub skip_index_budget: bool,
    pub word_pair_ids: bool,
    pub numeric_cache_keys: bool,
    pub parallel_cache_freeze: bool,
    pub ordered_index_writes: bool,
    pub writer_leaf_finger: bool,
    pub documents_compression: bool,
    pub ordered_document_writes: bool,
    pub equality_only_number_levels: bool,
    pub equality_only_facet_values: bool,
    pub s3_snapshot_options: Option<S3SnapshotOptions>,
    pub embedder_failure_modes: EmbedderFailureModes,
    /// `Some` when each batch chooses its number of indexing threads from the search load
    /// (`--experimental-adaptive-indexing-threads`); `None` when every batch uses `thread_pool`.
    pub adaptive_indexing_threads: Option<AdaptiveIndexingThreads>,
}

impl StaticIndexerConfig {
    pub fn grenad_parameters(&self) -> GrenadParameters {
        GrenadParameters {
            chunk_compression_type: self.chunk_compression_type,
            chunk_compression_level: self.chunk_compression_level,
            max_memory: self.max_memory,
            max_nb_chunks: self.max_nb_chunks,
            word_pair_ids: self.word_pair_ids,
            numeric_cache_keys: self.numeric_cache_keys,
            parallel_cache_freeze: self.parallel_cache_freeze,
            ordered_index_writes: self.ordered_index_writes,
            writer_leaf_finger: self.writer_leaf_finger,
            documents_compression: self.documents_compression,
            ordered_document_writes: self.ordered_document_writes,
            equality_only_number_levels: self.equality_only_number_levels,
            equality_only_facet_values: self.equality_only_facet_values,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct RuntimeTogglableFeatures {
    pub metrics: bool,
    pub logs_route: bool,
    pub tasks_streaming_route: bool,
    pub edit_documents_by_function: bool,
    pub contains_filter: bool,
    pub dynamic_search_rules: bool,
    pub network: bool,
    pub get_task_documents_route: bool,
    pub task_queue_compaction_route: bool,
    pub composite_embedders: bool,
    pub chat_completions: bool,
    pub multimodal: bool,
    pub foreign_keys: bool,
    pub legacy_search: Option<bool>,
    pub mcp_route: bool,
    pub ignore_embedder_failure: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct IndexerConfig<'a> {
    static_indexer_config: &'a StaticIndexerConfig,
    runtime_features: RuntimeTogglableFeatures,
    /// The pool of the batch, when it is not the static one (see [`Self::with_thread_pool`]).
    thread_pool: Option<&'a ThreadPoolNoAbort>,
}

impl<'a> IndexerConfig<'a> {
    pub fn new(
        static_indexer_config: &'a StaticIndexerConfig,
        runtime_features: RuntimeTogglableFeatures,
    ) -> Self {
        Self { static_indexer_config, runtime_features, thread_pool: None }
    }

    /// Makes [`Self::thread_pool`] return `thread_pool`, the pool of the batch.
    pub fn with_thread_pool(self, thread_pool: &'a ThreadPoolNoAbort) -> Self {
        Self { thread_pool: Some(thread_pool), ..self }
    }

    pub fn grenad_parameters(&self) -> GrenadParameters {
        self.static_indexer_config.grenad_parameters()
    }

    pub fn thread_pool(&self) -> &ThreadPoolNoAbort {
        self.thread_pool.unwrap_or(&self.static_indexer_config.thread_pool)
    }

    /// The thread pool of a batch. Take it once at the start of a batch, so that the whole
    /// batch runs on one pool.
    ///
    /// Without `--experimental-adaptive-indexing-threads`, it is the static pool. With it, it
    /// is a pool whose size is chosen from the search load of the last 60 seconds (see
    /// [`adaptive_thread_count`]).
    pub fn batch_thread_pool(&self) -> crate::Result<BatchThreadPool<'a>> {
        match &self.static_indexer_config.adaptive_indexing_threads {
            None => Ok(BatchThreadPool::Static(&self.static_indexer_config.thread_pool)),
            Some(adaptive) => Ok(BatchThreadPool::Adaptive(adaptive.pool()?)),
        }
    }

    /// The search load the search queue must record, when the indexing threads depend on it.
    pub fn search_load(&self) -> Option<&'a Arc<SearchLoad>> {
        self.static_indexer_config.adaptive_indexing_threads.as_ref().map(|a| &a.search_load)
    }

    pub fn embedder_failure_modes(&self) -> EmbedderFailureModes {
        if self.runtime_features.ignore_embedder_failure {
            EmbedderFailureModes::ignore_all()
        } else {
            self.static_indexer_config.embedder_failure_modes
        }
    }

    pub fn log_every_n(&self) -> Option<usize> {
        self.static_indexer_config.log_every_n
    }

    pub fn documents_chunk_size(&self) -> Option<usize> {
        self.static_indexer_config.documents_chunk_size
    }

    pub fn max_positions_per_attributes(&self) -> Option<u32> {
        self.static_indexer_config.max_positions_per_attributes
    }

    pub fn skip_index_budget(&self) -> bool {
        self.static_indexer_config.skip_index_budget
    }

    pub fn max_memory(&self) -> Option<usize> {
        self.static_indexer_config.max_memory
    }

    pub fn dump_import_static_config(self) -> Either<StaticIndexerConfig, &'a StaticIndexerConfig> {
        // Use all cpus to process dump if `max_indexing_threads` not configured
        if self.static_indexer_config.max_threads.is_none() {
            let (thread_pool, _) = default_thread_pool_and_threads();
            Either::Left(StaticIndexerConfig {
                thread_pool,
                s3_snapshot_options: self.static_indexer_config.s3_snapshot_options.clone(),
                adaptive_indexing_threads: None,
                ..*self.static_indexer_config
            })
        } else {
            Either::Right(self.static_indexer_config)
        }
    }
}

#[derive(Debug, Clone)]
pub struct S3SnapshotOptions {
    pub s3_bucket_url: String,
    pub s3_bucket_region: String,
    pub s3_bucket_name: String,
    pub s3_snapshot_prefix: String,
    pub s3_access_key: Option<String>,
    pub s3_secret_key: Option<String>,
    pub s3_role_arn: Option<String>,
    pub s3_web_identity_token_file: Option<PathBuf>,
    pub s3_max_in_flight_parts: NonZeroUsize,
    pub s3_compression_level: u32,
    pub s3_signature_duration: Duration,
    pub s3_multipart_part_size: u64,
}

/// By default use only 1 thread for indexing in tests
#[cfg(test)]
pub fn default_thread_pool_and_threads() -> (ThreadPoolNoAbort, Option<usize>) {
    let pool = ThreadPoolNoAbortBuilder::new_for_indexing()
        .num_threads(1)
        .build()
        .expect("failed to build default rayon thread pool");

    (pool, Some(1))
}

#[cfg(not(test))]
pub fn default_thread_pool_and_threads() -> (ThreadPoolNoAbort, Option<usize>) {
    let pool = ThreadPoolNoAbortBuilder::new_for_indexing()
        .build()
        .expect("failed to build default rayon thread pool");

    (pool, None)
}

impl Default for StaticIndexerConfig {
    fn default() -> Self {
        let (thread_pool, max_threads) = default_thread_pool_and_threads();

        Self {
            max_threads,
            thread_pool,
            log_every_n: None,
            max_nb_chunks: None,
            documents_chunk_size: None,
            max_memory: None,
            chunk_compression_type: CompressionType::None,
            chunk_compression_level: None,
            max_positions_per_attributes: None,
            skip_index_budget: false,
            word_pair_ids: false,
            numeric_cache_keys: false,
            parallel_cache_freeze: false,
            ordered_index_writes: false,
            writer_leaf_finger: false,
            documents_compression: false,
            ordered_document_writes: false,
            equality_only_number_levels: false,
            equality_only_facet_values: false,
            s3_snapshot_options: None,
            embedder_failure_modes: EmbedderFailureModes::default(),
            adaptive_indexing_threads: None,
        }
    }
}

/// The number of indexing threads of a batch, from `cap`, the most it can use, and
/// `search_peak`, the peak number of search requests in the instance at once over the last
/// minute.
///
/// With no search, the batch uses `cap` threads. Otherwise it leaves two threads per search
/// request and one more for the database writer, without going under a quarter of `cap` (at
/// least one thread). One thread per search request was too few: searches need about one core
/// each, and the server's other threads need cores too.
pub fn adaptive_thread_count(cap: usize, search_peak: usize) -> usize {
    let cap = cap.max(1);
    let floor = (cap / 4).max(1);
    let wanted = if search_peak == 0 {
        cap
    } else {
        cap.saturating_sub(search_peak.saturating_mul(2).saturating_add(1))
    };
    wanted.clamp(floor, cap)
}

/// What a batch needs to choose its number of indexing threads from the search load.
#[derive(Debug)]
pub struct AdaptiveIndexingThreads {
    /// The most threads a batch can use.
    cap: usize,
    search_load: Arc<SearchLoad>,
    /// The last pool built. Batches that choose the same size share it, so that batches
    /// processed at the same time do not each have their own pool.
    last_pool: Mutex<Option<Arc<ThreadPoolNoAbort>>>,
}

impl AdaptiveIndexingThreads {
    /// `cap` is the most threads a batch can use: `--max-indexing-threads` when it is set,
    /// otherwise the number of logical cores.
    pub fn new(cap: usize, search_load: Arc<SearchLoad>) -> Self {
        Self { cap: cap.max(1), search_load, last_pool: Mutex::new(None) }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn search_load(&self) -> &Arc<SearchLoad> {
        &self.search_load
    }

    /// The pool of a new batch: the last pool if it has the chosen size, else a new pool that
    /// replaces it. A replaced pool stops when the last batch that uses it ends.
    fn pool(&self) -> crate::Result<Arc<ThreadPoolNoAbort>> {
        let search_peak = self.search_load.peak();
        let threads = adaptive_thread_count(self.cap, search_peak);
        tracing::debug!(
            target: "indexing::threads",
            threads,
            search_peak,
            cap = self.cap,
            "Chose the number of indexing threads of the batch"
        );

        let mut last_pool = self.last_pool.lock().unwrap_or_else(PoisonError::into_inner);
        match &*last_pool {
            Some(pool) if pool.current_num_threads() == threads => Ok(pool.clone()),
            _ => {
                let pool = Arc::new(
                    ThreadPoolNoAbortBuilder::new_for_indexing().num_threads(threads).build()?,
                );
                *last_pool = Some(pool.clone());
                Ok(pool)
            }
        }
    }
}

/// The thread pool of a batch, from [`IndexerConfig::batch_thread_pool`].
pub enum BatchThreadPool<'a> {
    /// The pool built at startup.
    Static(&'a ThreadPoolNoAbort),
    /// A pool sized for this batch.
    Adaptive(Arc<ThreadPoolNoAbort>),
}

impl Deref for BatchThreadPool<'_> {
    type Target = ThreadPoolNoAbort;

    fn deref(&self) -> &ThreadPoolNoAbort {
        match self {
            BatchThreadPool::Static(pool) => pool,
            BatchThreadPool::Adaptive(pool) => pool,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_thread_count_from_search_peak() {
        assert_eq!(adaptive_thread_count(32, 0), 32);
        assert_eq!(adaptive_thread_count(32, 1), 29);
        assert_eq!(adaptive_thread_count(32, 2), 27);
        assert_eq!(adaptive_thread_count(32, 3), 25);
        assert_eq!(adaptive_thread_count(32, 8), 15);
        assert_eq!(adaptive_thread_count(32, 100), 8);
        assert_eq!(adaptive_thread_count(1, 0), 1);
        assert_eq!(adaptive_thread_count(1, 5), 1);
        assert_eq!(adaptive_thread_count(2, 0), 2);
        assert_eq!(adaptive_thread_count(2, 1), 1);
        assert_eq!(adaptive_thread_count(0, 0), 1);
    }

    #[test]
    fn static_pool_without_the_option() {
        let config = StaticIndexerConfig::default();
        let indexer_config = IndexerConfig::new(&config, RuntimeTogglableFeatures::default());
        let pool = indexer_config.batch_thread_pool().unwrap();
        assert!(matches!(pool, BatchThreadPool::Static(_)));
        assert!(std::ptr::eq(&*pool, &config.thread_pool));
        assert!(indexer_config.search_load().is_none());
    }

    #[test]
    fn adaptive_pool_is_shared_while_its_size_holds() {
        let search_load = Arc::new(SearchLoad::new());
        let config = StaticIndexerConfig {
            adaptive_indexing_threads: Some(AdaptiveIndexingThreads::new(4, search_load.clone())),
            ..Default::default()
        };
        let indexer_config = IndexerConfig::new(&config, RuntimeTogglableFeatures::default());

        let first = indexer_config.batch_thread_pool().unwrap();
        assert_eq!(first.current_num_threads(), 4);
        let second = indexer_config.batch_thread_pool().unwrap();
        assert!(std::ptr::eq(&*first, &*second));

        // A search arrives: 4 - 2 * 1 - 1 = 1 thread, in a new pool.
        search_load.record(1);
        let third = indexer_config.batch_thread_pool().unwrap();
        assert_eq!(third.current_num_threads(), 1);
        assert!(!std::ptr::eq(&*first, &*third));
        // The first pool still works for the batches that hold it.
        assert_eq!(first.install(rayon::current_num_threads).unwrap(), 4);

        let batch_config = indexer_config.with_thread_pool(&third);
        assert!(std::ptr::eq(batch_config.thread_pool(), &*third));
    }
}
