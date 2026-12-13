use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use hashbrown::HashMap;
use rustc_hash::FxBuildHasher;

use super::tokenize_document::DocumentTokenizer;
use crate::fields_ids_map::metadata::Metadata;
use crate::proximity::ProximityPrecision::ByWord;
use crate::proximity::{index_proximity, MAX_DISTANCE};
use crate::update::del_add::DelAdd;
use crate::update::new::document::{Document, DocumentContext};
use crate::update::new::extract::cache::BalancedCaches;
use crate::update::new::extract::numeric_keys::{InternedWord, NumericKey};
use crate::update::new::extract::searchable::OneOrTwoTokenizers;
use crate::update::new::indexer::document_changes::IndexingContext;
use crate::update::new::indexer::settings_change_extract;
use crate::update::new::indexer::settings_changes::{
    DocumentsIndentifiers, SettingsChangeExtractor,
};
use crate::update::new::ref_cell_ext::RefCellExt as _;
use crate::update::new::steps::IndexingStep;
use crate::update::new::thread_local::{FullySend, ThreadLocal};
use crate::update::new::DocumentIdentifiers;
use crate::update::settings::SettingsDelta;
use crate::{FieldId, PatternMatch, Result, MAX_POSITION_PER_ATTRIBUTE};

pub struct WordPairProximityDocidsExtractor;

impl WordPairProximityDocidsExtractor {
    pub fn run_extraction_from_settings<'fid, 'indexer, 'index, 'extractor, SD>(
        settings_delta: &SD,
        documents: &'indexer DocumentsIndentifiers<'indexer>,
        indexing_context: IndexingContext<'fid, 'indexer, 'index>,
        extractor_allocs: &'extractor mut ThreadLocal<FullySend<Bump>>,
        step: IndexingStep,
    ) -> Result<Vec<BalancedCaches<'extractor>>>
    where
        SD: SettingsDelta + Sync,
    {
        // Warning: this is highly inspired code from extract_word_docids.rs so if you
        //          change something here consider modifying the original place if necessary.
        let old_stop_words = settings_delta.old_stop_words();
        let old_dictionary = settings_delta.old_dictionary();
        let old_allowed_separators = settings_delta.old_allowed_separators();
        let old_localized_attributes_rules = settings_delta.old_localized_attributes_rules();

        let new_stop_words = settings_delta.new_stop_words();
        let new_dictionary = settings_delta.new_dictionary();
        let new_allowed_separators = settings_delta.new_allowed_separators();
        let new_localized_attributes_rules = settings_delta.new_localized_attributes_rules();

        // old tokenizer
        let mut tokenizer_builder = charabia::TokenizerBuilder::new();
        if let Some(stop_words) = old_stop_words {
            tokenizer_builder.stop_words(stop_words);
        }
        let dictionary_vec: Vec<_>;
        if let Some(dictionary) = old_dictionary {
            dictionary_vec = dictionary.iter().map(String::as_ref).collect();
            tokenizer_builder.words_dict(&dictionary_vec);
        }
        let separators_vec: Vec<_>;
        if let Some(separators) = old_allowed_separators {
            separators_vec = separators.iter().map(String::as_ref).collect();
            tokenizer_builder.separators(&separators_vec);
        }
        let old_document_tokenizer = DocumentTokenizer {
            tokenizer: &tokenizer_builder.build(),
            localized_attributes_rules: old_localized_attributes_rules,
            max_positions_per_attributes: MAX_POSITION_PER_ATTRIBUTE,
        };

        let mut new_tokenizer_builder = charabia::TokenizerBuilder::new();
        let new_dictionary_vec: Vec<_>;
        let new_separators_vec: Vec<_>;
        let new_tokenizer;
        let tokenizers = if old_stop_words.as_ref().map(|f| f.as_fst().as_bytes())
            == new_stop_words.as_ref().map(|f| f.as_fst().as_bytes())
            && old_dictionary == new_dictionary
            && old_allowed_separators == new_allowed_separators
            && old_localized_attributes_rules == new_localized_attributes_rules
        {
            OneOrTwoTokenizers::OneTokenizer(old_document_tokenizer)
        } else {
            // new tokenizer
            if let Some(stop_words) = new_stop_words {
                new_tokenizer_builder.stop_words(stop_words);
            }
            if let Some(dictionary) = new_dictionary {
                new_dictionary_vec = dictionary.iter().map(String::as_ref).collect();
                new_tokenizer_builder.words_dict(&new_dictionary_vec);
            }
            if let Some(separators) = new_allowed_separators {
                new_separators_vec = separators.iter().map(String::as_ref).collect();
                new_tokenizer_builder.separators(&new_separators_vec);
            }
            new_tokenizer = new_tokenizer_builder.build();
            let new_document_tokenizer = DocumentTokenizer {
                tokenizer: &new_tokenizer,
                localized_attributes_rules: new_localized_attributes_rules,
                max_positions_per_attributes: MAX_POSITION_PER_ATTRIBUTE,
            };
            OneOrTwoTokenizers::TwoTokenizer {
                old: old_document_tokenizer,
                new: new_document_tokenizer,
            }
        };

        let extractor_data = WordPairProximityDocidsSettingsExtractorData {
            tokenizers,
            max_memory_by_thread: indexing_context.grenad_parameters.max_memory_by_thread(),
            buckets: rayon::current_num_threads(),
            settings_delta,
        };
        let datastore = ThreadLocal::new();
        {
            let span = tracing::trace_span!(target: "indexing::documents::extract", "word_pair_proximity_docids_extraction");
            let _entered = span.enter();

            settings_change_extract(
                documents,
                &extractor_data,
                indexing_context,
                extractor_allocs,
                &datastore,
                step,
            )?;
        }

        Ok(datastore.into_iter().map(RefCell::into_inner).collect())
    }

