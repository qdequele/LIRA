/*!
This module tests the `WhenNeeded` word position index.

The index builds `word_position_docids` and `word_prefix_position_docids` only when
a ranking rule reads them: `attribute`, `wordPosition` or `exactness`. When they are
built, they are the databases of an index that always builds them; a search gives the
same results either way.
*/

use meili_snap::snapshot;

use crate::index::tests::TempIndex;
use crate::score_details::ScoringStrategy;
use crate::word_position_enabled::WordPositionIndex;
use crate::{Criterion, SearchResult, TermsMatchingStrategy};

const QUERIES: &[&str] = &[
    "red apple pie",
    "pie apple",
    "the best summer",
    "tasty re",
    "green ap",
    "best win",
    "aple",
    "\"red apple\"",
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

fn assert_same_results(expected: &TempIndex, index: &TempIndex) {
    for (expected, got) in search_all(expected).iter().zip(&search_all(index)) {
        assert_eq!(expected, got);
    }
}

/// The entries of `word_position_docids` and `word_prefix_position_docids`.
fn position_databases(index: &TempIndex) -> [Vec<(String, u16, Vec<u32>)>; 2] {
    let rtxn = index.read_txn().unwrap();
    [index.word_position_docids, index.word_prefix_position_docids].map(|db| {
        db.iter(&rtxn)
            .unwrap()
            .map(|entry| {
                let ((word, position), docids) = entry.unwrap();
                (word.to_owned(), position, docids.into_iter().collect())
            })
            .collect()
    })
}

fn is_empty(index: &TempIndex) -> bool {
    position_databases(index).iter().all(Vec::is_empty)
}

fn create_index(mode: WordPositionIndex, criteria: Vec<Criterion>) -> TempIndex {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned(), "text".to_owned(), "tags".to_owned()]);
            s.set_criteria(criteria.clone());
            s.set_word_position_index(mode);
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

/// The default ranking rules without the three that read the word positions.
fn rules_without_positions() -> Vec<Criterion> {
    vec![
        Criterion::Words,
        Criterion::Typo,
        Criterion::Proximity,
        Criterion::AttributeRank,
        Criterion::Sort,
    ]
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

/// The rules that read the word positions.
#[test]
fn built_when_a_rule_reads_them() {
    use WordPositionIndex::WhenNeeded;

    assert!(is_empty(&create_index(WhenNeeded, rules_without_positions())));
    assert!(is_empty(&create_index(WhenNeeded, vec![Criterion::Words])));
    for rule in [Criterion::Attribute, Criterion::WordPosition, Criterion::Exactness] {
        let index = create_index(WhenNeeded, vec![Criterion::Words, rule]);
        assert!(!is_empty(&index));
    }

    // A disabled word position is never built.
    let index = create_index(WhenNeeded, default_criteria());
    index.update_settings(|s| s.set_word_position(false)).unwrap();
    assert!(is_empty(&index));
    index.update_settings(|s| s.set_word_position(true)).unwrap();
    assert!(!is_empty(&index));
}

/// Without the databases the search gives the same results, on the document path.
#[test]
fn same_results_without_them() {
    let always = create_index(WordPositionIndex::Always, rules_without_positions());
    let index = create_index(WordPositionIndex::WhenNeeded, rules_without_positions());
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
    let always = create_index(WordPositionIndex::Always, default_criteria());
    let index = create_index(WordPositionIndex::WhenNeeded, rules_without_positions());
    add_prefixed_words(&always);
    add_prefixed_words(&index);
    assert!(is_empty(&index));
    assert!(!position_databases(&always)[1].is_empty(), "no word prefixes");

    index.update_settings(|s| s.set_criteria(default_criteria())).unwrap();
    assert_eq!(position_databases(&always), position_databases(&index));
    assert_same_results(&always, &index);

    index.update_settings(|s| s.set_criteria(rules_without_positions())).unwrap();
    assert!(is_empty(&index));

    for rule in [Criterion::WordPosition, Criterion::Exactness] {
        index.update_settings(|s| s.set_criteria(vec![Criterion::Words, rule.clone()])).unwrap();
        assert_eq!(position_databases(&always), position_databases(&index), "{rule}");
        index.update_settings(|s| s.set_criteria(rules_without_positions())).unwrap();
        assert!(is_empty(&index));
    }

    index.update_settings(|s| s.set_word_position_index(WordPositionIndex::Always)).unwrap();
    assert_eq!(position_databases(&always), position_databases(&index));

    index.update_settings(|s| s.reset_word_position_index()).unwrap();
    assert_eq!(position_databases(&always), position_databases(&index));
    index.update_settings(|s| s.set_word_position_index(WordPositionIndex::WhenNeeded)).unwrap();
    assert!(is_empty(&index));

    // The searchable fields change while the databases are not needed.
    for index in [&always, &index] {
        index.update_settings(|s| s.set_searchable_fields(vec!["text".to_owned()])).unwrap();
    }
    assert!(is_empty(&index));
    index.update_settings(|s| s.set_criteria(default_criteria())).unwrap();
    assert_eq!(position_databases(&always), position_databases(&index));
    assert_same_results(&always, &index);
}

/// Disabling then enabling the word position builds the databases again, word prefixes
/// included, with either mode.
#[test]
fn word_position_enabled_again() {
    let expected = create_index(WordPositionIndex::Always, default_criteria());
    add_prefixed_words(&expected);
    for mode in [WordPositionIndex::Always, WordPositionIndex::WhenNeeded] {
        let index = create_index(mode, default_criteria());
        add_prefixed_words(&index);
        index.update_settings(|s| s.set_word_position(false)).unwrap();
        assert!(is_empty(&index), "{mode:?}");
        index.update_settings(|s| s.set_word_position(true)).unwrap();
        assert_eq!(position_databases(&expected), position_databases(&index), "{mode:?}");
    }
}

/// The mode is stored in the `wordPosition` value only when it is `whenNeeded`, so that the
/// value of an index that does not use it reads as before.
#[test]
fn stored_value() {
    let stored = |index: &TempIndex| {
        let rtxn = index.read_txn().unwrap();
        serde_json::to_string(&index.word_position(&rtxn).unwrap()).unwrap()
    };
    let index = create_index(WordPositionIndex::Always, default_criteria());
    snapshot!(stored(&index), @r#"{"enabled":true}"#);
    index.update_settings(|s| s.set_word_position_index(WordPositionIndex::WhenNeeded)).unwrap();
    snapshot!(stored(&index), @r#"{"enabled":true,"index":"whenNeeded"}"#);
    let value: crate::word_position_enabled::WordPosition =
        serde_json::from_str(r#"{"enabled":false}"#).unwrap();
    snapshot!(format!("{value:?}"), @"WordPosition { enabled: false, index: Always }");
}
