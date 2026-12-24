//! Extracts the word databases and the word pair proximities in one pass.
//!
//! Both need the tokens of each document. Running them as two extractions
//! tokenizes every document twice; this extractor tokenizes once and feeds
//! the two sets of caches.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::mem::size_of;

use bumpalo::collections::vec::Vec as BumpVec;
use bumpalo::Bump;
use permissive_json_pointer::contained_in;

use super::extract_word_docids::{
    FieldDbExtraction, WordDocidsBalancedCaches, WordDocidsCaches, WordPositionExtraction,
};
use super::extract_word_pair_proximity_docids::{
    process_document_tokens_with, PairWords, RcWords, ThreadWordIds, WordIds,
};
use super::match_searchable_field;
use super::tokenize_document::{tokenizer_builder, DocumentTokenizer};
use crate::proximity::MAX_DISTANCE;
use crate::update::del_add::DelAdd;
use crate::update::new::document::DocumentContext;
use crate::update::new::extract::cache::BalancedCaches;
use crate::update::new::extract::numeric_keys::NumericKeyKind;
use crate::update::new::indexer::document_changes::{
    extract, DocumentChanges, Extractor, IndexingContext,
};
use crate::update::new::ref_cell_ext::RefCellExt as _;
use crate::update::new::steps::IndexingStep;
use crate::update::new::thread_local::{FullySend, MostlySend, ThreadLocal};
use crate::update::new::DocumentChange;
use crate::{FieldId, Result, UserError, MAX_POSITION_PER_ATTRIBUTE};

/// The caches of one thread: the word databases and the word pair proximities.
pub struct WordsAndProximityBalancedCaches<'extractor> {
    words: WordDocidsBalancedCaches<'extractor>,
    proximity: BalancedCaches<'extractor>,
}

// SAFETY: both fields are `MostlySend`.
unsafe impl MostlySend for WordsAndProximityBalancedCaches<'_> {}

struct WordsAndProximityExtractorData<'a, 'extractor> {
    /// The allocators of the word pair proximities, one per thread.
    proximity_allocs: &'extractor ThreadLocal<FullySend<Bump>>,
    tokenizer: DocumentTokenizer<'a>,
    max_memory_by_thread: Option<usize>,
    buckets: usize,
    searchable_attributes: Option<Vec<&'a str>>,
    word_pair_ids: bool,
    numeric_cache_keys: bool,
    /// Whether the index holds `word_fid_docids`.
    word_fid: bool,
    /// Whether the index holds `word_position_docids`.
    word_position: bool,
}

impl<'extractor> Extractor<'extractor> for WordsAndProximityExtractorData<'_, 'extractor> {
    type Data = RefCell<Option<WordsAndProximityBalancedCaches<'extractor>>>;

    fn init_data(&self, extractor_alloc: &'extractor Bump) -> Result<Self::Data> {
        // The word pair proximities get their own allocator. In the allocator of the
        // words their entries, which are many more, would sit between the entries of the
        // words: the merges would then read memory that is spread out.
        // The two arenas grow concurrently. By default each gets half the per-thread
        // spill threshold. Without the feature each gets the full threshold.
        let limit = if cfg!(feature = "split-extraction-budget") {
            self.max_memory_by_thread.map(|bytes| bytes / 2)
        } else {
            self.max_memory_by_thread
        };
        let proximity_alloc = &self.proximity_allocs.get_or_default().0;
        let proximity = if self.numeric_cache_keys {
            BalancedCaches::new_numeric_in(
                NumericKeyKind::WordPair,
                self.buckets,
                limit,
                proximity_alloc,
            )
        } else {
            BalancedCaches::new_in(self.buckets, limit, proximity_alloc)
        };
        Ok(RefCell::new(Some(WordsAndProximityBalancedCaches {
            words: WordDocidsBalancedCaches::new_maybe_numeric_in(
                self.numeric_cache_keys,
                self.buckets,
                limit,
                extractor_alloc,
            )
            .with_word_fid(self.word_fid)
            .with_word_position(self.word_position),
            proximity,
        })))
    }

