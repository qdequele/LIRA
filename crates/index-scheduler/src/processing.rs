use std::sync::Arc;

use meilisearch_types::milli::progress::{
    AtomicSubStep, NamedStep, Progress, ProgressVerbosityMode, ProgressView,
};
use meilisearch_types::milli::{make_atomic_progress, make_enum_progress};
use roaring::RoaringBitmap;

use crate::utils::ProcessingBatch;

#[derive(Clone, Default)]
pub struct ProcessingTasks {
    /// The first batch that is processing.
    pub batch: Option<Arc<ProcessingBatch>>,
    /// The list of tasks ids that are currently running, in every processing batch.
    pub processing: Arc<RoaringBitmap>,
    /// The progress of the first batch.
    pub progress: Option<Progress>,
    /// The other batches processing at the same time as the first one, each on its own index.
    ///
    /// Always empty unless `--experimental-max-concurrent-index-batches` is above 1.
    pub concurrent: Vec<ConcurrentBatch>,
}

/// A batch that is processing at the same time as [`ProcessingTasks::batch`].
#[derive(Clone)]
pub struct ConcurrentBatch {
    pub batch: Arc<ProcessingBatch>,
    /// The ids of the tasks of this batch.
    pub tasks: Arc<RoaringBitmap>,
    pub progress: Progress,
}

/// A view on one of the processing batches.
pub struct RunningBatch {
    pub batch: Arc<ProcessingBatch>,
    pub tasks: RoaringBitmap,
    pub progress: Option<Progress>,
}

impl ProcessingTasks {
    /// Creates an empty `ProcessingAt` struct.
    pub fn new() -> ProcessingTasks {
        ProcessingTasks::default()
    }

    pub fn get_progress_view(&self) -> Option<ProgressView> {
        self.progress.as_ref()?.as_progress_view()
    }

    /// Stores the currently processing tasks, and the date time at which it started.
    pub fn start_processing(
        &mut self,
        processing_batch: ProcessingBatch,
        processing: RoaringBitmap,
    ) -> Progress {
        self.batch = Some(Arc::new(processing_batch));
        self.processing = Arc::new(processing);
        self.concurrent.clear();
        let progress = Progress::new(ProgressVerbosityMode::Info);
        progress.update_progress(BatchProgress::ProcessingTasks);
        self.progress = Some(progress.clone());

        progress
    }

    /// Adds a batch that processes at the same time as the one given to [`Self::start_processing`].
    pub fn start_processing_concurrent(
        &mut self,
        processing_batch: ProcessingBatch,
        tasks: RoaringBitmap,
    ) -> Progress {
        let mut processing = (*self.processing).clone();
        processing |= &tasks;
        self.processing = Arc::new(processing);
        let progress = Progress::new(ProgressVerbosityMode::Info);
        progress.update_progress(BatchProgress::ProcessingTasks);
        self.concurrent.push(ConcurrentBatch {
            batch: Arc::new(processing_batch),
            tasks: Arc::new(tasks),
            progress: progress.clone(),
        });
        progress
    }

    /// Removes one finished batch, leaving the others processing.
    ///
    /// When the first batch is removed, the next one takes its place.
    pub fn finish_batch(&mut self, batch_uid: u32) {
        let tasks = match self.running().into_iter().find(|running| running.batch.uid == batch_uid)
        {
            Some(running) => running.tasks,
            None => return,
        };
        let mut processing = (*self.processing).clone();
        processing -= &tasks;
        self.processing = Arc::new(processing);

        if self.batch.as_ref().is_some_and(|batch| batch.uid == batch_uid) {
            if self.concurrent.is_empty() {
                self.batch = None;
                self.progress = None;
            } else {
                let next = self.concurrent.remove(0);
                self.batch = Some(next.batch);
                self.progress = Some(next.progress);
            }
        } else {
            self.concurrent.retain(|concurrent| concurrent.batch.uid != batch_uid);
        }
    }

    /// Set the processing tasks to an empty list
    pub fn stop_processing(&mut self) -> Self {
        Self {
            batch: std::mem::take(&mut self.batch),
            processing: std::mem::take(&mut self.processing),
            progress: std::mem::take(&mut self.progress),
            concurrent: std::mem::take(&mut self.concurrent),
        }
    }

    /// Returns `true` if there, at least, is one task that is currently processing that we must stop.
    pub fn must_cancel_processing_tasks(&self, canceled_tasks: &RoaringBitmap) -> bool {
        !self.processing.is_disjoint(canceled_tasks)
    }

    /// Every processing batch with its tasks, the first batch first.
    pub fn running(&self) -> Vec<RunningBatch> {
        let mut running = Vec::with_capacity(1 + self.concurrent.len());
        if let Some(batch) = &self.batch {
            let mut tasks = (*self.processing).clone();
            for concurrent in &self.concurrent {
                tasks -= &*concurrent.tasks;
            }
            running.push(RunningBatch {
                batch: batch.clone(),
                tasks,
                progress: self.progress.clone(),
            });
        }
        for concurrent in &self.concurrent {
            running.push(RunningBatch {
                batch: concurrent.batch.clone(),
                tasks: (*concurrent.tasks).clone(),
                progress: Some(concurrent.progress.clone()),
            });
        }
        running
    }

