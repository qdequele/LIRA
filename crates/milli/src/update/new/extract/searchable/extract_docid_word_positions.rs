//! Rebuilds the positions of the words of the documents after a settings change.
//!
//! The document path fills them from the words extraction, see `extract_word_docids.rs`.

use bumpalo::Bump;

use super::tokenize_document::DocumentTokenizer;
use crate::docid_word_positions::{self, absolute_position};
use crate::proximity::ProximityPrecision;
use crate::update::new::channel::DocidWordPositionsSender;
use crate::update::new::document::DocumentContext;
use crate::update::new::indexer::document_changes::IndexingContext;
use crate::update::new::indexer::settings_change_extract;
use crate::update::new::indexer::settings_changes::{
    DocumentsIndentifiers, SettingsChangeExtractor,
};
use crate::update::new::steps::IndexingStep;
use crate::update::new::thread_local::{FullySend, ThreadLocal};
use crate::update::new::DocumentIdentifiers;
use crate::update::settings::SettingsDelta;
use crate::{PatternMatch, Result, MAX_POSITION_PER_ATTRIBUTE};

struct DocidWordPositionsSettingsExtractorData<'a, 'b, SD> {
    sender: DocidWordPositionsSender<'a, 'b>,
    tokenizer: DocumentTokenizer<'a>,
    settings_delta: &'a SD,
}

impl<'extractor, SD: SettingsDelta + Sync> SettingsChangeExtractor<'extractor>
    for DocidWordPositionsSettingsExtractorData<'_, '_, SD>
{
    type Data = FullySend<()>;

    fn init_data<'doc>(&'doc self, _extractor_alloc: &'extractor Bump) -> Result<Self::Data> {
        Ok(FullySend(()))
    }

    fn process<'doc>(
        &'doc self,
        documents: impl Iterator<Item = Result<DocumentIdentifiers<'doc>>>,
        context: &'doc DocumentContext<Self::Data>,
    ) -> Result<()> {
        let new_fields_ids_map = self.settings_delta.new_fields_ids_map();
        let old_fields_ids_map = self.settings_delta.old_fields_ids_map();
        let doc_alloc = &context.doc_alloc;
        let mut encoded = Vec::new();

        for document in documents {
            let document = document?;
            let current = document.current(
                &context.rtxn,
                context.index,
                old_fields_ids_map.as_fields_ids_map(),
            )?;

            let mut positions = bumpalo::collections::Vec::new_in(doc_alloc);
            self.tokenizer.tokenize_document(
                current,
                &mut |field_name| match new_fields_ids_map.id_with_metadata(field_name) {
                    Some((fid, meta)) if meta.is_searchable() == PatternMatch::Match => {
                        Ok((fid, PatternMatch::Match))
                    }
                    Some((fid, _)) => Ok((fid, PatternMatch::Parent)),
                    None => panic!("Expected field `{field_name}` in the fields IDs map"),
                },
                &mut |_fname, fid, pos, word| {
                    let word: &str = doc_alloc.alloc_str(word);
                    positions.push((word, absolute_position(fid, pos)));
                    Ok(())
                },
            )?;

            if positions.is_empty() {
                self.sender.delete(document.docid())?;
            } else {
                encoded.clear();
                docid_word_positions::encode(&mut positions, &mut encoded);
                self.sender.write(document.docid(), &encoded)?;
            }
        }

        Ok(())
    }
}

/// Whether a settings change must rebuild the positions of the words of all the documents.
pub fn must_rebuild_docid_word_positions<SD: SettingsDelta>(settings_delta: &SD) -> bool {
    if *settings_delta.new_proximity_precision() != ProximityPrecision::ByPosition {
        return false;
    }
    if *settings_delta.old_proximity_precision() != ProximityPrecision::ByPosition {
        return true;
    }

    let tokenizer_changed = settings_delta.old_stop_words().as_ref().map(|f| f.as_fst().as_bytes())
        != settings_delta.new_stop_words().as_ref().map(|f| f.as_fst().as_bytes())
        || settings_delta.old_dictionary() != settings_delta.new_dictionary()
        || settings_delta.old_allowed_separators() != settings_delta.new_allowed_separators()
        || settings_delta.old_localized_attributes_rules()
            != settings_delta.new_localized_attributes_rules();
    if tokenizer_changed {
        return true;
    }

    // A field entered or left the searchable fields.
    let old = settings_delta.old_fields_ids_map();
    let new = settings_delta.new_fields_ids_map();
    new.iter().any(|(fid, _name, new_meta)| match old.metadata(fid) {
        Some(old_meta) => old_meta.is_searchable() != new_meta.is_searchable(),
        None => new_meta.is_searchable() == PatternMatch::Match,
    })
}

/// Tokenizes all the documents with the new settings and sends the positions of their words.
pub fn rebuild_docid_word_positions<'fid, 'indexer, 'index, 'extractor, SD>(
    settings_delta: &SD,
    documents: &'indexer DocumentsIndentifiers<'indexer>,
    indexing_context: IndexingContext<'fid, 'indexer, 'index>,
    extractor_allocs: &'extractor mut ThreadLocal<FullySend<Bump>>,
    sender: DocidWordPositionsSender<'_, '_>,
    step: IndexingStep,
) -> Result<()>
where
    SD: SettingsDelta + Sync,
{
    let mut tokenizer_builder = charabia::TokenizerBuilder::new();
    if let Some(stop_words) = settings_delta.new_stop_words() {
        tokenizer_builder.stop_words(stop_words);
    }
    let dictionary: Vec<_>;
    if let Some(new_dictionary) = settings_delta.new_dictionary() {
        dictionary = new_dictionary.iter().map(String::as_ref).collect();
        tokenizer_builder.words_dict(&dictionary);
    }
    let separators: Vec<_>;
    if let Some(new_separators) = settings_delta.new_allowed_separators() {
        separators = new_separators.iter().map(String::as_ref).collect();
        tokenizer_builder.separators(&separators);
    }
    let tokenizer = tokenizer_builder.build();

    let extractor_data = DocidWordPositionsSettingsExtractorData {
        sender,
        tokenizer: DocumentTokenizer {
            tokenizer: &tokenizer,
            localized_attributes_rules: settings_delta.new_localized_attributes_rules(),
            max_positions_per_attributes: MAX_POSITION_PER_ATTRIBUTE,
        },
        settings_delta,
    };
    let datastore = ThreadLocal::new();
    let span = tracing::trace_span!(target: "indexing::documents::extract", "docid_word_positions");
    let _entered = span.enter();
    settings_change_extract(
        documents,
        &extractor_data,
        indexing_context,
        extractor_allocs,
        &datastore,
        step,
    )
}
