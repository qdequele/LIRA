//! Tests of the equality-only facets: the launch options that skip the number facet levels
//! (`equality_only_number_levels`) and the per-document facet values
//! (`equality_only_facet_values`) of the fields faceted only for equality filters.
//!
//! Each test fills one index with the options off and one with the options on, and checks that
//! filters, facet distributions and `distinct` give the same results on both.

use std::collections::{BTreeMap, HashSet};

use big_s::S;
use indexmap::IndexMap;
use meili_snap::snapshot;
use roaring::RoaringBitmap;
use zerodb_typed::types::{Bytes, DecodeIgnore};

use crate::attribute_patterns::AttributePatterns;
use crate::codec::facet::FacetGroupKeyCodec;
use crate::codec::BytesRefCodec;
use crate::documents::mmap_from_objects;
use crate::filterable_attributes_rules::{
    FilterFeatures, FilterableAttributesFeatures, FilterableAttributesPatterns,
};
use crate::index::tests::TempIndex;
use crate::progress::Progress;
use crate::search::facet::get_highest_level;
use crate::{
    FacetDistribution, Filter, FilterableAttributesRule, Index, IndexFilter, OrderBy,
    TermsMatchingStrategy,
};

const EQUALITY_ONLY: &[&str] = &["colour", "size", "price", "tags.name", "flag"];

fn equality_only_rule(fields: &[&str]) -> FilterableAttributesRule {
    FilterableAttributesRule::Pattern(FilterableAttributesPatterns {
        attribute_patterns: AttributePatterns::from(
            fields.iter().map(|f| f.to_string()).collect::<Vec<_>>(),
        ),
        features: FilterableAttributesFeatures {
            facet_search: false,
            filter: FilterFeatures { equality: true, comparison: false },
        },
    })
}

fn documents(range: std::ops::Range<u32>) -> Vec<crate::Object> {
    let colours = ["Red", "BLUE", "Café", "Green"];
    let tags = ["Alpha", "Beta", "Gamma"];
    range
        .map(|i| {
            serde_json::json!({
                "id": i,
                "title": format!("document {i}"),
                "colour": colours[i as usize % colours.len()],
                "size": i % 40,
                "price": (i % 25) as f64 + 0.5,
                "tags": [{ "name": tags[i as usize % tags.len()] }, { "name": "Common" }],
                "flag": i % 2 == 0,
                "rank": i,
            })
            .as_object()
            .unwrap()
            .clone()
        })
        .collect()
}

/// An index whose fields `colour`, `size`, `price`, `tags.name` and `flag` are faceted only for
/// equality filters, and `rank` is sortable.
fn new_index(options_on: bool) -> TempIndex {
    let mut index = TempIndex::new_with_map_size(4096 * 10_000);
    index.indexer_config.equality_only_number_levels = options_on;
    index.indexer_config.equality_only_facet_values = options_on;
    index
        .update_settings(|settings| {
            settings.set_filterable_fields(vec![equality_only_rule(EQUALITY_ONLY)]);
            settings.set_sortable_fields(HashSet::from([S("rank")]));
        })
        .unwrap();
    let docs = documents(0..300);
    index.add_documents(mmap_from_objects(docs)).unwrap();
    index
}

/// The number of per-document facet values and the highest facet level of each field.
fn facet_databases(index: &Index) -> BTreeMap<String, (usize, usize, u8, u8)> {
    let rtxn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&rtxn).unwrap();
    let count = |db: zerodb_typed::Database<Bytes, DecodeIgnore>, fid: u16| {
        db.prefix_iter(&rtxn, &fid.to_be_bytes()).unwrap().count()
    };
    fields_ids_map
        .iter()
        .map(|(fid, name)| {
            let strings = count(index.field_id_docid_facet_strings.remap_types(), fid);
            let numbers = count(index.field_id_docid_facet_f64s.remap_types(), fid);
            let string_level = get_highest_level(
                &rtxn,
                index.facet_id_string_docids.remap_key_type::<FacetGroupKeyCodec<BytesRefCodec>>(),
                fid,
            )
            .unwrap();
            let number_level = get_highest_level(
                &rtxn,
                index.facet_id_f64_docids.remap_key_type::<FacetGroupKeyCodec<BytesRefCodec>>(),
                fid,
            )
            .unwrap();
            (name.to_string(), (strings, numbers, string_level, number_level))
        })
        .collect()
}

fn format_databases(index: &Index) -> String {
    let mut out = String::from("field: docid strings, docid numbers, string level, number level\n");
    for (name, (strings, numbers, string_level, number_level)) in facet_databases(index) {
        out.push_str(&format!("{name}: {strings}, {numbers}, {string_level}, {number_level}\n"));
    }
    out
}