    /// The ids of the processing batches.
    pub fn batch_uids(&self) -> RoaringBitmap {
        self.batch
            .iter()
            .map(|batch| batch.uid)
            .chain(self.concurrent.iter().map(|concurrent| concurrent.batch.uid))
            .collect()
    }

    /// The processing batch with this id, if any.
    pub fn running_batch(&self, batch_uid: u32) -> Option<RunningBatch> {
        if self.concurrent.is_empty() {
            // Avoid copying the bitmap in the common case of a single batch.
            let batch = self.batch.as_ref().filter(|batch| batch.uid == batch_uid)?;
            return Some(RunningBatch {
                batch: batch.clone(),
                tasks: (*self.processing).clone(),
                progress: self.progress.clone(),
            });
        }
        self.running().into_iter().find(|running| running.batch.uid == batch_uid)
    }

    /// The processing batch that contains this task, if any.
    pub fn batch_of_task(&self, task_uid: u32) -> Option<&Arc<ProcessingBatch>> {
        if !self.processing.contains(task_uid) {
            return None;
        }
        self.concurrent
            .iter()
            .find(|concurrent| concurrent.tasks.contains(task_uid))
            .map(|concurrent| &concurrent.batch)
            .or(self.batch.as_ref())
    }
}

make_enum_progress! {
    pub enum BatchProgress {
        ProcessingTasks,
        WritingTasksToDisk,
    }
}

make_enum_progress! {
    pub enum FinalizingIndexStep {
        Committing,
        ComputingStats,
    }
}

make_enum_progress! {
    pub enum TaskCancelationProgress {
        RetrievingTasks,
        CancelingUpgrade,
        CleaningCompactionLeftover,
        UpdatingTasks,
    }
}

make_enum_progress! {
    pub enum TaskDeletionProgress {
        RetrievingTasks,
        RetrievingBatchTasks,
        DeletingTasksDateTime,
        DeletingBatchesDateTime,
        DeletingTasksMetadata,
        DeletingBatchesMetadata,
        DeletingTasks,
        DeletingBatches,
    }
}

make_enum_progress! {
    pub enum UpgradeIndexesProgress {
        UpgradingUserIndexes,
        UpgradingDsrIndex,
    }
}

make_enum_progress! {
    pub enum SnapshotCreationProgress {
        StartTheSnapshotCreation,
        SnapshotTheIndexScheduler,
        SnapshotTheUpdateFiles,
        SnapshotTheIndexes,
        SnapshotTheApiKeys,
        CreateTheTarball,
    }
}

make_enum_progress! {
    pub enum DumpCreationProgress {
        StartTheDumpCreation,
        DumpTheApiKeys,
        DumpTheChatCompletionSettings,
        DumpTheTasks,
        DumpTheBatches,
        DumpTheIndexes,
        DumpTheExperimentalFeatures,
        DumpTheWebhooks,
        DumpDynamicSearchRules,
        CompressTheDump,
    }
}

make_enum_progress! {
    pub enum CreateIndexProgress {
        CreatingTheIndex,
    }
}

make_enum_progress! {
    pub enum UpdateIndexProgress {
        UpdatingTheIndex,
    }
}

make_enum_progress! {
    pub enum DeleteIndexProgress {
        DeletingTheIndex,
    }
}

make_enum_progress! {
    pub enum SwappingTheIndexes {
        EnsuringCorrectnessOfTheSwap,
        SwappingTheIndexes,
    }
}

make_enum_progress! {
    pub enum IndexCompaction {
        RetrieveTheIndex,
        CreateTemporaryFile,
        CopyAndCompactTheIndex,
        PersistTheCompactedIndex,
        CloseTheIndex,
        ReopenTheIndex,
    }
}

make_enum_progress! {
    pub enum InnerSwappingTwoIndexes {
        RetrieveTheTasks,
        UpdateTheTasks,
        UpdateTheIndexesMetadata,
    }
}

make_enum_progress! {
    pub enum DocumentOperationProgress {
        RetrievingConfig,
        ComputingDocumentChanges,
        ReadingPayloadStats,
        Indexing,
    }
}

make_enum_progress! {
    pub enum DocumentEditionProgress {
        RetrievingConfig,
        ComputingDocumentChanges,
        Indexing,
    }
}

make_enum_progress! {
    pub enum DocumentDeletionProgress {
        RetrievingConfig,
        DeleteDocuments,
        Indexing,
    }
}

make_enum_progress! {
    pub enum SettingsProgress {
        RetrievingAndMergingTheSettings,
        ApplyTheSettings,
    }
}

make_enum_progress! {
    pub enum Export {
        EnsuringCorrectnessOfTheTarget,
        ExportingTheSettings,
        ExportingTheDocuments,
    }
}

