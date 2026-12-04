//! Query-time stemming.
//!
//! Words are never stemmed in the posting databases. Instead we maintain a
//! "stems FST" next to the words FST: a set of `<language code><stem>\0<word>`
//! entries, one per indexed word and per stemming language. The stemming languages
//! are the locales of the localized attributes rules that have a stemming algorithm,
//! or English when there are no localized attributes rules.
//!
//! At search time a query word is stemmed and all the indexed words sharing its
//! stem are added as zero-typo derivations of the query term, much like synonyms.

use std::collections::BTreeSet;

use charabia::Language;
use fst::{IntoStreamer, Streamer};
use heed::{RoTxn, RwTxn};
use rust_stemmers::{Algorithm, Stemmer};

use crate::attribute_patterns::PatternMatch;
use crate::heed_codec::CboRoaringBitmapLenCodec;
use crate::update::del_add::DelAdd;
use crate::update::new::fst_merger_builder::FstMergerBuilder;
use crate::{AttributePatterns, Index, Result};

/// The largest value of the `experimentalStemmingMaxVariants` setting.
pub const MAX_VARIANTS_SETTING: usize = 100;

/// The value of the `stemming` setting.
///
/// Either `true` or `false`, to stem the query words in all the searchable attributes or in none,
/// or a list of attribute patterns, to stem the query words only in the matching attributes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(untagged)]
pub enum StemmingSetting {
    /// Stem the query words in all the searchable attributes, or in none.
    Enabled(bool),
    /// Stem the query words only in the attributes matching these patterns.
    #[schema(value_type = Vec<String>)]
    Attributes(AttributePatterns),
}

impl Default for StemmingSetting {
    fn default() -> Self {
        StemmingSetting::Enabled(false)
    }
}

impl StemmingSetting {
    /// Whether the query words are stemmed in at least one attribute.
    pub fn is_enabled(&self) -> bool {
        match self {
            StemmingSetting::Enabled(enabled) => *enabled,
            StemmingSetting::Attributes(attributes) => !attributes.patterns.is_empty(),
        }
    }

    /// Whether the query words are stemmed in the given attribute.
    pub fn stems_in(&self, field_name: &str) -> bool {
        match self {
            StemmingSetting::Enabled(enabled) => *enabled,
            StemmingSetting::Attributes(attributes) => {
                attributes.match_str(field_name) == PatternMatch::Match
            }
        }
    }
}

impl<E: deserr::DeserializeError> deserr::Deserr<E> for StemmingSetting {
    fn deserialize_from_value<V: deserr::IntoValue>(
        value: deserr::Value<V>,
        location: deserr::ValuePointerRef,
    ) -> std::result::Result<Self, E> {
        if value.kind() == deserr::ValueKind::Sequence {
            AttributePatterns::deserialize_from_value(value, location).map(Self::Attributes)
        } else {
            bool::deserialize_from_value(value, location).map(Self::Enabled)
        }
    }
}

impl routes::RequestBody for StemmingSetting {}

/// Separates the stem from the word in the entries of the stems FST.
const SEPARATOR: u8 = 0;

/// Returns the Snowball algorithm corresponding to the given language, if there is one.
pub fn algorithm(language: Language) -> Option<Algorithm> {
    Some(match language {
        Language::Ara => Algorithm::Arabic,
        Language::Dan => Algorithm::Danish,
        Language::Nld => Algorithm::Dutch,
        Language::Eng => Algorithm::English,
        Language::Fin => Algorithm::Finnish,
        Language::Fra => Algorithm::French,
        Language::Deu => Algorithm::German,
        Language::Ell => Algorithm::Greek,
        Language::Hun => Algorithm::Hungarian,
        Language::Ita => Algorithm::Italian,
        Language::Nob => Algorithm::Norwegian,
        Language::Por => Algorithm::Portuguese,
        Language::Ron => Algorithm::Romanian,
        Language::Rus => Algorithm::Russian,
        Language::Spa => Algorithm::Spanish,
        Language::Swe => Algorithm::Swedish,
        Language::Tam => Algorithm::Tamil,
        Language::Tur => Algorithm::Turkish,
        _ => return None,
    })
}

/// The stemmers of the languages stemming is enabled for.
#[derive(Default)]
pub struct Stemmers {
    stemmers: Vec<(Language, Stemmer)>,
}

impl Stemmers {
    /// Languages without a stemming algorithm are ignored.
    pub fn new(languages: &[Language]) -> Self {
        let languages: BTreeSet<_> = languages.iter().copied().collect();
        let stemmers = languages
            .into_iter()
            .filter_map(|language| Some((language, Stemmer::create(algorithm(language)?))))
            .collect();
        Self { stemmers }
    }

    pub fn is_empty(&self) -> bool {
        self.stemmers.is_empty()
    }

    /// Returns the `<language code><stem>\0` prefixes under which
    /// the words sharing a stem with `word` are stored in the stems FST.
    fn prefixes<'a>(&'a self, word: &'a str) -> impl Iterator<Item = Vec<u8>> + 'a {
        let stemmable = !word.is_empty() && !word.as_bytes().contains(&SEPARATOR);
        self.stemmers.iter().filter(move |_| stemmable).filter_map(move |(language, stemmer)| {
            let stem = stemmer.stem(word);
            if stem.is_empty() {
                return None;
            }
            let code = language.code();
            let mut prefix = Vec::with_capacity(code.len() + stem.len() + 1 + word.len());
            prefix.extend_from_slice(code.as_bytes());
            prefix.extend_from_slice(stem.as_bytes());
            prefix.push(SEPARATOR);
            Some(prefix)
        })
    }

