pub use facet_sort_ascending::ascending_facet_sort;
pub use facet_sort_descending::descending_facet_sort;
use roaring::RoaringBitmap;
use zerodb_typed::types::{Bytes, DecodeIgnore};
use zerodb_typed::BytesDecode;
use zerodb_typed::TxnRead;

pub use self::facet_distribution::{FacetDistribution, OrderBy, DEFAULT_VALUES_PER_FACET};
pub use self::filter::{
    serialize_index_filter_to_filter_string, value_bounds, BadGeoError, Filter, IndexFilter,
    SHARD_FIELD,
};
pub use self::search::{FacetValueHit, SearchForFacetValues};
use crate::codec::facet::{FacetGroupKeyCodec, OrderedF64Codec};
use crate::codec::BytesRefCodec;
use crate::fields_ids_map::metadata::MetadataBuilder;
use crate::update::new::document::DocumentFromDb;
use crate::update::new::{extract_document_facets, truncate_str};
use crate::{is_faceted_by, DocumentId, FieldsIdsMap, Index, PatternMatch, Result};

/// The facet values of one field of one document, read from the document itself.
///
/// The fields faceted only for equality filters have no per-document facet values in an
/// index in the equality-only mode (see `Index::equality_only_facet_values`).
#[derive(Debug, Default)]
pub(crate) struct DocumentFacetValues {
    /// The normalized and truncated strings, as in the keys of `facet_id_string_docids`,
    /// each with its original value.
    pub strings: Vec<(String, String)>,
    pub numbers: Vec<f64>,
}

/// Reads the facet values of the field `field_name` in the document `docid`, as the facet
/// extractor finds them: the strings, booleans and numbers of the field, in nested objects
/// and arrays too.
pub(crate) fn facet_values_from_document(
    index: &Index,
    rtxn: &impl TxnRead,
    fields_ids_map: &FieldsIdsMap,
    field_name: &str,
    docid: DocumentId,
) -> Result<DocumentFacetValues> {
    let mut values = DocumentFacetValues::default();
    let doc_alloc = bumpalo::Bump::new();
    let Some(document) = DocumentFromDb::new(docid, rtxn, index, fields_ids_map, &doc_alloc)?
    else {
        return Ok(values);
    };

    let metadata = MetadataBuilder::empty().metadata_for_field(field_name);
    extract_document_facets(
        document,
        |name| {
            if name == field_name {
                PatternMatch::Match
            } else if is_faceted_by(field_name, name) {
                PatternMatch::Parent
            } else {
                PatternMatch::NoMatch
            }
        },
        &mut |_name| Ok((0, metadata)),
        &mut |_fid, _meta, _depth, value| {
            match value {
                serde_json::Value::Number(number) => {
                    if let Some(number) = number.as_f64() {
                        values.numbers.push(number);
                    }
                }
                serde_json::Value::String(original) if !original.is_empty() => {
                    let normalized = crate::normalize_facet(original);
                    let key = truncate_str(&normalized).to_string();
                    values.strings.push((key, original.clone()));
                }
                serde_json::Value::Bool(b) => {
                    let b = if *b { "true" } else { "false" };
                    values.strings.push((b.to_string(), b.to_string()));
                }
                _ => (),
            }
            Ok(())
        },
    )?;

    Ok(values)
}

#[cfg(test)]
mod equality_only_tests;
mod facet_distribution;
mod facet_distribution_iter;
pub(crate) mod facet_range_search;
#[cfg(test)]
mod facet_range_search_test;
mod facet_sort_ascending;
mod facet_sort_descending;
mod filter;
pub(crate) mod numeric_columns;
pub(crate) mod range_cache;
mod search;

fn facet_extreme_value<'t>(
    mut extreme_it: impl Iterator<Item = zerodb_typed::Result<(RoaringBitmap, &'t [u8])>> + 't,
) -> Result<Option<f64>> {
    let extreme_value =
        if let Some(extreme_value) = extreme_it.next() { extreme_value } else { return Ok(None) };
    let (_, extreme_value) = extreme_value?;
    OrderedF64Codec::bytes_decode(extreme_value)
        .map(Some)
        .map_err(zerodb_typed::Error::Decoding)
        .map_err(Into::into)
}

