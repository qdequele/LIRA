//! A read-side shortcut for counting low-cardinality, single-valued numeric facets.
//! A column stores at most one byte per document ID and no document contents. If it cannot
//! represent the entire field, count via the usual facet databases instead.

use std::ops::{Bound, RangeBounds};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use roaring::RoaringBitmap;
use zerodb_typed::types::{Bytes, DecodeIgnore};
use zerodb_typed::{RoTxn, TxnRead};

use super::facet_distribution::FieldDistribution;
use crate::codec::facet::{FacetGroupKeyCodec, FacetGroupLazyValueCodec, OrderedF64Codec};
use crate::{CboRoaringBitmapCodec, FieldId, Index, Result};

/// Shared budget for the ordinal and value arrays of one open index. Nothing
/// is allocated for an index until a search asks for a distribution.
const MAX_BYTES: usize = 1024 * 1024;
const MAX_FIELDS: usize = 8;
const MISSING: u8 = u8::MAX;

#[derive(Default)]
pub(crate) struct NumericColumns(Mutex<Snapshot>);

#[derive(Default)]
struct Snapshot {
    env: usize,
    txnid: u64,
    roots: Option<(u64, u64)>,
    bytes: usize,
    fields: Vec<(FieldId, Option<Arc<Column>>)>,
    last_used: Option<FieldId>,
}

impl NumericColumns {
    pub(crate) fn cached(&self, txn: &RoTxn<'_>, field: FieldId) -> Option<Arc<Column>> {
        let snapshot = self.0.try_lock().ok()?;
        if snapshot.txnid != txn.txnid() || snapshot.env != txn.env_ident() {
            return None;
        }
        snapshot.fields.iter().find(|(fid, _)| *fid == field)?.1.clone()
    }

    // All callers use try_lock. Concurrent searches can still use the facet tree
    // while one builds a column, and never have to wait for a cache fill.
    pub(crate) fn get_or_build(
        &self,
        index: &Index,
        txn: &RoTxn<'_>,
        field: FieldId,
    ) -> Result<Option<Arc<Column>>> {
        let Ok(mut snapshot) = self.0.try_lock() else { return Ok(None) };
        let column = snapshot.get_or_build(index, txn, field)?;
        if column.is_some() {
            snapshot.last_used = Some(field);
        }
        Ok(column)
    }

    // At most one field, and only if a search actually used it in the preceding
    // snapshot. An idle index should never keep warming itself on every write.
    fn refresh(&self, index: &Index, txn: &RoTxn<'_>) -> Result<()> {
        let Ok(mut snapshot) = self.0.try_lock() else { return Ok(()) };
        if snapshot.txnid.checked_add(1) == Some(txn.txnid()) {
            if let Some(field) = snapshot.last_used.take() {
                snapshot.get_or_build(index, txn, field)?;
            }
        }
        Ok(())
    }
}

impl Index {
    /// Best effort, after commit. Readers can use the facet tree throughout
    /// the refresh, including on an older snapshot.
    pub fn refresh_facet_cache(&self, txn: &RoTxn<'_>) {
        if let Err(error) = self.numeric_columns.refresh(self, txn) {
            tracing::debug!(%error, "Could not warm the numeric facet cache");
        }
    }
}