    fn process<'doc>(
        &self,
        changes: impl Iterator<Item = Result<DocumentChange<'doc>>>,
        context: &DocumentContext<Self::Data>,
    ) -> Result<()> {
        for change in changes {
            extract_document_change(
                context,
                &self.tokenizer,
                self.searchable_attributes.as_deref(),
                self.word_pair_ids,
                self.numeric_cache_keys,
                change?,
            )?;
        }
        Ok(())
    }
}

pub struct WordsAndProximityExtractor;

/// Each spilling cache opens one grenad sorter per bucket on *each* worker.
/// With fixed buffers, grenad 0.5 reserves at least 10 MiB per sorter. Four
/// buckets keep that cost linear in worker count while retaining parallel
/// merges. All workers must agree on the width before hashing the first key.
///
/// Small batches barely touch those buffers and benefit from the full
/// merge width. Estimate the work once for the whole batch, before the
/// workers start. Document count is a proxy, not a byte limit.
fn word_buckets(workers: usize, changes: usize) -> usize {
    const MIN_CHANGES_PER_WORKER: usize = 16_384;
    if cfg!(feature = "bounded-word-buckets") && changes / workers >= MIN_CHANGES_PER_WORKER {
        workers.min(4)
    } else {
        workers
    }
}

impl WordsAndProximityExtractor {
    /// Returns the caches of the word databases and the caches of the word pair proximities.
    pub fn run_extraction<'pl, 'fid, 'indexer, 'index, 'extractor, DC: DocumentChanges<'pl>>(
        document_changes: &DC,
        indexing_context: IndexingContext<'fid, 'indexer, 'index>,
        extractor_allocs: &'extractor mut ThreadLocal<FullySend<Bump>>,
        proximity_allocs: &'extractor ThreadLocal<FullySend<Bump>>,
        step: IndexingStep,
    ) -> Result<(WordDocidsCaches<'extractor>, Vec<BalancedCaches<'extractor>>)> {
        let rtxn = indexing_context.index.read_txn()?;
        let stop_words = indexing_context.index.stop_words(&rtxn)?;
        let allowed_separators = indexing_context.index.allowed_separators(&rtxn)?;
        let allowed_separators: Option<Vec<_>> =
            allowed_separators.as_ref().map(|s| s.iter().map(String::as_str).collect());
        let dictionary = indexing_context.index.dictionary(&rtxn)?;
        let dictionary: Option<Vec<_>> =
            dictionary.as_ref().map(|s| s.iter().map(String::as_str).collect());
        let mut builder = tokenizer_builder(
            stop_words.as_ref(),
            allowed_separators.as_deref(),
            dictionary.as_deref(),
        );
        let tokenizer = builder.build();
        let localized_attributes_rules =
            indexing_context.index.localized_attributes_rules(&rtxn)?.unwrap_or_default();
        let document_tokenizer = DocumentTokenizer {
            tokenizer: &tokenizer,
            localized_attributes_rules: &localized_attributes_rules,
            max_positions_per_attributes: MAX_POSITION_PER_ATTRIBUTE,
        };
        let extractor_data = WordsAndProximityExtractorData {
            proximity_allocs,
            tokenizer: document_tokenizer,
            max_memory_by_thread: indexing_context.grenad_parameters.max_memory_by_thread(),
            buckets: word_buckets(rayon::current_num_threads(), document_changes.len()),
            searchable_attributes: indexing_context.index.user_defined_searchable_fields(&rtxn)?,
            word_pair_ids: indexing_context.grenad_parameters.word_pair_ids,
            numeric_cache_keys: indexing_context.grenad_parameters.numeric_cache_keys,
            word_fid: indexing_context.index.has_word_fid_docids(&rtxn)?,
            word_position: indexing_context.index.has_word_position_docids(&rtxn)?,
        };
        let datastore = ThreadLocal::new();
        {
            let span =
                tracing::trace_span!(target: "indexing::documents::extract", "docids_extraction");
            let _entered = span.enter();
            extract(
                document_changes,
                &extractor_data,
                indexing_context,
                extractor_allocs,
                &datastore,
                step,
            )?;
        }

        let mut words = WordDocidsCaches::new();
        let mut proximity = Vec::new();
        for mut caches in datastore.into_iter().flat_map(RefCell::into_inner) {
            // The pairs are numbered with the words of the same thread.
            if let Some(interned) = words.push(caches.words)? {
                caches.proximity.set_words(interned);
            }
            proximity.push(caches.proximity);
        }

        Ok((words, proximity))
    }
}

