use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use bumpalo::Bump;
use roaring::RoaringBitmap;
use tracing::Span;

use super::super::channel::*;
use super::super::extract::*;
use super::super::thread_local::{FullySend, ThreadLocal};
use super::super::FacetFieldIdsDelta;
use super::document_changes::{extract, extract_in_order, DocumentChanges, IndexingContext};
use super::settings_changes::settings_change_extract;
use crate::constants::{RESERVED_GEOJSON_FIELD_NAME, RESERVED_GEO_FIELD_NAME};
use crate::documents::{FieldIdMapper, PrimaryKey};
use crate::documents_compression::DocumentCompressor;
use crate::progress::EmbedderStats;
use crate::proximity::ProximityPrecision;
use crate::update::new::extract::cellulite::GeoJsonExtractor;
use crate::update::new::extract::EmbeddingExtractor;
use crate::update::new::indexer::settings_changes::DocumentsIndentifiers;
use crate::update::new::indexer::word_delta::{ChangedWords, OtherDatabasesChangedWords};
use crate::update::new::indexer::WordDelta;
use crate::update::new::merger::{
    merge_and_send_rtree, merge_scan_and_send_docids, EntryStatus, Operation,
};
use crate::update::new::ref_cell_ext::RefCellExt as _;
use crate::update::new::steps::{IndexingStep, MergingWordCache};
use crate::update::new::words_prefix_docids::PrefixBatch;
use crate::update::new::{merge_and_send_docids, merge_and_send_facet_docids, FacetDatabases};
use crate::update::settings::SettingsDelta;
use crate::vector::db::{EmbedderInfo, IndexEmbeddingConfig};
use crate::vector::RuntimeEmbedders;
use crate::{Index, InternalError, Result, ThreadPoolNoAbort, ThreadPoolNoAbortBuilder};