impl Snapshot {
    fn get_or_build(
        &mut self,
        index: &Index,
        txn: &RoTxn<'_>,
        field: FieldId,
    ) -> Result<Option<Arc<Column>>> {
        let txnid = txn.txnid();
        let env = txn.env_ident();
        if env != index.env.ident() {
            return Err(zerodb_typed::Error::Mdb(zerodb_typed::MdbError::BadDbi).into());
        }
        if self.txnid > txnid {
            return Ok(None);
        }
        if self.txnid != txnid || self.roots.is_none() {
            let numbers = index.facet_id_f64_docids.as_native();
            let strings = index.facet_id_string_docids.as_native();
            if txn.check_db(&numbers).is_err() || txn.check_db(&strings).is_err() {
                return Ok(None);
            }
            let roots = Some((txn.record_for(&numbers).root, txn.record_for(&strings).root));

            // ZeroDB copies a changed tree's root to a new page on the first write.
            // Across *one* commit both roots staying put therefore proves that
            // neither facet tree changed. After a gap page numbers may have been
            // recycled, so even identical root numbers are insufficient.
            if self.txnid.checked_add(1) == Some(txnid) && self.roots == roots {
                index.range_cache.reuse_unchanged_trees(index, txn);
                self.txnid = txnid;
            } else {
                *self = Self { env, txnid, roots, ..Self::default() };
            }
        }
        if let Some((_, column)) = self.fields.iter().find(|(fid, _)| *fid == field) {
            return Ok(column.clone());
        }
        if self.fields.len() == MAX_FIELDS {
            return Ok(None);
        }
        let column = Column::build(index, txn, field, MAX_BYTES - self.bytes)?.map(Arc::new);
        if let Some(column) = &column {
            self.bytes += column.ordinals.bytes.len() + column.values.len() * size_of::<f64>();
        }
        self.fields.push((field, column.clone()));
        Ok(column)
    }
}

pub(crate) struct Column {
    values: Box<[f64]>,
    ordinals: Ordinals,
}

/// Prefer a direct byte lookup. When a byte per row would exceed the budget,
/// use only the bits required for the values and an all-ones missing marker.
struct Ordinals {
    bytes: Box<[u8]>,
    len: usize,
    bits: usize,
    mask: u8,
}

impl Ordinals {
    fn new(len: usize, distinct: usize, budget: usize) -> Option<Self> {
        debug_assert!((1..=255).contains(&distinct));
        let bits = if len <= budget { 8 } else { distinct.ilog2() as usize + 1 };
        // Packed entries can straddle two bytes. Charge a padding byte so the
        // last entry can always use the same two-byte read as every other one.
        let size = (len * bits).div_ceil(8) + usize::from(bits != 8);
        if size > budget {
            return None;
        }
        let bytes = vec![MISSING; size].into_boxed_slice();
        Some(Self { bytes, len, bits, mask: MISSING >> (8 - bits) })
    }

    fn get(&self, doc: usize) -> u8 {
        if doc >= self.len {
            return MISSING;
        }
        if self.bits == 8 {
            return self.bytes[doc];
        }
        let bit = doc * self.bits;
        let byte = bit / 8;
        let pair = u16::from_le_bytes([self.bytes[byte], self.bytes[byte + 1]]);
        let value = (pair >> (bit % 8)) as u8 & self.mask;
        if value == self.mask {
            MISSING
        } else {
            value
        }
    }

    // Each document can occur only once. An overlapping leaf disqualifies this column.
    fn insert(&mut self, doc: usize, value: u8) -> bool {
        debug_assert!(value < self.mask);
        if self.bits == 8 {
            return std::mem::replace(&mut self.bytes[doc], value) == MISSING;
        }
        if self.get(doc) != MISSING {
            return false;
        }
        let bit = doc * self.bits;
        // Starting from all ones, clear only the zero bits of this ordinal.
        let [lo, hi] = (u16::from(self.mask ^ value) << (bit % 8)).to_le_bytes();
        self.bytes[bit / 8] &= !lo;
        self.bytes[bit / 8 + 1] &= !hi;
        true
    }
}

