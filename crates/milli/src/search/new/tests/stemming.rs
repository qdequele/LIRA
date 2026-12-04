/*!
This module tests the stemming setting:
- query words also match the indexed words sharing their stem
- the documents containing the exact query word always come first: the other forms
  of the word are ranked like words that are one typo away
- nothing changes when stemming is disabled
- words are stemmed in the locales of the localized attributes rules, or in English without any
- the stems are kept in sync with the indexed words
- with several locales, the query is stemmed in each of them
- when a word has too many variants, the most frequent ones are kept
- experimental: the other forms of the word can rank like the word itself, and their number
  can be capped
- some query words are never stemmed: short words, words with digits, exact words,
  and prefixes that are not indexed words
- stemming can be restricted to some attributes: the other forms of a word only match there
*/

use charabia::Language;

use super::collect_field_values;
use crate::index::tests::TempIndex;
use crate::stemming::{most_frequent_variants, Stemmers, StemmingSetting};
use crate::{LocalizedAttributesRule, Search, SearchResult, TermsMatchingStrategy};

fn all_attributes_are_in(locales: &[Language]) -> Vec<LocalizedAttributesRule> {
    vec![LocalizedAttributesRule::new(vec!["*".to_owned()], locales.to_vec())]
}

/// Creates an index whose attributes are in the given locales, with stemming enabled if there are any.
fn create_index(stemming: &[Language]) -> TempIndex {
    let index = TempIndex::new();

    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned()]);
            if !stemming.is_empty() {
                s.set_localized_attributes_rules(all_attributes_are_in(stemming));
                s.set_stemming(StemmingSetting::Enabled(true));
            }
        })
        .unwrap();

    index
        .add_documents(documents!([
            { "id": 0, "title": "Runs every morning" },
            { "id": 1, "title": "Running shoes" },
            { "id": 2, "title": "Run far away" },
            { "id": 3, "title": "Rune stone" },
            { "id": 4, "title": "Les chevaux sauvages" },
            { "id": 5, "title": "Un cheval blanc" },
        ]))
        .unwrap();

    index
}

/// Returns the `id` field of the matching documents, in ranking order.
fn search(index: &TempIndex, query: &str, configure: impl FnOnce(&mut Search<'_>)) -> Vec<u32> {
    let txn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&txn).unwrap();
    let mut s = index.search(&txn, &fields_ids_map);
    s.query(query);
    s.terms_matching_strategy(TermsMatchingStrategy::All);
    configure(&mut s);
    let SearchResult { documents_ids, .. } = s.execute().unwrap();
    collect_field_values(index, &txn, "id", &documents_ids)
        .into_iter()
        .map(|id| id.parse().unwrap())
        .collect()
}

fn variants(index: &TempIndex, word: &str) -> Vec<String> {
    let txn = index.read_txn().unwrap();
    let stemmers = Stemmers::new(&index.stemming_languages(&txn).unwrap());
    let stems_fst = index.stems_fst(&txn).unwrap();
    stemmers.variants(&stems_fst, word, usize::MAX).into_iter().collect()
}

#[test]
fn disabled_by_default() {
    let index = create_index(&[]);

    assert!(index.stems_fst(&index.read_txn().unwrap()).unwrap().is_empty());
    // "running" is long enough to tolerate one typo, but "run" and "runs" are two typos away.
    assert_eq!(search(&index, "running", |_| ()), vec![1]);
    assert_eq!(search(&index, "runs", |_| ()), vec![0]);
}

#[test]
fn matches_words_sharing_the_stem() {
    let index = create_index(&[Language::Eng]);

    assert_eq!(variants(&index, "running"), vec!["run", "runs"]);
    // "rune" is not a form of "run".
    assert_eq!(variants(&index, "rune"), Vec::<String>::new());

    // All else being equal, the document containing the exact word comes first.
    assert_eq!(search(&index, "running", |_| ()), vec![1, 0, 2]);
    assert_eq!(search(&index, "runs", |_| ()), vec![0, 1, 2]);
    // Stemming is not lemmatization: irregular forms are not related.
    assert_eq!(search(&index, "ran", |_| ()), Vec::<u32>::new());
}