    /// Pushes the stems FST entries of `word` into `entries`.
    fn entries(&self, word: &str, deladd: DelAdd, entries: &mut Vec<(Vec<u8>, DelAdd)>) {
        for mut entry in self.prefixes(word) {
            entry.extend_from_slice(word.as_bytes());
            entries.push((entry, deladd));
        }
    }

    /// Returns the indexed words that share a stem with `word`, excluding `word` itself.
    pub fn variants<A: AsRef<[u8]>>(
        &self,
        stems_fst: &fst::Set<A>,
        word: &str,
        limit: usize,
    ) -> BTreeSet<String> {
        let mut variants = BTreeSet::new();
        for prefix in self.prefixes(word) {
            // The separator is the smallest byte, so the entries of a stem are
            // exactly the keys in `[<prefix>, <prefix without separator>\x01)`.
            let mut end = prefix.clone();
            *end.last_mut().unwrap() = SEPARATOR + 1;
            let mut stream = stems_fst.range().ge(&prefix).lt(&end).into_stream();
            while let Some(entry) = stream.next() {
                if variants.len() >= limit {
                    return variants;
                }
                let Ok(variant) = std::str::from_utf8(&entry[prefix.len()..]) else { continue };
                if variant != word {
                    variants.insert(variant.to_owned());
                }
            }
        }
        variants
    }
}

/// Keeps the `limit` variants found in the most documents, the most frequent first.
///
/// Ties are broken by the order of the words, so that the result is deterministic.
pub fn most_frequent_variants(
    index: &Index,
    rtxn: &RoTxn<'_>,
    variants: BTreeSet<String>,
    limit: usize,
) -> Result<Vec<String>> {
    if variants.len() <= limit {
        return Ok(variants.into_iter().collect());
    }

    let word_docids_len = index.word_docids.remap_data_type::<CboRoaringBitmapLenCodec>();
    let mut counted = Vec::with_capacity(variants.len());
    for variant in variants {
        let count = word_docids_len.get(rtxn, &variant)?.unwrap_or(0);
        counted.push((count, variant));
    }
    // The sort is stable and the variants are in word order.
    counted.sort_by(|(left, _), (right, _)| right.cmp(left));
    Ok(counted.into_iter().take(limit).map(|(_, variant)| variant).collect())
}

/// Merges the given entries into the stems FST, the same way the words FST is built:
/// the current FST is streamed and merged with the sorted entries into a temporary file.
fn merge_into_stems_fst(
    index: &Index,
    wtxn: &mut RwTxn<'_>,
    mut entries: Vec<(Vec<u8>, DelAdd)>,
    from_scratch: bool,
) -> Result<()> {
    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));

    let stems_fst_mmap = {
        let current_stems_fst = index.stems_fst(wtxn)?;
        let current_stems_fst = if from_scratch { None } else { Some(&current_stems_fst) };
        let mut builder = FstMergerBuilder::new(current_stems_fst)?;
        for (entry, deladd) in &entries {
            builder.register(*deladd, entry, &mut |_, _| Ok(()))?;
        }
        builder.build(&mut |_, _| Ok(()))?
    };

    index.put_stems_fst(wtxn, &stems_fst_mmap)?;
    Ok(())
}

/// Rebuilds the stems FST from scratch, out of the words FST.
///
/// Deletes it when stemming is disabled.
pub fn rebuild_stems_fst(index: &Index, wtxn: &mut RwTxn<'_>) -> Result<()> {
    let stemmers = Stemmers::new(&index.stemming_languages(wtxn)?);
    if stemmers.is_empty() {
        index.delete_stems_fst(wtxn)?;
        return Ok(());
    }

    let mut entries = Vec::new();
    {
        let words_fst = index.words_fst(wtxn)?;
        let mut stream = words_fst.stream();
        while let Some(word) = stream.next() {
            if let Ok(word) = std::str::from_utf8(word) {
                stemmers.entries(word, DelAdd::Addition, &mut entries);
            }
        }
    }

    merge_into_stems_fst(index, wtxn, entries, true)
}

/// Updates the stems FST with the words that were added to and deleted from the words FST.
pub fn update_stems_fst<'a>(
    index: &Index,
    wtxn: &mut RwTxn<'_>,
    added_words: impl IntoIterator<Item = &'a str>,
    deleted_words: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    let stemmers = Stemmers::new(&index.stemming_languages(wtxn)?);
    if stemmers.is_empty() {
        return Ok(());
    }

    let mut entries = Vec::new();
    for word in added_words {
        stemmers.entries(word, DelAdd::Addition, &mut entries);
    }
    for word in deleted_words {
        stemmers.entries(word, DelAdd::Deletion, &mut entries);
    }
    if entries.is_empty() {
        return Ok(());
    }

    merge_into_stems_fst(index, wtxn, entries, false)
}
