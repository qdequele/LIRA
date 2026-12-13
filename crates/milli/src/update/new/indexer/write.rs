use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use bstr::ByteSlice as _;
use hashbrown::HashMap;
use rand::SeedableRng as _;
use time::OffsetDateTime;
use zerodb_typed::types::Bytes;
use zerodb_typed::{PutFlags, RwTxn};

use super::super::channel::*;
use crate::database_stats::DatabaseStats;
use crate::documents::PrimaryKey;
use crate::error::handle_store_mdb_error;
use crate::fields_ids_map::metadata::FieldIdMapWithMetadata;
use crate::progress::Progress;
use crate::update::settings::InnerIndexSettings;
use crate::vector::db::IndexEmbeddingConfig;
use crate::vector::settings::EmbedderAction;
use crate::vector::{Embedder, Embeddings, RuntimeEmbedders, VectorStore};
use crate::{DocumentId, Error, Index, InternalError, MustStopProcessing, Result, UserError};

pub fn write_to_db(
    mut writer_receiver: WriterBbqueueReceiver<'_>,
    finished_extraction: &AtomicBool,
    index: &Index,
    wtxn: &mut RwTxn<'_>,
    vector_stores: &HashMap<u8, (&str, &Embedder, VectorStore, usize)>,
    leaf_finger: bool,
    append_documents: bool,
) -> Result<ChannelCongestion> {
    // The leaf finger is on for the databases that this transaction touches from here on,
    // and off again for later transactions once the writer returns, on error too.
    let _leaf_finger = leaf_finger.then(|| WriterLeafFinger::new(index));
    // Used by the HannoySetVector to copy the embedding into an
    // aligned memory area, required by arroy to accept a new vector.
    let mut aligned_embedding = Vec::new();
    let mut documents_append = DocumentsAppend::new(append_documents);
    let span = tracing::trace_span!(target: "indexing::write_db", "all");
    let _entered = span.enter();
    let span = tracing::trace_span!(target: "indexing::write_db", "post_merge");
    let mut _entered_post_merge = None;
    while let Some(action) = writer_receiver.recv_action() {
        if _entered_post_merge.is_none()
            && finished_extraction.load(std::sync::atomic::Ordering::Relaxed)
        {
            _entered_post_merge = Some(span.enter());
        }

        match action {
            ReceiverAction::WakeUp => (),
            ReceiverAction::LargeEntry(LargeEntry { database, key, value }) => {
                apply_db_operation(
                    index,
                    wtxn,
                    &mut documents_append,
                    database,
                    &key,
                    Some(&value),
                )?;
            }
            ReceiverAction::LargeVectors(large_vectors) => {
                let LargeVectors { docid, embedder_id, .. } = large_vectors;
                let (_, _, writer, dimensions) =
                    vector_stores.get(&embedder_id).expect("requested a missing embedder");
                let mut embeddings = Embeddings::new(*dimensions);
                for embedding in large_vectors.read_embeddings(*dimensions) {
                    embeddings.push(embedding.to_vec()).unwrap();
                }
                writer.del_items(wtxn, *dimensions, docid)?;
                writer.add_items(wtxn, docid, &embeddings)?;
            }
            ReceiverAction::LargeVector(
                large_vector @ LargeVector { docid, embedder_id, extractor_id, .. },
            ) => {
                let (_, _, writer, dimensions) =
                    vector_stores.get(&embedder_id).expect("requested a missing embedder");
                let embedding = large_vector.read_embedding(*dimensions);
                writer.add_item_in_store(wtxn, docid, extractor_id, embedding)?;
            }
            ReceiverAction::LargeGeoJson(LargeGeoJson { docid, geojson }) => {
                // It cannot be a deletion because it's large. Deletions are always small
                let geojson: &[u8] = &geojson;
                index
                    .cellulite
                    .add_raw_zerometry(wtxn, docid, geojson)
                    .map_err(InternalError::CelluliteError)?;
            }
        }

        // Every time there is a message in the channel we search
        // for new entries in the BBQueue buffers.
        write_from_bbqueue(
            &mut writer_receiver,
            index,
            wtxn,
            vector_stores,
            &mut aligned_embedding,
            &mut documents_append,
        )?;
    }

    write_from_bbqueue(
        &mut writer_receiver,
        index,
        wtxn,
        vector_stores,
        &mut aligned_embedding,
        &mut documents_append,
    )?;

    Ok(ChannelCongestion {
        attempts: writer_receiver.sent_messages_attempts(),
        blocking_attempts: writer_receiver.blocking_sent_messages_attempts(),
    })
}

