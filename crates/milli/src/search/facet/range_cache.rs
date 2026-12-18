//! Reuse an unmasked range on the same snapshot or after proving that
//! both facet trees are unchanged and rechecking comparison access.
//! Keep only the most recent range, and never retain the input filter or a transaction.

use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::sync::{Arc, Mutex};

use filter_parser::{Condition, IndexFilterCondition, TokenLike};
use roaring::RoaringBitmap;
use zerodb_typed::RoTxn;

use super::numeric_columns::NumericRange;
use super::value_bounds::ValueBounds;
use crate::{FieldId, FieldsIdsMap, Index, IndexFilter, Result, SHARD_FIELD};

const MAX_BITMAP_BYTES: usize = 256 * 1024;
const MAX_KEY_BYTES: usize = 256;

#[derive(PartialEq, Eq)]
struct RangeKey {
    field: FieldId,
    name: Box<str>,
    lower: Bound<Box<str>>,
    upper: Bound<Box<str>>,
}

impl RangeKey {
    fn new(filter: &IndexFilter, fields: &FieldsIdsMap) -> Option<Self> {
        let IndexFilterCondition::Condition { fid, op } = &filter.condition else { return None };
        if fid.fragment() == SHARD_FIELD
            || fid.fragment() == crate::constants::RESERVED_VECTORS_FIELD_NAME
        {
            return None;
        }
        let field = fields.id(fid.fragment())?;
        let (lower, upper) = match op {
            Condition::GreaterThan(x) => (Excluded(x.fragment()), Unbounded),
            Condition::GreaterThanOrEqual(x) => (Included(x.fragment()), Unbounded),
            Condition::LowerThan(x) => (Unbounded, Excluded(x.fragment())),
            Condition::LowerThanOrEqual(x) => (Unbounded, Included(x.fragment())),
            Condition::Between { from, to } => (Included(from.fragment()), Included(to.fragment())),
            _ => return None,
        };
        let bound_len = |b| match b {
            Included(s) | Excluded(s) => str::len(s),
            Unbounded => 0,
        };
        if fid.fragment().len() + bound_len(lower) + bound_len(upper) > MAX_KEY_BYTES {
            return None;
        }
        Some(Self {
            field,
            name: Box::from(fid.fragment()),
            lower: lower.map(Box::from),
            upper: upper.map(Box::from),
        })
    }
}

struct Entry {
    txnid: u64,
    key: RangeKey,
    docids: Arc<[u8]>,
}

#[derive(Default)]
pub(crate) struct RangeCache(Mutex<Option<Entry>>);

pub(crate) enum FilterResult {
    Docids(RoaringBitmap),
    Numeric(NumericRange),
}

impl FilterResult {
    pub(crate) fn into_docids(self) -> RoaringBitmap {
        match self {
            Self::Docids(docs) => docs,
            Self::Numeric(range) => range.bitmap(),
        }
    }
}

impl RangeCache {
    /// Called only when both facet databases are unchanged across one
    /// commit. Recheck comparison access on the new snapshot. The lookup
    /// still matches the field name, field ID and both bounds.
    pub(super) fn reuse_unchanged_trees(&self, index: &Index, txn: &RoTxn<'_>) {
        use crate::filterable_attributes_rules::matching_features;

        let Ok(mut entry) = self.0.try_lock() else { return };
        let Some(entry) = entry.as_mut() else { return };
        if entry.txnid.checked_add(1) != Some(txn.txnid()) {
            return;
        }
        let Ok(rules) = index.filterable_attributes_rules(txn) else { return };
        if matching_features(&entry.key.name, &rules).is_some_and(|(_, features)| {
            features.is_filterable() && features.is_filterable_comparison()
        }) {
            entry.txnid = txn.txnid();
        }
    }