#[test]
fn exact_word_comes_first() {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_stemming(StemmingSetting::Enabled(true));
        })
        .unwrap();
    index
        .add_documents(documents!([
            // The other forms of the word are better placed than the exact word.
            { "id": 0, "title": "Running shoes" },
            { "id": 1, "title": "Run far away" },
            { "id": 2, "title": "Every morning before work he runs" },
        ]))
        .unwrap();

    // The two other documents are tied and returned in insertion order.
    assert_eq!(search(&index, "runs", |_| ()), vec![2, 0, 1]);
    assert_eq!(search(&index, "running", |_| ()), vec![0, 1, 2]);
}

#[test]
fn works_with_multiple_words() {
    let index = create_index(&[Language::Eng]);

    assert_eq!(search(&index, "shoe running", |_| ()), vec![1]);
    assert_eq!(search(&index, "mornings run", |_| ()), vec![0]);
}

#[test]
fn phrases_are_not_stemmed() {
    let index = create_index(&[Language::Eng]);

    assert_eq!(search(&index, "\"runs\"", |_| ()), vec![0]);
}

#[test]
fn stems_follow_the_indexed_words() {
    let index = create_index(&[Language::Eng]);
    assert_eq!(variants(&index, "run"), vec!["running", "runs"]);

    index.delete_document("1");
    assert_eq!(variants(&index, "run"), vec!["runs"]);
    // "running" is no longer an indexed word: as the last word of the query, it is a prefix
    // and is not stemmed, but it is stemmed when the query goes on after it.
    assert_eq!(search(&index, "running", |_| ()), Vec::<u32>::new());
    assert_eq!(search(&index, "running ", |_| ()), vec![0, 2]);

    index.add_documents(documents!([{ "id": 7, "title": "The runner" }])).unwrap();
    assert_eq!(variants(&index, "shoe"), Vec::<String>::new());
    assert_eq!(search(&index, "runners", |_| ()), vec![7]);
}

#[test]
fn can_be_toggled_without_reindexing() {
    let index = create_index(&[]);
    index
        .update_settings(|s| {
            s.set_localized_attributes_rules(all_attributes_are_in(&[Language::Eng]))
        })
        .unwrap();
    assert_eq!(search(&index, "runs", |_| ()), vec![0]);

    index.update_settings(|s| s.set_stemming(StemmingSetting::Enabled(true))).unwrap();
    assert_eq!(search(&index, "runs", |_| ()), vec![0, 1, 2]);

    index.update_settings(|s| s.reset_stemming()).unwrap();
    assert!(index.stems_fst(&index.read_txn().unwrap()).unwrap().is_empty());
    assert_eq!(search(&index, "runs", |_| ()), vec![0]);
}

#[test]
fn languages_come_from_the_localized_attributes() {
    let index = create_index(&[]);

    // Without any locale the words are assumed to be in English.
    index.update_settings(|s| s.set_stemming(StemmingSetting::Enabled(true))).unwrap();
    assert_eq!(index.stemming_languages(&index.read_txn().unwrap()).unwrap(), vec![Language::Eng]);
    assert_eq!(search(&index, "runs", |_| ()), vec![0, 1, 2]);
    assert_eq!(search(&index, "chevaux", |_| ()), vec![4]);

    // Locales without a stemming algorithm are ignored.
    index
        .update_settings(|s| {
            s.set_localized_attributes_rules(all_attributes_are_in(&[Language::Jpn]))
        })
        .unwrap();
    assert!(index.stems_fst(&index.read_txn().unwrap()).unwrap().is_empty());

    index
        .update_settings(|s| {
            s.set_localized_attributes_rules(all_attributes_are_in(&[Language::Fra]))
        })
        .unwrap();
    assert_eq!(search(&index, "chevaux", |_| ()), vec![4, 5]);

    // The stems follow the locales.
    index
        .update_settings(|s| {
            s.set_localized_attributes_rules(all_attributes_are_in(&[Language::Eng]))
        })
        .unwrap();
    assert_eq!(search(&index, "chevaux", |_| ()), vec![4]);
    assert_eq!(search(&index, "runs", |_| ()), vec![0, 1, 2]);

    // And go back to English when the locales are removed.
    index
        .update_settings(|s| {
            s.set_localized_attributes_rules(all_attributes_are_in(&[Language::Fra]))
        })
        .unwrap();
    index.update_settings(|s| s.reset_localized_attributes_rules()).unwrap();
    assert_eq!(search(&index, "chevaux", |_| ()), vec![4]);
    assert_eq!(search(&index, "runs", |_| ()), vec![0, 1, 2]);
}

