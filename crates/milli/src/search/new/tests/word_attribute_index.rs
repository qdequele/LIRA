/*!
This module tests the `WhenNeeded` word attribute index.

The index builds `word_fid_docids` and `word_prefix_fid_docids` only when its
settings can use them. When they are built, they are the databases of an index
that always builds them; a search gives the same results either way.
*/

use meili_snap::snapshot;

use crate::index::tests::TempIndex;
use crate::proximity::ProximityPrecision;
use crate::score_details::ScoringStrategy;
use crate::word_attribute_index::WordAttributeIndex;
use crate::{Criterion, SearchResult, TermsMatchingStrategy};

const QUERIES: &[&str] =
    &["red apple pie", "pie apple", "the best summer", "tasty re", "green ap", "best win", "aple"];

fn search_all(index: &TempIndex) -> Vec<String> {
    let txn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&txn).unwrap();
    let mut results = Vec::new();
    for query in QUERIES {
        for strategy in [TermsMatchingStrategy::All, TermsMatchingStrategy::Last] {
            let mut s = index.search(&txn, &fields_ids_map);
            s.terms_matching_strategy(strategy);
            s.scoring_strategy(ScoringStrategy::Detailed);
            s.limit(100);
            s.query(*query);
            let SearchResult { documents_ids, document_scores, .. } = s.execute().unwrap();
            results.push(format!("{query:?} {strategy:?}: {documents_ids:?} {document_scores:?}"));
        }
    }
    results
}

fn assert_same_results(expected: &TempIndex, index: &TempIndex) {
    for (expected, got) in search_all(expected).iter().zip(&search_all(index)) {
        assert_eq!(expected, got);
    }
}

/// The entries of `word_fid_docids` and `word_prefix_fid_docids`.
fn fid_databases(index: &TempIndex) -> [Vec<(String, u16, Vec<u32>)>; 2] {
    let rtxn = index.read_txn().unwrap();
    [index.word_fid_docids, index.word_prefix_fid_docids].map(|db| {
        db.iter(&rtxn)
            .unwrap()
            .map(|entry| {
                let ((word, fid), docids) = entry.unwrap();
                (word.to_owned(), fid, docids.into_iter().collect())
            })
            .collect()
    })
}

fn is_empty(index: &TempIndex) -> bool {
    fid_databases(index).iter().all(Vec::is_empty)
}

fn create_index(mode: WordAttributeIndex, criteria: Vec<Criterion>) -> TempIndex {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned(), "text".to_owned(), "tags".to_owned()]);
            s.set_criteria(criteria.clone());
            s.set_word_attribute_index(mode);
        })
        .unwrap();
    index
        .add_documents(documents!([
            { "id": 0, "title": "red apple pie", "text": "a tasty red apple pie. The best pie of the summer", "tags": ["apple", "pie"] },
            { "id": 1, "title": "apple", "text": "the red, green and yellow apple. Pie is not red", "tags": ["red apple"] },
            { "id": 2, "title": "pie apple red", "text": "tasty recipes with a green apple", "tags": [] },
            { "id": 3, "title": "winter", "text": "the best winter is a red winter with an apple", "ignored": "red apple pie" },
            { "id": 4, "title": "sun flower", "text": "the best summer flower", "tags": ["sun", "flower"] },
            { "id": 5, "title": "", "text": "apple apple apple pie pie red red", "tags": ["tasty", "red"] },
        ]))
        .unwrap();
    index
}

/// Adds documents whose words share their first letters, enough for the index to
/// store word prefixes.
fn add_prefixed_words(index: &TempIndex) {
    let documents: Vec<_> = (0..150u32)
        .map(|i| {
            let suffix: String = [i / 26, i % 26].iter().map(|n| char::from(b'a' + *n as u8)).collect();
            serde_json::json!({ "id": 100 + i, "title": format!("appl{suffix}"), "text": format!("red pi{suffix}") })
        })
        .collect();
    index.add_documents(documents!(documents)).unwrap();
}

fn words_typo_proximity() -> Vec<Criterion> {
    vec![Criterion::Words, Criterion::Typo, Criterion::Proximity]
}

fn default_criteria() -> Vec<Criterion> {
    vec![
        Criterion::Words,
        Criterion::Typo,
        Criterion::Proximity,
        Criterion::Attribute,
        Criterion::Sort,
        Criterion::Exactness,
    ]
}

