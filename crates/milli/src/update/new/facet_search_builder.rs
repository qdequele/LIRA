use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};

use charabia::normalizer::NormalizerOption;
use charabia::{Language, Normalize, StrDetection, Token};
use grenad::Sorter;
use zerodb_typed::types::{Bytes, SerdeJson};
use zerodb_typed::{BytesDecode, BytesEncode, RoTxn, RwTxn};

use super::fst_merger_builder::FstMergerBuilder;
use super::KvReaderDelAdd;
use crate::attribute_patterns::PatternMatch;
use crate::codec::facet::FacetGroupKey;
use crate::update::del_add::{DelAdd, KvWriterDelAdd};
use crate::update::{create_sorter, MergeDeladdBtreesetString};
use crate::{
    BEU16StrCodec, FieldId, FieldIdMapMissingEntry, FilterableAttributesFeatures,
    FilterableAttributesRule, GlobalFieldsIdsMap, Index, InternalError, LocalizedAttributesRule,
    Result, MAX_FACET_VALUE_LENGTH,
};

pub struct FacetSearchBuilder<'indexer> {
    registered_facets: HashMap<FieldId, usize>,
    normalized_facet_string_docids_sorter: Sorter<MergeDeladdBtreesetString>,
    global_fields_ids_map: GlobalFieldsIdsMap<'indexer>,
    localized_attributes_rules: Vec<LocalizedAttributesRule>,
    filterable_attributes_rules: Vec<FilterableAttributesRule>,
    // Buffered data below
    buffer: Vec<u8>,
    localized_field_ids: HashMap<FieldId, Option<Vec<Language>>>,
}

impl<'indexer> FacetSearchBuilder<'indexer> {
    pub fn new(
        global_fields_ids_map: GlobalFieldsIdsMap<'indexer>,
        localized_attributes_rules: Vec<LocalizedAttributesRule>,
        filterable_attributes_rules: Vec<FilterableAttributesRule>,
    ) -> Self {
        let registered_facets = HashMap::new();
        let normalized_facet_string_docids_sorter = create_sorter(
            grenad::SortAlgorithm::Stable,
            MergeDeladdBtreesetString,
            grenad::CompressionType::None,
            None,
            None,
            Some(0),
            true,
        );

        Self {
            registered_facets,
            normalized_facet_string_docids_sorter,
            buffer: Vec::new(),
            global_fields_ids_map,
            localized_attributes_rules,
            filterable_attributes_rules,
            localized_field_ids: HashMap::new(),
        }
    }

    pub fn register_from_key(
        &mut self,
        deladd: DelAdd,
        facet_key: FacetGroupKey<&str>,
    ) -> Result<()> {
        let FacetGroupKey { field_id, level: _level, left_bound } = facet_key;

        let filterable_attributes_features = self.filterable_attributes_features(field_id)?;

        // if facet search is disabled, we don't need to register the facet
        if !filterable_attributes_features.is_facet_searchable() {
            return Ok(());
        };

        if deladd == DelAdd::Addition {
            self.registered_facets.entry(field_id).and_modify(|count| *count += 1).or_insert(1);
        }

        let locales = self.locales(field_id);
        let hyper_normalized_value = normalize_facet_string(left_bound, locales);

        let set = BTreeSet::from_iter(std::iter::once(left_bound));

        // as the facet string is the same, we can put the deletion and addition in the same obkv.
        self.buffer.clear();
        let mut obkv = KvWriterDelAdd::new(&mut self.buffer);
        let val = SerdeJson::bytes_encode(&set).map_err(zerodb_typed::Error::Encoding)?;
        obkv.insert(deladd, val)?;
        obkv.finish()?;

        let key: (u16, &str) = (field_id, hyper_normalized_value.as_ref());
        let key_bytes = BEU16StrCodec::bytes_encode(&key).map_err(zerodb_typed::Error::Encoding)?;
        self.normalized_facet_string_docids_sorter.insert(key_bytes, &self.buffer)?;

        Ok(())
    }

    fn filterable_attributes_features(
        &mut self,
        field_id: u16,
    ) -> Result<FilterableAttributesFeatures> {
        let Some(filterable_attributes_features) =
            self.global_fields_ids_map.metadata(field_id).map(|metadata| {
                metadata.filterable_attributes_features(&self.filterable_attributes_rules)
            })
        else {
            return Err(InternalError::FieldIdMapMissingEntry(FieldIdMapMissingEntry::FieldId {
                field_id,
                process: "facet_search_builder::register_from_key",
            })
            .into());
        };
        Ok(filterable_attributes_features)
    }