/// Turns ZeroDB's leaf finger on for the databases that the writer fills, and back off
/// when dropped (`--experimental-writer-leaf-finger`).
struct WriterLeafFinger<'a>(&'a Index);

impl<'a> WriterLeafFinger<'a> {
    fn new(index: &'a Index) -> Self {
        index.set_writer_sequential_writes(true);
        WriterLeafFinger(index)
    }
}

impl Drop for WriterLeafFinger<'_> {
    fn drop(&mut self) {
        self.0.set_writer_sequential_writes(false);
    }
}

/// Stats exposing the congestion of a channel.
#[derive(Debug, Copy, Clone)]
pub struct ChannelCongestion {
    /// Number of attempts to send a message into the bbqueue buffer.
    pub attempts: usize,
    /// Number of blocking attempts which require a retry.
    pub blocking_attempts: usize,
}

impl ChannelCongestion {
    pub fn congestion_ratio(&self) -> f32 {
        self.blocking_attempts as f32 / self.attempts as f32
    }

    pub fn merge(left: Option<Self>, right: Option<Self>) -> Option<Self> {
        match (left, right) {
            (None, None) => None,
            (None, Some(this)) | (Some(this), None) => Some(this),
            (
                Some(Self { attempts: left_attempts, blocking_attempts: left_blocking_attempts }),
                Some(Self { attempts: right_attempts, blocking_attempts: right_blocking_attempts }),
            ) => Some(Self {
                attempts: left_attempts + right_attempts,
                blocking_attempts: left_blocking_attempts + right_blocking_attempts,
            }),
        }
    }
}