fn extract_document_change(
    context: &DocumentContext<RefCell<Option<WordsAndProximityBalancedCaches<'_>>>>,
    document_tokenizer: &DocumentTokenizer,
    searchable_attributes: Option<&[&str]>,
    word_pair_ids: bool,
    numeric_cache_keys: bool,
    document_change: DocumentChange,
) -> Result<()> {
    if numeric_cache_keys {
        // The word caches number the words of the thread: the pairs reuse these numbers.
        let last_word_id = Cell::new(0);
        extract_document_change_with(
            context,
            document_tokenizer,
            searchable_attributes,
            &mut ThreadWordIds { last_word_id: &last_word_id },
            Some(&last_word_id),
            document_change,
        )
    } else if word_pair_ids {
        let mut pair_words = WordIds::new_in(&context.doc_alloc);
        extract_document_change_with(
            context,
            document_tokenizer,
            searchable_attributes,
            &mut pair_words,
            None,
            document_change,
        )
    } else {
        extract_document_change_with(
            context,
            document_tokenizer,
            searchable_attributes,
            &mut RcWords,
            None,
            document_change,
        )
    }
}

fn extract_document_change_with<W: PairWords>(
    context: &DocumentContext<RefCell<Option<WordsAndProximityBalancedCaches<'_>>>>,
    document_tokenizer: &DocumentTokenizer,
    searchable_attributes: Option<&[&str]>,
    pair_words: &mut W,
    // Where the word caches put the number of each token, when they number the words.
    last_word_id: Option<&Cell<u32>>,
    document_change: DocumentChange,
) -> Result<()> {
    let index = context.index;
    let rtxn = &context.rtxn;
    let doc_alloc = &context.doc_alloc;

    let mut caches = context.data.borrow_mut_or_yield();
    let WordsAndProximityBalancedCaches { words, proximity } = caches.as_mut().unwrap();
    let mut new_fields_ids_map = context.new_fields_ids_map.borrow_mut_or_yield();
    let new_fields_ids_map = &mut *new_fields_ids_map;

    let exact_attributes = index.exact_attributes(rtxn)?;
    let disabled_typos_terms = index.disabled_typos_terms(rtxn)?;
    let is_exact = |fname: &str, word: &str| {
        exact_attributes.iter().any(|attr| contained_in(fname, attr))
            || disabled_typos_terms.is_exact(word)
    };
    let word_position_enabled = if index.word_position(rtxn)?.enabled {
        WordPositionExtraction::Extract
    } else {
        WordPositionExtraction::Skip
    };

    let mut key_buffer = bumpalo::collections::Vec::new_in(doc_alloc);
    let mut del_word_pair_proximity = bumpalo::collections::Vec::new_in(doc_alloc);
    let mut add_word_pair_proximity = bumpalo::collections::Vec::new_in(doc_alloc);
    // is a vecdequeue, and will be smol, so can stay on the heap for now
    let mut word_positions: VecDeque<(W::Word, u16)> =
        VecDeque::with_capacity(MAX_DISTANCE as usize);

    let docid = document_change.docid();

    macro_rules! process {
        ($document:expr, $side:expr) => {{
            let side: DelAdd = $side;
            process_document_tokens_with(
                $document,
                document_tokenizer,
                &mut *pair_words,
                &mut word_positions,
                &mut |field_name| {
                    new_fields_ids_map
                        .id_with_metadata_or_insert(field_name)
                        .ok_or(UserError::AttributeLimitReached.into())
                },
                &mut |fname: &str, fid: FieldId, pos: u16, word: &str| {
                    let inserted = match side {
                        DelAdd::Deletion => words.insert_del_u32(
                            fid,
                            pos,
                            word,
                            is_exact(fname, word),
                            FieldDbExtraction::Extract,
                            word_position_enabled,
                            docid,
                            doc_alloc,
                        ),
                        DelAdd::Addition => words.insert_add_u32(
                            fid,
                            pos,
                            word,
                            is_exact(fname, word),
                            FieldDbExtraction::Extract,
                            word_position_enabled,
                            docid,
                            doc_alloc,
                        ),
                    };
                    if let Some(last_word_id) = last_word_id {
                        last_word_id.set(words.last_word_id());
                    }
                    inserted
                },
                &mut |(w1, w2), prox| match side {
                    DelAdd::Deletion => del_word_pair_proximity.push(((w1, w2), prox)),
                    DelAdd::Addition => add_word_pair_proximity.push(((w1, w2), prox)),
                },
            )?
        }};
    }

    match document_change {
        DocumentChange::Deletion(inner) => {
            process!(inner.current(rtxn, index, context.db_fields_ids_map)?, DelAdd::Deletion);
        }
        DocumentChange::Update(inner) => {
            if !inner.has_changed_for_fields(
                &mut |field_name: &str| match_searchable_field(field_name, searchable_attributes),
                rtxn,
                index,
                context.db_fields_ids_map,
            )? {
                return Ok(());
            }

            process!(inner.current(rtxn, index, context.db_fields_ids_map)?, DelAdd::Deletion);
            process!(inner.merged(rtxn, index, context.db_fields_ids_map)?, DelAdd::Addition);
        }
        DocumentChange::Insertion(inner) => {
            process!(inner.inserted(), DelAdd::Addition);
        }
    }

    let interned = words.interned_words();
    for (side, pairs) in [
        (DelAdd::Deletion, &mut del_word_pair_proximity),
        (DelAdd::Addition, &mut add_word_pair_proximity),
    ] {
        pairs.sort_unstable();
        pairs.dedup_by(|(k1, _), (k2, _)| k1 == k2);
        for ((w1, w2), prox) in pairs.iter() {
            pair_words.insert_pair(
                proximity,
                side,
                (w1, w2),
                *prox,
                docid,
                interned,
                &mut key_buffer,
            )?;
        }
    }

    let buffer_size = size_of::<FieldId>();
    let mut buffer = BumpVec::with_capacity_in(buffer_size, doc_alloc);
    words.flush_fid_word_count(&mut buffer)
}

