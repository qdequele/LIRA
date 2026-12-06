//! Word pair proximities computed from the positions of the words of the documents.
//!
//! This is the search side of the `ByPosition` proximity precision. It gives the
//! bitmaps that the word pair proximity database would hold, restricted to the
//! documents that the caller asks for. See [`crate::docid_word_positions`].

use std::collections::hash_map::Entry;

use fxhash::FxHashMap;
use roaring::RoaringBitmap;

use super::interner::Interned;
use crate::docid_word_positions::{self, Scratch};
use crate::proximity::MAX_DISTANCE;
use crate::{DocumentId, Result, SearchContext};

/// What is known of one pair of words.
#[derive(Default)]
pub struct PositionalPair {
    /// The documents that contain the two words. `None` until it is computed.
    candidates: Option<RoaringBitmap>,
    /// The candidates that were read.
    examined: RoaringBitmap,
    /// The examined documents, by proximity of the pair.
    by_proximity: [RoaringBitmap; MAX_DISTANCE as usize],
}

#[derive(Default)]
pub struct PositionalProximityCache<'ctx> {
    /// The documents that were read: a pair of words reads a document once per search.
    documents: FxHashMap<DocumentId, Option<&'ctx [u8]>>,
    /// Keyed by (left word, right word).
    pairs: FxHashMap<(Interned<String>, Interned<String>), PositionalPair>,
    /// Keyed by (left word, right prefix).
    prefix_pairs: FxHashMap<(Interned<String>, Interned<String>), PositionalPair>,
    scratch: Scratch,
}

impl<'ctx> SearchContext<'ctx> {
    /// All the documents that contain the word, in any field.
    ///
    /// The word pair proximity database is not restricted to the fields of the search,
    /// so this must not be either.
    fn positional_word_docids(&self, word: &str) -> Result<Option<RoaringBitmap>> {
        let tolerant = self.index.word_docids.get(self.txn, word)?;
        let exact = self.index.exact_word_docids.get(self.txn, word)?;
        Ok(match (tolerant, exact) {
            (None, None) => None,
            (Some(docids), None) | (None, Some(docids)) => Some(docids),
            (Some(tolerant), Some(exact)) => Some(tolerant | exact),
        })
    }

    fn positional_prefix_docids(&self, prefix: &str) -> Result<Option<RoaringBitmap>> {
        let tolerant = self.index.word_prefix_docids.get(self.txn, prefix)?;
        let exact = self.index.exact_word_prefix_docids.get(self.txn, prefix)?;
        Ok(match (tolerant, exact) {
            (None, None) => None,
            (Some(docids), None) | (None, Some(docids)) => Some(docids),
            (Some(tolerant), Some(exact)) => Some(tolerant | exact),
        })
    }

    /// The documents of the universe where `word1` is followed by `word2` at `proximity`.
    pub(super) fn positional_word_pair_proximity_docids(
        &mut self,
        universe: Option<&RoaringBitmap>,
        word1: Interned<String>,
        word2: Interned<String>,
        proximity: u8,
    ) -> Result<Option<RoaringBitmap>> {
        if proximity == 0 || proximity as u32 >= MAX_DISTANCE {
            return Ok(None);
        }

        if !self.positional_proximity.pairs.contains_key(&(word1, word2)) {
            let left = self.positional_word_docids(self.word_interner.get(word1))?;
            let right = self.positional_word_docids(self.word_interner.get(word2))?;
            let candidates = match (left, right) {
                (Some(left), Some(right)) => left & right,
                _ => RoaringBitmap::new(),
            };
            self.positional_proximity.pairs.insert(
                (word1, word2),
                PositionalPair { candidates: Some(candidates), ..Default::default() },
            );
        }

        let PositionalProximityCache { pairs, scratch, documents, .. } =
            &mut self.positional_proximity;
        let pair = pairs.get_mut(&(word1, word2)).unwrap();
        let candidates = pair.candidates.as_ref().unwrap();
        let mut todo = match universe {
            Some(universe) => candidates & universe,
            None => candidates.clone(),
        };
        todo -= &pair.examined;

        if !todo.is_empty() {
            let left = self.word_interner.get(word1).as_bytes();
            let right = self.word_interner.get(word2).as_bytes();
            for docid in &todo {
                let document = match documents.entry(docid) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        *entry.insert(self.index.docid_word_positions.get(self.txn, &docid)?)
                    }
                };
                let Some(document) = document else { continue };
                if let Some(found) =
                    docid_word_positions::word_pair_proximity(document, left, right, scratch)
                {
                    pair.by_proximity[found as usize].insert(docid);
                }
            }
            pair.examined |= todo;
        }

        let mut docids = pair.by_proximity[proximity as usize].clone();
        if let Some(universe) = universe {
            docids &= universe;
        }
        Ok((!docids.is_empty()).then_some(docids))
    }

    /// The documents of the universe where `word1` is followed, at `proximity`,
    /// by a word that starts with `prefix2`.
    pub(super) fn positional_word_prefix_pair_proximity_docids(
        &mut self,
        universe: Option<&RoaringBitmap>,
        word1: Interned<String>,
        prefix2: Interned<String>,
        proximity: u8,
    ) -> Result<Option<RoaringBitmap>> {
        if proximity == 0 || proximity as u32 >= MAX_DISTANCE {
            return Ok(Some(RoaringBitmap::new()));
        }

        if !self.positional_proximity.prefix_pairs.contains_key(&(word1, prefix2)) {
            let left = self.positional_word_docids(self.word_interner.get(word1))?;
            let right = self.positional_prefix_docids(self.word_interner.get(prefix2))?;
            let candidates = match (left, right) {
                (Some(left), Some(right)) => left & right,
                // The prefix is not in the prefix databases: any document with the left word
                // can have a word that starts with it.
                (Some(left), None) => left,
                (None, _) => RoaringBitmap::new(),
            };
            self.positional_proximity.prefix_pairs.insert(
                (word1, prefix2),
                PositionalPair { candidates: Some(candidates), ..Default::default() },
            );
        }

        let PositionalProximityCache { prefix_pairs, scratch, documents, .. } =
            &mut self.positional_proximity;
        let pair = prefix_pairs.get_mut(&(word1, prefix2)).unwrap();
        let candidates = pair.candidates.as_ref().unwrap();
        let mut todo = match universe {
            Some(universe) => candidates & universe,
            None => candidates.clone(),
        };
        todo -= &pair.examined;

        if !todo.is_empty() {
            let left = self.word_interner.get(word1).as_bytes();
            let prefix = self.word_interner.get(prefix2).as_bytes();
            for docid in &todo {
                let document = match documents.entry(docid) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        *entry.insert(self.index.docid_word_positions.get(self.txn, &docid)?)
                    }
                };
                let Some(document) = document else { continue };
                let found = docid_word_positions::word_prefix_pair_proximities(
                    document, left, prefix, scratch,
                );
                for (proximity, docids) in pair.by_proximity.iter_mut().enumerate().skip(1) {
                    if found & (1 << proximity) != 0 {
                        docids.insert(docid);
                    }
                }
            }
            pair.examined |= todo;
        }

        let mut docids = pair.by_proximity[proximity as usize].clone();
        if let Some(universe) = universe {
            docids &= universe;
        }
        Ok(Some(docids))
    }
}