#[tracing::instrument(level = "debug", skip_all, target = "indexing::vectors")]
#[allow(clippy::too_many_arguments)]
pub fn build_vectors(
    index: &Index,
    wtxn: &mut RwTxn<'_>,
    progress: &Progress,
    index_embeddings: Vec<IndexEmbeddingConfig>,
    vector_memory: Option<usize>,
    vector_stores: &mut HashMap<u8, (&str, &Embedder, VectorStore, usize)>,
    embeder_actions: Option<&BTreeMap<String, EmbedderAction>>,
    must_stop_processing: &MustStopProcessing,
) -> Result<()> {
    if index_embeddings.is_empty() {
        return Ok(());
    }

    let seed = rand::random();
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    for (_index, (embedder_name, _embedder, writer, dimensions)) in vector_stores {
        let dimensions = *dimensions;
        let quantize_to = embeder_actions
            .and_then(|actions| actions.get(*embedder_name))
            .and_then(|action| action.quantize_to);
        writer.build_and_quantize(
            wtxn,
            progress.clone(),
            &mut rng,
            dimensions,
            quantize_to,
            vector_memory,
            must_stop_processing,
        )?;
    }

    index.embedding_configs().put_embedding_configs(wtxn, index_embeddings)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn update_index(
    index: &Index,
    wtxn: &mut RwTxn<'_>,
    new_fields_ids_map: FieldIdMapWithMetadata,
    new_primary_key: Option<PrimaryKey<'_>>,
    embedders: RuntimeEmbedders,
    embedder_ip_policy: &http_client::policy::IpPolicy,
    field_distribution: std::collections::BTreeMap<String, u64>,
    document_ids: roaring::RoaringBitmap,
) -> Result<()> {
    index.put_fields_ids_map(wtxn, new_fields_ids_map.as_fields_ids_map())?;
    if let Some(new_primary_key) = new_primary_key {
        index.put_primary_key(wtxn, new_primary_key.name())?;
    }
    let mut inner_index_settings =
        InnerIndexSettings::from_index(index, wtxn, embedder_ip_policy, Some(embedders))?;
    inner_index_settings.recompute_searchables(wtxn, index)?;
    index.put_field_distribution(wtxn, &field_distribution)?;
    index.put_documents_ids(wtxn, &document_ids)?;
    index.set_updated_at(wtxn, &OffsetDateTime::now_utc())?;
    let stats = DatabaseStats::new(index.documents.remap_data_type(), wtxn)?;
    index.put_documents_stats(wtxn, stats)?;
    Ok(())
}

/// A function dedicated to manage all the available BBQueue frames.
///
/// It reads all the available frames, do the corresponding database operations
/// and stops when no frame are available.
pub fn write_from_bbqueue(
    writer_receiver: &mut WriterBbqueueReceiver<'_>,
    index: &Index,
    wtxn: &mut RwTxn<'_>,
    vector_stores: &HashMap<u8, (&str, &crate::vector::Embedder, VectorStore, usize)>,
    aligned_embedding: &mut Vec<f32>,
    documents_append: &mut DocumentsAppend,
) -> crate::Result<()> {
    while let Some(frame_with_header) = writer_receiver.recv_frame() {
        match frame_with_header.header() {
            EntryHeader::DbOperation(operation) => {
                let (key, value) = operation.key_value(frame_with_header.frame());
                apply_db_operation(index, wtxn, documents_append, operation.database, key, value)?;
            }
            EntryHeader::DbOperations => {
                for (database, key, value) in db_operations(frame_with_header.frame()) {
                    apply_db_operation(index, wtxn, documents_append, database, key, value)?;
                }
            }
            EntryHeader::DeleteVector(DeleteVector { docid }) => {
                for (_index, (_name, _embedder, writer, dimensions)) in vector_stores {
                    let dimensions = *dimensions;
                    writer.del_items(wtxn, dimensions, docid)?;
                }
            }
            EntryHeader::SetVectors(asvs) => {
                let SetVectors { docid, embedder_id, .. } = asvs;
                let frame = frame_with_header.frame();
                let (_, _, writer, dimensions) =
                    vector_stores.get(&embedder_id).expect("requested a missing embedder");
                let mut embeddings = Embeddings::new(*dimensions);
                let all_embeddings = asvs.read_all_embeddings_into_vec(frame, aligned_embedding);
                writer.del_items(wtxn, *dimensions, docid)?;
                if !all_embeddings.is_empty() {
                    if embeddings.append(all_embeddings.to_vec()).is_err() {
                        return Err(Error::UserError(UserError::InvalidVectorDimensions {
                            expected: *dimensions,
                            found: all_embeddings.len(),
                        }));
                    }
                    writer.add_items(wtxn, docid, &embeddings)?;
                }
            }
            EntryHeader::SetVector(asv @ SetVector { docid, embedder_id, extractor_id, .. }) => {
                let frame = frame_with_header.frame();
                let (_, _, writer, dimensions) =
                    vector_stores.get(&embedder_id).expect("requested a missing embedder");
                let embedding = asv.read_all_embeddings_into_vec(frame, aligned_embedding);

                if embedding.is_empty() {
                    writer.del_item_in_store(wtxn, docid, extractor_id, *dimensions)?;
                } else {
                    if embedding.len() != *dimensions {
                        return Err(Error::UserError(UserError::InvalidVectorDimensions {
                            expected: *dimensions,
                            found: embedding.len(),
                        }));
                    }
                    writer.add_item_in_store(wtxn, docid, extractor_id, embedding)?;
                }
            }
            EntryHeader::CelluliteItem(docid) => {
                let frame = frame_with_header.frame();
                let skip = EntryHeader::variant_size() + std::mem::size_of::<DocumentId>();
                let geojson = &frame[skip..];

                index
                    .cellulite
                    .add_raw_zerometry(wtxn, docid, geojson)
                    .map_err(InternalError::CelluliteError)?;
            }
            EntryHeader::CelluliteRemove(docid) => {
                index.cellulite.delete(wtxn, docid).map_err(InternalError::CelluliteError)?;
            }
        }
    }

    Ok(())
}

/// Appends the documents whose id is greater than every id of the documents database
/// (`--experimental-ordered-document-writes`).
///
/// ZeroDB splits a full leaf on an append by keeping every entry on the left page, and on
/// a plain put at the end of the leaf by moving its last entry to the new page, as LMDB
/// does. A leaf of the documents database holds a few entries only, so ascending plain
/// puts leave each leaf one entry short of full; appends fill it.
pub(crate) struct DocumentsAppend {
    enabled: bool,
    /// The greatest key of the documents database, or one that was deleted since, once read.
    last_key: Option<Option<[u8; 4]>>,
}

impl DocumentsAppend {
    pub(crate) fn new(enabled: bool) -> Self {
        Self { enabled, last_key: None }
    }

    /// Whether the document can be appended: its key is greater than every key of the
    /// documents database. Every key that this returns `true` for must then be put.
    fn append(&mut self, index: &Index, wtxn: &RwTxn<'_>, key: &[u8]) -> crate::Result<bool> {
        if !self.enabled {
            return Ok(false);
        }
        let last_key = match self.last_key {
            Some(last_key) => last_key,
            None => {
                let documents = index.documents.remap_types::<Bytes, Bytes>();
                let last_key = documents.last(wtxn)?.and_then(|(key, _)| key.try_into().ok());
                *self.last_key.insert(last_key)
            }
        };
        let Ok(key) = <[u8; 4]>::try_from(key) else { return Ok(false) };
        // A deleted greatest key stays recorded: a key above it is still above every key.
        let append = last_key.is_none_or(|last_key| key > last_key);
        if append {
            self.last_key = Some(Some(key));
        }
        Ok(append)
    }
}

/// Puts the value under the key, or deletes the key when there is no value.
fn apply_db_operation(
    index: &Index,
    wtxn: &mut RwTxn<'_>,
    documents_append: &mut DocumentsAppend,
    database: Database,
    key: &[u8],
    value: Option<&[u8]>,
) -> crate::Result<()> {
    let append = value.is_some()
        && matches!(database, Database::Documents)
        && documents_append.append(index, wtxn, key)?;
    let database_name = database.database_name();
    let database = database.database(index);
    match value {
        Some(value) => {
            let result = if append {
                database.put_with_flags(wtxn, PutFlags::APPEND, key, value)
            } else {
                database.put(wtxn, key, value)
            };
            if let Err(error) = result {
                return Err(handle_store_mdb_error(database_name, key, Some(value.len()), error));
            }
        }
        None => match database.delete(wtxn, key) {
            Ok(false) => {
                tracing::error!(
                    database_name,
                    key_bytes = ?key,
                    formatted_key = ?key.as_bstr(),
                    "Attempt to delete an unknown key"
                );
            }
            Ok(_) => (),
            Err(error) => {
                return Err(handle_store_mdb_error(database_name, key, None, error));
            }
        },
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use std::collections::BTreeMap;

    use meili_snap::snapshot;
    use zerodb_typed::types::Bytes;

    use crate::documents::mmap_from_objects;
    use crate::index::main_key;
    use crate::index::tests::TempIndex;
    use crate::update::IndexDocumentsMethod;
    use crate::{FilterableAttributesRule, ThreadPoolNoAbortBuilder};

    type Entries = BTreeMap<&'static str, Vec<(Vec<u8>, Vec<u8>)>>;

    /// Indexes the same documents with the given options, on several threads, and returns
    /// every entry of the databases that the writer and the post-processing fill. The main
    /// database's timestamps are left out, and so are its documents stats: they are computed
    /// from the page count of the documents tree, which depends on the order in which the
    /// extraction threads send the documents, and so varies from run to run.
    fn indexed_entries(ordered_index_writes: bool, writer_leaf_finger: bool) -> Entries {
        let mut index = TempIndex::new();
        index.indexer_config.thread_pool =
            ThreadPoolNoAbortBuilder::new_for_indexing().num_threads(4).build().unwrap();
        index.indexer_config.max_threads = Some(4);
        index.indexer_config.ordered_index_writes = ordered_index_writes;
        index.indexer_config.writer_leaf_finger = writer_leaf_finger;
        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![
                    FilterableAttributesRule::Field("tag".to_string()),
                    FilterableAttributesRule::Field("rank".to_string()),
                ]);
            })
            .unwrap();

        let words = |i: u32| -> String {
            (0..12).map(|j| format!("w{}", (i * 7 + j * 13) % 997)).collect::<Vec<_>>().join(" ")
        };
        let batch = |ids: std::ops::Range<u32>, salt: u32| {
            mmap_from_objects(ids.map(|i| {
                let document = serde_json::json!({
                    "id": i,
                    "text": words(i + salt),
                    "tag": format!("t{}", (i + salt) % 37),
                    "rank": (i * 3 + salt) % 101,
                });
                document.as_object().unwrap().clone()
            }))
        };
        // An import into an empty index, then an update that replaces half of the
        // documents and adds new ones, so that keys land inside the trees.
        index.add_documents(batch(0..3_000, 0)).unwrap();
        index.add_documents(batch(1_500..4_500, 5)).unwrap();

        // The writer turns the finger back off when it is done.
        for database in [index.word_docids.as_native(), index.documents.as_native()] {
            assert!(!index.env.sequential_writes(&database));
        }

        entries(&index)
    }

    /// Every entry of the databases that the writer and the post-processing fill, except
    /// the main database's timestamps and documents stats (see [`indexed_entries`]).
    fn entries(index: &TempIndex) -> Entries {
        let rtxn = index.read_txn().unwrap();
        let databases = [
            ("main", index.main.remap_types::<Bytes, Bytes>()),
            ("documents", index.documents.remap_types()),
            ("external_documents_ids", index.external_documents_ids.remap_types()),
            ("word_docids", index.word_docids.remap_types()),
            ("exact_word_docids", index.exact_word_docids.remap_types()),
            ("word_prefix_docids", index.word_prefix_docids.remap_types()),
            ("exact_word_prefix_docids", index.exact_word_prefix_docids.remap_types()),
            ("word_pair_proximity_docids", index.word_pair_proximity_docids.remap_types()),
            ("docid_word_positions", index.docid_word_positions.remap_types()),
            ("word_position_docids", index.word_position_docids.remap_types()),
            ("word_fid_docids", index.word_fid_docids.remap_types()),
            ("field_id_word_count_docids", index.field_id_word_count_docids.remap_types()),
            ("word_prefix_position_docids", index.word_prefix_position_docids.remap_types()),
            ("word_prefix_fid_docids", index.word_prefix_fid_docids.remap_types()),
            ("facet_id_exists_docids", index.facet_id_exists_docids.remap_types()),
            ("facet_id_is_null_docids", index.facet_id_is_null_docids.remap_types()),
            ("facet_id_is_empty_docids", index.facet_id_is_empty_docids.remap_types()),
            ("facet_id_f64_docids", index.facet_id_f64_docids.remap_types()),
            ("facet_id_string_docids", index.facet_id_string_docids.remap_types()),
            ("field_id_docid_facet_f64s", index.field_id_docid_facet_f64s.remap_types()),
            ("field_id_docid_facet_strings", index.field_id_docid_facet_strings.remap_types()),
        ];
        let varying = [
            main_key::CREATED_AT_KEY.as_bytes(),
            main_key::UPDATED_AT_KEY.as_bytes(),
            main_key::DOCUMENTS_STATS.as_bytes(),
        ];
        databases
            .into_iter()
            .map(|(name, database)| {
                let entries = database
                    .iter(&rtxn)
                    .unwrap()
                    .map(|entry| entry.map(|(k, v)| (k.to_vec(), v.to_vec())))
                    .filter(|entry| {
                        !(name == "main"
                            && entry.as_ref().is_ok_and(|(k, _)| varying.contains(&&k[..])))
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                (name, entries)
            })
            .collect()
    }

    #[test]
    fn writer_leaf_finger_stores_the_same_entries() {
        for ordered_index_writes in [true, false] {
            let without = indexed_entries(ordered_index_writes, false);
            let with = indexed_entries(ordered_index_writes, true);
            assert!(without["word_docids"].len() > 900);
            assert!(without["documents"].len() == 4_500);
            assert!(!without["facet_id_string_docids"].is_empty());
            for (name, entries) in &without {
                assert!(
                    entries == &with[name],
                    "{name} differs (ordered index writes: {ordered_index_writes})"
                );
            }
        }
    }

    /// Imports documents of about 1 KiB, a few to a leaf of the documents database, then
    /// deletes the greatest ids and others, adds documents that take the freed ids and new
    /// ones, replaces some and updates others partially, on four threads. Returns the index
    /// and the leaf pages of the documents database after the import.
    fn index_with_ordered_document_writes(ordered_document_writes: bool) -> (TempIndex, usize) {
        let mut index = TempIndex::new_with_map_size(4096 * 100_000);
        index.indexer_config.thread_pool =
            ThreadPoolNoAbortBuilder::new_for_indexing().num_threads(4).build().unwrap();
        index.indexer_config.max_threads = Some(4);
        index.indexer_config.ordered_document_writes = ordered_document_writes;

        let text = |i: u32| -> String {
            (0..150).map(|j| format!("w{}", (i * 7 + j * 13) % 997)).collect::<Vec<_>>().join(" ")
        };
        let batch = |ids: std::ops::Range<u32>, salt: u32| {
            mmap_from_objects(ids.map(|i| {
                let document = serde_json::json!({ "id": i, "text": text(i + salt) });
                document.as_object().unwrap().clone()
            }))
        };
        index.add_documents(batch(0..3_000, 0)).unwrap();
        let rtxn = index.read_txn().unwrap();
        let leaf_pages = index.documents.stat(&rtxn).unwrap().leaf_pages;
        drop(rtxn);

        // The greatest ids go, so the next batch appends after the new greatest id.
        index.delete_documents((2_900..3_000).chain(100..200).map(|i| i.to_string()).collect());
        // The 200 freed ids are taken again first, then new ids follow.
        index.add_documents(batch(3_000..3_400, 0)).unwrap();
        index.add_documents(batch(1_000..1_300, 3)).unwrap();
        index.index_documents_config.update_method = IndexDocumentsMethod::UpdateDocuments;
        index
            .add_documents(mmap_from_objects((2_000..2_100).map(|i: u32| {
                serde_json::json!({ "id": i, "title": format!("title {i}") })
                    .as_object()
                    .unwrap()
                    .clone()
            })))
            .unwrap();
        index.index_documents_config.update_method = IndexDocumentsMethod::ReplaceDocuments;
        (index, leaf_pages)
    }

    #[test]
    fn ordered_document_writes_store_the_same_entries() {
        let (unordered, unordered_leaf_pages) = index_with_ordered_document_writes(false);
        let (ordered, ordered_leaf_pages) = index_with_ordered_document_writes(true);

        let unordered_entries = entries(&unordered);
        let ordered_entries = entries(&ordered);
        snapshot!(unordered_entries["documents"].len(), @"3200");
        snapshot!(unordered_entries["external_documents_ids"].len(), @"3200");
        for (name, entries) in &unordered_entries {
            assert!(entries == &ordered_entries[name], "{name} differs");
        }

        // The documents reach the writer in id order and are appended: the leaves are full.
        // The leaves of the import in arrival order vary from run to run.
        snapshot!(ordered_leaf_pages, @"600");
        assert!(
            ordered_leaf_pages < unordered_leaf_pages,
            "{ordered_leaf_pages} leaves in order, {unordered_leaf_pages} without"
        );
    }
}