#[cfg(test)]
mod tests {
    use zerodb_typed::types::Bytes;

    use crate::index::tests::TempIndex;
    use crate::Index;

    #[test]
    fn word_bucket_width() {
        let widths = [1, 2, 3, 4, 8, 16].map(|workers| super::word_buckets(workers, 500_000));
        let small = [0, 20_000, 8 * 16_384 - 1].map(|len| super::word_buckets(8, len));
        meili_snap::snapshot!(format!("{small:?}"), @"[8, 8, 8]");
        #[cfg(feature = "bounded-word-buckets")]
        meili_snap::snapshot!(format!("{widths:?}"), @"[1, 2, 3, 4, 4, 4]");
        #[cfg(not(feature = "bounded-word-buckets"))]
        meili_snap::snapshot!(format!("{widths:?}"), @"[1, 2, 3, 4, 8, 16]");
    }

    /// Some texts with repeated words, so that pairs repeat within and across documents.
    fn text(seed: usize, len: usize) -> String {
        const WORDS: &[&str] = &[
            "the",
            "virus",
            "spike",
            "protein",
            "binds",
            "to",
            "ACE2",
            "receptor",
            "cells",
            "coronavirus",
            "SARS-CoV-2",
            "infection",
            "lung",
            "the",
            "of",
            "and",
            "café",
            "naïve",
            "études",
            "東京",
            "test",
            "virus",
            "protein",
        ];
        (0..len)
            .map(|i| WORDS[(seed * 7 + i * i * 3 + i) % WORDS.len()])
            .collect::<Vec<_>>()
            .join(if seed.is_multiple_of(3) { " " } else { ". " })
    }

