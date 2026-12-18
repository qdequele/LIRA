pub mod attribute_fid;
pub mod cutoff;
pub mod distinct;
pub mod exactness;
pub mod geo_sort;
pub mod integration;
#[cfg(feature = "all-tokenizations")]
#[cfg(not(feature = "chinese-pinyin"))]
pub mod language;
pub mod ngram_split_words;
pub mod proximity;
pub mod proximity_by_position;
pub mod proximity_none;
pub mod proximity_typo;
pub mod sort;
pub mod stemming;
pub mod stop_words;
pub mod typo;
pub mod typo_proximity;
pub mod word_attribute_index;
pub mod word_position;
pub mod word_position_index;
pub mod words_tms;

fn collect_field_values(
    index: &crate::Index,
    txn: &zerodb_typed::RoTxn<'_>,
    fid: &str,
    docids: &[u32],
) -> Vec<String> {
    let mut values = vec![];
    let fid = index.fields_ids_map(txn).unwrap().id(fid).unwrap();
    for doc in index.documents(txn, docids.iter().copied()).unwrap() {
        if let Some(v) = doc.1.get(fid) {
            let v: serde_json::Value = serde_json::from_slice(v).unwrap();
            let v = v.to_string();
            values.push(v);
        } else {
            values.push("__does_not_exist__".to_owned());
        }
    }
    values
}

#[test]
fn expanded_prefix_uses_only_requested_fields_positions_and_candidates() {
    use crate::index::tests::TempIndex;
    use crate::score_details::ScoringStrategy;
    use meili_snap::snapshot;
    use roaring::RoaringBitmap;

    let mut index = TempIndex::new();
    index.indexer_config.ordered_document_writes = true;
    index
        .update_settings(|s| {
            s.set_searchable_fields(vec!["name".into(), "summary".into()]);
        })
        .unwrap();
    // Enough different words for a grouped scan, fewer than the threshold
    // for an indexed prefix. Positions and fields differ between the words.
    index
        .add_documents(documents!([
            {"id": 0, "name": "pie"},
            {"id": 1, "summary": "fresh pineapple"},
            {"id": 2, "name": "yellow pineapple"},
            {"id": 3, "name": "pine"},
            {"id": 4, "name": "new milk pitcher"},
            {"id": 5, "summary": "pizza"},
            {"id": 6, "name": "pillar"},
            {"id": 7, "summary": "pink"},
            {"id": 8, "name": "pirate"},
            {"id": 9, "summary": "piano"},
            {"id": 10, "name": "pi"},
            {"id": 11, "name": "pumpkin"}
        ]))
        .unwrap();
    let txn = index.read_txn().unwrap();
    let fields = index.fields_ids_map(&txn).unwrap();
    let mask: RoaringBitmap = (0..12).filter(|id| *id != 8).collect();
    let run = |attrs: &[String]| {
        let mut search = index.search(&txn, &fields);
        if !attrs.is_empty() {
            search.searchable_attributes(attrs);
        }
        let r = search
            .candidates(&mask)
            .query("pi")
            .scoring_strategy(ScoringStrategy::Detailed)
            .execute()
            .unwrap();
        (r.candidates.iter().collect::<Vec<_>>(), r.documents_ids)
    };
    snapshot!(format!("{:?}",run(&[])), @"([0, 1, 2, 3, 4, 5, 6, 7, 9, 10], [10, 0, 3, 6, 2, 4, 5, 7, 9, 1])");
    snapshot!(format!("{:?}",run(&["summary".into()])), @"([1, 5, 7, 9], [5, 7, 9, 1])");
    snapshot!(format!("{:?}",run(&["name".into()])), @"([0, 2, 3, 4, 6, 10], [10, 0, 3, 6, 2, 4])");
}

#[test]
fn tied_prefix_buckets_and_cached_phrases_respect_candidate_masks() {
    use crate::index::tests::TempIndex;
    use crate::score_details::ScoringStrategy;
    use crate::{Filter, FilterableAttributesRule, TermsMatchingStrategy};
    use meili_snap::snapshot;
    use roaring::RoaringBitmap;

    let mut index = TempIndex::new();
    index.indexer_config.ordered_document_writes = true;
    index
        .update_settings(|s| {
            s.set_searchable_fields(vec!["text".into()]);
            s.set_filterable_fields(vec![FilterableAttributesRule::Field("visible".into())]);
        })
        .unwrap();
    index
        .add_documents(documents!([
            {"id":0,"text":"blue apple","visible":0},
            {"id":1,"text":"blue apple","visible":1},
            {"id":2,"text":"blue apricot","visible":1},
            {"id":3,"text":"blue apple","visible":1},
            {"id":4,"text":"green apple","visible":1},
            {"id":5,"text":"blue apple","visible":1}
        ]))
        .unwrap();
    let txn = index.read_txn().unwrap();
    let fields = index.fields_ids_map(&txn).unwrap();
    let mask: RoaringBitmap = [0, 1, 2, 3, 4].into_iter().collect();
    let run = |query: &str, offset, limit| {
        let r = index
            .search(&txn, &fields)
            .candidates(&mask)
            .filter(Filter::from_str("visible >= 1").unwrap().map(Into::into))
            .terms_matching_strategy(TermsMatchingStrategy::All)
            .scoring_strategy(ScoringStrategy::Detailed)
            .query(query)
            .offset(offset)
            .limit(limit)
            .execute()
            .unwrap();
        (r.candidates.iter().collect::<Vec<_>>(), r.documents_ids, r.document_scores.len())
    };
    snapshot!(format!("{:?}",run("bl",1,1)), @"([1, 2, 3], [2], 1)");
    snapshot!(format!("{:?}",run("blue ap",0,10)), @"([1, 2, 3], [1, 2, 3], 3)");
    snapshot!(format!("{:?}",run(r#""blue apple""#,0,10)), @"([1, 3], [1, 3], 2)");
}
