use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::ops::ControlFlow;
use std::sync::LazyLock;
use std::{fmt, mem};

use indexmap::IndexMap;
use ordered_float::OrderedFloat;
use rand::SeedableRng;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use zerodb_typed::types::{Bytes, DecodeIgnore};
use zerodb_typed::BytesDecode;

use crate::attribute_patterns::match_field_legacy;
use crate::codec::facet::{
    FacetGroupKey, FacetGroupKeyCodec, FacetGroupLazyValue, FacetGroupLazyValueCodec,
    FieldDocIdFacetF64Codec, FieldDocIdFacetStringCodec, OrderedF64Codec,
};
use crate::codec::{BytesRefCodec, StrRefCodec};
use crate::facet::FacetType;
use crate::filterable_attributes_rules::{filtered_matching_patterns, matching_features};
use crate::progress::Progress;
use crate::search::facet::facet_distribution_iter::{
    count_iterate_over_facet_distribution, lexicographically_iterate_over_facet_distribution,
};
use crate::search::facet::facet_values_from_document;
use crate::search::steps::FacetDistributionStep;
use crate::search::SearchThreads;
use crate::{
    fetch_from_env_or, CboRoaringBitmapCodec, Error, FieldId, FieldsIdsMap,
    FilterableAttributesRule, Index, PatternMatch, Result, UserError,
};

/// The default number of values by facets that will
/// be fetched from the key-value store.
pub const DEFAULT_VALUES_PER_FACET: usize = 100;

/// Threshold on the number of candidates that will make
/// the system to choose between linear or tree scanning.
const LINEAR_SCAN_CANDIDATES_THRESHOLD: u64 = 3000;

/// For a handful of matches, read the per-document keys directly. For broad
/// searches cap the work of counting ordinals and use the facet levels instead.
const MIN_COLUMN_CANDIDATES: u64 = 128;
const MAX_COLUMN_CANDIDATES: u64 = 65_536;

/// The number of candidates to use as a sample when
/// computing facet value counts.
const SAMPLE_CANDIDATES: usize = 1000;

/// How should we fetch the facets?
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderBy {
    /// By lexicographic order...
    #[default]
    Lexicographic,
    /// by number of docids in common...
    Count,
    /// Or by count based on a sample of docids?
    SampledCount,
}

impl Display for OrderBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OrderBy::Lexicographic => f.write_str("alphabetically"),
            OrderBy::Count => f.write_str("by count"),
            OrderBy::SampledCount => f.write_str("sampled by count"),
        }
    }
}

type Distributions = BTreeMap<String, IndexMap<String, u64>>;
type FacetStats = BTreeMap<String, (f64, f64)>;

pub(super) struct FieldDistribution {
    pub values: IndexMap<String, u64>,
    pub bounds: Option<(f64, f64)>,
}

/// A field of a facet distribution.
#[derive(Clone, Copy)]
struct FacetField<'a> {
    id: FieldId,
    name: &'a str,
    /// Whether the field has its per-document facet values
    /// (`field_id_docid_facet_f64s` and `field_id_docid_facet_strings`).
    has_docid_values: bool,
}

pub enum OrderByWithSample<'s> {
    Lexicographic,
    Count,
    SampledCount { sample: &'s RoaringBitmap },
}

pub struct FacetDistribution<'a> {
    facets: Option<HashMap<String, OrderBy>>,
    candidates: Option<RoaringBitmap>,
    max_values_per_facet: usize,
    default_order_by: OrderBy,
    rtxn: &'a zerodb_typed::RoTxn<'a>,
    index: &'a Index,
    fields_ids_map: &'a FieldsIdsMap,
    threads: Option<SearchThreads>,
}

