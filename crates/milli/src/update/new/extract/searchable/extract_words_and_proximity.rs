//! Extracts the word databases and the word pair proximities in one pass.
//!
//! Both need the tokens of each document. Running them as two extractions
//! tokenizes every document twice; this extractor tokenizes once and feeds
//! the two sets of caches.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;

use bumpalo::collections::vec::Vec as BumpVec;
use bumpalo::Bump;
use permissive_json_pointer::contained_in;

use super::extract_word_docids::{
    FieldDbExtraction, WordDocidsBalancedCaches, WordDocidsCaches, WordPositionExtraction,
};
use super::extract_word_pair_proximity_docids::{
    build_key, process_document_tokens_with, PairWords, RcWords, WordIds,
};
use super::match_searchable_field;
use super::tokenize_document::{tokenizer_builder, DocumentTokenizer};
use crate::proximity::MAX_DISTANCE;
use crate::update::new::document::DocumentContext;
use crate::update::new::extract::cache::BalancedCaches;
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
}

impl<'extractor> Extractor<'extractor> for WordsAndProximityExtractorData<'_, 'extractor> {
    type Data = RefCell<Option<WordsAndProximityBalancedCaches<'extractor>>>;

    fn init_data(&self, extractor_alloc: &'extractor Bump) -> Result<Self::Data> {
        // The word pair proximities get their own allocator. In the allocator of the
        // words their entries, which are many more, would sit between the entries of the
        // words: the merges would then read memory that is spread out. The memory limit
        // is on what an allocator holds, so each of the two sets of caches has the limit
        // that it had as a separate extraction.
        let proximity_alloc = &self.proximity_allocs.get_or_default().0;
        Ok(RefCell::new(Some(WordsAndProximityBalancedCaches {
            words: WordDocidsBalancedCaches::new_in(
                self.buckets,
                self.max_memory_by_thread,
                extractor_alloc,
            ),
            proximity: BalancedCaches::new_in(
                self.buckets,
                self.max_memory_by_thread,
                proximity_alloc,
            ),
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
                change?,
            )?;
        }
        Ok(())
    }
}

pub struct WordsAndProximityExtractor;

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
            buckets: rayon::current_num_threads(),
            searchable_attributes: indexing_context.index.user_defined_searchable_fields(&rtxn)?,
            word_pair_ids: indexing_context.grenad_parameters.word_pair_ids,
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
        for caches in datastore.into_iter().flat_map(RefCell::into_inner) {
            words.push(caches.words)?;
            proximity.push(caches.proximity);
        }

        Ok((words, proximity))
    }
}

/// Whether the tokens of a version of a document are removed from or added to the index.
#[derive(Clone, Copy)]
enum Side {
    Del,
    Add,
}

fn extract_document_change(
    context: &DocumentContext<RefCell<Option<WordsAndProximityBalancedCaches<'_>>>>,
    document_tokenizer: &DocumentTokenizer,
    searchable_attributes: Option<&[&str]>,
    word_pair_ids: bool,
    document_change: DocumentChange,
) -> Result<()> {
    if word_pair_ids {
        let mut pair_words = WordIds::new_in(&context.doc_alloc);
        extract_document_change_with(
            context,
            document_tokenizer,
            searchable_attributes,
            &mut pair_words,
            document_change,
        )
    } else {
        extract_document_change_with(
            context,
            document_tokenizer,
            searchable_attributes,
            &mut RcWords,
            document_change,
        )
    }
}

fn extract_document_change_with<W: PairWords>(
    context: &DocumentContext<RefCell<Option<WordsAndProximityBalancedCaches<'_>>>>,
    document_tokenizer: &DocumentTokenizer,
    searchable_attributes: Option<&[&str]>,
    pair_words: &mut W,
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
            let side: Side = $side;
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
                &mut |fname: &str, fid: FieldId, pos: u16, word: &str| match side {
                    Side::Del => words.insert_del_u32(
                        fid,
                        pos,
                        word,
                        is_exact(fname, word),
                        FieldDbExtraction::Extract,
                        word_position_enabled,
                        docid,
                        doc_alloc,
                    ),
                    Side::Add => words.insert_add_u32(
                        fid,
                        pos,
                        word,
                        is_exact(fname, word),
                        FieldDbExtraction::Extract,
                        word_position_enabled,
                        docid,
                        doc_alloc,
                    ),
                },
                &mut |(w1, w2), prox| match side {
                    Side::Del => del_word_pair_proximity.push(((w1, w2), prox)),
                    Side::Add => add_word_pair_proximity.push(((w1, w2), prox)),
                },
            )?
        }};
    }

    match document_change {
        DocumentChange::Deletion(inner) => {
            process!(inner.current(rtxn, index, context.db_fields_ids_map)?, Side::Del);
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

            process!(inner.current(rtxn, index, context.db_fields_ids_map)?, Side::Del);
            process!(inner.merged(rtxn, index, context.db_fields_ids_map)?, Side::Add);
        }
        DocumentChange::Insertion(inner) => {
            process!(inner.inserted(), Side::Add);
        }
    }

    del_word_pair_proximity.sort_unstable();
    del_word_pair_proximity.dedup_by(|(k1, _), (k2, _)| k1 == k2);
    for ((w1, w2), prox) in del_word_pair_proximity.iter() {
        let key = build_key(*prox, pair_words.text(w1), pair_words.text(w2), &mut key_buffer);
        proximity.insert_del_u32(key, docid)?;
    }

    add_word_pair_proximity.sort_unstable();
    add_word_pair_proximity.dedup_by(|(k1, _), (k2, _)| k1 == k2);
    for ((w1, w2), prox) in add_word_pair_proximity.iter() {
        let key = build_key(*prox, pair_words.text(w1), pair_words.text(w2), &mut key_buffer);
        proximity.insert_add_u32(key, docid)?;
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
}