impl Column {
    fn build(
        index: &Index,
        txn: &RoTxn<'_>,
        field: FieldId,
        budget: usize,
    ) -> Result<Option<Self>> {
        let [a, b] = field.to_be_bytes();
        let prefix = [a, b, 0];
        let strings = index.facet_id_string_docids.remap_types::<Bytes, DecodeIgnore>();
        if strings.prefix_iter(txn, &prefix)?.next().transpose()?.is_some() {
            return Ok(None);
        }
        let count = index.number_of_documents(txn)?;
        if count > 8 * budget as u64 {
            return Ok(None);
        }

        // Check the distinct value count before decoding any document lists.
        let numbers = index.facet_id_f64_docids.remap_types::<Bytes, FacetGroupLazyValueCodec>();
        let iter = numbers
            .prefix_iter(txn, &prefix)?
            .remap_key_type::<FacetGroupKeyCodec<OrderedF64Codec>>();
        let mut leaves = Vec::new();
        for entry in iter {
            if leaves.len() == MISSING as usize {
                return Ok(None);
            }
            leaves.push(entry?);
        }
        if leaves.is_empty() {
            return Ok(None);
        }
        let Some(max) = index.documents_ids(txn)?.max() else { return Ok(None) };
        if max as u64 >= 8 * budget as u64 {
            return Ok(None);
        }
        let len = max as usize + 1;
        if len as u64 > 2 * count {
            return Ok(None);
        }
        let remaining = budget.saturating_sub(leaves.len() * size_of::<f64>());
        let Some(mut ordinals) = Ordinals::new(len, leaves.len(), remaining) else {
            return Ok(None);
        };
        let mut values = Vec::with_capacity(leaves.len());
        for (key, value) in leaves {
            let ordinal = values.len() as u8;
            values.push(key.left_bound);
            let bitmap = CboRoaringBitmapCodec::deserialize_from(value.bitmap_bytes)?;
            if bitmap.max().is_some_and(|last| last > max) {
                return Ok(None);
            }
            let mut multiple = false;
            bitmap.iter().for_each(|docid| {
                multiple |= !ordinals.insert(docid as usize, ordinal);
            });
            if multiple {
                return Ok(None);
            }
        }
        Ok(Some(Self { values: values.into_boxed_slice(), ordinals }))
    }

    /// Broad numeric ranges can be evaluated against the keyword matches.
    /// Keep using the facet tree for a narrow interval.
    pub(super) fn range(
        self: Arc<Self>,
        lower: Bound<f64>,
        upper: Bound<f64>,
    ) -> Option<NumericRange> {
        // Use the very same sort keys as the facet tree, including signed zeros.
        let key = |n: f64| {
            let mut bytes = [0; 16];
            OrderedF64Codec::serialize_into(n, &mut bytes).expect("finite facet or filter value");
            bytes
        };
        let bounds = (lower.map(key), upper.map(key));
        let mut selected = self.values.iter().map(|&v| bounds.contains(&key(v)));
        let first = selected.clone().position(|v| v)?;
        let last = selected.rposition(|v| v)?;
        let width = last + 1 - first;
        if width * 4 < self.values.len() {
            return None;
        }
        Some(NumericRange { column: self, first: first as u8, width: width as u8 })
    }

    pub(crate) fn stats(&self, candidates: &RoaringBitmap) -> Option<(f64, f64)> {
        let mut min = MISSING;
        let mut max = 0;
        candidates.iter().for_each(|docid| {
            let id = self.ordinals.get(docid as usize);
            if id != MISSING {
                min = min.min(id);
                max = max.max(id);
            }
        });
        (min != MISSING).then(|| (self.values[min as usize], self.values[max as usize]))
    }

    pub(super) fn distribution(
        &self,
        candidates: &RoaringBitmap,
        linear: bool,
        max: usize,
    ) -> FieldDistribution {
        let mut counts = [0u64; 256];
        candidates.iter().for_each(|docid| {
            counts[self.ordinals.get(docid as usize) as usize] += 1;
        });
        let counts = &counts[..self.values.len()];
        let bounds = counts
            .iter()
            .position(|&n| n != 0)
            .zip(counts.iter().rposition(|&n| n != 0))
            .map(|(min, max)| (self.values[min], self.values[max]));
        let mut distribution: IndexMap<_, _> = self
            .values
            .iter()
            .zip(counts.iter().copied())
            .filter(|(_, count)| *count != 0)
            .map(|(value, count)| (value.to_string(), count))
            .collect();
        // The small-candidate path sorts rendered numbers. Facet levels use numeric order.
        if linear {
            distribution.sort_keys();
        }
        distribution.truncate(max);
        FieldDistribution { values: distribution, bounds }
    }
}