    /// Extracts document words from a settings change.
    fn extract_document_from_settings_change<SD: SettingsDelta>(
        document: DocumentIdentifiers<'_>,
        context: &DocumentContext<RefCell<BalancedCaches<'_>>>,
        tokenizers: OneOrTwoTokenizers<'_>,
        settings_delta: &SD,
    ) -> Result<()> {
        let mut cached_sorter = context.data.borrow_mut_or_yield();
        let doc_alloc = &context.doc_alloc;

        let new_fields_ids_map = settings_delta.new_fields_ids_map();
        let old_fields_ids_map = settings_delta.old_fields_ids_map();
        let old_proximity_precision = *settings_delta.old_proximity_precision();
        let new_proximity_precision = *settings_delta.new_proximity_precision();

        let current_document = document.current(
            &context.rtxn,
            context.index,
            old_fields_ids_map.as_fields_ids_map(),
        )?;

        #[derive(Debug, Clone, Copy, PartialEq)]
        enum ActionToOperate {
            ReindexAllFields,
            SkipDocument,
        }

        // TODO prefix_fid delete_old_fid_based_databases
        let mut action = match (old_proximity_precision, new_proximity_precision) {
            (old, ByWord) if old != ByWord => ActionToOperate::ReindexAllFields,
            (_, _) => ActionToOperate::SkipDocument,
        };

        if action != ActionToOperate::ReindexAllFields {
            match tokenizers {
                OneOrTwoTokenizers::OneTokenizer(document_tokenizer) => {
                    // Here we do a preliminary check to determine the action to take.
                    // This check doesn't trigger the tokenizer as we never return
                    // PatternMatch::Match.
                    document_tokenizer.tokenize_document(
                        current_document,
                        &mut |field_name| {
                            let fid = match new_fields_ids_map.id(field_name) {
                                Some(field_id) => field_id,
                                None => {
                                    panic!("Expected field `{field_name}` in the fields IDs map")
                                }
                            };

                            // If the document must be reindexed, early return NoMatch to stop the scanning process.
                            if action == ActionToOperate::ReindexAllFields {
                                return Ok((fid, PatternMatch::NoMatch));
                            }

                            let old_field_metadata = old_fields_ids_map.metadata(fid).unwrap();
                            let new_field_metadata = new_fields_ids_map.metadata(fid).unwrap();

                            action = match (old_field_metadata, new_field_metadata) {
                                // At least one field is removed or added from the searchable fields
                                (
                                    Metadata { searchable: (was_matching, _), .. },
                                    Metadata { searchable: (is_matching, _), .. },
                                ) if was_matching != is_matching
                                    && (was_matching == PatternMatch::Match
                                        || is_matching == PatternMatch::Match) =>
                                {
                                    ActionToOperate::ReindexAllFields
                                }
                                _ => action,
                            };

                            Ok((fid, PatternMatch::Parent))
                        },
                        &mut |_, _, _, _| Ok(()),
                    )?;
                }
                OneOrTwoTokenizers::TwoTokenizer { old: _, new: _ } => {
                    // If the tokenizer changed, we need to reindex the whole document.
                    action = ActionToOperate::ReindexAllFields;
                }
            }
        }

        // Early return when we don't need to index the document
        if action == ActionToOperate::SkipDocument {
            return Ok(());
        }

        let mut del_word_pair_proximity = bumpalo::collections::Vec::new_in(doc_alloc);
        let mut add_word_pair_proximity = bumpalo::collections::Vec::new_in(doc_alloc);

        // is a vecdequeue, and will be smol, so can stay on the heap for now
        let mut word_positions: VecDeque<(Rc<str>, u16)> =
            VecDeque::with_capacity(MAX_DISTANCE as usize);

        let (old_document_tokenizer, new_document_tokenizer) = match tokenizers {
            OneOrTwoTokenizers::OneTokenizer(this) => (this, this),
            OneOrTwoTokenizers::TwoTokenizer { old, new } => (old, new),
        };

        process_document_tokens(
            current_document,
            &old_document_tokenizer,
            &mut word_positions,
            &mut |field_name| match old_fields_ids_map.id_with_metadata(field_name) {
                Some(field_id) => Ok(field_id),
                None => panic!("Expected field `{field_name}` in the fields IDs map"),
            },
            &mut |(w1, w2), prox| {
                del_word_pair_proximity.push(((w1, w2), prox));
            },
        )?;

        process_document_tokens(
            current_document,
            &new_document_tokenizer,
            &mut word_positions,
            &mut |field_name| match new_fields_ids_map.id_with_metadata(field_name) {
                Some(field_id) => Ok(field_id),
                None => panic!("Expected field `{field_name}` in the fields IDs map"),
            },
            &mut |(w1, w2), prox| {
                add_word_pair_proximity.push(((w1, w2), prox));
            },
        )?;

        let mut key_buffer = bumpalo::collections::Vec::new_in(doc_alloc);

        del_word_pair_proximity.sort_unstable();
        del_word_pair_proximity.dedup_by(|(k1, _), (k2, _)| k1 == k2);
        for ((w1, w2), prox) in del_word_pair_proximity.iter() {
            let key = build_key(*prox, w1, w2, &mut key_buffer);
            cached_sorter.insert_del_u32(key, document.docid())?;
        }

        add_word_pair_proximity.sort_unstable();
        add_word_pair_proximity.dedup_by(|(k1, _), (k2, _)| k1 == k2);
        for ((w1, w2), prox) in add_word_pair_proximity.iter() {
            let key = build_key(*prox, w1, w2, &mut key_buffer);
            cached_sorter.insert_add_u32(key, document.docid())?;
        }

        Ok(())
    }
}