pub fn facet_min_value<'t>(
    index: &'t Index,
    rtxn: &'t zerodb_typed::RoTxn<'t>,
    field_id: u16,
    candidates: RoaringBitmap,
) -> Result<Option<f64>> {
    let db = index.facet_id_f64_docids.remap_key_type::<FacetGroupKeyCodec<BytesRefCodec>>();
    let it = ascending_facet_sort(rtxn, db, field_id, candidates)?;
    facet_extreme_value(it)
}

pub fn facet_max_value<'t>(
    index: &'t Index,
    rtxn: &'t zerodb_typed::RoTxn<'t>,
    field_id: u16,
    candidates: RoaringBitmap,
) -> Result<Option<f64>> {
    let db = index.facet_id_f64_docids.remap_key_type::<FacetGroupKeyCodec<BytesRefCodec>>();
    let it = descending_facet_sort(rtxn, db, field_id, candidates)?;
    facet_extreme_value(it)
}

/// Get the first facet value in the facet database
pub(crate) fn get_first_facet_value<'t, BoundCodec, DC>(
    txn: &'t impl TxnRead,
    db: zerodb_typed::Database<FacetGroupKeyCodec<BytesRefCodec>, DC>,
    field_id: u16,
) -> zerodb_typed::Result<Option<BoundCodec::DItem>>
where
    BoundCodec: BytesDecode<'t>,
{
    let mut level0prefix = vec![];
    level0prefix.extend_from_slice(&field_id.to_be_bytes());
    level0prefix.push(0);
    let mut level0_iter_forward =
        db.remap_types::<Bytes, DecodeIgnore>().prefix_iter(txn, level0prefix.as_slice())?;
    if let Some(first) = level0_iter_forward.next() {
        let (first_key, _) = first?;
        let first_key = FacetGroupKeyCodec::<BoundCodec>::bytes_decode(first_key)
            .map_err(zerodb_typed::Error::Decoding)?;
        Ok(Some(first_key.left_bound))
    } else {
        Ok(None)
    }
}

/// Get the last facet value in the facet database
pub(crate) fn get_last_facet_value<'t, BoundCodec, DC>(
    txn: &'t impl TxnRead,
    db: zerodb_typed::Database<FacetGroupKeyCodec<BytesRefCodec>, DC>,
    field_id: u16,
) -> zerodb_typed::Result<Option<BoundCodec::DItem>>
where
    BoundCodec: BytesDecode<'t>,
{
    let mut level0prefix = vec![];
    level0prefix.extend_from_slice(&field_id.to_be_bytes());
    level0prefix.push(0);
    let mut level0_iter_backward =
        db.remap_types::<Bytes, DecodeIgnore>().rev_prefix_iter(txn, level0prefix.as_slice())?;
    if let Some(last) = level0_iter_backward.next() {
        let (last_key, _) = last?;
        let last_key = FacetGroupKeyCodec::<BoundCodec>::bytes_decode(last_key)
            .map_err(zerodb_typed::Error::Decoding)?;
        Ok(Some(last_key.left_bound))
    } else {
        Ok(None)
    }
}

/// Get the height of the highest level in the facet database
pub(crate) fn get_highest_level<DC>(
    txn: &impl TxnRead,
    db: zerodb_typed::Database<FacetGroupKeyCodec<BytesRefCodec>, DC>,
    field_id: u16,
) -> zerodb_typed::Result<u8> {
    let field_id_prefix = &field_id.to_be_bytes();
    Ok(db
        .remap_types::<Bytes, DecodeIgnore>()
        .rev_prefix_iter(txn, field_id_prefix)?
        .next()
        .map(|el| {
            let (key, _) = el.unwrap();
            let key = FacetGroupKeyCodec::<BytesRefCodec>::bytes_decode(key).unwrap();
            key.level
        })
        .unwrap_or(0))
}

#[cfg(test)]
pub(crate) mod tests {
    use rand::{RngExt as _, SeedableRng};
    use roaring::RoaringBitmap;