pub mod network {
    use meilisearch_types::milli::make_enum_progress;
    use meilisearch_types::tasks::network::NetworkTopologyState as DbNetworkTopologyState;

    make_enum_progress! {
            pub enum NetworkTopologyState {
                WaitingForOlderTasks,
                ExportingDocuments,
                ImportingDocuments,
                WaitingForOthers,
                DeletingDocuments,
                Finished,
        }
    }

    impl From<DbNetworkTopologyState> for self::NetworkTopologyState {
        fn from(value: DbNetworkTopologyState) -> Self {
            match value {
                DbNetworkTopologyState::WaitingForOlderTasks => Self::WaitingForOlderTasks,
                DbNetworkTopologyState::ExportingDocuments => Self::ExportingDocuments,
                DbNetworkTopologyState::ImportingDocuments => Self::ImportingDocuments,
                DbNetworkTopologyState::WaitingForOthers => Self::WaitingForOthers,
                DbNetworkTopologyState::DeletingDocuments => Self::DeletingDocuments,
                DbNetworkTopologyState::Finished => Self::Finished,
            }
        }
    }

    #[cfg(feature = "enterprise")] // only used in enterprise edition for now
    /// used in VariableNamedStep while ExportingDocuments
    pub enum ExportIndex {}

    #[cfg(feature = "enterprise")] // only used in enterprise edition for now
    /// used in VariableNamedStep while deleting documents
    pub enum DeleteDocumentsFromIndex {}

    #[cfg(feature = "enterprise")] // only used in enterprise edition for now
    /// used in VariableNamedStep while waiting for other remotes to finish importing
    pub enum ImportRemotes {}
}

make_atomic_progress!(Task alias AtomicTaskStep => "task" );
make_atomic_progress!(Document alias AtomicDocumentStep => "document" );
make_atomic_progress!(Index alias AtomicIndexStep => "index" );
make_atomic_progress!(Batch alias AtomicBatchStep => "batch" );
make_atomic_progress!(UpdateFile alias AtomicUpdateFileStep => "update file" );

#[cfg(test)]
mod test {
    use std::sync::atomic::Ordering;

    use meili_snap::{json_string, snapshot};

    use super::*;

    #[test]
    fn one_level() {
        let mut processing = ProcessingTasks::new();
        processing.start_processing(ProcessingBatch::new(0), RoaringBitmap::new());
        snapshot!(json_string!(processing.get_progress_view()), @r#"
        {
          "steps": [
            {
              "currentStep": "processing tasks",
              "finished": 0,
              "total": 2
            }
          ],
          "percentage": 0.0
        }
        "#);
        processing.progress.as_ref().unwrap().update_progress(BatchProgress::WritingTasksToDisk);
        snapshot!(json_string!(processing.get_progress_view()), @r#"
        {
          "steps": [
            {
              "currentStep": "writing tasks to disk",
              "finished": 1,
              "total": 2
            }
          ],
          "percentage": 50.0
        }
        "#);
    }

    #[test]
    fn task_progress() {
        let mut processing = ProcessingTasks::new();
        processing.start_processing(ProcessingBatch::new(0), RoaringBitmap::new());
        let (atomic, tasks) = AtomicTaskStep::new(10);
        processing.progress.as_ref().unwrap().update_progress(tasks);
        snapshot!(json_string!(processing.get_progress_view()), @r#"
        {
          "steps": [
            {
              "currentStep": "processing tasks",
              "finished": 0,
              "total": 2
            },
            {
              "currentStep": "task",
              "finished": 0,
              "total": 10
            }
          ],
          "percentage": 0.0
        }
        "#);
        atomic.fetch_add(6, Ordering::Relaxed);
        snapshot!(json_string!(processing.get_progress_view()), @r#"
        {
          "steps": [
            {
              "currentStep": "processing tasks",
              "finished": 0,
              "total": 2
            },
            {
              "currentStep": "task",
              "finished": 6,
              "total": 10
            }
          ],
          "percentage": 30.000002
        }
        "#);
        processing.progress.as_ref().unwrap().update_progress(BatchProgress::WritingTasksToDisk);
        snapshot!(json_string!(processing.get_progress_view()), @r#"
        {
          "steps": [
            {
              "currentStep": "writing tasks to disk",
              "finished": 1,
              "total": 2
            }
          ],
          "percentage": 50.0
        }
        "#);
        let (atomic, tasks) = AtomicTaskStep::new(5);
        processing.progress.as_ref().unwrap().update_progress(tasks);
        atomic.fetch_add(4, Ordering::Relaxed);
        snapshot!(json_string!(processing.get_progress_view()), @r#"
        {
          "steps": [
            {
              "currentStep": "writing tasks to disk",
              "finished": 1,
              "total": 2
            },
            {
              "currentStep": "task",
              "finished": 4,
              "total": 5
            }
          ],
          "percentage": 90.0
        }
        "#);
    }
}