/// The rules that read the words of each attribute, and the settings that do.
#[test]
fn built_when_a_setting_uses_them() {
    use WordAttributeIndex::WhenNeeded;

    assert!(is_empty(&create_index(WhenNeeded, words_typo_proximity())));
    assert!(is_empty(&create_index(WhenNeeded, vec![Criterion::Words, Criterion::WordPosition])));
    for rule in [Criterion::Attribute, Criterion::AttributeRank, Criterion::Exactness] {
        let index = create_index(WhenNeeded, vec![Criterion::Words, rule]);
        assert!(!is_empty(&index));
    }

    let index = create_index(WhenNeeded, words_typo_proximity());
    index.update_settings(|s| s.set_proximity_precision(ProximityPrecision::ByAttribute)).unwrap();
    assert!(!is_empty(&index));
    index.update_settings(|s| s.set_proximity_precision(ProximityPrecision::ByWord)).unwrap();
    assert!(is_empty(&index));
}

/// Without the databases the search gives the same results, on the document path.
#[test]
fn same_results_without_them() {
    let always = create_index(WordAttributeIndex::Always, words_typo_proximity());
    let index = create_index(WordAttributeIndex::WhenNeeded, words_typo_proximity());
    assert!(!is_empty(&always));
    assert!(is_empty(&index));
    assert_same_results(&always, &index);

    for index in [&always, &index] {
        index
            .add_documents(documents!([
                { "id": 1, "title": "pie", "text": "an apple and a red pie", "tags": [] },
                { "id": 7, "title": "tasty red apple", "text": "green apples are tasty. Red apples too" },
            ]))
            .unwrap();
        index.delete_documents(vec!["0".to_owned()]);
    }
    assert!(is_empty(&index));
    assert_same_results(&always, &index);
}

/// A settings change builds the databases, the same as an index that always builds them,
/// and clears them.
#[test]
fn settings_changes_build_and_clear_them() {
    let always = create_index(WordAttributeIndex::Always, default_criteria());
    let index = create_index(WordAttributeIndex::WhenNeeded, words_typo_proximity());
    add_prefixed_words(&always);
    add_prefixed_words(&index);
    assert!(is_empty(&index));
    assert!(!fid_databases(&always)[1].is_empty(), "no word prefixes");

    index.update_settings(|s| s.set_criteria(default_criteria())).unwrap();
    assert_eq!(fid_databases(&always), fid_databases(&index));
    assert_same_results(&always, &index);

    index.update_settings(|s| s.set_criteria(words_typo_proximity())).unwrap();
    assert!(is_empty(&index));

    index.update_settings(|s| s.set_word_attribute_index(WordAttributeIndex::Always)).unwrap();
    assert_eq!(fid_databases(&always), fid_databases(&index));

    index.update_settings(|s| s.reset_word_attribute_index()).unwrap();
    assert_eq!(fid_databases(&always), fid_databases(&index));
    index.update_settings(|s| s.set_word_attribute_index(WordAttributeIndex::WhenNeeded)).unwrap();
    assert!(is_empty(&index));

    // The searchable fields change while the databases are not needed.
    for index in [&always, &index] {
        index.update_settings(|s| s.set_searchable_fields(vec!["text".to_owned()])).unwrap();
    }
    assert!(is_empty(&index));
    index.update_settings(|s| s.set_criteria(default_criteria())).unwrap();
    assert_eq!(fid_databases(&always), fid_databases(&index));
}

/// `attributesToSearchOn` reads the words of each attribute: it is refused, unless it
/// lists all the searchable attributes.
#[test]
fn attributes_to_search_on() {
    let index = create_index(WordAttributeIndex::WhenNeeded, words_typo_proximity());
    let txn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&txn).unwrap();
    let docids = |attributes: &[String]| {
        let mut s = index.search(&txn, &fields_ids_map);
        s.query("apple");
        s.searchable_attributes(attributes);
        s.execute().map(|result| format!("{:?}", result.documents_ids))
    };

    let error = docids(&["title".to_owned()]).unwrap_err();
    snapshot!(error, @"`attributesToSearchOn` needs the words of each attribute, and this index does not store them: its `wordAttributeIndex` is `whenNeeded` and none of its settings use them. Search all the searchable attributes, or set `wordAttributeIndex` to `always`.");

    let all = ["tags".to_owned(), "title".to_owned(), "text".to_owned()];
    snapshot!(docids(&all).unwrap(), @"[0, 1, 2, 3, 5]");
    snapshot!(docids(&["*".to_owned()]).unwrap(), @"[0, 1, 2, 3, 5]");
}

/// `proximityPrecision: none` and the databases skipped give, for a search ranked by
/// the words alone, the results of the default databases.
#[test]
fn minimal_index_with_the_words_rule() {
    let expected = create_index(WordAttributeIndex::Always, vec![Criterion::Words]);
    let index = create_index(WordAttributeIndex::WhenNeeded, vec![Criterion::Words]);
    index.update_settings(|s| s.set_proximity_precision(ProximityPrecision::None)).unwrap();
    let rtxn = index.read_txn().unwrap();
    assert_eq!(index.word_pair_proximity_docids.len(&rtxn).unwrap(), 0);
    assert!(is_empty(&index));
    assert_same_results(&expected, &index);
}