    use crate::codec::facet::OrderedF64Codec;
    use crate::codec::StrRefCodec;
    use crate::update::facet::test_helpers::FacetIndex;

    pub fn get_simple_index() -> FacetIndex<OrderedF64Codec> {
        let index = FacetIndex::<OrderedF64Codec>::new(4, 8, 5);
        let mut txn = index.env.write_txn().unwrap();
        for i in 0..256u16 {
            let mut bitmap = RoaringBitmap::new();
            bitmap.insert(i as u32);
            index.insert(&mut txn, 0, &(i as f64), &bitmap);
        }
        txn.commit().unwrap();
        index
    }
    pub fn get_random_looking_index() -> FacetIndex<OrderedF64Codec> {
        let index = FacetIndex::<OrderedF64Codec>::new(4, 8, 5);
        let mut txn = index.env.write_txn().unwrap();
        let mut rng = rand::rngs::SmallRng::from_seed([0; 32]);

        for key in std::iter::from_fn(|| Some(rng.random_range(0..256))).take(128) {
            let mut bitmap = RoaringBitmap::new();
            bitmap.insert(key);
            bitmap.insert(key + 100);
            index.insert(&mut txn, 0, &(key as f64), &bitmap);
        }
        txn.commit().unwrap();
        index
    }
    pub fn get_simple_index_with_multiple_field_ids() -> FacetIndex<OrderedF64Codec> {
        let index = FacetIndex::<OrderedF64Codec>::new(4, 8, 5);
        let mut txn = index.env.write_txn().unwrap();
        for fid in 0..2 {
            for i in 0..256u16 {
                let mut bitmap = RoaringBitmap::new();
                bitmap.insert(i as u32);
                index.insert(&mut txn, fid, &(i as f64), &bitmap);
            }
        }
        txn.commit().unwrap();
        index
    }
    pub fn get_random_looking_index_with_multiple_field_ids() -> FacetIndex<OrderedF64Codec> {
        let index = FacetIndex::<OrderedF64Codec>::new(4, 8, 5);
        let mut txn = index.env.write_txn().unwrap();

        let mut rng = rand::rngs::SmallRng::from_seed([0; 32]);
        let keys =
            std::iter::from_fn(|| Some(rng.random_range(0..256))).take(128).collect::<Vec<u32>>();
        for fid in 0..2 {
            for &key in &keys {
                let mut bitmap = RoaringBitmap::new();
                bitmap.insert(key);
                bitmap.insert(key + 100);
                index.insert(&mut txn, fid, &(key as f64), &bitmap);
            }
        }
        txn.commit().unwrap();
        index
    }
    pub fn get_simple_string_index_with_multiple_field_ids() -> FacetIndex<StrRefCodec> {
        let index = FacetIndex::<StrRefCodec>::new(4, 8, 5);
        let mut txn = index.env.write_txn().unwrap();
        for fid in 0..2 {
            for i in 0..256u16 {
                let mut bitmap = RoaringBitmap::new();
                bitmap.insert(i as u32);
                if i % 2 == 0 {
                    index.insert(&mut txn, fid, &format!("{i}").as_str(), &bitmap);
                } else {
                    index.insert(&mut txn, fid, &"", &bitmap);
                }
            }
        }
        txn.commit().unwrap();
        index
    }
    pub fn get_random_looking_string_index_with_multiple_field_ids() -> FacetIndex<StrRefCodec> {
        let index = FacetIndex::<StrRefCodec>::new(4, 8, 5);
        let mut txn = index.env.write_txn().unwrap();

        let mut rng = rand::rngs::SmallRng::from_seed([0; 32]);
        let keys =
            std::iter::from_fn(|| Some(rng.random_range(0..256))).take(128).collect::<Vec<u32>>();
        for fid in 0..2 {
            for &key in &keys {
                let mut bitmap = RoaringBitmap::new();
                bitmap.insert(key);
                bitmap.insert(key + 100);
                if key % 2 == 0 {
                    index.insert(&mut txn, fid, &format!("{key}").as_str(), &bitmap);
                } else {
                    index.insert(&mut txn, fid, &"", &bitmap);
                }
            }
        }
        txn.commit().unwrap();
        index
    }
}
