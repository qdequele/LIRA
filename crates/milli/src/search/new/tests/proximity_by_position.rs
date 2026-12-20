/*!
This module tests the `ByPosition` proximity precision.

It must give the results of `ByWord`: the same documents, in the same order,
with the same scores. The tests run the same searches on two indexes that
differ only by the precision and compare what they return.
*/

use super::proximity::{create_edge_cases_index, create_simple_index};
use crate::index::tests::TempIndex;
use crate::proximity::ProximityPrecision;
use crate::score_details::ScoringStrategy;
use crate::{Criterion, SearchResult, TermsMatchingStrategy};

const QUERIES: &[&str] = &[
    "the quick brown fox jumps over the lazy dog",
    "quick brown",
    "brown quick",
    "the dog",
    "lazy dog",
    "quickbrown fox",
    "\"quick brown\" fox",
    "\"brown fox jumps\"",
    "\"the lazy dog\"",
    "\"lazy the\"",
    "sunflower wilting",
    "\"sun flower\" wilting",
    "xyz wilting",
    "best s",
    "best su",
    "best win",
    "best wint",
    "best wi",
    "sun flower",
    "summer best",
    "winter",
    "red apple pie",
    "\"apple pie\" red",
    "pie apple",
    "tasty re",
    "green ap",
];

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

fn assert_same_results(by_word: &TempIndex, by_position: &TempIndex) {
    let expected = search_all(by_word);
    let got = search_all(by_position);
    for (expected, got) in expected.iter().zip(&got) {
        assert_eq!(expected, got);
    }
}

fn set_precision(index: &TempIndex, precision: ProximityPrecision) {
    index.update_settings(|s| s.set_proximity_precision(precision)).unwrap();
}

fn positions_count(index: &TempIndex) -> u64 {
    let rtxn = index.read_txn().unwrap();
    index.docid_word_positions.len(&rtxn).unwrap()
}

fn pairs_count(index: &TempIndex) -> u64 {
    let rtxn = index.read_txn().unwrap();
    index.word_pair_proximity_docids.len(&rtxn).unwrap()
}

/// The settings path: the documents are there when the precision changes.
#[test]
fn switching_the_precision_keeps_the_results() {
    for create in [create_simple_index, create_edge_cases_index] {
        let by_word = create();
        let index = create();
        assert_eq!(positions_count(&index), 0);

        set_precision(&index, ProximityPrecision::ByPosition);
        assert_eq!(pairs_count(&index), 0);
        assert_eq!(
            positions_count(&index),
            index.number_of_documents(&index.read_txn().unwrap()).unwrap()
        );
        assert_same_results(&by_word, &index);

        // And back: the word pair proximities are rebuilt, the positions are removed.
        set_precision(&index, ProximityPrecision::ByWord);
        assert_eq!(positions_count(&index), 0);
        assert_eq!(pairs_count(&index), pairs_count(&by_word));
        assert_same_results(&by_word, &index);

        // Through byAttribute.
        set_precision(&index, ProximityPrecision::ByAttribute);
        set_precision(&index, ProximityPrecision::ByPosition);
        assert_same_results(&by_word, &index);
    }
}

fn create_empty_index(precision: ProximityPrecision) -> TempIndex {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned(), "text".to_owned(), "tags".to_owned()]);
            s.set_criteria(vec![
                Criterion::Words,
                Criterion::Typo,
                Criterion::Proximity,
                Criterion::Attribute,
                Criterion::Exactness,
            ]);
            s.set_proximity_precision(precision);
        })
        .unwrap();
    index
}