impl<'a> FacetDistribution<'a> {
    pub fn new(
        rtxn: &'a zerodb_typed::RoTxn<'a>,
        index: &'a Index,
        fields_ids_map: &'a FieldsIdsMap,
    ) -> FacetDistribution<'a> {
        FacetDistribution {
            facets: None,
            candidates: None,
            max_values_per_facet: DEFAULT_VALUES_PER_FACET,
            default_order_by: OrderBy::default(),
            rtxn,
            index,
            fields_ids_map,
            threads: None,
        }
    }

    pub fn facets<I: IntoIterator<Item = (A, OrderBy)>, A: AsRef<str>>(
        &mut self,
        names_ordered_by: I,
    ) -> &mut Self {
        self.facets = Some(
            names_ordered_by
                .into_iter()
                .map(|(name, order_by)| (name.as_ref().to_string(), order_by))
                .collect(),
        );
        self
    }

    pub fn max_values_per_facet(&mut self, max: usize) -> &mut Self {
        self.max_values_per_facet = max;
        self
    }

    pub fn default_order_by(&mut self, order_by: OrderBy) -> &mut Self {
        self.default_order_by = order_by;
        self
    }

    pub fn candidates(&mut self, candidates: RoaringBitmap) -> &mut Self {
        self.candidates = Some(candidates);
        self
    }

    /// Lets the distribution and the stats compute their fields at the same time on these threads.
    ///
    /// `None`, the default, computes the fields one after the other on the calling thread.
    pub fn threads(&mut self, threads: Option<SearchThreads>) -> &mut Self {
        self.threads = threads;
        self
    }

    /// Returns normalized facet strings ordered by most count first
    /// of the provided candidates.
    ///
    /// The returned tuples corresponds to the normalized value,
    /// the first original value found, and the count.
    fn facet_distribution_from_sample(
        &self,
        field_id: FieldId,
        facet_type: FacetType,
        sample: &RoaringBitmap,
        candidates: &RoaringBitmap,
        distribution: &mut IndexMap<String, u64>,
    ) -> zerodb_typed::Result<()> {
        let limit = self.max_values_per_facet.saturating_sub(distribution.len());

        match facet_type {
            FacetType::String => {
                let mut normalized_distribution = HashMap::new();
                let mut key_buffer: Vec<_> = field_id.to_be_bytes().to_vec();

                // We collect the facet strings from the sample of documents
                let db = self.index.field_id_docid_facet_strings;
                for docid in sample {
                    key_buffer.truncate(mem::size_of::<FieldId>());
                    key_buffer.extend_from_slice(&docid.to_be_bytes());
                    let iter = db
                        .remap_key_type::<Bytes>()
                        .prefix_iter(self.rtxn, &key_buffer)?
                        .remap_key_type::<FieldDocIdFacetStringCodec>();

                    for result in iter {
                        let ((_, _, normalized_value), original) = result?;
                        let (_, count) = normalized_distribution
                            .entry(normalized_value)
                            .or_insert_with(|| (original, 0));
                        *count += 1;
                    }
                }

                // If the sample is equal to the candidates just skip
                // the retrieval and use the exhaustive sample counts.
                if sample.len() == candidates.len() {
                    let mut sorted: Vec<_> = normalized_distribution.into_iter().collect();
                    sorted.sort_unstable_by_key(|(_, count)| Reverse(*count));
                    for (_normalized_value, (original, count)) in sorted.into_iter().take(limit) {
                        distribution.insert(original.to_string(), count);
                    }

                    return Ok(());
                }

                let mut sorted_normalized_distribution = Vec::new();
                for (normalized_value, (original, _count)) in normalized_distribution {
                    let key = FacetGroupKey { field_id, level: 0, left_bound: normalized_value };
                    if let Some(FacetGroupLazyValue { size: _, bitmap_bytes }) = self
                        .index
                        .facet_id_string_docids
                        .remap_data_type::<FacetGroupLazyValueCodec>()
                        .get(self.rtxn, &key)?
                    {
                        // Note that we could compute only the cardinality instead
                        // of the whole set but the method doesn't exists.
                        let count = CboRoaringBitmapCodec::intersection_with_serialized(
                            bitmap_bytes,
                            candidates,
                        )?;
                        sorted_normalized_distribution.push((original, count.len()));
                    }
                }

                // Make sure the values are ordered by count, in descending order.
                sorted_normalized_distribution.sort_unstable_by_key(|(_, count)| Reverse(*count));

                let iter = sorted_normalized_distribution
                    .into_iter()
                    // Note we could avoid fetching too many facet values if we already have enough of them.
                    .take(limit)
                    .map(|(original, count)| (original.to_string(), count));
                distribution.extend(iter);
            }
            FacetType::Number => {
                let mut normalized_distribution = HashMap::new();
                let mut key_buffer: Vec<_> = field_id.to_be_bytes().to_vec();

                // We collect the facet numbers from the sample of documents
                let db = self.index.field_id_docid_facet_f64s;
                for docid in sample {
                    key_buffer.truncate(mem::size_of::<FieldId>());
                    key_buffer.extend_from_slice(&docid.to_be_bytes());
                    let iter = db
                        .remap_key_type::<Bytes>()
                        .prefix_iter(self.rtxn, &key_buffer)?
                        .remap_key_type::<FieldDocIdFacetF64Codec>();

                    for result in iter {
                        let ((_fid, _docid, value), ()) = result?;
                        *normalized_distribution.entry(OrderedFloat(value)).or_insert(0) += 1;
                    }
                }

                // If the sample is equal to the candidates just skip
                // the retrieval and use the exhaustive sample counts.
                if sample.len() == candidates.len() {
                    let mut sorted: Vec<_> = normalized_distribution.into_iter().collect();
                    sorted.sort_unstable_by_key(|(_, count)| Reverse(*count));
                    for (OrderedFloat(value), count) in sorted.into_iter().take(limit) {
                        distribution.insert(value.to_string(), count);
                    }

                    return Ok(());
                }

                let mut sorted_normalized_distribution = Vec::new();
                for (OrderedFloat(value), _count) in normalized_distribution {
                    let key = FacetGroupKey { field_id, level: 0, left_bound: value };
                    if let Some(FacetGroupLazyValue { size: _, bitmap_bytes }) = self
                        .index
                        .facet_id_f64_docids
                        .remap_data_type::<FacetGroupLazyValueCodec>()
                        .get(self.rtxn, &key)?
                    {
                        // Note that we could compute only the cardinality instead
                        // of the whole set but the method doesn't exists.
                        let count = CboRoaringBitmapCodec::intersection_with_serialized(
                            bitmap_bytes,
                            candidates,
                        )?;
                        sorted_normalized_distribution.push((value, count.len()));
                    }
                }

                // Make sure the values are ordered by count, in descending order.
                sorted_normalized_distribution.sort_unstable_by_key(|(_, count)| Reverse(*count));

                let iter = sorted_normalized_distribution
                    .into_iter()
                    // Note we could avoid fetching too many facet values if we already have enough of them.
                    .take(self.max_values_per_facet.saturating_sub(distribution.len()))
                    .map(|(value, count)| (value.to_string(), count));
                distribution.extend(iter);
            }
        }

        Ok(())
    }

    /// There is a small amount of candidates OR we ask for facet string values so we
    /// decide to iterate over the facet values of each one of them, one by one.
    fn facet_distribution_from_documents(
        &self,
        field_id: FieldId,
        facet_type: FacetType,
        candidates: &RoaringBitmap,
        distribution: &mut IndexMap<String, u64>,
    ) -> zerodb_typed::Result<()> {
        // Most fields use only one type. One lookup for the field can avoid
        // hundreds of empty per-document lookups in the other database.
        if candidates.len() >= 32 {
            let db = match facet_type {
                FacetType::Number => {
                    self.index.field_id_docid_facet_f64s.remap_types::<Bytes, DecodeIgnore>()
                }
                FacetType::String => {
                    self.index.field_id_docid_facet_strings.remap_types::<Bytes, DecodeIgnore>()
                }
            };
            if db.prefix_iter(self.rtxn, &field_id.to_be_bytes())?.next().transpose()?.is_none() {
                return Ok(());
            }
        }
        match facet_type {
            FacetType::Number => {
                let mut lexicographic_distribution = BTreeMap::new();
                let mut key_buffer: Vec<_> = field_id.to_be_bytes().to_vec();

                let db = self.index.field_id_docid_facet_f64s;
                for docid in candidates {
                    key_buffer.truncate(mem::size_of::<FieldId>());
                    key_buffer.extend_from_slice(&docid.to_be_bytes());
                    let iter = db
                        .remap_key_type::<Bytes>()
                        .prefix_iter(self.rtxn, &key_buffer)?
                        .remap_key_type::<FieldDocIdFacetF64Codec>();

                    for result in iter {
                        let ((_, _, value), ()) = result?;
                        *lexicographic_distribution.entry(value.to_string()).or_insert(0) += 1;
                    }
                }

                distribution.extend(
                    lexicographic_distribution
                        .into_iter()
                        .take(self.max_values_per_facet.saturating_sub(distribution.len())),
                );
            }
            FacetType::String => {
                let mut normalized_distribution = BTreeMap::new();
                let mut key_buffer: Vec<_> = field_id.to_be_bytes().to_vec();

                let db = self.index.field_id_docid_facet_strings;
                for docid in candidates {
                    key_buffer.truncate(mem::size_of::<FieldId>());
                    key_buffer.extend_from_slice(&docid.to_be_bytes());
                    let iter = db
                        .remap_key_type::<Bytes>()
                        .prefix_iter(self.rtxn, &key_buffer)?
                        .remap_key_type::<FieldDocIdFacetStringCodec>();

                    for result in iter {
                        let ((_, _, normalized_value), original_value) = result?;
                        let (_, count) = normalized_distribution
                            .entry(normalized_value)
                            .or_insert_with(|| (original_value, 0));
                        *count += 1;

                        // we'd like to break here if we have enough facet values, but we are collecting them by increasing docid,
                        // so higher ranked facets could be in later docids
                    }
                }

                let iter = normalized_distribution
                    .into_iter()
                    .take(self.max_values_per_facet.saturating_sub(distribution.len()))
                    .map(|(_normalized, (original, count))| (original.to_string(), count));
                distribution.extend(iter);
            }
        }

        Ok(())
    }

    /// There is too much documents, we use the facet levels to move throught
    /// the facet values, to find the candidates and values associated.
    fn facet_numbers_distribution_from_facet_levels(
        &self,
        field_id: FieldId,
        candidates: &RoaringBitmap,
        lexicographical_order: bool,
        distribution: &mut IndexMap<String, u64>,
    ) -> zerodb_typed::Result<()> {
        let search_function = if lexicographical_order {
            lexicographically_iterate_over_facet_distribution
        } else {
            count_iterate_over_facet_distribution
        };

        search_function(
            self.rtxn,
            self.index.facet_id_f64_docids.remap_key_type::<FacetGroupKeyCodec<BytesRefCodec>>(),
            field_id,
            candidates,
            |facet_key, nbr_docids, _| {
                let facet_key = OrderedF64Codec::bytes_decode(facet_key).unwrap();
                distribution.insert(facet_key.to_string(), nbr_docids);
                if distribution.len() == self.max_values_per_facet {
                    Ok(ControlFlow::Break(()))
                } else {
                    Ok(ControlFlow::Continue(()))
                }
            },
        )
    }

    fn facet_strings_distribution_from_facet_levels(
        &self,
        field: FacetField<'_>,
        candidates: &RoaringBitmap,
        lexicographical_order: bool,
        distribution: &mut IndexMap<String, u64>,
    ) -> Result<()> {
        let FacetField { id: field_id, name: field_name, has_docid_values } = field;
        let search_function = if lexicographical_order {
            lexicographically_iterate_over_facet_distribution
        } else {
            count_iterate_over_facet_distribution
        };

        let mut document_error = None;
        search_function(
            self.rtxn,
            self.index.facet_id_string_docids.remap_key_type::<FacetGroupKeyCodec<BytesRefCodec>>(),
            field_id,
            candidates,
            |facet_key, nbr_docids, any_docid| {
                let facet_key = StrRefCodec::bytes_decode(facet_key).unwrap();

                let key: (FieldId, _, &str) = (field_id, any_docid, facet_key);
                let optional_original_string = if has_docid_values {
                    self.index.field_id_docid_facet_strings.get(self.rtxn, &key)?
                } else {
                    None
                };

                let original_string = match optional_original_string {
                    Some(original_string) => original_string.to_owned(),
                    // The field has no per-document facet values: the original
                    // string is read from the document.
                    None if !has_docid_values => {
                        let values = match facet_values_from_document(
                            self.index,
                            self.rtxn,
                            self.fields_ids_map,
                            field_name,
                            any_docid,
                        ) {
                            Ok(values) => values,
                            Err(error) => {
                                document_error = Some(error);
                                return Ok(ControlFlow::Break(()));
                            }
                        };
                        values
                            .strings
                            .into_iter()
                            .find(|(key, _)| key == facet_key)
                            .map_or_else(|| facet_key.to_string(), |(_, original)| original)
                    }
                    None => {
                        tracing::error!(
                            "Missing original facet string. Using the normalized facet {} instead",
                            facet_key
                        );
                        facet_key.to_string()
                    }
                };

                distribution.insert(original_string, nbr_docids);
                if distribution.len() == self.max_values_per_facet {
                    Ok(ControlFlow::Break(()))
                } else {
                    Ok(ControlFlow::Continue(()))
                }
            },
        )?;

        match document_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn facet_values(
        &self,
        field: FacetField<'_>,
        order_by: OrderByWithSample,
    ) -> Result<FieldDistribution> {
        use FacetType::{Number, String};

        let field_id = field.id;
        let mut distribution = IndexMap::new();
        if let (OrderByWithSample::Lexicographic, Some(candidates)) = (&order_by, &self.candidates)
        {
            if (MIN_COLUMN_CANDIDATES..=MAX_COLUMN_CANDIDATES).contains(&candidates.len())
                && self.max_values_per_facet != 0
            {
                if let Some(column) =
                    self.index.numeric_columns.get_or_build(self.index, self.rtxn, field_id)?
                {
                    let linear = field.has_docid_values
                        && candidates.len() <= LINEAR_SCAN_CANDIDATES_THRESHOLD;
                    return Ok(column.distribution(candidates, linear, self.max_values_per_facet));
                }
            }
        }
        match (order_by, &self.candidates) {
            (OrderByWithSample::SampledCount { sample }, cnd) if field.has_docid_values => {
                let candidates;
                let candidates = match cnd {
                    Some(cnd) => cnd,
                    None => {
                        candidates = self.index.documents_ids(self.rtxn)?;
                        &candidates
                    }
                };

                self.facet_distribution_from_sample(
                    field_id,
                    String,
                    sample,
                    candidates,
                    &mut distribution,
                )?;
                self.facet_distribution_from_sample(
                    field_id,
                    Number,
                    sample,
                    candidates,
                    &mut distribution,
                )?;
            }
            (OrderByWithSample::Lexicographic, Some(candidates))
                if field.has_docid_values
                    && candidates.len() <= LINEAR_SCAN_CANDIDATES_THRESHOLD =>
            {
                // Classic search, candidates were specified, we must return facet values only related
                // to those candidates. We also enter here for facet strings for performance reasons.
                self.facet_distribution_from_documents(
                    field_id,
                    Number,
                    candidates,
                    &mut distribution,
                )?;
                self.facet_distribution_from_documents(
                    field_id,
                    String,
                    candidates,
                    &mut distribution,
                )?;
            }
            // A field without per-document facet values reads its values from the facet
            // bitmaps, and counts all of its candidates instead of a sample.
            (order_by, cnd) => {
                let candidates;
                let candidates = match &cnd {
                    Some(candidates) => candidates,
                    None => {
                        candidates = self.index.documents_ids(self.rtxn)?;
                        &candidates
                    }
                };

                let lexicographical_order = matches!(order_by, OrderByWithSample::Lexicographic);

                self.facet_numbers_distribution_from_facet_levels(
                    field_id,
                    candidates,
                    lexicographical_order,
                    &mut distribution,
                )?;
                self.facet_strings_distribution_from_facet_levels(
                    field,
                    candidates,
                    lexicographical_order,
                    &mut distribution,
                )?;
            }
        };

        Ok(FieldDistribution { values: distribution, bounds: None })
    }

    pub fn compute_stats(&self) -> Result<FacetStats> {
        self.remaining_stats(&FacetStats::new())
    }

    fn remaining_stats(&self, counted: &FacetStats) -> Result<FacetStats> {
        let candidates = if let Some(candidates) = self.candidates.as_ref() {
            candidates
        } else {
            return Ok(Default::default());
        };

        let filterable_attributes_rules = self.index.filterable_attributes_rules(self.rtxn)?;
        self.check_faceted_fields(&filterable_attributes_rules)?;

        let fields: Vec<_> = self
            .fields_ids_map
            .iter()
            .filter(|(_, name)| {
                !counted.contains_key(*name)
                    && self.select_field(name, &filterable_attributes_rules)
            })
            .collect();

        let stats_of = |(fid, name): (FieldId, &str)| -> Result<Option<(String, (f64, f64))>> {
            if candidates.len() <= MAX_COLUMN_CANDIDATES {
                if let Some(column) = self.index.numeric_columns.cached(self.rtxn, fid) {
                    return Ok(column.stats(candidates).map(|values| (name.to_string(), values)));
                }
            }
            let Some(min_value) = crate::search::facet::facet_min_value(
                self.index,
                self.rtxn,
                fid,
                candidates.clone(),
            )?
            else {
                return Ok(None);
            };
            let Some(max_value) = crate::search::facet::facet_max_value(
                self.index,
                self.rtxn,
                fid,
                candidates.clone(),
            )?
            else {
                return Ok(None);
            };
            Ok(Some((name.to_string(), (min_value, max_value))))
        };

        // the first error in field order is returned, as when computing one field after the other
        let stats: Vec<_> = match &self.threads {
            Some(threads) => threads.map(fields, stats_of).into_iter().collect::<Result<_>>()?,
            None => fields.into_iter().map(stats_of).collect::<Result<_>>()?,
        };
        let distribution = stats.into_iter().flatten().collect();

        Ok(distribution)
    }

    pub fn execute(&self, progress: &Progress) -> Result<Distributions> {
        self.count_fields(progress, &mut FacetStats::new())
    }

    /// Keep the numeric bounds obtained while counting, before truncating
    /// the distribution. Other fields still use the regular stats lookup.
    pub fn execute_with_stats(&self, progress: &Progress) -> Result<(Distributions, FacetStats)> {
        let mut stats = FacetStats::new();
        let distribution = self.count_fields(progress, &mut stats)?;
        let _step = progress.update_progress_scoped(FacetDistributionStep::ComputeFacetStats);
        if stats.len() != distribution.len() {
            stats.extend(self.remaining_stats(&stats)?);
        }
        Ok((distribution, stats))
    }

    fn count_fields(&self, progress: &Progress, stats: &mut FacetStats) -> Result<Distributions> {
        let _step =
            progress.update_progress_scoped(FacetDistributionStep::ComputeFacetDistribution);
        let filterable_attributes_rules = self.index.filterable_attributes_rules(self.rtxn)?;
        self.check_faceted_fields(&filterable_attributes_rules)?;

        let fields: Vec<_> = self
            .fields_ids_map
            .iter()
            .filter(|(_, name)| self.select_field(name, &filterable_attributes_rules))
            .map(|(fid, name)| {
                let order_by = self
                    .facets
                    .as_ref()
                    .and_then(|facets| facets.get(name).copied())
                    .unwrap_or(self.default_order_by);
                (fid, name, order_by)
            })
            .collect();

        // all the fields sorted by sampled count share one sample of the candidates
        let sample_candidates = if fields
            .iter()
            .any(|(_, _, order_by)| *order_by == OrderBy::SampledCount)
        {
            static SAMPLE_CANDIDATES_COUNT: LazyLock<usize> = LazyLock::new(|| {
                fetch_from_env_or("MEILI_EXPERIMENTAL_SAMPLE_CANDIDATE_COUNT", SAMPLE_CANDIDATES)
            });

            let candidates;
            let candidates = match self.candidates.as_ref() {
                Some(cnd) => cnd,
                None => {
                    candidates = self.index.documents_ids(self.rtxn)?;
                    &candidates
                }
            };

            let cardinality = candidates.len() as usize;
            // If there are less candidates than the sample we want...
            let sample = if *SAMPLE_CANDIDATES_COUNT >= cardinality {
                // ...we use all the candidates for the sample...
                candidates.clone()
            } else {
                // ...else we compute them by...
                let amount = SAMPLE_CANDIDATES_COUNT.min(cardinality);
                let mut rng = rand::rngs::SmallRng::seed_from_u64(42);
                // ...efficiently computing a set of indices to fetch from the candidates...
                let indexes = rand::seq::index::sample(&mut rng, cardinality, amount);

                // ...and constructing a RoaringBitmap from the fetched values from these indices.
                RoaringBitmap::from_iter(
                    indexes.into_iter().flat_map(|i| candidates.select(i as u32)),
                )
            };
            Some(sample)
        } else {
            None
        };

        // In the equality-only mode, the fields faceted only for equality filters have no
        // per-document facet values.
        let fields_metadata = if self.index.equality_only_facet_values(self.rtxn)? {
            Some(self.index.fields_ids_map_with_metadata(self.rtxn)?)
        } else {
            None
        };

        let values_of = |(fid, name, order_by): (FieldId, &str, OrderBy)| -> Result<(String, FieldDistribution)> {
            let order_by = match (order_by, sample_candidates.as_ref()) {
                (OrderBy::Lexicographic, _) => OrderByWithSample::Lexicographic,
                (OrderBy::Count, _) | (OrderBy::SampledCount, None) => OrderByWithSample::Count,
                (OrderBy::SampledCount, Some(sample)) => OrderByWithSample::SampledCount { sample },
            };
            let has_docid_values = match &fields_metadata {
                None => true,
                Some(fields_metadata) => fields_metadata
                    .metadata(fid)
                    .is_none_or(|meta| meta.require_facet_docid_values(&filterable_attributes_rules)),
            };
            let field = FacetField { id: fid, name, has_docid_values };
            let values = self.facet_values(field, order_by)?;
            Ok((name.to_string(), values))
        };

        let collect = |result: Result<(String, FieldDistribution)>| {
            let (name, field) = result?;
            if let Some(bounds) = field.bounds {
                stats.insert(name.clone(), bounds);
            }
            Ok((name, field.values))
        };
        // Collect on the caller in field order, including errors from parallel searches.
        match &self.threads {
            Some(threads) => threads.map(fields, values_of).into_iter().map(collect).collect(),
            None => fields.into_iter().map(values_of).map(collect).collect(),
        }
    }

    /// Select a field if it is filterable and in the facets.
    fn select_field(
        &self,
        name: &str,
        filterable_attributes_rules: &[FilterableAttributesRule],
    ) -> bool {
        // If the field is not filterable, we don't want to compute the facet distribution.
        if !matching_features(name, filterable_attributes_rules)
            .is_some_and(|(_, features)| features.is_filterable())
        {
            return false;
        }

        match &self.facets {
            Some(facets) => {
                // The list of facets provided by the user is a legacy pattern ("dog.age" must be selected with "dog").
                facets.keys().any(|key| match_field_legacy(key, name) == PatternMatch::Match)
            }
            None => true,
        }
    }

    /// Check if the fields in the facets are valid filterable fields.
    fn check_faceted_fields(
        &self,
        filterable_attributes_rules: &[FilterableAttributesRule],
    ) -> Result<()> {
        if let Some(facets) = &self.facets {
            for field in facets.keys() {
                let matched_rule = matching_features(field, filterable_attributes_rules);
                let is_filterable = matched_rule.is_some_and(|(_, f)| f.is_filterable());

                if !is_filterable {
                    let valid_patterns =
                        filtered_matching_patterns(filterable_attributes_rules, &|features| {
                            features.is_filterable()
                        })
                        .into_iter()
                        .map(String::from)
                        .collect();

                    return Err(Error::UserError(UserError::InvalidFacetsDistribution {
                        invalid_facet_pattern: field.to_string(),
                        valid_patterns,
                        // If the field matched a rule but that rule doesn't enable filtering,
                        // store the rule index for better error messages
                        matching_rule_index: matched_rule.map(|(rule_index, _)| rule_index),
                    }));
                }
            }
        }

        Ok(())
    }
}

