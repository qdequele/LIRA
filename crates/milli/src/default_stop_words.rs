//! The stop words a new index starts with, and that resetting `stopWords` brings back.
//!
//! Lucene's classic English stop set. Without stop words, the words ranking rule treats
//! "what", "is" or "the" like any other query word, and long natural-language queries keep
//! documents that only share those words.

use std::collections::BTreeSet;

pub const DEFAULT_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

pub fn default_stop_words() -> BTreeSet<String> {
    DEFAULT_STOP_WORDS.iter().map(|w| w.to_string()).collect()
}

pub fn default_stop_words_fst() -> fst::Set<Vec<u8>> {
    fst::Set::from_iter(default_stop_words()).expect("the default stop words are sorted")
}
