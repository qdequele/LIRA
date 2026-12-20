/*!
This module tests the `None` proximity precision.

The index stores neither the word pairs nor the positions of the words. A search
gives the results of a `ByWord` index whose ranking rules do not have `proximity`,
except for split words, which are not derived, and phrases of two words or more,
which are refused.
*/

use meili_snap::snapshot;

use crate::index::tests::TempIndex;
use crate::proximity::ProximityPrecision;
use crate::score_details::ScoringStrategy;
use crate::{Criterion, SearchResult, TermsMatchingStrategy};

/// Queries without phrases of two words and without a word that the index has split.
const QUERIES: &[&str] = &[
    "red apple pie",
    "pie apple",
    "the best summer",
    "tasty re",
    "green ap",
    "best win",
    "winter apple",
    "\"apple\" red",
    "applle pie",
    "-red apple",
];

fn search(
    index: &TempIndex,
    query: &str,
    strategy: TermsMatchingStrategy,
) -> crate::Result<String> {
    let txn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&txn).unwrap();
    let mut s = index.search(&txn, &fields_ids_map);
    s.terms_matching_strategy(strategy);
    s.scoring_strategy(ScoringStrategy::Detailed);
    s.limit(100);
    s.query(query);
    let SearchResult { documents_ids, document_scores, .. } = s.execute()?;
    Ok(format!("{documents_ids:?} {document_scores:?}"))
}

fn search_all(index: &TempIndex) -> Vec<String> {
    let mut results = Vec::new();
    for query in QUERIES {
        for strategy in [TermsMatchingStrategy::All, TermsMatchingStrategy::Last] {
            let result = search(index, query, strategy).unwrap();
            results.push(format!("{query:?} {strategy:?}: {result}"));
        }
    }
    results
}

fn assert_same_results(expected: &TempIndex, index: &TempIndex) {
    for (expected, got) in search_all(expected).iter().zip(&search_all(index)) {
        assert_eq!(expected, got);
    }
}

fn pairs_count(index: &TempIndex) -> u64 {
    let rtxn = index.read_txn().unwrap();
    index.word_pair_proximity_docids.len(&rtxn).unwrap()
}

fn positions_count(index: &TempIndex) -> u64 {
    let rtxn = index.read_txn().unwrap();
    index.docid_word_positions.len(&rtxn).unwrap()
}

fn create_index(precision: ProximityPrecision, criteria: Vec<Criterion>) -> TempIndex {
    let index = TempIndex::new();
    index
        .update_settings(|s| {
            s.set_primary_key("id".to_owned());
            s.set_searchable_fields(vec!["title".to_owned(), "text".to_owned(), "tags".to_owned()]);
            s.set_criteria(criteria.clone());
            s.set_proximity_precision(precision);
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
            { "id": 6, "title": "sunflower", "text": "a big sunflower", "tags": [] },
        ]))
        .unwrap();
    index
}

fn with_proximity() -> Vec<Criterion> {
    vec![
        Criterion::Words,
        Criterion::Typo,
        Criterion::Proximity,
        Criterion::Attribute,
        Criterion::Exactness,
    ]
}

fn without_proximity() -> Vec<Criterion> {
    vec![Criterion::Words, Criterion::Typo, Criterion::Attribute, Criterion::Exactness]
}

/// The proximity ranking rule is skipped: the results are those of an index without it.
#[test]
fn ranks_as_without_the_proximity_rule() {
    let expected = create_index(ProximityPrecision::ByWord, without_proximity());
    let index = create_index(ProximityPrecision::None, with_proximity());
    assert_eq!(pairs_count(&index), 0);
    assert_eq!(positions_count(&index), 0);
    assert_same_results(&expected, &index);
}

#[test]
fn skip_only_synonyms_that_require_proximity() {
    let index = create_index(ProximityPrecision::None, with_proximity());
    let set = |synonyms: std::collections::BTreeMap<String, Vec<String>>| {
        index.update_settings(|s| s.set_synonyms(synonyms.clone())).unwrap()
    };
    let results = |query| search(&index, query, TermsMatchingStrategy::All).unwrap();
    let literal = results("pie");
    set(std::collections::BTreeMap::from([("pie".to_owned(), vec!["winter".to_owned()])]));
    let expanded = results("pie");
    assert_ne!(expanded, literal);
    let phrase_key = results("apple pie");

    set(std::collections::BTreeMap::from([
        ("pie".to_owned(), vec!["red apple".to_owned(), "winter".to_owned()]),
        ("apple pie".to_owned(), vec!["green apple".to_owned()]),
    ]));
    assert_eq!(results("pie"), expanded);
    assert_eq!(results("apple pie"), phrase_key);
}

