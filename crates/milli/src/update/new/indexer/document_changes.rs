use std::cell::{Cell, RefCell};
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use bumpalo::Bump;
use rayon::iter::{IndexedParallelIterator, ParallelIterator};
use roaring::RoaringBitmap;

use super::super::document_change::DocumentChange;
use crate::fields_ids_map::metadata::FieldIdMapWithMetadata;
use crate::progress::{AtomicDocumentStep, Progress};
use crate::update::new::document::DocumentContext;
use crate::update::new::parallel_iterator_ext::ParallelIteratorExt as _;
use crate::update::new::steps::IndexingStep;
use crate::update::new::thread_local::{FullySend, MostlySend, ThreadLocal};
use crate::update::GrenadParameters;
use crate::{
    EmbedderFailureModes, FieldsIdsMap, GlobalFieldsIdsMap, Index, InternalError,
    MustStopProcessing, Result,
};

/// An internal iterator (i.e. using `foreach`) of `DocumentChange`s
pub trait Extractor<'extractor>: Sync {
    type Data: MostlySend;

    fn init_data<'doc>(&'doc self, extractor_alloc: &'extractor Bump) -> Result<Self::Data>;

    fn process<'doc>(
        &'doc self,
        changes: impl Iterator<Item = Result<DocumentChange<'doc>>>,
        context: &'doc DocumentContext<'doc, 'extractor, '_, '_, Self::Data>,
    ) -> Result<()>;
}

pub trait DocumentChanges<'pl // lifetime of the underlying payload
>: Sync {
    type Item: Send;

    fn iter(&self, chunk_size: usize) -> impl IndexedParallelIterator<Item = impl AsRef<[Self::Item]>>;

    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn item_to_document_change<'doc, // lifetime of a single `process` call
     T: MostlySend>(
        &'doc self,
        context: &'doc DocumentContext<T>,
        item: &'doc Self::Item,
    ) -> Result<Option<DocumentChange<'doc>>> where 'pl: 'doc // the payload must survive the process calls
    ;

    /// Update the docids associated with a shard.
    ///
    /// Returns `false` if `docids` were definitely not modified.
    ///
    /// For example, add newly added documents to a shard, remove deleted documents from a shard, or
    /// leave the docids unchanged.
    fn shard_docids(&self, shard: &str, docids: &mut RoaringBitmap) -> bool;
}

pub struct IndexingContext<
    'fid,     // invariant lifetime of fields ids map
    'indexer, // covariant lifetime of objects that are borrowed  during the entire indexing operation
    'index,   // covariant lifetime of the index
> {
    pub index: &'index Index,
    pub db_fields_ids_map: &'indexer FieldsIdsMap,
    pub new_fields_ids_map: &'fid RwLock<FieldIdMapWithMetadata>,
    pub doc_allocs: &'indexer ThreadLocal<FullySend<Cell<Bump>>>,
    pub fields_ids_map_store: &'indexer ThreadLocal<FullySend<RefCell<GlobalFieldsIdsMap<'fid>>>>,
    pub must_stop_processing: &'indexer MustStopProcessing,
    pub progress: &'indexer Progress,
    pub grenad_parameters: &'indexer GrenadParameters,
    pub embedder_failure_modes: EmbedderFailureModes,
}

impl Copy
    for IndexingContext<
        '_, // invariant lifetime of fields ids map
        '_, // covariant lifetime of objects that are borrowed  during the entire indexing operation
        '_, // covariant lifetime of the index
    >
{
}

impl Clone
    for IndexingContext<
        '_, // invariant lifetime of fields ids map
        '_, // covariant lifetime of objects that are borrowed  during the entire indexing operation
        '_, // covariant lifetime of the index
    >
{
    fn clone(&self) -> Self {
        *self
    }
}

const CHUNK_SIZE: usize = 100;