#[allow(clippy::too_many_arguments)]
pub(super) fn extract_all<'pl, 'extractor, DC>(
    document_changes: &DC,
    indexing_context: IndexingContext,
    indexer_span: Span,
    extractor_sender: ExtractorBbqueueSender,
    embedders: &RuntimeEmbedders,
    extractor_allocs: &'extractor mut ThreadLocal<FullySend<Bump>>,
    finished_extraction: &AtomicBool,
    field_distribution: &mut BTreeMap<String, u64>,
    mut index_embeddings: Vec<IndexEmbeddingConfig>,
    document_ids: &mut RoaringBitmap,
    modified_docids: &mut RoaringBitmap,
    embedder_stats: &EmbedderStats,
    document_compressor: Option<&DocumentCompressor>,
) -> Result<(FacetFieldIdsDelta, WordDelta, Vec<IndexEmbeddingConfig>)>
where
    DC: DocumentChanges<'pl>,
{
    let span =
        tracing::trace_span!(target: "indexing::documents", parent: &indexer_span, "extract");
    let _entered = span.enter();

    let index = indexing_context.index;
    let rtxn = index.read_txn()?;

    // document but we need to create a function that collects and compresses documents.
    let document_sender = extractor_sender.documents();
    let ordered_document_writes = indexing_context.grenad_parameters.ordered_document_writes;
    let document_extractor = DocumentsExtractor::new(
        document_sender,
        embedders,
        document_compressor,
        ordered_document_writes,
    );
    let datastore = ThreadLocal::with_capacity(rayon::current_num_threads());
    {
        let span = tracing::trace_span!(target: "indexing::documents::extract", parent: &indexer_span, "documents");
        let _entered = span.enter();
        if ordered_document_writes {
            // The documents reach the writer in document id order, so that the writer can
            // append the new ones at the end of the documents database.
            let mut batch = document_sender.batch();
            extract_in_order(
                document_changes,
                &document_extractor,
                indexing_context,
                extractor_allocs,
                &datastore,
                IndexingStep::ExtractingDocuments,
                |data: &FullySend<RefCell<DocumentExtractorData>>| {
                    data.0.borrow_mut_or_yield().writes.take()
                },
                |writes| document_sender.send_writes(writes, &mut batch),
            )?;
            batch.flush()?;
        } else {
            extract(
                document_changes,
                &document_extractor,
                indexing_context,
                extractor_allocs,
                &datastore,
                IndexingStep::ExtractingDocuments,
            )?;
        }
    }
    {
        let span = tracing::trace_span!(target: "indexing::documents::merge", parent: &indexer_span, "documents");
        let _entered = span.enter();
        for document_extractor_data in datastore {
            let document_extractor_data = document_extractor_data.0.into_inner();
            for (field, delta) in document_extractor_data.field_distribution_delta {
                let current = field_distribution.entry(field).or_default();
                // adding the delta should never cause a negative result, as we are removing fields that previously existed.
                *current = current.saturating_add_signed(delta);
            }
            document_extractor_data.docids_delta.apply_to(document_ids, modified_docids);
        }

        field_distribution.retain(|_, v| *v != 0);
    }

    let facet_field_ids_delta;
    let word_delta;
    let mut other_databases = OtherDatabasesChangedWords {
        prefixes: PrefixBatch::for_documents(document_changes.len()),
        ..Default::default()
    };

    {
        let caches = {
            let span = tracing::trace_span!(target: "indexing::documents::extract", parent: &indexer_span, "faceted");
            let _entered = span.enter();

            FacetedDocidsExtractor::run_extraction(
                document_changes,
                indexing_context,
                extractor_allocs,
                &extractor_sender.field_id_docid_facet_sender(),
                IndexingStep::ExtractingFacets,
            )?
        };

        {
            let span = tracing::trace_span!(target: "indexing::documents::merge", parent: &indexer_span, "faceted");
            let _entered = span.enter();
            indexing_context.progress.update_progress(IndexingStep::MergingFacetCaches);

            facet_field_ids_delta = merge_and_send_facet_docids(
                caches,
                FacetDatabases::new(index),
                index,
                &rtxn,
                extractor_sender.facet_docids(),
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }
    }

    {
        // The word pair proximities are extracted only if the precision is by word.
        // This works only if the settings didn't change during this transaction.
        let proximity_precision = index.proximity_precision(&rtxn)?.unwrap_or_default();
        // Declared before the caches that borrow them.
        let proximity_allocs = ThreadLocal::new();
        let mut proximity_caches = None;

        {
            let WordDocidsCaches {
                word_docids,
                word_fid_docids,
                exact_word_docids,
                word_position_docids,
                fid_word_count_docids,
            } = {
                let span =
                    tracing::trace_span!(target: "indexing::documents::extract", "word_docids");
                let _entered = span.enter();
                if proximity_precision == ProximityPrecision::ByWord {
                    // The word pair proximities need the same tokens as the word databases:
                    // one extraction tokenizes the documents for both.
                    let (word_caches, caches) = WordsAndProximityExtractor::run_extraction(
                        document_changes,
                        indexing_context,
                        extractor_allocs,
                        &proximity_allocs,
                        IndexingStep::ExtractingWords,
                    )?;
                    proximity_caches = Some(caches);
                    word_caches
                } else {
                    // With the `ByPosition` precision, the words extraction also sends
                    // the positions of the words of each document.
                    let positions_sender = (proximity_precision == ProximityPrecision::ByPosition)
                        .then(|| extractor_sender.docid_word_positions());
                    WordDocidsExtractors::run_extraction(
                        document_changes,
                        indexing_context,
                        extractor_allocs,
                        positions_sender,
                        IndexingStep::ExtractingWords,
                    )?
                }
            };

            indexing_context.progress.update_progress(IndexingStep::MergingWordCaches);

            {
                let span =
                    tracing::trace_span!(target: "indexing::documents::merge", "word_docids");
                let _entered = span.enter();
                indexing_context.progress.update_progress(MergingWordCache::WordDocids);

                word_delta = merge_scan_and_send_docids(
                    word_docids,
                    index.word_docids.remap_types(),
                    index,
                    extractor_sender.docids::<WordDocids>(),
                    |output: &mut WordDelta, key, operation| {
                        let word = std::str::from_utf8(key)?.to_string();
                        match operation {
                            Operation::Write { bitmap: _, status } => match status {
                                EntryStatus::Created => output.insert_added(word),
                                EntryStatus::Updated => output.insert_modified(word),
                            },
                            Operation::Delete => output.insert_deleted(word),
                            Operation::Ignore => (),
                        }
                        Ok(())
                    },
                    other_databases.prefixes.as_mut().map(|edits| &mut edits.words),
                    indexing_context.must_stop_processing,
                    indexing_context.grenad_parameters.parallel_cache_freeze,
                    indexing_context.grenad_parameters.ordered_index_writes,
                )?;
            }

            {
                let span =
                    tracing::trace_span!(target: "indexing::documents::merge", "word_fid_docids");
                let _entered = span.enter();
                indexing_context.progress.update_progress(MergingWordCache::WordFieldIdDocids);

                other_databases.word_fid_docids = merge_scan_and_send_docids(
                    word_fid_docids,
                    index.word_fid_docids.remap_types(),
                    index,
                    extractor_sender.docids::<WordFidDocids>(),
                    register_changed_word::<3>,
                    other_databases.prefixes.as_mut().map(|edits| &mut edits.fields),
                    indexing_context.must_stop_processing,
                    indexing_context.grenad_parameters.parallel_cache_freeze,
                    indexing_context.grenad_parameters.ordered_index_writes,
                )?;
            }

            {
                let span =
                    tracing::trace_span!(target: "indexing::documents::merge", "exact_word_docids");
                let _entered = span.enter();
                indexing_context.progress.update_progress(MergingWordCache::ExactWordDocids);

                other_databases.exact_word_docids = merge_scan_and_send_docids(
                    exact_word_docids,
                    index.exact_word_docids.remap_types(),
                    index,
                    extractor_sender.docids::<ExactWordDocids>(),
                    register_changed_word::<0>,
                    other_databases.prefixes.as_mut().map(|edits| &mut edits.exact),
                    indexing_context.must_stop_processing,
                    indexing_context.grenad_parameters.parallel_cache_freeze,
                    indexing_context.grenad_parameters.ordered_index_writes,
                )?;
            }

            {
                let span = tracing::trace_span!(target: "indexing::documents::merge", "word_position_docids");
                let _entered = span.enter();
                indexing_context.progress.update_progress(MergingWordCache::WordPositionDocids);

                other_databases.word_position_docids = merge_scan_and_send_docids(
                    word_position_docids,
                    index.word_position_docids.remap_types(),
                    index,
                    extractor_sender.docids::<WordPositionDocids>(),
                    register_changed_word::<3>,
                    other_databases.prefixes.as_mut().map(|edits| &mut edits.positions),
                    indexing_context.must_stop_processing,
                    indexing_context.grenad_parameters.parallel_cache_freeze,
                    indexing_context.grenad_parameters.ordered_index_writes,
                )?;
            }

            {
                let span = tracing::trace_span!(target: "indexing::documents::merge", "fid_word_count_docids");
                let _entered = span.enter();
                indexing_context.progress.update_progress(MergingWordCache::FieldIdWordCountDocids);

                merge_and_send_docids(
                    fid_word_count_docids,
                    index.field_id_word_count_docids.remap_types(),
                    index,
                    extractor_sender.docids::<FidWordCountDocids>(),
                    indexing_context.must_stop_processing,
                    indexing_context.grenad_parameters.parallel_cache_freeze,
                    indexing_context.grenad_parameters.ordered_index_writes,
                )?;
            }
        }

        if let Some(caches) = proximity_caches {
            {
                let span = tracing::trace_span!(target: "indexing::documents::merge", "word_pair_proximity_docids");
                let _entered = span.enter();
                indexing_context.progress.update_progress(IndexingStep::MergingWordProximity);

                merge_and_send_docids(
                    caches,
                    index.word_pair_proximity_docids.remap_types(),
                    index,
                    extractor_sender.docids::<WordPairProximityDocids>(),
                    indexing_context.must_stop_processing,
                    indexing_context.grenad_parameters.parallel_cache_freeze,
                    indexing_context.grenad_parameters.ordered_index_writes,
                )?;
            }
        }
    }

    'vectors: {
        if index_embeddings.is_empty() {
            break 'vectors;
        }

        let embedding_sender = extractor_sender.embeddings();
        let extractor = EmbeddingExtractor::new(
            embedders,
            embedding_sender,
            field_distribution,
            embedder_stats,
            request_threads(),
            indexing_context.embedder_failure_modes,
        );
        let mut datastore = ThreadLocal::with_capacity(rayon::current_num_threads());
        {
            let span = tracing::debug_span!(target: "indexing::documents::extract", "vectors");
            let _entered = span.enter();

            extract(
                document_changes,
                &extractor,
                indexing_context,
                extractor_allocs,
                &datastore,
                IndexingStep::ExtractingEmbeddings,
            )?;
        }
        {
            let span = tracing::debug_span!(target: "indexing::documents::merge", "vectors");
            let _entered = span.enter();

            let embedder_configs = index.embedding_configs();
            for config in &mut index_embeddings {
                let mut infos = embedder_configs.embedder_info(&rtxn, &config.name)?.unwrap();

                'data: for data in datastore.iter_mut() {
                    let data = &mut data.get_mut().0;
                    let Some(delta) = data.remove(&config.name) else {
                        continue 'data;
                    };
                    delta.apply_to(&mut infos.embedding_status);
                }

                extractor_sender.embeddings().embedding_status(&config.name, infos).unwrap();
            }
        }
    }

    'geo: {
        let Some(extractor) = GeoExtractor::new(&rtxn, index, *indexing_context.grenad_parameters)?
        else {
            break 'geo;
        };
        let datastore = ThreadLocal::with_capacity(rayon::current_num_threads());

        {
            let span = tracing::trace_span!(target: "indexing::documents::extract", "geo");
            let _entered = span.enter();

            extract(
                document_changes,
                &extractor,
                indexing_context,
                extractor_allocs,
                &datastore,
                IndexingStep::WritingGeoPoints,
            )?;
        }

        merge_and_send_rtree(
            datastore,
            &rtxn,
            index,
            extractor_sender.geo(),
            indexing_context.must_stop_processing,
        )?;
    }

    'cellulite: {
        let Some(extractor) = GeoJsonExtractor::new(&rtxn, index, extractor_sender.geojson())?
        else {
            break 'cellulite;
        };
        let datastore = ThreadLocal::with_capacity(rayon::current_num_threads());

        let span = tracing::trace_span!(target: "indexing::documents::extract", "cellulite");
        let _entered = span.enter();

        extract(
            document_changes,
            &extractor,
            indexing_context,
            extractor_allocs,
            &datastore,
            IndexingStep::WritingGeoJson,
        )?;
    }

    indexing_context.progress.update_progress(IndexingStep::WaitingForDatabaseWrites);
    finished_extraction.store(true, Ordering::Relaxed);

    let mut word_delta: WordDelta = word_delta;
    word_delta.other_databases = Some(other_databases);

    Result::Ok((facet_field_ids_delta, word_delta, index_embeddings))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn extract_all_settings_changes<SD>(
    indexing_context: IndexingContext,
    indexer_span: Span,
    extractor_sender: ExtractorBbqueueSender,
    settings_delta: &SD,
    extractor_allocs: &mut ThreadLocal<FullySend<Bump>>,
    finished_extraction: &AtomicBool,
    field_distribution: &mut BTreeMap<String, u64>,
    mut index_embeddings: Vec<IndexEmbeddingConfig>,
    embedder_stats: &EmbedderStats,
    document_compressor: Option<&DocumentCompressor>,
) -> Result<(Vec<IndexEmbeddingConfig>, WordDelta, FacetFieldIdsDelta)>
where
    SD: SettingsDelta + Sync,
{
    // Create the list of document ids to extract
    let index = indexing_context.index;
    let rtxn = index.read_txn()?;
    let all_document_ids = index.documents_ids(&rtxn)?.into_iter().collect::<Vec<_>>();
    let primary_key = primary_key_from_db(index, &rtxn, &indexing_context.db_fields_ids_map)?;
    let documents = DocumentsIndentifiers::new(&all_document_ids, primary_key);

    let span =
        tracing::trace_span!(target: "indexing::documents", parent: &indexer_span, "extract");
    let _entered = span.enter();

    let word_delta;
    let facet_field_ids_delta;

    update_database_documents(
        &documents,
        indexing_context,
        &extractor_sender,
        settings_delta,
        extractor_allocs,
        document_compressor,
    )?;

    {
        let caches = {
            let span = tracing::trace_span!(target: "indexing::documents::extract", parent: &indexer_span, "faceted");
            let _entered = span.enter();

            FacetedDocidsExtractor::run_extraction_from_settings(
                settings_delta,
                &documents,
                indexing_context,
                extractor_allocs,
                &extractor_sender.field_id_docid_facet_sender(),
                IndexingStep::ExtractingFacets,
            )?
        };

        {
            let span = tracing::trace_span!(target: "indexing::documents::merge", parent: &indexer_span, "faceted");
            let _entered = span.enter();
            indexing_context.progress.update_progress(IndexingStep::MergingFacetCaches);

            facet_field_ids_delta = merge_and_send_facet_docids(
                caches,
                FacetDatabases::new(index),
                index,
                &rtxn,
                extractor_sender.facet_docids(),
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }
    }

    {
        let WordDocidsCaches {
            word_docids,
            word_fid_docids,
            exact_word_docids,
            word_position_docids,
            fid_word_count_docids,
        } = {
            let span = tracing::trace_span!(target: "indexing::documents::extract", "word_docids");
            let _entered = span.enter();
            WordDocidsExtractors::run_extraction_from_settings(
                settings_delta,
                &documents,
                indexing_context,
                extractor_allocs,
                IndexingStep::ExtractingWords,
            )?
        };

        indexing_context.progress.update_progress(IndexingStep::MergingWordCaches);

        {
            let span = tracing::trace_span!(target: "indexing::documents::merge", "word_docids");
            let _entered = span.enter();
            indexing_context.progress.update_progress(MergingWordCache::WordDocids);

            word_delta = merge_scan_and_send_docids(
                word_docids,
                index.word_docids.remap_types(),
                index,
                extractor_sender.docids::<WordDocids>(),
                |output: &mut WordDelta, key, operation| {
                    let word = std::str::from_utf8(key)?.to_string();
                    match operation {
                        Operation::Write { bitmap: _, status } => match status {
                            EntryStatus::Created => output.insert_added(word),
                            EntryStatus::Updated => output.insert_modified(word),
                        },
                        Operation::Delete => output.insert_deleted(word),
                        Operation::Ignore => (),
                    }
                    Ok(())
                },
                None,
                indexing_context.must_stop_processing,
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }

        {
            let span =
                tracing::trace_span!(target: "indexing::documents::merge", "word_fid_docids");
            let _entered = span.enter();
            indexing_context.progress.update_progress(MergingWordCache::WordFieldIdDocids);

            merge_and_send_docids(
                word_fid_docids,
                index.word_fid_docids.remap_types(),
                index,
                extractor_sender.docids::<WordFidDocids>(),
                indexing_context.must_stop_processing,
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }

        {
            let span =
                tracing::trace_span!(target: "indexing::documents::merge", "exact_word_docids");
            let _entered = span.enter();
            indexing_context.progress.update_progress(MergingWordCache::ExactWordDocids);

            merge_and_send_docids(
                exact_word_docids,
                index.exact_word_docids.remap_types(),
                index,
                extractor_sender.docids::<ExactWordDocids>(),
                indexing_context.must_stop_processing,
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }

        {
            let span =
                tracing::trace_span!(target: "indexing::documents::merge", "word_position_docids");
            let _entered = span.enter();
            indexing_context.progress.update_progress(MergingWordCache::WordPositionDocids);

            merge_and_send_docids(
                word_position_docids,
                index.word_position_docids.remap_types(),
                index,
                extractor_sender.docids::<WordPositionDocids>(),
                indexing_context.must_stop_processing,
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }

        {
            let span =
                tracing::trace_span!(target: "indexing::documents::merge", "fid_word_count_docids");
            let _entered = span.enter();
            indexing_context.progress.update_progress(MergingWordCache::FieldIdWordCountDocids);

            merge_and_send_docids(
                fid_word_count_docids,
                index.field_id_word_count_docids.remap_types(),
                index,
                extractor_sender.docids::<FidWordCountDocids>(),
                indexing_context.must_stop_processing,
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }
    }

    // With the ByPosition precision, the positions of the words of the documents replace
    // the word pair proximities.
    if must_rebuild_docid_word_positions(settings_delta) {
        rebuild_docid_word_positions(
            settings_delta,
            &documents,
            indexing_context,
            extractor_allocs,
            extractor_sender.docid_word_positions(),
            IndexingStep::ExtractingWordProximity,
        )?;
    }

    // Run the proximity extraction only if the precision is ByWord.
    let new_proximity_precision = settings_delta.new_proximity_precision();
    if *new_proximity_precision == ProximityPrecision::ByWord {
        let caches = {
            let span = tracing::trace_span!(target: "indexing::documents::extract", "word_pair_proximity_docids");
            let _entered = span.enter();

            WordPairProximityDocidsExtractor::run_extraction_from_settings(
                settings_delta,
                &documents,
                indexing_context,
                extractor_allocs,
                IndexingStep::ExtractingWordProximity,
            )?
        };

        {
            let span = tracing::trace_span!(target: "indexing::documents::merge", "word_pair_proximity_docids");
            let _entered = span.enter();
            indexing_context.progress.update_progress(IndexingStep::MergingWordProximity);

            merge_and_send_docids(
                caches,
                index.word_pair_proximity_docids.remap_types(),
                index,
                extractor_sender.docids::<WordPairProximityDocids>(),
                indexing_context.must_stop_processing,
                indexing_context.grenad_parameters.parallel_cache_freeze,
                indexing_context.grenad_parameters.ordered_index_writes,
            )?;
        }
    }

    'vectors: {
        if settings_delta.embedder_actions().is_empty() {
            break 'vectors;
        }

        let embedding_sender = extractor_sender.embeddings();

        // extract the remaining embeddings
        let extractor = SettingsChangeEmbeddingExtractor::new(
            settings_delta,
            embedder_stats,
            embedding_sender,
            field_distribution,
            request_threads(),
            indexing_context.embedder_failure_modes,
        );
        let mut datastore = ThreadLocal::with_capacity(rayon::current_num_threads());
        {
            let span = tracing::debug_span!(target: "indexing::documents::extract", "vectors");
            let _entered = span.enter();

            settings_change_extract(
                &documents,
                &extractor,
                indexing_context,
                extractor_allocs,
                &datastore,
                IndexingStep::ExtractingEmbeddings,
            )?;
        }
        {
            let span = tracing::debug_span!(target: "indexing::documents::merge", "vectors");
            let _entered = span.enter();

            let embedder_configs = indexing_context.index.embedding_configs();
            for config in &mut index_embeddings {
                // retrieve infos for existing embedder or create a fresh one
                let mut infos =
                    embedder_configs.embedder_info(&rtxn, &config.name)?.unwrap_or_else(|| {
                        let embedder_id =
                            *settings_delta.new_embedder_category_id().get(&config.name).unwrap();
                        EmbedderInfo { embedder_id, embedding_status: Default::default() }
                    });

                'data: for data in datastore.iter_mut() {
                    let data = &mut data.get_mut().0;
                    let Some(delta) = data.remove(&config.name) else {
                        continue 'data;
                    };
                    delta.apply_to(&mut infos.embedding_status);
                }

                extractor_sender.embeddings().embedding_status(&config.name, infos).unwrap();
            }
        }
    }

    'geo: {
        let old_enabled_geo = settings_delta
            .old_fields_ids_map()
            .id_with_metadata(RESERVED_GEO_FIELD_NAME)
            .is_some_and(|(_id, meta)| meta.is_geo_enabled());
        let new_enabled_geo = settings_delta
            .new_fields_ids_map()
            .id_with_metadata(RESERVED_GEO_FIELD_NAME)
            .is_some_and(|(_id, meta)| meta.is_geo_enabled());

        if old_enabled_geo || !new_enabled_geo {
            break 'geo;
        }

        let caches = {
            let span = tracing::trace_span!(target: "indexing::documents::extract", "geo");
            let _entered = span.enter();

            GeoExtractor::run_extraction_from_settings(
                &documents,
                indexing_context,
                extractor_allocs,
                IndexingStep::WritingGeoPoints,
            )?
        };

        merge_and_send_rtree(
            caches,
            &rtxn,
            index,
            extractor_sender.geo(),
            indexing_context.must_stop_processing,
        )?;
    }

    'cellulite: {
        let old_enabled_geojson = settings_delta
            .old_fields_ids_map()
            .id_with_metadata(RESERVED_GEOJSON_FIELD_NAME)
            .is_some_and(|(_id, meta)| meta.is_geojson_enabled());
        let new_enabled_geojson = settings_delta
            .new_fields_ids_map()
            .id_with_metadata(RESERVED_GEOJSON_FIELD_NAME)
            .is_some_and(|(_id, meta)| meta.is_geojson_enabled());

        if old_enabled_geojson || !new_enabled_geojson {
            break 'cellulite;
        }

        let span = tracing::trace_span!(target: "indexing::documents::extract", "cellulite");
        let _entered = span.enter();

        GeoJsonExtractor::run_extraction_from_settings(
            settings_delta,
            &documents,
            indexing_context,
            extractor_allocs,
            extractor_sender.geojson(),
            IndexingStep::WritingGeoPoints,
        )?;
    }

    indexing_context.progress.update_progress(IndexingStep::WaitingForDatabaseWrites);
    finished_extraction.store(true, Ordering::Relaxed);

    Result::Ok((index_embeddings, word_delta, facet_field_ids_delta))
}

fn primary_key_from_db<'indexer>(
    index: &'indexer Index,
    rtxn: &'indexer zerodb_typed::RoTxn<'_>,
    fields: &'indexer impl FieldIdMapper,
) -> Result<PrimaryKey<'indexer>> {
    let Some(primary_key) = index.primary_key(rtxn)? else {
        return Err(InternalError::DatabaseMissingEntry {
            db_name: crate::index::db_name::MAIN,
            key: Some(crate::index::main_key::PRIMARY_KEY_KEY),
        }
        .into());
    };
    let Some(primary_key) = PrimaryKey::new(primary_key, fields) else {
        unreachable!("Primary key must exist at this point");
    };
    Ok(primary_key)
}

/// The thread pool that sends the requests to the embedders.
pub fn request_threads() -> &'static ThreadPoolNoAbort {
    static REQUEST_THREADS: OnceLock<ThreadPoolNoAbort> = OnceLock::new();

    REQUEST_THREADS.get_or_init(|| {
        ThreadPoolNoAbortBuilder::new()
            .num_threads(crate::vector::REQUEST_PARALLELISM)
            .thread_name(|index| format!("embedding-request-{index}"))
            .build()
            .unwrap()
    })
}

/// Registers the word of an entry that the merge writes or deletes.
///
/// `SUFFIX` is the length of what follows the word in the key.
fn register_changed_word<const SUFFIX: usize>(
    changed: &mut ChangedWords,
    key: &[u8],
    operation: &Operation,
) -> Result<()> {
    let deleted = match operation {
        Operation::Write { .. } => false,
        Operation::Delete => true,
        Operation::Ignore => return Ok(()),
    };
    let word = key.get(..key.len().saturating_sub(SUFFIX)).unwrap_or_default();
    changed.register(std::str::from_utf8(word)?, deleted);
    Ok(())
}
