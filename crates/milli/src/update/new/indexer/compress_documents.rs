//! Brings the `documents` database of an index to the format the indexer is asked for,
//! at the start of a batch and in its write transaction.
//!
//! See [`crate::documents_compression`] for the format.

use std::cell::RefCell;
use std::io::{BufReader, BufWriter, Read as _, Seek as _, Write as _};
use std::sync::atomic::{AtomicUsize, Ordering};

use bumpalo::Bump;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use zerodb_typed::types::Bytes;
use zerodb_typed::{PutFlags, RwTxn};

use super::document_changes::{extract, DocumentChanges, Extractor, IndexingContext};
use crate::documents_compression::{
    train_dictionary, DocumentCompressor, MIN_DOCUMENTS_FOR_DICTIONARY, SAMPLE_DOCUMENTS,
};
use crate::update::new::document::{write_to_obkv, DocumentContext};
use crate::update::new::ref_cell_ext::RefCellExt as _;
use crate::update::new::steps::IndexingStep;
use crate::update::new::thread_local::{FullySend, ThreadLocal};
use crate::update::new::vector_document::VectorDocumentFromVersions;
use crate::update::new::DocumentChange;
use crate::{DocumentId, Index, InternalError, Result, ThreadPoolNoAbort};

/// The number of documents read, converted on the pool, then written, at a time.
const CONVERSION_CHUNK: usize = 10_000;
/// The maximum number of bytes a dictionary is trained on.
const MAX_SAMPLE_BYTES: usize = 32 * 1024 * 1024;

/// Documents sampled to train a dictionary: the bytes of each sample one after the other.
#[derive(Default)]
pub(super) struct Samples {
    pub bytes: Vec<u8>,
    pub sizes: Vec<usize>,
}

impl Samples {
    fn is_full(&self) -> bool {
        self.sizes.len() >= SAMPLE_DOCUMENTS || self.bytes.len() >= MAX_SAMPLE_BYTES
    }

    fn push(&mut self, sample: &[u8]) {
        self.bytes.extend_from_slice(sample);
        self.sizes.push(sample.len());
    }
}

/// Brings the documents of `index` to the format asked for, in `wtxn`, and returns the
/// compressor of the documents the batch writes.
///
/// - Off, with a dictionary: decompresses every document and deletes the dictionary.
/// - On, with a dictionary: returns a compressor with it.
/// - On, without a dictionary: when the index and the batch reach
///   [`MIN_DOCUMENTS_FOR_DICTIONARY`] documents, trains a dictionary on the documents of
///   the index and on those `sample_payload` returns, writes it and compresses every
///   document already in the index.
///
/// The extractors read the documents with a read transaction opened before this function
/// returns its changes, so they see the documents and the dictionary as they were before.
pub(super) fn prepare_documents_compression(
    wtxn: &mut RwTxn<'_>,
    index: &Index,
    pool: &ThreadPoolNoAbort,
    enabled: bool,
    documents_in_batch: usize,
    sample_payload: impl FnOnce(usize) -> Result<Samples>,
) -> Result<Option<DocumentCompressor>> {
    let dictionary = index.document_compression_dictionary(wtxn)?.map(<[u8]>::to_vec);
    match (enabled, dictionary) {
        (false, None) => Ok(None),
        (false, Some(_)) => {
            let decompressor = index.document_decompressor(wtxn)?;
            convert_documents(wtxn, index, pool, |entry| {
                Ok(decompressor.decompress(entry)?.into_owned())
            })?;
            index.delete_document_compression_dictionary(wtxn)?;
            tracing::info!("the documents of the index are no longer compressed");
            Ok(None)
        }
        (true, Some(dictionary)) => Ok(Some(DocumentCompressor::new(&dictionary)?)),
        (true, None) => {
            let documents_in_index = index.number_of_documents(wtxn)? as usize;
            if documents_in_index + documents_in_batch < MIN_DOCUMENTS_FOR_DICTIONARY {
                return Ok(None);
            }

            let mut samples = Samples::default();
            for docid in index.documents_ids(wtxn)? {
                if samples.is_full() {
                    break;
                }
                // Without a dictionary, the entries are the obkvs themselves.
                if let Some(entry) = index.raw_document(wtxn, docid)? {
                    samples.push(entry);
                }
            }
            if !samples.is_full() {
                let payload = sample_payload(SAMPLE_DOCUMENTS - samples.sizes.len())?;
                samples.bytes.extend_from_slice(&payload.bytes);
                samples.sizes.extend_from_slice(&payload.sizes);
            }

            let Some(dictionary) = train_dictionary(&samples.bytes, &samples.sizes) else {
                return Ok(None);
            };
            index.put_document_compression_dictionary(wtxn, &dictionary)?;
            let compressor = DocumentCompressor::new(&dictionary)?;
            convert_documents(wtxn, index, pool, |entry| Ok(compressor.compress(entry)?))?;
            tracing::info!(
                samples = samples.sizes.len(),
                dictionary_size = dictionary.len(),
                "the documents of the index are now compressed"
            );
            Ok(Some(compressor))
        }
    }
}