impl fmt::Debug for FacetDistribution<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let FacetDistribution {
            facets,
            candidates,
            max_values_per_facet,
            default_order_by,
            rtxn: _,
            index: _,
            fields_ids_map: _,
            threads,
        } = self;

        f.debug_struct("FacetDistribution")
            .field("facets", facets)
            .field("candidates", candidates)
            .field("max_values_per_facet", max_values_per_facet)
            .field("default_order_by", default_order_by)
            .field("threads", threads)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use big_s::S;

    use crate::documents::mmap_from_objects;
    use crate::index::tests::TempIndex;
    use crate::progress::Progress;
    use crate::{milli_snap, FacetDistribution, FilterableAttributesRule, OrderBy};

    #[test]
    fn threads_give_the_same_distribution_and_stats() {
        use std::collections::BTreeMap;
        use std::num::NonZeroUsize;

        use indexmap::IndexMap;

        use crate::SearchThreads;

        let index = TempIndex::new();

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![
                    FilterableAttributesRule::Field(S("colour")),
                    FilterableAttributesRule::Field(S("size")),
                    FilterableAttributesRule::Field(S("price")),
                ])
            })
            .unwrap();

        let documents: Vec<_> = (0..2000)
            .map(|id| {
                let colour = ["Blue", "red", "Green", "black"][id % 4];
                serde_json::json!({
                    "id": id,
                    "colour": colour,
                    "size": id % 37,
                    "price": (id % 101) as f64 / 3.0,
                })
                .as_object()
                .unwrap()
                .clone()
            })
            .collect();
        index.add_documents(mmap_from_objects(documents)).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();
        let progress = Progress::quiet();
        let threads = SearchThreads::new(NonZeroUsize::new(4).unwrap()).unwrap();
        let candidates: roaring::RoaringBitmap = (0..2000).step_by(3).collect();

        for order_by in [OrderBy::Lexicographic, OrderBy::Count, OrderBy::SampledCount] {
            let compute = |threads: Option<SearchThreads>| {
                let mut distribution = FacetDistribution::new(&txn, &index, &fields_ids_map);
                distribution
                    .facets([("colour", order_by), ("size", order_by), ("price", order_by)])
                    .candidates(candidates.clone())
                    .max_values_per_facet(1000)
                    .threads(threads);
                (distribution.execute(&progress).unwrap(), distribution.compute_stats().unwrap())
            };

            let (single_distribution, single_stats) = compute(None);
            let (multi_distribution, multi_stats) = compute(Some(threads.clone()));
            if order_by == OrderBy::SampledCount {
                // Values with the same sampled count come in no set order, even on one thread:
                // compare them as sets.
                let sorted = |distribution: &BTreeMap<String, IndexMap<String, u64>>| {
                    distribution
                        .iter()
                        .map(|(field, values)| {
                            (field.clone(), values.clone().into_iter().collect())
                        })
                        .collect::<BTreeMap<String, BTreeMap<String, u64>>>()
                };
                assert_eq!(sorted(&single_distribution), sorted(&multi_distribution));
            } else {
                assert_eq!(single_distribution, multi_distribution, "order by {order_by}");
            }
            assert_eq!(single_stats, multi_stats, "order by {order_by}");
            assert_eq!(single_distribution.len(), 3);
            assert_eq!(single_stats.len(), 2);
        }
    }

    #[test]
    fn few_candidates_few_facet_values() {
        // All the tests here avoid using the code in `facet_distribution_iter` because there aren't
        // enough candidates.

        let index = TempIndex::new();

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![FilterableAttributesRule::Field(S("colour"))])
            })
            .unwrap();

        let documents = documents!([
            { "id": 0, "colour": "Blue" },
            { "id": 1, "colour": "  blue" },
            { "id": 2, "colour": "RED" }
        ]);

        index.add_documents(documents).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();

        let progress = Progress::quiet();
        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 2, "RED": 1}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates([0, 1, 2].iter().copied().collect())
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 2, "RED": 1}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates([1, 2].iter().copied().collect())
            .execute(&progress)
            .unwrap();

        // I think it would be fine if "  blue" was "Blue" instead.
        // We just need to get any non-normalised string I think, even if it's not in
        // the candidates
        milli_snap!(format!("{map:?}"), @r###"{"colour": {"  blue": 1, "RED": 1}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates([2].iter().copied().collect())
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"RED": 1}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates([0, 1, 2].iter().copied().collect())
            .max_values_per_facet(1)
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 2}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::Count)))
            .candidates([0, 1, 2].iter().copied().collect())
            .max_values_per_facet(1)
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 2}}"###);
    }

    #[test]
    fn many_candidates_few_facet_values() {
        let index = TempIndex::new_with_map_size(4096 * 10_000);

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![FilterableAttributesRule::Field(S("colour"))])
            })
            .unwrap();

        let facet_values = ["Red", "RED", " red ", "Blue", "BLUE"];

        let mut documents = vec![];
        for i in 0..10_000 {
            let document = serde_json::json!({
                "id": i,
                "colour": facet_values[i % 5],
            })
            .as_object()
            .unwrap()
            .clone();
            documents.push(document);
        }

        let documents = mmap_from_objects(documents);
        index.add_documents(documents).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();

        let progress = Progress::quiet();
        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 4000, "Red": 6000}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .max_values_per_facet(1)
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 4000}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..10_000).collect())
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 4000, "Red": 6000}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..5_000).collect())
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 2000, "Red": 3000}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..5_000).collect())
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 2000, "Red": 3000}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..5_000).collect())
            .max_values_per_facet(1)
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Blue": 2000}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::Count)))
            .candidates((0..5_000).collect())
            .max_values_per_facet(1)
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), @r###"{"colour": {"Red": 3000}}"###);
    }

    #[test]
    fn many_candidates_many_facet_values() {
        let index = TempIndex::new_with_map_size(4096 * 10_000);

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![FilterableAttributesRule::Field(S("colour"))])
            })
            .unwrap();

        let facet_values = (0..1000).map(|x| format!("{x:x}")).collect::<Vec<_>>();

        let mut documents = vec![];
        for i in 0..10_000 {
            let document = serde_json::json!({
                "id": i,
                "colour": facet_values[i % 1000],
            })
            .as_object()
            .unwrap()
            .clone();
            documents.push(document);
        }

        let documents = mmap_from_objects(documents);
        index.add_documents(documents).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();

        let progress = Progress::quiet();
        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), "no_candidates", @"ac9229ed5964d893af96a7076e2f8af5");

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .max_values_per_facet(2)
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), "no_candidates_with_max_2", @r###"{"colour": {"0": 10, "1": 10}}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..10_000).collect())
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_0_10_000", @"ac9229ed5964d893af96a7076e2f8af5");

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..5_000).collect())
            .execute(&progress)
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_0_5_000", @"825f23a4090d05756f46176987b7d992");
    }

    #[test]
    fn facet_stats() {
        let index = TempIndex::new_with_map_size(4096 * 10_000);

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![FilterableAttributesRule::Field(S("colour"))])
            })
            .unwrap();

        let facet_values = (0..1000).collect::<Vec<_>>();

        let mut documents = vec![];
        for i in 0..1000 {
            let document = serde_json::json!({
                "id": i,
                "colour": facet_values[i % 1000],
            })
            .as_object()
            .unwrap()
            .clone();
            documents.push(document);
        }

        let documents = mmap_from_objects(documents);
        index.add_documents(documents).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "no_candidates", @"{}");

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..1000).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_0_1000", @r###"{"colour": (0.0, 999.0)}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((217..777).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_217_777", @r###"{"colour": (217.0, 776.0)}"###);
    }

    #[test]
    fn facet_stats_array() {
        let index = TempIndex::new_with_map_size(4096 * 10_000);

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![FilterableAttributesRule::Field(S("colour"))])
            })
            .unwrap();

        let facet_values = (0..1000).collect::<Vec<_>>();

        let mut documents = vec![];
        for i in 0..1000 {
            let document = serde_json::json!({
                "id": i,
                "colour": [facet_values[i % 1000], facet_values[i % 1000] + 1000],
            })
            .as_object()
            .unwrap()
            .clone();
            documents.push(document);
        }

        let documents = mmap_from_objects(documents);
        index.add_documents(documents).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "no_candidates", @"{}");

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..1000).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_0_1000", @r###"{"colour": (0.0, 1999.0)}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((217..777).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_217_777", @r###"{"colour": (217.0, 1776.0)}"###);
    }

    #[test]
    fn facet_stats_mixed_array() {
        let index = TempIndex::new_with_map_size(4096 * 10_000);

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![FilterableAttributesRule::Field(S("colour"))])
            })
            .unwrap();

        let facet_values = (0..1000).collect::<Vec<_>>();

        let mut documents = vec![];
        for i in 0..1000 {
            let document = serde_json::json!({
                "id": i,
                "colour": [facet_values[i % 1000], format!("{}", facet_values[i % 1000] + 1000)],
            })
            .as_object()
            .unwrap()
            .clone();
            documents.push(document);
        }

        let documents = mmap_from_objects(documents);
        index.add_documents(documents).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "no_candidates", @"{}");

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..1000).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_0_1000", @r###"{"colour": (0.0, 999.0)}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((217..777).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_217_777", @r###"{"colour": (217.0, 776.0)}"###);
    }

    #[test]
    fn facet_mixed_values() {
        let index = TempIndex::new_with_map_size(4096 * 10_000);

        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![FilterableAttributesRule::Field(S("colour"))])
            })
            .unwrap();

        let facet_values = (0..1000).collect::<Vec<_>>();

        let mut documents = vec![];
        for i in 0..1000 {
            let document = if i % 2 == 0 {
                serde_json::json!({
                    "id": i,
                    "colour": [facet_values[i % 1000], facet_values[i % 1000] + 1000],
                })
            } else {
                serde_json::json!({
                    "id": i,
                    "colour": format!("{}", facet_values[i % 1000] + 10000),
                })
            };
            let document = document.as_object().unwrap().clone();
            documents.push(document);
        }

        let documents = mmap_from_objects(documents);
        index.add_documents(documents).unwrap();

        let txn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&txn).unwrap();

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "no_candidates", @"{}");

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((0..1000).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_0_1000", @r###"{"colour": (0.0, 1998.0)}"###);

        let map = FacetDistribution::new(&txn, &index, &fields_ids_map)
            .facets(iter::once(("colour", OrderBy::default())))
            .candidates((217..777).collect())
            .compute_stats()
            .unwrap();

        milli_snap!(format!("{map:?}"), "candidates_217_777", @r###"{"colour": (218.0, 1776.0)}"###);
    }
}