const FILTERS: &[&str] = &[
    "colour = red",
    "colour = \"CAFÉ\"",
    "colour != blue",
    "NOT colour = green",
    "colour IN [red, blue]",
    "size = 7",
    "size != 7",
    "size IN [1, 2, 39]",
    "NOT size IN [1, 2]",
    "price = 3.5",
    "tags.name = alpha",
    "tags.name = common AND NOT tags.name = beta",
    "flag = true",
    "colour EXISTS",
    "NOT size EXISTS",
    "colour IS EMPTY",
    "colour IS NULL",
];

fn filter_results(index: &Index) -> Vec<RoaringBitmap> {
    let rtxn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&rtxn).unwrap();
    FILTERS
        .iter()
        .map(|filter| {
            let filter = Filter::from_str(filter).unwrap().unwrap();
            IndexFilter::from(filter).evaluate(&rtxn, index, &fields_ids_map).unwrap()
        })
        .collect()
}

type Distribution = BTreeMap<String, IndexMap<String, u64>>;

/// The facet distributions of the equality-only fields, for each order and for no candidates,
/// few candidates (the linear scan) and many candidates.
fn distributions(index: &Index) -> Vec<Distribution> {
    let rtxn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&rtxn).unwrap();
    let progress = Progress::quiet();
    let few: RoaringBitmap = (0..300).step_by(7).collect();
    let all: RoaringBitmap = (0..300).collect();
    let mut out = Vec::new();
    for order_by in [OrderBy::Lexicographic, OrderBy::Count, OrderBy::SampledCount] {
        for candidates in [None, Some(&few), Some(&all)] {
            let mut distribution = FacetDistribution::new(&rtxn, index, &fields_ids_map);
            distribution
                .facets(EQUALITY_ONLY.iter().map(|field| (*field, order_by)))
                .max_values_per_facet(1000);
            if let Some(candidates) = candidates {
                distribution.candidates(candidates.clone());
            }
            out.push(distribution.execute(&progress).unwrap());
        }
    }
    out
}

/// The hits of a placeholder search with a search-time `distinct` on each field.
fn distinct_results(index: &TempIndex) -> Vec<(String, Vec<u32>)> {
    let rtxn = index.read_txn().unwrap();
    let fields_ids_map = index.fields_ids_map(&rtxn).unwrap();
    ["colour", "size", "tags.name", "flag"]
        .into_iter()
        .map(|field| {
            let mut search = index.search(&rtxn, &fields_ids_map);
            search.distinct(field.to_string());
            search.terms_matching_strategy(TermsMatchingStrategy::default());
            search.limit(100);
            let result = search.execute().unwrap();
            (field.to_string(), result.documents_ids)
        })
        .collect()
}