    fn locales(&mut self, field_id: FieldId) -> Option<&[Language]> {
        if let Entry::Vacant(e) = self.localized_field_ids.entry(field_id) {
            let Some(field_name) = self.global_fields_ids_map.name(field_id) else {
                unreachable!("Field id {field_id} not found in the global fields ids map");
            };

            let locales = self
                .localized_attributes_rules
                .iter()
                .find(|rule| rule.match_str(field_name) == PatternMatch::Match)
                .map(|rule| rule.locales.clone());

            e.insert(locales);
        }

        self.localized_field_ids.get(&field_id).unwrap().as_deref()
    }

    #[tracing::instrument(level = "trace", skip_all, target = "indexing::facet_fst")]
    pub fn merge_and_write(self, index: &Index, wtxn: &mut RwTxn, rtxn: &RoTxn) -> Result<()> {
        tracing::trace!("merge facet strings for facet search: {:?}", self.registered_facets);

        let reader = self.normalized_facet_string_docids_sorter.into_reader_cursors()?;
        let mut builder = grenad::MergerBuilder::new(MergeDeladdBtreesetString);
        builder.extend(reader);

        let database = index.facet_id_normalized_string_strings.remap_types::<Bytes, Bytes>();

        let mut merger_iter = builder.build().into_stream_merger_iter()?;
        let mut current_field_id = None;
        let mut fst;
        let mut fst_merger_builder: Option<FstMergerBuilder> = None;
        while let Some((key, deladd)) = merger_iter.next()? {
            let (field_id, normalized_facet_string) =
                BEU16StrCodec::bytes_decode(key).map_err(zerodb_typed::Error::Encoding)?;

            let previous = database.get(rtxn, key)?;
            let deladd: &KvReaderDelAdd = deladd.into();
            let del = deladd.get(DelAdd::Deletion);
            let add = deladd.get(DelAdd::Addition);

            // Several spellings may share a normalized key. A change to the set
            // of spellings alone does not require rebuilding the field's FST.
            let change = match merge_btreesets(previous, del, add)? {
                Operation::Write(value) => {
                    database.put(wtxn, key, &value)?;
                    if previous.is_some() {
                        continue;
                    }
                    DelAdd::Addition
                }
                Operation::Delete => {
                    database.delete(wtxn, key)?;
                    DelAdd::Deletion
                }
                Operation::Ignore => continue,
            };

            if current_field_id != Some(field_id) {
                if let (Some(current_field_id), Some(fst_merger_builder)) =
                    (current_field_id, fst_merger_builder)
                {
                    let mmap = fst_merger_builder.build(&mut callback)?;
                    index.facet_id_string_fst.remap_data_type::<Bytes>().put(
                        wtxn,
                        &current_field_id,
                        &mmap,
                    )?;
                }

                fst = index.facet_id_string_fst.get(rtxn, &field_id)?;
                fst_merger_builder = Some(FstMergerBuilder::new(fst.as_ref())?);
                current_field_id = Some(field_id);
            }

            fst_merger_builder.as_mut().unwrap().register(
                change,
                normalized_facet_string.as_bytes(),
                &mut callback,
            )?;
        }

        if let (Some(field_id), Some(fst_merger_builder)) = (current_field_id, fst_merger_builder) {
            let mmap = fst_merger_builder.build(&mut callback)?;
            index.facet_id_string_fst.remap_data_type::<Bytes>().put(wtxn, &field_id, &mmap)?;
        }

        Ok(())
    }
}

fn callback(_bytes: &[u8], _deladd: DelAdd) -> Result<()> {
    Ok(())
}

fn merge_btreesets(
    current: Option<&[u8]>,
    del: Option<&[u8]>,
    add: Option<&[u8]>,
) -> Result<Operation> {
    let mut result: BTreeSet<String> = match current {
        Some(current) => SerdeJson::bytes_decode(current).map_err(zerodb_typed::Error::Encoding)?,
        None => BTreeSet::new(),
    };
    if let Some(del) = del {
        let del: BTreeSet<String> =
            SerdeJson::bytes_decode(del).map_err(zerodb_typed::Error::Encoding)?;
        result = result.difference(&del).cloned().collect();
    }
    if let Some(add) = add {
        let add: BTreeSet<String> =
            SerdeJson::bytes_decode(add).map_err(zerodb_typed::Error::Encoding)?;
        result.extend(add);
    }

    // An empty set serializes to the non-empty byte sequence `[]`.
    if result.is_empty() {
        return Ok(if current.is_some() { Operation::Delete } else { Operation::Ignore });
    }
    let result =
        SerdeJson::bytes_encode(&result).map_err(zerodb_typed::Error::Encoding)?.into_owned();
    if Some(result.as_ref()) == current {
        Ok(Operation::Ignore)
    } else {
        Ok(Operation::Write(result))
    }
}