#[test]
fn multiple_locales() {
    let index = create_index(&[Language::Eng, Language::Fra]);

    assert_eq!(search(&index, "chevaux", |_| ()), vec![4, 5]);
    // Every word is stemmed in every locale: the French stemmer
    // also relates "runs" to "rune", which the English one doesn't.
    assert_eq!(search(&index, "runs", |_| ()), vec![0, 1, 2, 3]);
}

#[test]
fn some_words_are_not_stemmed() {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned()]);
            // Without typos, the stems are the only way for the forms of a word to match.
            s.set_authorize_typos(false);
            s.set_stemming(StemmingSetting::Enabled(true));
        })
        .unwrap();
    index
        .add_documents(documents!([
            { "id": 0, "title": "128gb memory cards" },
            { "id": 1, "title": "128gbs memory card" },
            { "id": 2, "title": "Running shoes" },
            { "id": 3, "title": "Run far away" },
        ]))
        .unwrap();

    // The control: the forms of a word match each other.
    assert_eq!(search(&index, "cards memory", |_| ()), vec![0, 1]);
    assert_eq!(search(&index, "running shoes", |_| ()), vec![2]);
    assert_eq!(search(&index, "run far", |_| ()), vec![3]);
    assert_eq!(search(&index, "running", |_| ()), vec![2, 3]);

    // Words containing a digit are identifiers, not words.
    assert_eq!(search(&index, "128gbs memory", |_| ()), vec![1]);

    // A prefix that is not itself an indexed word is not stemmed: "runnin" only matches "running".
    assert_eq!(search(&index, "runnin", |_| ()), vec![2]);

    // The exact words only match themselves.
    index
        .update_settings(|s| s.set_exact_words(["running".to_owned()].into_iter().collect()))
        .unwrap();
    assert_eq!(search(&index, "running", |_| ()), vec![2]);
    assert_eq!(search(&index, "run far", |_| ()), vec![3]);
    assert_eq!(search(&index, "run", |_| ()), vec![3, 2]);
}

#[test]
fn the_most_frequent_variants_are_kept() {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_stemming(StemmingSetting::Enabled(true));
        })
        .unwrap();
    index
        .add_documents(documents!([
            { "id": 0, "title": "connections" },
            { "id": 1, "title": "connected connections" },
            { "id": 2, "title": "connecting connections connected" },
            { "id": 3, "title": "connect" },
        ]))
        .unwrap();

    let txn = index.read_txn().unwrap();
    let all: std::collections::BTreeSet<String> =
        variants(&index, "connection").into_iter().collect();
    let kept = |limit| most_frequent_variants(&index, &txn, all.clone(), limit).unwrap();
    // "connections" is in 3 documents, "connected" in 2, "connect" and "connecting" in 1.
    assert_eq!(kept(2), vec!["connections", "connected"]);
    assert_eq!(kept(3), vec!["connections", "connected", "connect"]);
    // Under the limit, all the variants are kept, in word order.
    assert_eq!(kept(10), vec!["connect", "connected", "connecting", "connections"]);
}

