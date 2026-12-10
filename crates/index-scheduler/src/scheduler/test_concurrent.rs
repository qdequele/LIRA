//! Index batches on different indexes processed at the same time
//! (`--experimental-max-concurrent-index-batches`).

use meili_snap::snapshot;
use meilisearch_auth::AuthFilter;
use meilisearch_types::tasks::{KindWithContent, Status};
use roaring::RoaringBitmap;

use crate::insta_snapshot::snapshot_index_scheduler;
use crate::test_utils::Breakpoint::*;
use crate::test_utils::{
    index_creation_task, replace_document_import_task, sample_documents, FailureLocation,
    IndexSchedulerHandle,
};
use crate::{IndexScheduler, Query};

fn concurrent_scheduler(
    max_concurrent_index_batches: usize,
    planned_failures: Vec<(usize, FailureLocation)>,
) -> (IndexScheduler, IndexSchedulerHandle) {
    IndexScheduler::test_with_custom_config(planned_failures, |config| {
        config.max_concurrent_index_batches = max_concurrent_index_batches;
        None
    })
}

/// Register one document addition, of one document, per index, in this order.
fn register_document_additions(index_scheduler: &IndexScheduler, indexes: &[&'static str]) {
    for (i, index) in indexes.iter().enumerate() {
        let (file, documents_count) = sample_documents(index_scheduler, i as u128, i);
        file.persist().unwrap();
        index_scheduler
            .register(replace_document_import_task(index, Some("id"), i as u128, documents_count))
            .unwrap();
    }
}

/// The uid, status and batch uid of every task, as the task route shows them.
fn tasks_view(index_scheduler: &IndexScheduler) -> String {
    let (tasks, _) = index_scheduler
        .get_tasks_from_authorized_indexes(&Query::default(), &AuthFilter::default())
        .unwrap();
    let mut tasks: Vec<_> = tasks
        .into_iter()
        .map(|task| {
            format!("{} {} {:?} {:?}", task.uid, task.kind.as_kind(), task.status, task.batch_uid)
        })
        .collect();
    tasks.sort();
    tasks.join("\n")
}

/// The uid of every batch, whether it reports a progress, and its task statuses, as the batch
/// route shows them.
fn batches_view(index_scheduler: &IndexScheduler) -> String {
    let (batches, _) = index_scheduler
        .get_batches_from_authorized_indexes(&Query::default(), &AuthFilter::default())
        .unwrap();
    let mut batches: Vec<_> = batches
        .into_iter()
        .map(|batch| {
            let mut statuses: Vec<_> = batch.stats.status.keys().map(|s| s.to_string()).collect();
            statuses.sort();
            format!(
                "batch {} indexes {:?} progress {} statuses {:?}",
                batch.uid,
                batch.stats.index_uids.keys().collect::<Vec<_>>(),
                batch.progress.is_some(),
                statuses
            )
        })
        .collect();
    batches.sort();
    batches.join("\n")
}

#[test]
fn two_indexes_processed_together() {
    let (index_scheduler, mut handle) = concurrent_scheduler(2, vec![]);
    register_document_additions(&index_scheduler, &["catto", "doggo"]);

    handle.advance_till([Start, BatchCreated]);
    snapshot!(snapshot_index_scheduler(&index_scheduler), name: "both_batches_processing");
    assert!(index_scheduler.is_index_processing("catto").unwrap());
    assert!(index_scheduler.is_index_processing("doggo").unwrap());
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Processing Some(0)
    1 documentAdditionOrUpdate Processing Some(1)
    ");
    snapshot!(batches_view(&index_scheduler), @r#"
    batch 0 indexes ["catto"] progress true statuses ["processing"]
    batch 1 indexes ["doggo"] progress true statuses ["processing"]
    "#);
    let stats = index_scheduler.get_stats().unwrap();
    snapshot!(format!("{:?}", stats["statuses"]), @r#"{"canceled": 0, "enqueued": 0, "failed": 0, "processing": 2, "succeeded": 0}"#);

    handle.advance_till([
        InsideProcessBatch,
        InsideProcessBatch,
        ProcessBatchSucceeded,
        ProcessBatchSucceeded,
        AfterProcessing,
    ]);
    snapshot!(snapshot_index_scheduler(&index_scheduler), name: "both_batches_processed");
    assert!(!index_scheduler.is_index_processing("catto").unwrap());
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Succeeded Some(0)
    1 documentAdditionOrUpdate Succeeded Some(1)
    ");
    snapshot!(batches_view(&index_scheduler), @r#"
    batch 0 indexes ["catto"] progress false statuses ["succeeded"]
    batch 1 indexes ["doggo"] progress false statuses ["succeeded"]
    "#);
}

#[test]
fn one_batch_per_tick_by_default() {
    let (index_scheduler, mut handle) = concurrent_scheduler(1, vec![]);
    register_document_additions(&index_scheduler, &["catto", "doggo"]);

    handle.advance_till([Start, BatchCreated]);
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Processing Some(0)
    1 documentAdditionOrUpdate Enqueued None
    ");
    handle.advance_till([InsideProcessBatch, ProcessBatchSucceeded, AfterProcessing]);
    handle.advance_one_successful_batch();
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Succeeded Some(0)
    1 documentAdditionOrUpdate Succeeded Some(1)
    ");
}

#[test]
fn barrier_task_is_not_overtaken() {
    let (index_scheduler, mut handle) = concurrent_scheduler(3, vec![]);
    let (file, documents_count) = sample_documents(&index_scheduler, 0, 0);
    file.persist().unwrap();
    index_scheduler
        .register(replace_document_import_task("catto", Some("id"), 0, documents_count))
        .unwrap();
    // Not an index operation: nothing enqueued after it may run before it.
    index_scheduler.register(index_creation_task("beavero", "id")).unwrap();
    let (file, documents_count) = sample_documents(&index_scheduler, 2, 2);
    file.persist().unwrap();
    index_scheduler
        .register(replace_document_import_task("doggo", Some("id"), 2, documents_count))
        .unwrap();

    handle.advance_till([Start, BatchCreated]);
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Processing Some(0)
    1 indexCreation Enqueued None
    2 documentAdditionOrUpdate Enqueued None
    ");
    handle.advance_till([InsideProcessBatch, ProcessBatchSucceeded, AfterProcessing]);

    // The index creation runs alone.
    handle.advance_till([Start, BatchCreated]);
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Succeeded Some(0)
    1 indexCreation Processing Some(1)
    2 documentAdditionOrUpdate Enqueued None
    ");
    handle.advance_till([InsideProcessBatch]);
    loop {
        match handle.advance() {
            InsideProcessBatch => (),
            ProcessBatchSucceeded => break,
            breakpoint => panic!("unexpected breakpoint {breakpoint:?}"),
        }
    }
    handle.advance_till([AfterProcessing]);

    handle.advance_one_successful_batch();
    snapshot!(snapshot_index_scheduler(&index_scheduler), name: "barrier_respected");
}

#[test]
fn earlier_task_on_the_same_index_is_a_barrier_for_its_index_only() {
    // Autobatching is limited to one task per batch so that the second catto task is left out
    // of the first batch.
    let (index_scheduler, mut handle) = IndexScheduler::test_with_custom_config(vec![], |config| {
        config.max_concurrent_index_batches = 3;
        config.max_number_of_batched_tasks = 1;
        None
    });
    register_document_additions(&index_scheduler, &["catto", "catto", "doggo"]);

    handle.advance_till([Start, BatchCreated]);
    // The second catto task waits for the first one, but doggo runs with it.
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Processing Some(0)
    1 documentAdditionOrUpdate Enqueued None
    2 documentAdditionOrUpdate Processing Some(1)
    ");
    handle.advance_till([
        InsideProcessBatch,
        InsideProcessBatch,
        ProcessBatchSucceeded,
        ProcessBatchSucceeded,
        AfterProcessing,
    ]);
    handle.advance_one_successful_batch();
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Succeeded Some(0)
    1 documentAdditionOrUpdate Succeeded Some(2)
    2 documentAdditionOrUpdate Succeeded Some(1)
    ");
}

#[test]
fn one_failing_batch_does_not_affect_the_other() {
    let (index_scheduler, mut handle) = concurrent_scheduler(
        2,
        vec![(1, FailureLocation::PanicInsideProcessBatchOnIndex { index: "doggo" })],
    );
    register_document_additions(&index_scheduler, &["catto", "doggo"]);

    handle.advance_till([
        Start,
        BatchCreated,
        InsideProcessBatch,
        InsideProcessBatch,
        ProcessBatchSucceeded,
        ProcessBatchFailed,
        AfterProcessing,
    ]);
    snapshot!(snapshot_index_scheduler(&index_scheduler), name: "doggo_failed_catto_succeeded");
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Succeeded Some(0)
    1 documentAdditionOrUpdate Failed Some(1)
    ");

    // The scheduler keeps working on the index whose batch failed.
    let (file, documents_count) = sample_documents(&index_scheduler, 2, 2);
    file.persist().unwrap();
    index_scheduler
        .register(replace_document_import_task("doggo", Some("id"), 2, documents_count))
        .unwrap();
    handle.advance_one_successful_batch();
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Succeeded Some(0)
    1 documentAdditionOrUpdate Failed Some(1)
    2 documentAdditionOrUpdate Succeeded Some(2)
    ");
}

#[test]
fn one_erroring_batch_does_not_affect_the_other() {
    let (index_scheduler, mut handle) = concurrent_scheduler(
        2,
        vec![(1, FailureLocation::InsideProcessBatchOnIndex { index: "catto" })],
    );
    register_document_additions(&index_scheduler, &["catto", "doggo"]);

    handle.advance_till([
        Start,
        BatchCreated,
        InsideProcessBatch,
        InsideProcessBatch,
        ProcessBatchFailed,
        ProcessBatchSucceeded,
        AfterProcessing,
    ]);
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Failed Some(0)
    1 documentAdditionOrUpdate Succeeded Some(1)
    ");
}

#[test]
fn cancelation_stops_every_running_batch() {
    let (index_scheduler, mut handle) = concurrent_scheduler(2, vec![]);
    register_document_additions(&index_scheduler, &["catto", "doggo"]);

    // The first batch thread is paused at its breakpoint, the second one waits for it: neither
    // has started indexing.
    handle.advance_till([Start, BatchCreated, InsideProcessBatch]);
    index_scheduler
        .register(KindWithContent::TaskCancelation {
            query: "test_query".to_owned(),
            tasks: RoaringBitmap::from_iter([1]),
        })
        .unwrap();
    snapshot!(snapshot_index_scheduler(&index_scheduler), name: "cancel_registered");

    // Both batches stop, the one on catto too: its task is processed again.
    handle.advance_till([InsideProcessBatch, AbortedIndexation, AbortedIndexation]);
    handle.advance_one_successful_batch();
    snapshot!(tasks_view(&index_scheduler), @r"
    0 documentAdditionOrUpdate Enqueued None
    1 documentAdditionOrUpdate Canceled Some(0)
    2 taskCancelation Succeeded Some(0)
    ");
    handle.advance_one_successful_batch();
    snapshot!(snapshot_index_scheduler(&index_scheduler), name: "cancel_processed");
    let (tasks, _) = index_scheduler
        .get_tasks_from_authorized_indexes(&Query::default(), &AuthFilter::default())
        .unwrap();
    let catto = tasks.iter().find(|task| task.uid == 0).unwrap();
    assert_eq!(catto.status, Status::Succeeded);
}