pub fn extract<
    'pl,        // covariant lifetime of the underlying payload
    'extractor, // invariant lifetime of extractor_alloc
    'fid,       // invariant lifetime of fields ids map
    'indexer,   // covariant lifetime of objects that are borrowed during the entire indexing
    'data,      // invariant on EX::Data lifetime of datastore
    'index,     // covariant lifetime of the index
    EX,
    DC: DocumentChanges<'pl>,
>(
    document_changes: &DC,
    extractor: &EX,
    IndexingContext {
        index,
        db_fields_ids_map,
        new_fields_ids_map,
        doc_allocs,
        fields_ids_map_store,
        must_stop_processing,
        progress,
        grenad_parameters: _,
        embedder_failure_modes: _,
    }: IndexingContext<'fid, 'indexer, 'index>,
    extractor_allocs: &'extractor mut ThreadLocal<FullySend<Bump>>,
    datastore: &'data ThreadLocal<EX::Data>,
    step: IndexingStep,
) -> Result<()>
where
    EX: Extractor<'extractor>,
{
    tracing::trace!("We are resetting the extractor allocators");
    progress.update_progress(step);
    // Clean up and reuse the extractor allocs
    for extractor_alloc in extractor_allocs.iter_mut() {
        tracing::trace!("\tWith {} bytes reset", extractor_alloc.0.allocated_bytes());
        extractor_alloc.0.reset();
    }

    let total_documents = document_changes.len() as u32;
    let (step, progress_step) = AtomicDocumentStep::new(total_documents);
    progress.update_progress(progress_step);

    let pi = document_changes.iter(CHUNK_SIZE);
    pi.try_arc_for_each_try_init(
        || {
            DocumentContext::new(
                index,
                db_fields_ids_map,
                new_fields_ids_map,
                extractor_allocs,
                doc_allocs,
                datastore,
                fields_ids_map_store,
                move |index_alloc| extractor.init_data(index_alloc),
            )
        },
        |context, items| {
            if must_stop_processing.get() {
                return Err(Arc::new(InternalError::AbortedIndexation.into()));
            }

            // Clean up and reuse the document-specific allocator
            context.doc_alloc.reset();

            let items = items.as_ref();
            let changes = items.iter().filter_map(|item| {
                document_changes.item_to_document_change(context, item).transpose()
            });

            let res = extractor.process(changes, context).map_err(Arc::new);
            step.fetch_add(items.as_ref().len() as u32, Ordering::Relaxed);

            // send back the doc_alloc in the pool
            context.doc_allocs.get_or_default().0.set(std::mem::take(&mut context.doc_alloc));

            res
        },
    )?;
    step.store(total_documents, Ordering::Relaxed);

    Ok(())
}

/// The number of chunks of a window of [`extract_in_order`] is chosen so that the window
/// holds about this many bytes of writes.
const ORDERED_WINDOW_BYTES: usize = 32 * 1024 * 1024;
/// The most chunks of a window of [`extract_in_order`], per indexing thread.
const ORDERED_WINDOW_CHUNKS_PER_THREAD: usize = 16;

/// Runs `extractor` on the document changes like [`extract`], and sends the writes it
/// records in the order of the document changes.
///
/// The chunks of document changes are taken window after window. The chunks of a window
/// are processed in parallel; after each chunk, `take_writes` takes the writes that the
/// extractor recorded in its data. The calling thread sends the writes of a window with
/// `send_writes`, chunk after chunk, while the next window is processed. All the writes are
/// sent from the calling thread, so the writer receives them in this order.
///
/// The first window has one chunk per thread; the next windows are sized from the bytes
/// of the previous one, to about [`ORDERED_WINDOW_BYTES`], so that at most two windows of
/// writes are held in memory.
#[allow(clippy::too_many_arguments)]
pub fn extract_in_order<
    'pl,        // covariant lifetime of the underlying payload
    'extractor, // invariant lifetime of extractor_alloc
    'fid,       // invariant lifetime of fields ids map
    'indexer,   // covariant lifetime of objects that are borrowed during the entire indexing
    'data,      // invariant on EX::Data lifetime of datastore
    'index,     // covariant lifetime of the index
    EX,
    DC: DocumentChanges<'pl>,