    pub(crate) fn evaluate(
        &self,
        txn: &RoTxn<'_>,
        index: &Index,
        fields: &FieldsIdsMap,
        filter: &IndexFilter,
    ) -> Result<FilterResult> {
        let Some(key) = RangeKey::new(filter, fields) else {
            return filter.evaluate(txn, index, fields).map(FilterResult::Docids);
        };
        // Transaction IDs are unique only within one environment.
        if txn.env_ident() != index.env.ident() {
            return Err(zerodb_typed::Error::Mdb(zerodb_typed::MdbError::BadDbi).into());
        }
        let txnid = txn.txnid();
        // The key uses the effective token fragments, including any escape
        // processing. Match both the field name and the resolved field ID.
        let mut same_field = false;
        let hit = self.0.try_lock().ok().and_then(|entry| {
            let entry = entry.as_ref()?;
            same_field =
                entry.txnid == txnid && entry.key.field == key.field && entry.key.name == key.name;
            (same_field && entry.key == key).then(|| entry.docids.clone())
        });
        if let Some(bytes) = hit {
            return Ok(FilterResult::Docids(RoaringBitmap::deserialize_unchecked_from(
                bytes.as_ref(),
            )?));
        }

        // All five range operators require the same comparison permission.
        // Only use a column after a successful evaluation on this exact field
        // and snapshot, or after revalidating access on unchanged trees.
        let numeric = if same_field {
            index.numeric_columns.cached(txn, key.field).and_then(|column| {
                let IndexFilterCondition::Condition { op, .. } = &filter.condition else {
                    return None;
                };
                let ValueBounds::Range { number: Some((lower, upper)), .. } = ValueBounds::new(op)
                else {
                    return None;
                };
                column.range(lower, upper)
            })
        } else {
            None
        };
        if let Some(range) = numeric {
            return Ok(FilterResult::Numeric(range));
        }
        let docids = filter.evaluate(txn, index, fields)?;
        let size = docids.serialized_size();
        if size <= MAX_BITMAP_BYTES {
            let mut bytes = Vec::with_capacity(size);
            docids.serialize_into(&mut bytes)?;
            if let Ok(mut entry) = self.0.try_lock() {
                if entry.as_ref().is_none_or(|e| e.txnid <= txnid) {
                    *entry = Some(Entry { txnid, key, docids: bytes.into() });
                }
            }
        }
        Ok(FilterResult::Docids(docids))
    }
}

#[cfg(test)]
mod tests {
    use meili_snap::snapshot;
    use roaring::RoaringBitmap;
    use zerodb_typed::RoTxn;

    use super::*;
    use crate::index::tests::TempIndex;
    use crate::progress::Progress;
    use crate::search::new::filtered_universe;
    use crate::{Filter, FilterableAttributesRule};

    fn test_index() -> TempIndex {
        let mut index = TempIndex::new_with_map_size(128 * 1024 * 1024);
        index.indexer_config.ordered_document_writes = true;
        index
            .update_settings(|s| {
                s.set_filterable_fields(vec![
                    FilterableAttributesRule::Field("price".into()),
                    FilterableAttributesRule::Field("stock".into()),
                ])
            })
            .unwrap();
        index
            .add_documents(documents!([
                { "id": 0, "price": 0, "stock": 10 },
                { "id": 1, "price": 10, "stock": 0 },
                { "id": 2, "price": 20, "stock": 0 },
                { "id": 3, "price": [4, 5], "stock": 1 }
            ]))
            .unwrap();
        index
    }

    fn filter(expression: &str) -> IndexFilter {
        Filter::from_str(expression).unwrap().unwrap().into()
    }

    fn search(
        index: &Index,
        txn: &RoTxn<'_>,
        expression: &str,
        mask: Option<&RoaringBitmap>,
    ) -> Result<RoaringBitmap> {
        let fields = index.fields_ids_map(txn)?;
        filtered_universe(index, txn, &fields, &Some(filter(expression)), mask, &Progress::quiet())
    }

    #[test]
    fn unchanged_trees_still_require_comparison_access_on_the_new_snapshot() {
        let index = test_index();
        let old = index.read_txn().unwrap();
        let cache = || index.range_cache.0.lock().unwrap().as_ref().unwrap().docids.clone();
        let stock = index.fields_ids_map(&old).unwrap().id("stock").unwrap();
        let load = |txn: &RoTxn<'_>| {
            index.numeric_columns.get_or_build(&index, txn, stock).unwrap().unwrap()
        };
        let before = load(&old);
        search(&index, &old, "stock > 0", None).unwrap();
        let first = cache();

