//! Verify that all the words of a phrase occur together in one searchable field.

use bumpalo::Bump;
use fxhash::FxHashMap;
use roaring::RoaringBitmap;

use super::{Interned, SearchContext};
use crate::docid_word_positions::{absolute_position, decode_positions, Reader};
use crate::update::new::document::DocumentFromDb;
use crate::update::new::{match_searchable_field, tokenizer_builder, DocumentTokenizer};
use crate::{PatternMatch, Result, MAX_POSITION_PER_ATTRIBUTE};

struct PhraseMatcher<'a> {
    terms: Vec<(usize, &'a str)>,
    positions: FxHashMap<&'a str, Vec<u32>>,
    ends: Vec<u32>,
    next: Vec<u32>,
}

impl<'a> PhraseMatcher<'a> {
    fn new(ctx: &'a SearchContext<'_>, words: &[Option<Interned<String>>]) -> Self {
        let terms: Vec<_> = words
            .iter()
            .enumerate()
            .filter_map(|(offset, word)| word.map(|w| (offset, ctx.word_interner.get(w).as_str())))
            .collect();
        let positions = terms.iter().map(|&(_, word)| (word, Vec::new())).collect();
        Self { terms, positions, ends: Vec::new(), next: Vec::new() }
    }

    /// Keep only positions that end a match of the entire prefix seen so far.
    /// A stop word permits one extra position between consecutive indexed words.
    fn matches(&mut self, ctx: &SearchContext<'_>) -> bool {
        let (mut previous, first) = self.terms[0];
        self.ends.clone_from(&self.positions[first]);
        if let Some(fields) = &ctx.restricted_fids {
            self.ends.retain(|pos| fields.contains(&((pos >> 16) as u16)));
        }
        for &(offset, word) in &self.terms[1..] {
            self.next.clear();
            let max_distance = (offset - previous) as u32;
            let mut i = 0;
            for &pos in &self.positions[word] {
                // Both lists are sorted by field and then by position.
                let field_start = absolute_position((pos >> 16) as u16, 0);
                let earliest = pos.saturating_sub(max_distance).max(field_start);
                while i < self.ends.len() && self.ends[i] < earliest {
                    i += 1;
                }
                let Some(&end) = self.ends.get(i) else { break };
                if end < pos {
                    self.next.push(pos);
                }
            }
            if self.next.is_empty() {
                return false;
            }
            std::mem::swap(&mut self.ends, &mut self.next);
            previous = offset;
        }
        true
    }
}

pub(super) fn from_positions(
    ctx: &SearchContext<'_>,
    words: &[Option<Interned<String>>],
    candidates: &RoaringBitmap,
) -> Result<RoaringBitmap> {
    let mut matcher = PhraseMatcher::new(ctx, words);
    let mut matches = RoaringBitmap::new();
    for docid in candidates {
        let Some(bytes) = ctx.index.docid_word_positions.get(ctx.txn, &docid)? else { continue };
        let reader = Reader::new(bytes);
        for (word, positions) in &mut matcher.positions {
            decode_positions(reader.positions(word.as_bytes()).unwrap_or_default(), positions);
        }
        if matcher.matches(ctx) {
            matches.insert(docid);
        }
    }
    Ok(matches)
}

/// ByWord stores minimum pair distances. Recover the positions of just the
/// phrase words from each surviving document using the indexer's tokenizer.
pub(super) fn from_documents(
    ctx: &SearchContext<'_>,
    words: &[Option<Interned<String>>],
    candidates: &RoaringBitmap,
) -> Result<RoaringBitmap> {
    let stop_words = ctx.index.stop_words(ctx.txn)?;
    let separators = ctx.index.allowed_separators(ctx.txn)?;
    let separators: Option<Vec<_>> =
        separators.as_ref().map(|s| s.iter().map(String::as_str).collect());
    let dictionary = ctx.index.dictionary(ctx.txn)?;
    let dictionary: Option<Vec<_>> =
        dictionary.as_ref().map(|s| s.iter().map(String::as_str).collect());
    let mut builder =
        tokenizer_builder(stop_words.as_ref(), separators.as_deref(), dictionary.as_deref());
    let tokenizer = builder.build();
    let rules = ctx.index.localized_attributes_rules(ctx.txn)?.unwrap_or_default();
    let tokenizer = DocumentTokenizer {
        tokenizer: &tokenizer,
        localized_attributes_rules: &rules,
        max_positions_per_attributes: MAX_POSITION_PER_ATTRIBUTE,
    };
    let searchable = ctx.index.user_defined_searchable_fields(ctx.txn)?;
    let mut matcher = PhraseMatcher::new(ctx, words);
    let mut matches = RoaringBitmap::new();
    let mut alloc = Bump::new();
    for docid in candidates {
        alloc.reset();
        let Some(doc) = DocumentFromDb::new(docid, ctx.txn, ctx.index, ctx.fields_ids_map, &alloc)?
        else {
            continue;
        };
        for positions in matcher.positions.values_mut() {
            positions.clear();
        }
        tokenizer.tokenize_document(
            doc,
            &mut |name| {
                let Some(fid) = ctx.fields_ids_map.id(name) else {
                    return Ok((0, PatternMatch::Parent));
                };
                Ok((fid, match_searchable_field(name, searchable.as_deref())))
            },
            &mut |_, fid, pos, word| {
                if let Some(positions) = matcher.positions.get_mut(word) {
                    positions.push(absolute_position(fid, pos));
                }
                Ok(())
            },
        )?;
        for positions in matcher.positions.values_mut() {
            positions.sort_unstable();
        }
        if matcher.matches(ctx) {
            matches.insert(docid);
        }
    }
    Ok(matches)
}