/// A phrase of two words or more needs the proximity of the words: it is refused.
/// A phrase of one word, once its stop words are removed, is the word itself.
#[test]
fn phrases() {
    let index = create_index(ProximityPrecision::None, with_proximity());
    let error = search(&index, "\"red apple\" pie", TermsMatchingStrategy::Last).unwrap_err();
    snapshot!(error, @"Phrase search needs the proximity of the words, and this index does not store it: its `proximityPrecision` is `none`. Search the words without quotes, or set `proximityPrecision` to `byWord`, `byAttribute` or `byPosition`.");
    let error = search(&index, "pie -\"red apple\"", TermsMatchingStrategy::Last).unwrap_err();
    assert!(matches!(error, crate::Error::UserError(crate::UserError::PhraseWithoutProximity)));

    // Unsupported quoted queries are invalid even if a term has no postings
    // or the matching strategy could drop the phrase.
    for query in [r#""red absentword""#, r#"pie -"red absentword""#, r#"pie "red absentword""#] {
        let error = search(&index, query, TermsMatchingStrategy::Last).unwrap_err();
        assert!(matches!(error, crate::Error::UserError(crate::UserError::PhraseWithoutProximity)));
    }

    let docids = |query| {
        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();
        let mut s = index.search(&txn, &fields_ids_map);
        s.query(query);
        format!("{:?}", s.execute().unwrap().documents_ids)
    };
    snapshot!(docids("\"apple\""), @"[1, 0, 2, 5, 3]");
    snapshot!(docids("apple"), @"[1, 0, 2, 5, 3]");
    index.update_settings(|s| s.set_stop_words(["the".to_owned()].into())).unwrap();
    snapshot!(docids("\"the winter\""), @"[3]");
    snapshot!(docids("winter"), @"[3]");
}

/// Split words are found with the word pairs: a word is not split.
/// Word concatenation reads the word databases only: it still works.
#[test]
fn split_words_and_concatenation() {
    let by_word = create_index(ProximityPrecision::ByWord, with_proximity());
    let index = create_index(ProximityPrecision::None, with_proximity());

    let docids = |index: &TempIndex, query| {
        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();
        let mut s = index.search(&txn, &fields_ids_map);
        s.query(query);
        let mut docids = s.execute().unwrap().documents_ids;
        docids.sort_unstable();
        docids
    };

    // "sunflower" is split into "sun flower" by the `byWord` index only.
    snapshot!(format!("{:?}", docids(&by_word, "sunflower")), @"[4, 6]");
    snapshot!(format!("{:?}", docids(&index, "sunflower")), @"[6]");
    // "sun flower" is concatenated into "sunflower" by both.
    snapshot!(format!("{:?}", docids(&by_word, "sun flower")), @"[4, 6]");
    snapshot!(format!("{:?}", docids(&index, "sun flower")), @"[4, 6]");
}

/// Settings changes to and from `None` clear and build the word pairs and the positions.
#[test]
fn switching_the_precision() {
    let by_word = create_index(ProximityPrecision::ByWord, with_proximity());
    let expected = create_index(ProximityPrecision::ByWord, without_proximity());
    let index = create_index(ProximityPrecision::ByWord, with_proximity());
    let pairs = pairs_count(&by_word);
    assert!(pairs > 10, "{pairs}");

    let set = |precision| index.update_settings(|s| s.set_proximity_precision(precision)).unwrap();

    set(ProximityPrecision::None);
    assert_eq!(pairs_count(&index), 0);
    assert_same_results(&expected, &index);

    set(ProximityPrecision::ByWord);
    assert_eq!(pairs_count(&index), pairs);
    assert_same_results(&by_word, &index);

    set(ProximityPrecision::ByPosition);
    set(ProximityPrecision::None);
    assert_eq!(positions_count(&index), 0);
    assert_same_results(&expected, &index);

    set(ProximityPrecision::ByPosition);
    assert_eq!(positions_count(&index), 7);
    assert_eq!(pairs_count(&index), 0);

    set(ProximityPrecision::ByAttribute);
    set(ProximityPrecision::None);
    set(ProximityPrecision::ByWord);
    assert_eq!(pairs_count(&index), pairs);
    assert_same_results(&by_word, &index);
}