>(
    document_changes: &DC,
    extractor: &EX,
    IndexingContext {
        index,
        db_fields_ids_map,
        new_fields_ids_map,
        doc_allocs,
        fields_ids_map_store,
        must_stop_processing,
        progress,
        grenad_parameters: _,
        embedder_failure_modes: _,
    }: IndexingContext<'fid, 'indexer, 'index>,
    extractor_allocs: &'extractor mut ThreadLocal<FullySend<Bump>>,
    datastore: &'data ThreadLocal<EX::Data>,
    step: IndexingStep,
    take_writes: impl Fn(&EX::Data) -> Vec<u8> + Sync,
    mut send_writes: impl FnMut(&[u8]) -> Result<()> + Send,
) -> Result<()>
where
    EX: Extractor<'extractor>,
{
    progress.update_progress(step);
    for extractor_alloc in extractor_allocs.iter_mut() {
        extractor_alloc.0.reset();
    }
    let extractor_allocs = &*extractor_allocs;

    let total_documents = document_changes.len() as u32;
    let (step, progress_step) = AtomicDocumentStep::new(total_documents);
    progress.update_progress(progress_step);

    let total_chunks = document_changes.iter(CHUNK_SIZE).len();
    let threads = rayon::current_num_threads().max(1);
    let max_window = threads * ORDERED_WINDOW_CHUNKS_PER_THREAD;

    let extract_window = |start: usize, len: usize| -> Result<Vec<Vec<u8>>> {
        document_changes
            .iter(CHUNK_SIZE)
            .skip(start)
            .take(len)
            .map_init(
                || {
                    DocumentContext::new(
                        index,
                        db_fields_ids_map,
                        new_fields_ids_map,
                        extractor_allocs,
                        doc_allocs,
                        datastore,
                        fields_ids_map_store,
                        move |index_alloc| extractor.init_data(index_alloc),
                    )
                },
                |context, items| {
                    let context = match context {
                        Ok(context) => context,
                        // The first chunk of this thread returns the error, the next ones stop.
                        Err(error) => {
                            return Err(std::mem::replace(
                                error,
                                InternalError::AbortedIndexation.into(),
                            ))
                        }
                    };
                    if must_stop_processing.get() {
                        return Err(InternalError::AbortedIndexation.into());
                    }

                    context.doc_alloc.reset();
                    let items = items.as_ref();
                    let changes = items.iter().filter_map(|item| {
                        document_changes.item_to_document_change(context, item).transpose()
                    });
                    let result = extractor.process(changes, context);
                    step.fetch_add(items.len() as u32, Ordering::Relaxed);
                    context
                        .doc_allocs
                        .get_or_default()
                        .0
                        .set(std::mem::take(&mut context.doc_alloc));
                    result?;

                    Ok(take_writes(context.data))
                },
            )
            .collect()
    };

    let mut start = 0;
    let mut window = threads.min(total_chunks);
    let mut extracted: Vec<Vec<u8>> = Vec::new();
    loop {
        let len = window.min(total_chunks - start);
        let to_send = std::mem::take(&mut extracted);
        let send_writes = &mut send_writes;
        // `join` runs its first closure on the calling thread, so the writes always leave
        // from the same thread, in order.
        let (sent, next) = rayon::join(
            move || to_send.iter().try_for_each(|writes| send_writes(writes)),
            || if len == 0 { Ok(Vec::new()) } else { extract_window(start, len) },
        );
        sent?;
        if len == 0 {
            break;
        }
        extracted = next?;
        start += len;

        let bytes: usize = extracted.iter().map(Vec::len).sum();
        window = (ORDERED_WINDOW_BYTES / (bytes / len).max(1)).clamp(threads, max_window);
    }
    step.store(total_documents, Ordering::Relaxed);

    Ok(())
}