/// Rewrites every document of the index with `convert`, which runs on the pool.
///
/// The converted entries go to a temporary file, then the database is cleared and filled
/// again in document id order. Putting the new entries over the old ones would leave the
/// leaves as many as before and partly empty, as the entries shrink or grow in place.
fn convert_documents(
    wtxn: &mut RwTxn<'_>,
    index: &Index,
    pool: &ThreadPoolNoAbort,
    convert: impl Fn(&[u8]) -> Result<Vec<u8>> + Sync,
) -> Result<()> {
    let documents_ids: Vec<DocumentId> = index.documents_ids(wtxn)?.into_iter().collect();
    let mut converted_file = BufWriter::new(tempfile::tempfile()?);
    let mut converted_count = 0;
    for chunk in documents_ids.chunks(CONVERSION_CHUNK) {
        let mut entries = Vec::with_capacity(chunk.len());
        for &docid in chunk {
            if let Some(entry) = index.raw_document(wtxn, docid)? {
                entries.push((docid, entry.to_vec()));
            }
        }
        let converted: Result<Vec<(DocumentId, Vec<u8>)>> = pool
            .install(|| {
                entries
                    .into_par_iter()
                    .map(|(docid, entry)| Ok((docid, convert(&entry)?)))
                    .collect()
            })
            .map_err(InternalError::from)?;
        for (docid, entry) in converted? {
            converted_file.write_all(&docid.to_be_bytes())?;
            converted_file.write_all(&(entry.len() as u32).to_be_bytes())?;
            converted_file.write_all(&entry)?;
            converted_count += 1;
        }
    }

    let mut converted_file =
        BufReader::new(converted_file.into_inner().map_err(|e| e.into_error())?);
    converted_file.rewind()?;
    let documents = index.documents.remap_data_type::<Bytes>();
    documents.clear(wtxn)?;
    let mut header = [0; 8];
    let mut entry = Vec::new();
    for _ in 0..converted_count {
        converted_file.read_exact(&mut header)?;
        let docid = DocumentId::from_be_bytes(header[..4].try_into().unwrap());
        let len = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
        entry.resize(len, 0);
        converted_file.read_exact(&mut entry)?;
        documents.put_with_flags(wtxn, PutFlags::APPEND, &docid, &entry)?;
    }
    Ok(())
}

/// Samples the documents a batch inserts or updates, for a dictionary: each one as the obkv
/// the documents extractor stores, without its vectors.
pub(super) fn sample_document_changes<'pl, DC>(
    document_changes: &DC,
    indexing_context: IndexingContext,
    extractor_allocs: &mut ThreadLocal<FullySend<Bump>>,
    wanted: usize,
) -> Result<Samples>
where
    DC: DocumentChanges<'pl>,
{
    let extractor = SampleExtractor { wanted, sampled: AtomicUsize::new(0) };
    let datastore = ThreadLocal::with_capacity(rayon::current_num_threads());
    extract(
        document_changes,
        &extractor,
        indexing_context,
        extractor_allocs,
        &datastore,
        IndexingStep::ExtractingDocuments,
    )?;

    let mut samples = Samples::default();
    for data in datastore {
        let data = data.0.into_inner();
        samples.bytes.extend_from_slice(&data.bytes);
        samples.sizes.extend_from_slice(&data.sizes);
    }
    Ok(samples)
}

struct SampleExtractor {
    wanted: usize,
    sampled: AtomicUsize,
}

impl<'extractor> Extractor<'extractor> for SampleExtractor {
    type Data = FullySend<RefCell<Samples>>;

    fn init_data(&self, _extractor_alloc: &'extractor Bump) -> Result<Self::Data> {
        Ok(FullySend(Default::default()))
    }

    fn process<'doc>(
        &'doc self,
        changes: impl Iterator<Item = Result<DocumentChange<'doc>>>,
        context: &'doc DocumentContext<'doc, 'extractor, '_, '_, Self::Data>,
    ) -> Result<()> {
        let mut samples = context.data.0.borrow_mut_or_yield();
        let mut document_buffer = bumpalo::collections::Vec::new_in(&context.doc_alloc);
        let no_vectors: Option<&VectorDocumentFromVersions<'_>> = None;
        let embedder_actions = Default::default();
        for change in changes {
            // Stop before reading the next document from the payload.
            if self.sampled.load(Ordering::Relaxed) >= self.wanted {
                break;
            }
            // Take the borrow inside the loop, as the documents extractor does.
            let mut fields_ids_map = context.new_fields_ids_map.borrow_mut_or_yield();
            // The obkv the documents extractor would store, without the vectors.
            match change? {
                DocumentChange::Deletion(_) => continue,
                DocumentChange::Update(update) => {
                    let merged =
                        update.merged(&context.rtxn, context.index, &context.db_fields_ids_map)?;
                    let sample = write_to_obkv(
                        &merged,
                        no_vectors,
                        &embedder_actions,
                        true,
                        &mut fields_ids_map,
                        &mut document_buffer,
                    )?;
                    samples.push(sample.as_bytes());
                }
                DocumentChange::Insertion(insertion) => {
                    let inserted = insertion.inserted();
                    let sample = write_to_obkv(
                        &inserted,
                        no_vectors,
                        &embedder_actions,
                        true,
                        &mut fields_ids_map,
                        &mut document_buffer,
                    )?;
                    samples.push(sample.as_bytes());
                }
            }
            self.sampled.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}