pub(super) fn build_key<'a>(
    prox: u8,
    w1: &str,
    w2: &str,
    key_buffer: &'a mut bumpalo::collections::Vec<u8>,
) -> &'a [u8] {
    key_buffer.clear();
    key_buffer.push(prox);
    key_buffer.extend_from_slice(w1.as_bytes());
    key_buffer.push(0);
    key_buffer.extend_from_slice(w2.as_bytes());
    key_buffer.as_slice()
}

/// How the words of a document are held while its word pairs are computed.
pub(super) trait PairWords {
    type Word: Clone + Ord;

    /// Returns the handle of a word of the document.
    fn word(&mut self, word: &str) -> Self::Word;

    /// Inserts `docid` in the deletions (`side` is [`DelAdd::Deletion`]) or the additions of
    /// `pair` at `proximity`.
    ///
    /// `interned` are the words numbered by the extraction thread, for the numeric caches.
    #[allow(clippy::too_many_arguments)]
    fn insert_pair(
        &self,
        proximity_caches: &mut BalancedCaches,
        side: DelAdd,
        pair: (&Self::Word, &Self::Word),
        proximity: u8,
        docid: u32,
        interned: &[InternedWord],
        key_buffer: &mut BumpVec<u8>,
    ) -> Result<()>;
}