    fn documents(range: std::ops::Range<usize>, version: usize) -> Vec<serde_json::Value> {
        range
            .map(|i| {
                serde_json::json!({
                    "id": i,
                    "title": text(i + version, 6),
                    "abstract": text(i * 3 + version, 40 + i % 30),
                    "nested": { "body": text(i + 11 * version, 25), "tags": [text(i, 2), text(i + 1, 3)] },
                })
            })
            .collect()
    }

    fn word_databases(index: &Index) -> Vec<Vec<(Vec<u8>, Vec<u8>)>> {
        let rtxn = index.read_txn().unwrap();
        let dump = |db: zerodb_typed::Database<Bytes, Bytes>| {
            db.iter(&rtxn)
                .unwrap()
                .map(|e| e.map(|(k, v)| (k.to_vec(), v.to_vec())).unwrap())
                .collect::<Vec<_>>()
        };
        vec![
            dump(index.word_docids.remap_types()),
            dump(index.exact_word_docids.remap_types()),
            dump(index.word_pair_proximity_docids.remap_types()),
            dump(index.word_position_docids.remap_types()),
            dump(index.word_fid_docids.remap_types()),
            dump(index.field_id_word_count_docids.remap_types()),
        ]
    }

    /// The word pairs numbered per document give the same databases as the pairs of copied words,
    /// for insertions, updates and deletions.
    #[test]
    fn word_pair_ids_extract_the_same_entries() {
        let indexes: Vec<_> = [false, true]
            .into_iter()
            .map(|word_pair_ids| {
                let mut index = TempIndex::new();
                index.indexer_config.word_pair_ids = word_pair_ids;
                let first = documents(0..300, 0);
                index.add_documents(documents!(first)).unwrap();
                let second = documents(150..450, 1);
                index.add_documents(documents!(second)).unwrap();
                index.delete_documents((0..300).step_by(7).map(|i| i.to_string()).collect());
                index
            })
            .collect();

        let off = word_databases(&indexes[0]);
        let on = word_databases(&indexes[1]);
        assert!(off[2].len() > 1000, "too few word pairs: {}", off[2].len());
        assert_eq!(off, on);
    }