/// The document path: additions, updates and deletions with the precision already set.
#[test]
fn document_changes_keep_the_results() {
    let by_word = create_empty_index(ProximityPrecision::ByWord);
    let by_position = create_empty_index(ProximityPrecision::ByPosition);

    for index in [&by_word, &by_position] {
        index
            .add_documents(documents!([
                { "id": 0, "title": "red apple pie", "text": "a tasty red apple pie. The best pie of the summer", "tags": ["apple", "pie"] },
                { "id": 1, "title": "apple", "text": "the red, green and yellow apple. Pie is not red", "tags": ["red apple"] },
                { "id": 2, "title": "pie apple red", "text": "tasty recipes with a green apple", "tags": [] },
                { "id": 3, "title": "winter", "text": "the best winter is a red winter with an apple", "ignored": "red apple pie" },
                { "id": 4, "title": "sun flower", "text": "sunflower is the best summer flower", "tags": ["sun", "flower"] },
                { "id": 5, "title": "", "text": "apple apple apple pie pie red red", "tags": ["tasty", "red"] },
                { "id": 6, "title": "numbers", "text": 12, "tags": [true] },
            ]))
            .unwrap();
    }
    assert_eq!(pairs_count(&by_position), 0);
    assert_eq!(positions_count(&by_position), 7);
    assert_same_results(&by_word, &by_position);

    // Replace some documents, one with a document that has no searchable word.
    for index in [&by_word, &by_position] {
        index
            .add_documents(documents!([
                { "id": 1, "title": "pie", "text": "an apple and a red pie", "tags": [] },
                { "id": 2, "ignored": "nothing to search" },
                { "id": 7, "title": "tasty red apple", "text": "green apples are tasty. Red apples too" },
            ]))
            .unwrap();
    }
    assert_eq!(positions_count(&by_position), 7);
    assert_same_results(&by_word, &by_position);

    for index in [&by_word, &by_position] {
        index.delete_documents(vec!["0".to_owned(), "5".to_owned()]);
    }
    assert_eq!(positions_count(&by_position), 5);
    assert_same_results(&by_word, &by_position);

    // A change of the searchable fields rebuilds the positions.
    for index in [&by_word, &by_position] {
        index
            .update_settings(|s| {
                s.set_searchable_fields(vec!["text".to_owned(), "ignored".to_owned()]);
            })
            .unwrap();
    }
    assert_same_results(&by_word, &by_position);

    for index in [&by_word, &by_position] {
        index.update_settings(|s| s.reset_searchable_fields()).unwrap();
    }
    assert_same_results(&by_word, &by_position);
}

#[test]
fn phrase_pairs_must_share_one_occurrence() {
    use meili_snap::snapshot;

    for precision in [ProximityPrecision::ByWord, ProximityPrecision::ByPosition] {
        let index = create_empty_index(precision);
        index.update_settings(|s| s.set_stop_words(["the".to_owned()].into())).unwrap();
        index
            .add_documents(documents!([
                { "id": 0, "title": "red red blue red orange", "ignored": "red red orange" },
                { "id": 1, "title": "red red orange" },
                { "id": 2, "title": "red blue red orange blue orange" },
                { "id": 3, "title": "red blue red blue orange" },
                { "id": 4, "title": "red blue red orange", "text": "blue orange" },
                { "id": 5, "title": "red the blue orange" },
                { "id": 6, "title": "red orange blue", "text": "red blue orange" }
            ]))
            .unwrap();
        let txn = index.read_txn().unwrap();
        let fields = index.fields_ids_map(&txn).unwrap();
        let hits = |query: &str, title_only: bool| {
            let title = ["title".to_owned()];
            let mut search = index.search(&txn, &fields);
            search.query(query);
            if title_only {
                search.searchable_attributes(&title);
            }
            let mut ids = search.execute().unwrap().documents_ids;
            ids.sort_unstable();
            format!("{ids:?}")
        };
        snapshot!(hits(r#""red red red""#, false), @"[]");
        snapshot!(hits(r#""red red orange""#, false), @"[1]");
        snapshot!(hits(r#"red -"red red orange""#, false), @"[0, 2, 3, 4, 5, 6]");
        snapshot!(hits(r#""red blue orange""#, false), @"[3, 6]");
        snapshot!(hits(r#""red blue orange""#, true), @"[3]");
        snapshot!(hits(r#""red blue""#, true), @"[0, 2, 3, 4]");
        snapshot!(hits(r#""red the blue orange""#, false), @"[2, 3, 5, 6]");
    }
}