/// Normalizes the facet string and truncates it to the max length.
fn normalize_facet_string(facet_string: &str, locales: Option<&[Language]>) -> String {
    let options: NormalizerOption = NormalizerOption { lossy: true, ..Default::default() };
    let mut detection = StrDetection::new(facet_string, locales);

    let script = detection.script();
    // Detect the language of the facet string only if several locales are explicitly provided.
    let language = match locales {
        Some(&[language]) => Some(language),
        Some(multiple_locales) if multiple_locales.len() > 1 => detection.language(),
        _ => None,
    };

    let token = Token {
        lemma: std::borrow::Cow::Borrowed(facet_string),
        script,
        language,
        ..Default::default()
    };

    // truncate the facet string to the max length
    token
        .normalize(&options)
        .lemma
        .char_indices()
        .take_while(|(idx, _)| *idx < MAX_FACET_VALUE_LENGTH)
        .map(|(_, c)| c)
        .collect()
}

enum Operation {
    Write(Vec<u8>),
    Delete,
    Ignore,
}

#[cfg(test)]
mod tests {
    use zerodb_typed::types::Bytes;

    use crate::documents::mmap_from_objects;
    use crate::index::tests::TempIndex;
    use crate::FilterableAttributesRule;

    #[test]
    fn facet_search_updates_match_a_full_rebuild() {
        let batch = |count, version: &str| {
            mmap_from_objects((0..count).map(|id| {
                let doc = serde_json::json!({
                    "id": id,
                    "tag": format!("{version}{id}"),
                    "group": if id == 0 { version } else { "common" },
                });
                doc.as_object().unwrap().clone()
            }))
        };
        for ordered in [false, true] {
            let mut index = TempIndex::new();
            index.indexer_config.ordered_index_writes = ordered;
            index
                .update_settings(|s| {
                    s.set_filterable_fields(vec![
                        FilterableAttributesRule::Field("tag".into()),
                        FilterableAttributesRule::Field("group".into()),
                    ]);
                })
                .unwrap();
            let entries = || {
                let txn = index.read_txn().unwrap();
                [
                    index.facet_id_string_fst.remap_types::<Bytes, Bytes>(),
                    index.facet_id_normalized_string_strings.remap_types::<Bytes, Bytes>(),
                ]
                .map(|db| {
                    db.iter(&txn)
                        .unwrap()
                        .map(|entry| {
                            let (key, value) = entry.unwrap();
                            (key.to_vec(), value.to_vec())
                        })
                        .collect::<Vec<_>>()
                })
            };

            index.add_documents(batch(1200, "initial")).unwrap();
            // A large update forces a scan, then a point edit uses individual
            // keys. In both cases the small second field changes as well.
            for (count, version) in [(600, "bulk"), (1, "single")] {
                index.add_documents(batch(count, version)).unwrap();
                let updated = entries();
                meili_snap::snapshot!(updated[1].len(), @"1202");
                index.update_settings(|s| s.set_facet_search(false)).unwrap();
                assert!(entries().iter().all(Vec::is_empty));
                index.update_settings(|s| s.set_facet_search(true)).unwrap();
                assert!(updated == entries(), "ordered={ordered}, update={version}");
            }
        }
    }

    #[test]
    fn facet_dictionary_keeps_a_key_until_its_last_spelling_disappears() {
        let index = TempIndex::new();
        index
            .update_settings(|s| {
                s.set_filterable_fields(vec![FilterableAttributesRule::Field("tag".into())]);
            })
            .unwrap();

        // Both spellings share a normalized key. Updating its set of spellings
        // should neither lose the remaining spelling nor leave an empty key.
        let mut states = Vec::new();
        for tags in [vec!["cafe", "café"], vec!["café"], vec!["cafe"], vec![], vec!["café"]] {
            let doc = serde_json::json!({"id": 0, "tag": tags});
            index.add_documents(mmap_from_objects([doc.as_object().unwrap().clone()])).unwrap();
            let txn = index.read_txn().unwrap();
            let fid = index.fields_ids_map(&txn).unwrap().id("tag").unwrap();
            let fst = index.facet_id_string_fst.get(&txn, &fid).unwrap().unwrap();
            let values =
                index.facet_id_normalized_string_strings.get(&txn, &(fid, "cafe")).unwrap();
            if let Some(spellings) = &values {
                let expected = tags.iter().map(|s| crate::normalize_facet(s)).collect();
                assert_eq!(spellings, &expected);
            }
            states.push((fst.contains("cafe"), values.map(|set| set.len())));
        }
        meili_snap::snapshot!(format!("{states:?}"), @"[(true, Some(2)), (true, Some(1)), (true, Some(1)), (false, None), (true, Some(1))]");
    }
}