        let permit = |allow: bool| {
            let mut writer = index.write_txn().unwrap();
            let rules =
                if allow { index.filterable_attributes_rules(&old).unwrap() } else { Vec::new() };
            index.put_filterable_attributes_rules(&mut writer, &rules).unwrap();
            writer.commit().unwrap();
            let current = index.read_txn().unwrap();
            index.refresh_facet_cache(&current);
            current
        };
        let same = permit(true);
        let same_data = Arc::ptr_eq(&before, &load(&same));
        let result = search(&index, &same, "stock > 0", None).unwrap();
        snapshot!(format!("{:?}", (same_data, Arc::ptr_eq(&first, &cache()), result.len())), @"(true, true, 2)");
        // Change just the rules, deliberately leaving both trees untouched.
        let restricted = permit(false);
        snapshot!(Arc::ptr_eq(&before, &load(&restricted)), @"true");
        snapshot!(search(&index, &restricted, "stock > 0", None).is_err(), @"true");
        snapshot!(search(&index, &old, "stock > 0", None).unwrap().len(), @"2");
    }

    #[test]
    fn ranges_are_reused_before_applying_the_search_mask() {
        let index = test_index();
        let txn = index.read_txn().unwrap();
        let mask: RoaringBitmap = [1].into_iter().collect();
        let masked = search(&index, &txn, "price >= 10", Some(&mask)).unwrap();
        let cached = index.range_cache.0.lock().unwrap().as_ref().unwrap().docids.clone();
        let all = search(&index, &txn, "price >= 10", None).unwrap();
        let reused =
            Arc::ptr_eq(&cached, &index.range_cache.0.lock().unwrap().as_ref().unwrap().docids);
        snapshot!(format!("{:?} {:?} {reused}",masked.iter().collect::<Vec<_>>(),all.iter().collect::<Vec<_>>()), @"[1] [1, 2] true");

        let cases = [
            "price > 10",
            "stock >= 10",
            "price < 10",
            "price <= 10",
            "price 5 TO 10",
            "price >= 0 AND stock = 0",
        ];
        let counts = cases.map(|expr| search(&index, &txn, expr, None).unwrap().len());
        snapshot!(format!("{counts:?}"), @"[1, 1, 2, 3, 2, 2]");
    }

    #[test]
    fn committed_ranges_never_leak_between_snapshots_or_into_a_writer() {
        let index = test_index();
        let old = index.read_txn().unwrap();
        let count = |txn: &RoTxn<'_>| search(&index, txn, "price >= 10", None).unwrap().len();
        let before = count(&old);

        let mut writer = index.write_txn().unwrap();
        index.add_documents_using_wtxn(&mut writer, documents!([{ "id": 1, "price": 1 }])).unwrap();
        let fields = index.fields_ids_map(&writer).unwrap();
        let pending = filter("price >= 10").evaluate(&writer, &index, &fields).unwrap().len();
        writer.commit().unwrap();

        let new = index.read_txn().unwrap();
        let counts = [before, pending, count(&new), count(&old), count(&new)];
        snapshot!(format!("{counts:?}"), @"[2, 1, 1, 2, 1]");
        let saved = index.range_cache.0.lock().unwrap().as_ref().unwrap().txnid;
        snapshot!(saved == new.txnid(), @"true");

        // A settings change invalidates both the data and the previous permission check.
        index.update_settings(|s| s.set_filterable_fields(Vec::new())).unwrap();
        let restricted = index.read_txn().unwrap();
        snapshot!(search(&index,&restricted,"price >= 10",None).is_err(), @"true");
    }

    #[test]
    fn equal_transaction_numbers_on_different_indexes_cannot_share_results() {
        let index = test_index();
        let other = test_index();
        let first = index.read_txn().unwrap();
        let second = other.read_txn().unwrap();
        snapshot!(first.txnid() == second.txnid(), @"true");
        let fields = index.fields_ids_map(&first).unwrap();
        let query = filter("price >= 10");
        index.range_cache.evaluate(&first, &index, &fields, &query).unwrap();
        snapshot!(index.range_cache.evaluate(&second, &index, &fields, &query).is_err(), @"true");
    }

    #[test]
    fn do_not_cache_compounds_or_keep_oversized_tokens() {
        let index = test_index();
        let txn = index.read_txn().unwrap();
        let fields = index.fields_ids_map(&txn).unwrap();
        let long = format!("price >= '{}'", "a".repeat(MAX_KEY_BYTES + 1));
        let cases = ["price >= 1 AND stock = 1", "price = 1", "price >= 1", &long];
        snapshot!(format!("{:?}", cases.map(|expr| RangeKey::new(&filter(expr), &fields).is_some())), @"[false, false, true, false]");
    }
}