#[test]
fn experimental_rank_as_exact() {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_stemming(StemmingSetting::Enabled(true));
        })
        .unwrap();
    index
        .add_documents(documents!([
            { "id": 0, "title": "Running shoes" },
            { "id": 1, "title": "Run far away" },
            { "id": 2, "title": "Every morning before work he runs" },
        ]))
        .unwrap();
    assert_eq!(search(&index, "runs", |_| ()), vec![2, 0, 1]);

    // The other forms no longer cost a typo: the word position decides.
    index.update_settings(|s| s.set_stemming_rank_as_exact(true)).unwrap();
    assert_eq!(search(&index, "runs", |_| ()), vec![0, 1, 2]);
    assert_eq!(search(&index, "running", |_| ()), vec![0, 1, 2]);
    // The guards still apply.
    assert_eq!(search(&index, "runnin", |_| ()), vec![0]);

    index.update_settings(|s| s.reset_stemming_rank_as_exact()).unwrap();
    assert_eq!(search(&index, "runs", |_| ()), vec![2, 0, 1]);
}

#[test]
fn experimental_max_variants() {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned()]);
            s.set_authorize_typos(false);
            s.set_stemming(StemmingSetting::Enabled(true));
        })
        .unwrap();
    index
        .add_documents(documents!([
            { "id": 0, "title": "connections" },
            { "id": 1, "title": "connected connections" },
            { "id": 2, "title": "connecting connections connected" },
            { "id": 3, "title": "connect" },
        ]))
        .unwrap();
    assert_eq!(search(&index, "connecting", |_| ()), vec![2, 0, 1, 3]);

    // Only "connections", the most frequent other form, is kept.
    index.update_settings(|s| s.set_stemming_max_variants(1)).unwrap();
    assert_eq!(search(&index, "connecting", |_| ()), vec![2, 0, 1]);

    for invalid in [0, crate::stemming::MAX_VARIANTS_SETTING + 1] {
        let error = index.update_settings(|s| s.set_stemming_max_variants(invalid)).unwrap_err();
        assert!(error.to_string().contains("experimentalStemmingMaxVariants"), "{error}");
    }

    index.update_settings(|s| s.reset_stemming_max_variants()).unwrap();
    assert_eq!(search(&index, "connecting", |_| ()), vec![2, 0, 1, 3]);
}

#[test]
fn only_in_the_given_attributes() {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned(), "description".to_owned()]);
            s.set_stemming(StemmingSetting::Attributes(vec!["title".to_owned()].into()));
        })
        .unwrap();
    index
        .add_documents(documents!([
            { "id": 0, "title": "Running shoes", "description": "For the road" },
            { "id": 1, "title": "Road bike", "description": "Runs smoothly" },
            { "id": 2, "title": "Runs every morning", "description": "A habit" },
            { "id": 3, "title": "Trail bike", "description": "Running on trails" },
        ]))
        .unwrap();

    let txn = index.read_txn().unwrap();
    assert!(index.stemming(&txn).unwrap());
    drop(txn);

    // "runs" also matches "running" in the title, but not in the description.
    assert_eq!(search(&index, "runs", |_| ()), vec![2, 1, 0]);
    // The exact word still matches everywhere.
    assert_eq!(search(&index, "running", |_| ()), vec![0, 3, 2]);
    // Restricting the search to the description leaves only the exact matches.
    let description: &'static [String] = Box::leak(Box::new(["description".to_owned()]));
    assert_eq!(
        search(&index, "runs", |s| {
            s.searchable_attributes(description);
        }),
        vec![1]
    );

    // Patterns select the attributes, and an empty list disables stemming.
    index
        .update_settings(|s| {
            s.set_stemming(StemmingSetting::Attributes(vec!["desc*".to_owned()].into()))
        })
        .unwrap();
    assert_eq!(search(&index, "runs", |_| ()), vec![2, 1, 3]);
    index.update_settings(|s| s.set_stemming(StemmingSetting::Attributes(vec![].into()))).unwrap();
    assert!(!index.stemming(&index.read_txn().unwrap()).unwrap());
    assert_eq!(search(&index, "runs", |_| ()), vec![2, 1]);
}