/// Inserts a pair of words given by their text, keyed on bytes.
fn insert_text_pair(
    proximity_caches: &mut BalancedCaches,
    side: DelAdd,
    (first, second): (&str, &str),
    proximity: u8,
    docid: u32,
    key_buffer: &mut BumpVec<u8>,
) -> Result<()> {
    let key = build_key(proximity, first, second, key_buffer);
    match side {
        DelAdd::Deletion => proximity_caches.insert_del_u32(key, docid),
        DelAdd::Addition => proximity_caches.insert_add_u32(key, docid),
    }
}

/// Holds each occurrence of a word as its own reference-counted copy.
pub(super) struct RcWords;

impl PairWords for RcWords {
    type Word = Rc<str>;

    fn word(&mut self, word: &str) -> Rc<str> {
        Rc::from(word)
    }

    fn insert_pair(
        &self,
        proximity_caches: &mut BalancedCaches,
        side: DelAdd,
        (first, second): (&Rc<str>, &Rc<str>),
        proximity: u8,
        docid: u32,
        _interned: &[InternedWord],
        key_buffer: &mut BumpVec<u8>,
    ) -> Result<()> {
        insert_text_pair(proximity_caches, side, (first, second), proximity, docid, key_buffer)
    }
}

/// Numbers the distinct words of a document in the order they first appear.
///
/// A word is copied into the document allocator once, the first time it appears,
/// and the pairs are then made, sorted and deduplicated on numbers.
pub(super) struct WordIds<'b> {
    alloc: &'b Bump,
    ids: HashMap<&'b str, u32, FxBuildHasher, &'b Bump>,
    words: BumpVec<'b, &'b str>,
}

impl<'b> WordIds<'b> {
    pub(super) fn new_in(alloc: &'b Bump) -> Self {
        WordIds {
            alloc,
            ids: HashMap::with_hasher_in(FxBuildHasher, alloc),
            words: BumpVec::new_in(alloc),
        }
    }
}

impl PairWords for WordIds<'_> {
    type Word = u32;

    fn word(&mut self, word: &str) -> u32 {
        if let Some(&id) = self.ids.get(word) {
            return id;
        }
        let word = self.alloc.alloc_str(word);
        let id = self.words.len() as u32;
        self.words.push(word);
        self.ids.insert(word, id);
        id
    }

    fn insert_pair(
        &self,
        proximity_caches: &mut BalancedCaches,
        side: DelAdd,
        (first, second): (&u32, &u32),
        proximity: u8,
        docid: u32,
        _interned: &[InternedWord],
        key_buffer: &mut BumpVec<u8>,
    ) -> Result<()> {
        let words = (self.words[*first as usize], self.words[*second as usize]);
        insert_text_pair(proximity_caches, side, words, proximity, docid, key_buffer)
    }
}

/// Takes the numbers that the extraction thread gives to its words
/// ([`crate::update::new::extract::numeric_keys::WordInterner`]).
///
/// The word caches number each token before its pairs are computed: they store the number
/// in `last_word_id`, which [`PairWords::word`] then returns. The pairs are inserted in a
/// numeric cache of [`NumericKeyKind::WordPair`] keys.
pub(super) struct ThreadWordIds<'a> {
    pub(super) last_word_id: &'a Cell<u32>,
}

impl PairWords for ThreadWordIds<'_> {
    type Word = u32;

    fn word(&mut self, _word: &str) -> u32 {
        self.last_word_id.get()
    }

    fn insert_pair(
        &self,
        proximity_caches: &mut BalancedCaches,
        side: DelAdd,
        (first, second): (&u32, &u32),
        proximity: u8,
        docid: u32,
        interned: &[InternedWord],
        _key_buffer: &mut BumpVec<u8>,
    ) -> Result<()> {
        let key = NumericKey::word_pair(proximity, *first, *second);
        match side {
            DelAdd::Deletion => proximity_caches.insert_del_numeric(key, interned, docid),
            DelAdd::Addition => proximity_caches.insert_add_numeric(key, interned, docid),
        }
    }
}

fn word_positions_into_word_pair_proximity<W: Clone>(
    word_positions: &mut VecDeque<(W, u16)>,
    word_pair_proximity: &mut impl FnMut((W, W), u8),
) {
    let (head_word, head_position) = word_positions.pop_front().unwrap();
    for (word, position) in word_positions.iter() {
        let prox = index_proximity(head_position as u32, *position as u32) as u8;
        if prox > 0 && prox < MAX_DISTANCE as u8 {
            word_pair_proximity((head_word.clone(), word.clone()), prox);
        }
    }
}