/// A validated interval of ordinals on a single committed snapshot.
pub(crate) struct NumericRange {
    column: Arc<Column>,
    first: u8,
    width: u8,
}

impl NumericRange {
    fn contains(&self, id: u8) -> bool {
        // Ordinals below first wrap past the interval, and MISSING is
        // greater than every valid ordinal.
        id.wrapping_sub(self.first) < self.width
    }

    /// A sparse lookup touches one byte per matching ID. For more than
    /// one in twelve rows a sequential scan avoids too many random reads.
    pub(crate) fn intersect(&self, docs: &mut RoaringBitmap) {
        if docs.len() <= self.column.ordinals.len as u64 / 12 {
            docs.retain(|doc| self.contains(self.column.ordinals.get(doc as usize)));
        } else {
            *docs &= self.bitmap();
        }
    }

    pub(crate) fn bitmap(&self) -> RoaringBitmap {
        // One byte for each eight consecutive document IDs, least significant bit first.
        let ordinals = &self.column.ordinals;
        let mut bytes = vec![0u8; ordinals.len.div_ceil(8)];
        if ordinals.bits == 8 {
            for (byte, ids) in bytes.iter_mut().zip(ordinals.bytes.chunks(8)) {
                for (i, &id) in ids.iter().enumerate() {
                    *byte |= u8::from(self.contains(id)) << i;
                }
            }
        } else {
            for doc in 0..ordinals.len {
                bytes[doc / 8] |= u8::from(self.contains(ordinals.get(doc))) << (doc % 8);
            }
        }
        RoaringBitmap::from_lsb0_bytes(0, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use meili_snap::snapshot;
    use serde_json::json;

    use super::*;
    use crate::documents::mmap_from_objects;
    use crate::index::tests::TempIndex;
    use crate::progress::Progress;
    use crate::{FacetDistribution, FilterableAttributesRule, OrderBy};

    #[test]
    fn packed_values_preserve_neighbors_and_reserve_a_missing_code() {
        let mut failures = Vec::new();
        let len = 1031;
        for distinct in 1usize..=255 {
            let bits = distinct.ilog2() as usize + 1;
            let size = (len * bits).div_ceil(8) + usize::from(bits != 8);
            let mut ids = Ordinals::new(len, distinct, size).unwrap();
            let mut ok =
                ids.bytes.len() == size && Ordinals::new(len, distinct, size - 1).is_none();
            // Write backwards so an unaligned write can clobber either neighbor.
            for doc in (0..len).rev().filter(|d| d % 11 != 0) {
                ok &= ids.insert(doc, (doc % distinct) as u8);
            }
            for doc in 0..=len {
                let expected =
                    if doc == len || doc % 11 == 0 { MISSING } else { (doc % distinct) as u8 };
                ok &= ids.get(doc) == expected;
            }
            ok &= !ids.insert(1, 0);
            if !ok {
                failures.push(distinct);
            }
        }
        snapshot!(format!("{failures:?}"), @"[]");
    }

    #[test]
    fn packed_column_obeys_the_budget_for_counts_stats_and_ranges() {
        let index = test_index();
        let txn = index.read_txn().unwrap();
        let price = index.fields_ids_map(&txn).unwrap().id("price").unwrap();
        // 4,096 rows of two bits each, a padding byte, and three f64 values.
        let budget = 1024 + 1 + 3 * size_of::<f64>();
        let build = |bytes| Column::build(&index, &txn, price, bytes).unwrap();
        snapshot!(build(budget - 1).is_none(), @"true");
        let column = Arc::new(build(budget).unwrap());
        let candidates: RoaringBitmap = (0..4097).collect();
        let counts = column.distribution(&candidates, false, 2);
        snapshot!(format!("{:?} {:?} {:?}", counts.values, counts.bounds, column.stats(&candidates)), @r#"{"-1.5": 1024, "2": 1024} Some((-1.5, 10.0)) Some((-1.5, 10.0))"#);
        let range = column.range(Bound::Included(2.0), Bound::Unbounded).unwrap();
        let expected: RoaringBitmap = (0..4096).filter(|i| matches!(i % 4, 1 | 2)).collect();
        let mut sparse: RoaringBitmap = (0..4097).step_by(19).collect();
        let allowed = &sparse & &expected;
        range.intersect(&mut sparse);
        snapshot!(format!("{:?}", (range.bitmap() == expected, sparse == allowed)), @"(true, true)");
    }

    fn test_index() -> TempIndex {
        let mut index = TempIndex::new_with_map_size(128 * 1024 * 1024);
        index.indexer_config.ordered_document_writes = true;
        index
            .update_settings(|s| {
                s.set_stop_words(["the".to_owned()].into());
                s.set_searchable_fields(vec!["title".into()]);
                s.set_filterable_fields(
                    ["price", "array", "mixed", "unique"]
                        .map(|field| FilterableAttributesRule::Field(field.into()))
                        .to_vec(),
                )
            })
            .unwrap();
        let docs = (0..4096)
            .map(|id| {
                let price = [Some(-1.5), Some(2.0), Some(10.0), None][id % 4];
                json!({
                    "id": id, "price":price, "unique":id, "array":[1,2], "mixed":[2,"red"],
                    "title": if id % 5 == 0 { "green apple" } else { "blue berry" }
                })
                .as_object()
                .unwrap()
                .clone()
            })
            .collect::<Vec<_>>();
        index.add_documents(mmap_from_objects(docs)).unwrap();
        index
    }

    fn count(index: &Index, txn: &RoTxn<'_>, candidates: RoaringBitmap, limit: usize) -> String {
        let fields = index.fields_ids_map(txn).unwrap();
        let mut distribution = FacetDistribution::new(txn, index, &fields);
        distribution
            .facets([("price", OrderBy::Lexicographic)])
            .candidates(candidates)
            .max_values_per_facet(limit);
        let (counts, stats) = distribution.execute_with_stats(&Progress::quiet()).unwrap();
        snapshot!(stats == distribution.compute_stats().unwrap(), @"true");
        format!("{:?} {:?}", counts["price"], stats.get("price"))
    }

    #[test]
    fn numeric_counts_preserve_both_orderings_and_ignore_missing_documents() {
        let index = test_index();
        let txn = index.read_txn().unwrap();
        snapshot!(count(&index,&txn,(0..3000).collect(),2), @r#"{"-1.5": 750, "10": 750} Some((-1.5, 10.0))"#);
        snapshot!(count(&index,&txn,(0..4096).collect(),2), @r#"{"-1.5": 1024, "2": 1024} Some((-1.5, 10.0))"#);
        snapshot!(count(&index,&txn,(3..4096).step_by(4).collect(),3), @"{} None");
        snapshot!(count(&index,&txn,(1..4096).step_by(4).collect(),3), @r#"{"2": 1024} Some((2.0, 2.0))"#);
        let price = index.fields_ids_map(&txn).unwrap().id("price").unwrap();
        snapshot!(index.numeric_columns.cached(&txn,price).is_some(),@"true");
    }

    #[test]
    fn pending_ranges_intersect_keywords_and_placeholder_searches_before_ranking() {
        use crate::search::facet::range_cache::FilterResult;
        use crate::{Filter, IndexFilter};

        let index = test_index();
        let txn = index.read_txn().unwrap();
        let fields = index.fields_ids_map(&txn).unwrap();
        let price = fields.id("price").unwrap();
        let parse = |s: &str| -> IndexFilter { Filter::from_str(s).unwrap().unwrap().into() };
        index.numeric_columns.get_or_build(&index, &txn, price).unwrap().unwrap();
        index.range_cache.evaluate(&txn, &index, &fields, &parse("price >= -10")).unwrap();
        let filter = parse("price >= 2");
        let range = index.range_cache.evaluate(&txn, &index, &fields, &filter).unwrap();
        snapshot!(matches!(range, FilterResult::Numeric(_)), @"true");

        // Compare with a prefiltered universe. Exercise both the selective
        // and full scans, including masked, missing and out-of-range values.
        let allowed = filter.evaluate(&txn, &index, &fields).unwrap();
        let mut differences = Vec::new();
        for end in [60, 4096] {
            let mask: RoaringBitmap = (0..end).collect();
            let restricted = &mask & &allowed;
            for text in ["", "the ", "-green", "blue -apple", "gre", "apple", r#""blue berry""#] {
                let run = |docs: &RoaringBitmap, filter| {
                    let result = index
                        .search(&txn, &fields)
                        .query(text)
                        .candidates(docs)
                        .filter(filter)
                        .offset(1)
                        .limit(5)
                        .execute()
                        .unwrap();
                    (result.candidates, result.documents_ids)
                };
                if run(&mask, Some(parse("price >= 2"))) != run(&restricted, None) {
                    differences.push((end, text));
                }
            }
        }
        snapshot!(format!("{differences:?}"), @"[]");
    }

    #[test]
    fn numeric_range_matches_the_tree_with_missing_values_and_a_partial_byte() {
        use crate::{Filter, IndexFilter};

        let index = test_index();
        index
            .add_documents(documents!([
                { "id": 4096, "price": -0.0 },
                { "id": 4097, "price": 0.0 },
                { "id": 4098, "price": 4.25 }
            ]))
            .unwrap();
        let txn = index.read_txn().unwrap();
        let fields = index.fields_ids_map(&txn).unwrap();
        let price = fields.id("price").unwrap();
        let column = index.numeric_columns.get_or_build(&index, &txn, price).unwrap().unwrap();
        let expressions = [
            "price >= -10",
            "price >= 0",
            "price > 0",
            "price >= -0",
            "price <= -0",
            "price < 2",
            "price -1.5 TO 10",
            "price 2 TO 4.25",
            "price 10 TO 2",
            "price > 100",
            "price < -20",
            "price >= 'invalid'",
        ];
        let different: Vec<_> = expressions
            .into_iter()
            .filter(|expr| {
                let filter: IndexFilter = Filter::from_str(expr).unwrap().unwrap().into();
                let expected = filter.evaluate(&txn, &index, &fields).unwrap();
                let actual = index
                    .range_cache
                    .evaluate(&txn, &index, &fields, &filter)
                    .unwrap()
                    .into_docids();
                actual != expected
            })
            .collect();
        snapshot!(format!("{different:?}"), @"[]");
        snapshot!(column.range(Bound::Included(-1.5),Bound::Included(10.0)).unwrap().bitmap().len(), @"3075");
    }

    #[test]
    fn numeric_counts_follow_the_read_transaction() {
        let index = test_index();
        let old = index.read_txn().unwrap();
        let all: RoaringBitmap = (0..4096).collect();
        let before = count(&index, &old, all.clone(), 4);
        index.add_documents(documents!([{ "id": 0, "price": 99 }])).unwrap();
        let new = index.read_txn().unwrap();
        snapshot!(count(&index,&new,all.clone(),4), @r#"{"-1.5": 1023, "2": 1024, "10": 1024, "99": 1} Some((-1.5, 99.0))"#);
        snapshot!(count(&index,&old,all,4) == before, @"true");
        let price = index.fields_ids_map(&new).unwrap().id("price").unwrap();
        snapshot!(index.numeric_columns.cached(&old,price).is_none(),@"true");
        snapshot!(index.numeric_columns.cached(&new,price).is_some(),@"true");
    }

    #[test]
    fn refresh_only_follows_an_active_reader_and_cannot_rewind_the_snapshot() {
        let index = test_index();
        let old = index.read_txn().unwrap();
        let price = index.fields_ids_map(&old).unwrap().id("price").unwrap();
        index.refresh_facet_cache(&old);
        snapshot!(index.numeric_columns.cached(&old, price).is_none(), @"true");
        let before = index.numeric_columns.get_or_build(&index, &old, price).unwrap().unwrap();
        index.add_documents(documents!([{ "id": 0, "price": 99 }])).unwrap();
        let new = index.read_txn().unwrap();
        index.refresh_facet_cache(&new);
        index.refresh_facet_cache(&old);
        let after = index.numeric_columns.cached(&new, price).unwrap();
        let zero = RoaringBitmap::from_iter([0]);
        snapshot!(format!("{:?}", (before.stats(&zero), after.stats(&zero))), @"(Some((-1.5, -1.5)), Some((99.0, 99.0)))");

        // No subsequent distribution asked for the column, so the next
        // commit should not build it again.
        index.add_documents(documents!([{ "id": 0, "price": 100 }])).unwrap();
        let idle = index.read_txn().unwrap();
        index.refresh_facet_cache(&idle);
        snapshot!(index.numeric_columns.cached(&idle, price).is_none(), @"true");
    }

    #[test]
    fn reuse_requires_adjacent_snapshots_and_both_unchanged_trees() {
        let index = test_index();
        let column = || {
            let txn = index.read_txn().unwrap();
            let price = index.fields_ids_map(&txn).unwrap().id("price").unwrap();
            index.numeric_columns.get_or_build(&index, &txn, price).unwrap()
        };
        let initial = column().unwrap();
        index.add_documents(documents!([{ "id": 4096, "note": "a" }])).unwrap();
        let adjacent = column().unwrap();
        snapshot!(Arc::ptr_eq(&initial, &adjacent), @"true");

        // A new document without a price can be outside the cached array.
        let txn = index.read_txn().unwrap();
        snapshot!(count(&index, &txn, (0..4097).collect(), 3), @r#"{"-1.5": 1024, "2": 1024, "10": 1024} Some((-1.5, 10.0))"#);
        drop(txn);
        index.add_documents(documents!([{ "id": 4096, "note": "b" }])).unwrap();
        index.add_documents(documents!([{ "id": 4096, "note": "c" }])).unwrap();
        let after_gap = column().unwrap();
        snapshot!(Arc::ptr_eq(&adjacent, &after_gap), @"false");

        index.add_documents(documents!([{ "id": 4096, "price": "sale" }])).unwrap();
        snapshot!(column().is_none(), @"true");
    }

    #[test]
    fn unsupported_columns_and_contended_lookups_use_regular_facets() {
        let index = test_index();
        let txn = index.read_txn().unwrap();
        let fields = index.fields_ids_map(&txn).unwrap();
        let eligible = ["price", "array", "mixed", "unique"].map(|name| {
            let field = fields.id(name).unwrap();
            index.numeric_columns.get_or_build(&index, &txn, field).unwrap().is_some()
        });
        snapshot!(format!("{eligible:?}"), @"[true, false, false, false]");
        let price = fields.id("price").unwrap();
        // Even a single bit per row would exceed this budget.
        snapshot!(Column::build(&index, &txn, price, 511).unwrap().is_none(), @"true");
        let expected = count(&index, &txn, (0..4096).collect(), 3);
        let _busy = index.numeric_columns.0.lock().unwrap();
        snapshot!(count(&index, &txn, (0..4096).collect(), 3) == expected, @"true");
    }
}