#[test]
fn equality_only_fields_skip_values_and_number_levels() {
    let off = new_index(false);
    let on = new_index(true);

    // `size` and `price` lose their number levels, every equality-only field its
    // per-document values; `rank`, sortable, keeps both.
    snapshot!(format_databases(&off), @r"
        field: docid strings, docid numbers, string level, number level
        colour: 300, 0, 0, 0
        flag: 300, 0, 0, 0
        id: 0, 0, 0, 0
        price: 0, 300, 0, 1
        rank: 0, 300, 0, 1
        size: 0, 300, 0, 1
        tags: 0, 0, 0, 0
        tags.name: 600, 0, 0, 0
        title: 0, 0, 0, 0

        ");
    snapshot!(format_databases(&on), @r"
        field: docid strings, docid numbers, string level, number level
        colour: 0, 0, 0, 0
        flag: 0, 0, 0, 0
        id: 0, 0, 0, 0
        price: 0, 0, 0, 0
        rank: 0, 300, 0, 3
        size: 0, 0, 0, 0
        tags: 0, 0, 0, 0
        tags.name: 0, 0, 0, 0
        title: 0, 0, 0, 0

        ");

    assert!(!off.equality_only_facet_values(&off.read_txn().unwrap()).unwrap());
    assert!(on.equality_only_facet_values(&on.read_txn().unwrap()).unwrap());

    assert_eq!(filter_results(&off), filter_results(&on));
    assert_eq!(distributions(&off), distributions(&on));
    assert_eq!(distinct_results(&off), distinct_results(&on));

    // The original strings come back, not the normalized ones.
    let distribution = &distributions(&on)[0];
    snapshot!(format!("{:?}", distribution["colour"]), @"{\"BLUE\": 75, \"Café\": 75, \"Green\": 75, \"Red\": 75}");
    snapshot!(format!("{:?}", distribution["tags.name"]), @"{\"Alpha\": 100, \"Beta\": 100, \"Common\": 300, \"Gamma\": 100}");
}

#[test]
fn equality_only_fields_after_updates_and_deletions() {
    let off = new_index(false);
    let on = new_index(true);
    for index in [&off, &on] {
        // Update some documents, add others, and delete a few.
        let docs: Vec<_> = documents(250..350)
            .into_iter()
            .map(|mut doc| {
                doc.insert(S("colour"), serde_json::json!("Purple"));
                doc
            })
            .collect();
        index.add_documents(mmap_from_objects(docs)).unwrap();
        index.delete_documents((0..300).step_by(11).map(|i| i.to_string()).collect());
    }

    snapshot!(format_databases(&on), @r"
        field: docid strings, docid numbers, string level, number level
        colour: 0, 0, 0, 0
        flag: 0, 0, 0, 0
        id: 0, 0, 0, 0
        price: 0, 0, 0, 0
        rank: 0, 322, 0, 3
        size: 0, 0, 0, 0
        tags: 0, 0, 0, 0
        tags.name: 0, 0, 0, 0
        title: 0, 0, 0, 0

        ");
    assert_eq!(filter_results(&off), filter_results(&on));
    assert_eq!(distributions(&off), distributions(&on));
    assert_eq!(distinct_results(&off), distinct_results(&on));
}

#[test]
fn settings_changes_build_and_clear_values_and_levels() {
    let off = new_index(false);
    let on = new_index(true);

    // `size` becomes comparable and `colour` the distinct attribute: both need their
    // per-document values back, and `size` its levels.
    for index in [&off, &on] {
        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![
                    equality_only_rule(&["colour", "price", "tags.name", "flag"]),
                    FilterableAttributesRule::Pattern(FilterableAttributesPatterns {
                        attribute_patterns: AttributePatterns::from(vec![S("size")]),
                        features: FilterableAttributesFeatures {
                            facet_search: false,
                            filter: FilterFeatures { equality: true, comparison: true },
                        },
                    }),
                ]);
                settings.set_distinct_field(S("colour"));
            })
            .unwrap();
    }
    snapshot!(format_databases(&on), @r"
        field: docid strings, docid numbers, string level, number level
        colour: 300, 0, 0, 0
        flag: 0, 0, 0, 0
        id: 0, 0, 0, 0
        price: 0, 0, 0, 0
        rank: 0, 300, 0, 3
        size: 0, 300, 0, 1
        tags: 0, 0, 0, 0
        tags.name: 0, 0, 0, 0
        title: 0, 0, 0, 0

        ");
    let size = |index: &Index| facet_databases(index)["size"];
    assert_eq!(size(&off), size(&on));
    let colour = |index: &Index| facet_databases(index)["colour"].0;
    assert_eq!(colour(&off), colour(&on));
    assert_eq!(filter_results(&off), filter_results(&on));
    assert_eq!(distributions(&off), distributions(&on));

    // Back to the equality-only fields: the values and the levels are removed again.
    for index in [&off, &on] {
        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![equality_only_rule(EQUALITY_ONLY)]);
                settings.reset_distinct_field();
            })
            .unwrap();
    }
    snapshot!(format_databases(&on), @r"
        field: docid strings, docid numbers, string level, number level
        colour: 0, 0, 0, 0
        flag: 0, 0, 0, 0
        id: 0, 0, 0, 0
        price: 0, 0, 0, 0
        rank: 0, 300, 0, 4
        size: 0, 0, 0, 0
        tags: 0, 0, 0, 0
        tags.name: 0, 0, 0, 0
        title: 0, 0, 0, 0

        ");
    assert_eq!(filter_results(&off), filter_results(&on));
    assert_eq!(distributions(&off), distributions(&on));
    assert_eq!(distinct_results(&off), distinct_results(&on));
}

#[test]
fn an_index_keeps_its_mode() {
    // Filled with the options on, then indexed with them off: it stays in the
    // equality-only mode, so new documents get no per-document values either.
    let mut on = new_index(true);
    on.indexer_config.equality_only_facet_values = false;
    let docs = documents(300..320);
    on.add_documents(mmap_from_objects(docs)).unwrap();
    assert!(on.equality_only_facet_values(&on.read_txn().unwrap()).unwrap());
    assert_eq!(facet_databases(&on)["colour"].0, 0);

    // Filled with the options off, then indexed with them on: it stays out of the mode.
    let mut off = new_index(false);
    off.indexer_config.equality_only_facet_values = true;
    let docs = documents(300..320);
    off.add_documents(mmap_from_objects(docs)).unwrap();
    assert!(!off.equality_only_facet_values(&off.read_txn().unwrap()).unwrap());
    assert_eq!(facet_databases(&off)["colour"].0, 320);

    assert_eq!(filter_results(&off), filter_results(&on));
    assert_eq!(distributions(&off), distributions(&on));
    assert_eq!(distinct_results(&off), distinct_results(&on));

    // The number levels follow the launch option: turned on later, the levels that an
    // equality-only field had are removed at the next indexing of the field.
    off.indexer_config.equality_only_number_levels = true;
    let docs = documents(320..330);
    off.add_documents(mmap_from_objects(docs)).unwrap();
    assert_eq!(facet_databases(&off)["size"].3, 0);
}