fn drain_word_positions<W: Clone>(
    word_positions: &mut VecDeque<(W, u16)>,
    word_pair_proximity: &mut impl FnMut((W, W), u8),
) {
    while !word_positions.is_empty() {
        word_positions_into_word_pair_proximity(word_positions, word_pair_proximity);
    }
}

fn process_document_tokens<'doc>(
    document: impl Document<'doc>,
    document_tokenizer: &DocumentTokenizer,
    word_positions: &mut VecDeque<(Rc<str>, u16)>,
    field_id_and_metadata: &mut impl FnMut(&str) -> Result<(FieldId, Metadata)>,
    word_pair_proximity: &mut impl FnMut((Rc<str>, Rc<str>), u8),
) -> Result<()> {
    process_document_tokens_with(
        document,
        document_tokenizer,
        &mut RcWords,
        word_positions,
        field_id_and_metadata,
        &mut |_fname, _fid, _pos, _word| Ok(()),
        word_pair_proximity,
    )
}

/// Tokenizes the document once, calls `on_token` with each token (field name, field id,
/// position, word), and `word_pair_proximity` with each pair of close words.
pub(super) fn process_document_tokens_with<'doc, W: PairWords>(
    document: impl Document<'doc>,
    document_tokenizer: &DocumentTokenizer,
    words: &mut W,
    word_positions: &mut VecDeque<(W::Word, u16)>,
    field_id_and_metadata: &mut impl FnMut(&str) -> Result<(FieldId, Metadata)>,
    on_token: &mut impl FnMut(&str, FieldId, u16, &str) -> Result<()>,
    word_pair_proximity: &mut impl FnMut((W::Word, W::Word), u8),
) -> Result<()> {
    let mut field_id = None;
    let mut token_fn = |fname: &str, fid: FieldId, pos: u16, word: &str| {
        on_token(fname, fid, pos, word)?;
        if field_id != Some(fid) {
            field_id = Some(fid);
            drain_word_positions(word_positions, word_pair_proximity);
        }
        // drain the proximity window until the head word is considered close to the word we are inserting.
        while word_positions
            .front()
            .is_some_and(|(_w, p)| index_proximity(*p as u32, pos as u32) >= MAX_DISTANCE)
        {
            word_positions_into_word_pair_proximity(word_positions, word_pair_proximity);
        }

        // insert the new word.
        word_positions.push_back((words.word(word), pos));
        Ok(())
    };

    let mut should_tokenize = |field_name: &str| {
        let (field_id, meta) = field_id_and_metadata(field_name)?;

        let pattern_match = if meta.is_searchable() == PatternMatch::Match {
            PatternMatch::Match
        } else {
            // TODO: should be a match on the field_name using `match_field_legacy` function,
            //       but for legacy reasons we iterate over all the fields to fill the field_id_map.
            PatternMatch::Parent
        };

        Ok((field_id, pattern_match))
    };

    document_tokenizer.tokenize_document(document, &mut should_tokenize, &mut token_fn)?;

    drain_word_positions(word_positions, word_pair_proximity);
    Ok(())
}

pub struct WordPairProximityDocidsSettingsExtractorData<'a, SD> {
    tokenizers: OneOrTwoTokenizers<'a>,
    max_memory_by_thread: Option<usize>,
    buckets: usize,
    settings_delta: &'a SD,
}

impl<'extractor, SD: SettingsDelta + Sync> SettingsChangeExtractor<'extractor>
    for WordPairProximityDocidsSettingsExtractorData<'_, SD>
{
    type Data = RefCell<BalancedCaches<'extractor>>;

    fn init_data<'doc>(&'doc self, extractor_alloc: &'extractor Bump) -> crate::Result<Self::Data> {
        Ok(RefCell::new(BalancedCaches::new_in(
            self.buckets,
            self.max_memory_by_thread,
            extractor_alloc,
        )))
    }

    fn process<'doc>(
        &'doc self,
        documents: impl Iterator<Item = crate::Result<DocumentIdentifiers<'doc>>>,
        context: &'doc DocumentContext<Self::Data>,
    ) -> crate::Result<()> {
        for document in documents {
            let document = document?;
            WordPairProximityDocidsExtractor::extract_document_from_settings_change(
                document,
                context,
                self.tokenizers,
                self.settings_delta,
            )?;
        }
        Ok(())
    }
}