    /// Every entry of every named database, except the creation and update dates and the
    /// documents stats. These stats are estimated from the number of pages of the documents
    /// database, which depends on the order in which the threads write the documents.
    fn all_databases(index: &Index) -> Vec<(&'static str, Vec<(Vec<u8>, Vec<u8>)>)> {
        use crate::index::db_name::*;
        use crate::index::main_key::{CREATED_AT_KEY, DOCUMENTS_STATS, UPDATED_AT_KEY};

        let names = [
            MAIN,
            WORD_DOCIDS,
            EXACT_WORD_DOCIDS,
            SYNONYMS,
            WORD_PREFIX_DOCIDS,
            EXACT_WORD_PREFIX_DOCIDS,
            EXTERNAL_DOCUMENTS_IDS,
            DOCID_WORD_POSITIONS,
            WORD_PAIR_PROXIMITY_DOCIDS,
            WORD_POSITION_DOCIDS,
            WORD_FIELD_ID_DOCIDS,
            WORD_PREFIX_POSITION_DOCIDS,
            WORD_PREFIX_FIELD_ID_DOCIDS,
            FIELD_ID_WORD_COUNT_DOCIDS,
            FACET_ID_F64_DOCIDS,
            FACET_ID_EXISTS_DOCIDS,
            FACET_ID_IS_NULL_DOCIDS,
            FACET_ID_IS_EMPTY_DOCIDS,
            FACET_ID_STRING_DOCIDS,
            FACET_ID_NORMALIZED_STRING_STRINGS,
            FACET_ID_STRING_FST,
            FIELD_ID_DOCID_FACET_F64S,
            FIELD_ID_DOCID_FACET_STRINGS,
            VECTOR_EMBEDDER_CATEGORY_ID,
            SHARD_DOCIDS,
            DOCUMENTS,
        ];
        let rtxn = index.read_txn().unwrap();
        names
            .into_iter()
            .map(|name| {
                let db =
                    zerodb_typed::Database::<Bytes, Bytes>::open(&index.env, &rtxn, Some(name))
                        .unwrap()
                        .unwrap_or_else(|| panic!("no database {name}"));
                let entries = db
                    .iter(&rtxn)
                    .unwrap()
                    .map(|e| e.map(|(k, v)| (k.to_vec(), v.to_vec())).unwrap())
                    .filter(|(k, _)| {
                        name != MAIN
                            || ![CREATED_AT_KEY, UPDATED_AT_KEY, DOCUMENTS_STATS]
                                .iter()
                                .any(|skipped| k == skipped.as_bytes())
                    })
                    .collect();
                (name, entries)
            })
            .collect()
    }

    /// Indexes, updates and deletes documents with the given options and proximity precision.
    fn index_with(
        numeric_cache_keys: bool,
        word_pair_ids: bool,
        ordered_index_writes: bool,
        proximity_precision: crate::proximity::ProximityPrecision,
    ) -> TempIndex {
        let mut index = TempIndex::new();
        index.indexer_config.numeric_cache_keys = numeric_cache_keys;
        index.indexer_config.word_pair_ids = word_pair_ids;
        index.indexer_config.ordered_index_writes = ordered_index_writes;
        index
            .update_settings(|settings| {
                settings.set_exact_attributes(["title".to_string()].into_iter().collect());
                settings.set_proximity_precision(proximity_precision);
            })
            .unwrap();
        let first = documents(0..300, 0);
        index.add_documents(documents!(first)).unwrap();
        let second = documents(150..450, 1);
        index.add_documents(documents!(second)).unwrap();
        index.delete_documents((0..300).step_by(7).map(|i| i.to_string()).collect());
        index
    }

    /// The caches keyed on word numbers write the same bytes in every database as the caches
    /// keyed on the bytes of the words, for insertions, updates and deletions, with either
    /// merge of the caches and either proximity precision.
    #[test]
    fn numeric_cache_keys_write_the_same_databases() {
        use crate::proximity::ProximityPrecision::{ByAttribute, ByWord};

        for (precision, ordered_index_writes) in
            [(ByWord, false), (ByWord, true), (ByAttribute, false), (ByAttribute, true)]
        {
            let off = all_databases(&index_with(false, false, ordered_index_writes, precision));
            for word_pair_ids in [false, true] {
                let on = all_databases(&index_with(
                    true,
                    word_pair_ids,
                    ordered_index_writes,
                    precision,
                ));
                for ((name, off), (_, on)) in off.iter().zip(&on) {
                    assert!(
                        off == on,
                        "{name} differs ({precision:?}, ordered writes {ordered_index_writes}, \
                         word pair ids {word_pair_ids}): {} entries off, {} on",
                        off.len(),
                        on.len()
                    );
                }
            }
            let entries = |name| off.iter().find(|(n, _)| *n == name).unwrap().1.len();
            assert!(entries(crate::index::db_name::WORD_DOCIDS) > 10);
            assert!(entries(crate::index::db_name::EXACT_WORD_DOCIDS) > 10);
            if precision == ByWord {
                assert!(entries(crate::index::db_name::WORD_PAIR_PROXIMITY_DOCIDS) > 1000);
            }
        }
    }
}
