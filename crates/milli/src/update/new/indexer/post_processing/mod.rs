use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::iter;
use zerodb_typed::TxnRead;

use either::Either;
use facet_bulk::generate_facet_levels;
use fst::Streamer;
use itertools::{merge_join_by, EitherOrBoth};
use zerodb_typed::types::{Bytes, DecodeIgnore, Str, Unit};
use zerodb_typed::{Database, RwTxn};

use super::document_changes::IndexingContext;
use crate::codec::facet::{FacetGroupKey, FacetGroupKeyCodec};
use crate::codec::{BytesRefCodec, StrRefCodec};
use crate::facet::FacetType;
use crate::fields_ids_map::metadata::Metadata;
use crate::index::main_key::{WORDS_FST_KEY, WORDS_PREFIXES_FST_KEY};
use crate::index::PrefixSearch;
use crate::progress::Progress;
use crate::search::facet::get_highest_level;
use crate::update::del_add::DelAdd;
use crate::update::facet::new_incremental::FacetsUpdateIncremental;
use crate::update::facet::{FACET_GROUP_SIZE, FACET_MAX_GROUP_SIZE, FACET_MIN_LEVEL_SIZE};
use crate::update::new::facet_search_builder::FacetSearchBuilder;
use crate::update::new::indexer::word_delta::ChangedWords;
use crate::update::new::indexer::{MiniString, WordDelta};
use crate::update::new::merger::{FacetFieldIdDelta, FacetSearchDelta};
use crate::update::new::steps::{IndexingStep, PostProcessingFacets, PostProcessingWords};
use crate::update::new::word_fst_builder::{PrefixData, WordFstBuilder};
use crate::update::new::words_prefix_docids::{
    compute_exact_word_prefix_docids, compute_word_prefix_docids, compute_word_prefix_fid_docids,
    compute_word_prefix_position_docids, PrefixChanges,
};
use crate::update::new::FacetFieldIdsDelta;
use crate::update::FacetsUpdateBulk;
use crate::{FieldId, GlobalFieldsIdsMap, Index, PatternMatch, Result};

mod facet_bulk;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UpdateKind {
    Documents,
    Settings,
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing")]
pub(super) fn post_process(
    indexing_context: IndexingContext,
    wtxn: &mut RwTxn<'_>,
    mut global_fields_ids_map: GlobalFieldsIdsMap<'_>,
    word_delta: &WordDelta,
    mut facet_field_ids_delta: FacetFieldIdsDelta,
    kind: UpdateKind,
) -> Result<()> {
    let index = indexing_context.index;
    indexing_context.progress.update_progress(IndexingStep::PostProcessingFacets);
    // Level construction consumes the delta. Settings can change which fields are
    // searchable even when no level-zero posting has changed.
    let facet_search = match kind {
        UpdateKind::Documents => Some(facet_field_ids_delta.take_facet_search()),
        UpdateKind::Settings => None,
    };
    compute_facet_level_database(
        index,
        wtxn,
        facet_field_ids_delta,
        &mut global_fields_ids_map,
        indexing_context.grenad_parameters.equality_only_number_levels,
        indexing_context.progress,
    )?;
    if !matches!(&facet_search, Some(FacetSearchDelta::Values(values)) if values.is_empty()) {
        compute_facet_search_database(
            index,
            wtxn,
            global_fields_ids_map,
            facet_search,
            indexing_context.progress,
        )?;
    }
    indexing_context.progress.update_progress(IndexingStep::PostProcessingWords);
    // Only a change in vocabulary can change the word, stem and prefix dictionaries.
    // The postings for existing prefixes may still change, even for a position-only edit.
    if kind == UpdateKind::Documents && word_delta.added_or_deleted_words().next().is_none() {
        if word_delta.has_posting_changes()
            && index.prefix_search(wtxn)?.unwrap_or_default() == PrefixSearch::IndexingTime
        {
            compute_prefix_database(index, wtxn, word_delta, None, indexing_context.progress)?;
        }
        return Ok(());
    }
    let prefix_data = compute_word_fst(index, wtxn, word_delta, indexing_context.progress)?;
    compute_stems_fst(index, wtxn, word_delta)?;
    if let Some(prefix_data) = prefix_data {
        compute_prefix_database(
            index,
            wtxn,
            word_delta,
            Some(&prefix_data),
            indexing_context.progress,
        )?;
    }

    Ok(())
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    target = "indexing::post_processing",
    name = "prefix"
)]
fn compute_prefix_database(
    index: &Index,
    wtxn: &mut RwTxn,
    word_delta: &WordDelta,
    prefix_data: Option<&PrefixData>,
    progress: &Progress,
) -> Result<()> {
    progress.update_progress(PostProcessingWords::ComputePrefixes);
    // The index as it was before the batch.
    let rtxn = index.read_txn()?;
    let old_prefix_fst = index.words_prefixes_fst(&rtxn)?;
    let (prefix_fst, created, removed) = if let Some(data) = prefix_data {
        let fst = fst::Set::new(&data.prefixes_fst_mmap[..])?;
        let created = prefixes_only_in(&fst, &old_prefix_fst)?;
        let removed = prefixes_only_in(&old_prefix_fst, &fst)?;
        (fst, created, removed)
    } else {
        (fst::Set::new(old_prefix_fst.as_fst().as_bytes())?, BTreeSet::new(), BTreeSet::new())
    };

    let context = PrefixContext {
        prefix_fst: &prefix_fst,
        created: &created,
        removed: &removed,
        word_count: index.word_docids.len(&rtxn)?,
    };
    let other_databases = word_delta.other_databases.as_ref();

    // A settings change or a new dictionary can create whole prefix keys.
    // In that case, or after a single overflow, use the normal updater.
    if let Some(edits) = other_databases
        .and_then(|dbs| dbs.prefixes.as_ref())
        .filter(|edits| prefix_data.is_none() && edits.complete())
    {
        progress.update_progress(PostProcessingWords::WordPrefixDocids);
        edits.words.apply::<0>(index.word_prefix_docids.remap_key_type(), wtxn, &prefix_fst)?;
        progress.update_progress(PostProcessingWords::ExactWordPrefixDocids);
        edits.exact.apply::<0>(
            index.exact_word_prefix_docids.remap_key_type(),
            wtxn,
            &prefix_fst,
        )?;
        progress.update_progress(PostProcessingWords::WordPrefixFieldIdDocids);
        edits.fields.apply::<3>(
            index.word_prefix_fid_docids.remap_key_type(),
            wtxn,
            &prefix_fst,
        )?;
        progress.update_progress(PostProcessingWords::WordPrefixPositionDocids);
        edits.positions.apply::<3>(
            index.word_prefix_position_docids.remap_key_type(),
            wtxn,
            &prefix_fst,
        )?;
        return Ok(());
    }

    progress.update_progress(PostProcessingWords::WordPrefixDocids);
    let changes = context.word_changes(word_delta, other_databases.is_some())?;
    compute_word_prefix_docids(wtxn, index, &changes)?;

    progress.update_progress(PostProcessingWords::ExactWordPrefixDocids);
    let changed = other_databases.map(|changed| &changed.exact_word_docids);
    let changes = context.other_changes(word_delta, changed)?;
    compute_exact_word_prefix_docids(wtxn, index, &changes)?;

    progress.update_progress(PostProcessingWords::WordPrefixFieldIdDocids);
    let changed = other_databases.map(|changed| &changed.word_fid_docids);
    let changes = context.other_changes(word_delta, changed)?;
    compute_word_prefix_fid_docids(wtxn, index, &changes)?;

    progress.update_progress(PostProcessingWords::WordPrefixPositionDocids);
    let changed = other_databases.map(|changed| &changed.word_position_docids);
    let changes = context.other_changes(word_delta, changed)?;
    compute_word_prefix_position_docids(wtxn, index, &changes)?;

    Ok(())
}

/// What is needed to tell how a batch changes a prefix database.
struct PrefixContext<'a> {
    /// The prefixes that are stored after the batch.
    prefix_fst: &'a fst::Set<&'a [u8]>,
    /// The prefixes that are stored since this batch.
    created: &'a BTreeSet<MiniString>,
    /// The prefixes that are no longer stored.
    removed: &'a BTreeSet<MiniString>,
    /// The number of words of the index before the batch.
    word_count: u64,
}

impl<'a> PrefixContext<'a> {
    /// The changes of the prefix database of the word docids database.
    fn word_changes(&self, word_delta: &'a WordDelta, update: bool) -> Result<PrefixChanges<'a>> {
        self.changes(
            word_delta.added_or_modified_words().collect(),
            word_delta.deleted_words(),
            update,
        )
    }

    /// The changes of the prefix database of another word database, from its changed words.
    fn other_changes(
        &self,
        word_delta: &'a WordDelta,
        changed: Option<&'a ChangedWords>,
    ) -> Result<PrefixChanges<'a>> {
        match changed {
            Some(changed) => self.changes(
                changed.written.iter().map(String::as_str).collect(),
                changed.deleted.iter().map(String::as_str),
                true,
            ),
            // The indexer did not record the changed words of this database.
            None => self.word_changes(word_delta, false),
        }
    }

    /// The changes of a prefix database, from the sorted words that have written entries and
    /// the sorted words that have deleted entries in its word database.
    ///
    /// The prefixes that exist since this batch, and the prefixes of the words that have
    /// deleted entries, are computed from all their words. With `update`, the other prefixes
    /// of the words that have written entries are updated from these words alone, unless the
    /// batch changes so many words that reading them all is no cheaper than computing the
    /// prefixes.
    fn changes(
        &self,
        written: Vec<&'a str>,
        deleted: impl Iterator<Item = &'a str>,
        update: bool,
    ) -> Result<PrefixChanges<'a>> {
        let mut full = self.created.clone();
        full.extend(compute_prefixes(self.prefix_fst, deleted)?);
        if update && written.len() as u64 * 2 <= self.word_count {
            Ok(PrefixChanges {
                full,
                removed: self.removed,
                written_words: written,
                stored_prefixes: Some(self.prefix_fst),
            })
        } else {
            full.extend(compute_prefixes(self.prefix_fst, written)?);
            Ok(PrefixChanges::full_only(full, self.removed))
        }
    }
}

/// The prefixes that are in `left` and not in `right`.
fn prefixes_only_in<A, B>(left: &fst::Set<A>, right: &fst::Set<B>) -> Result<BTreeSet<MiniString>>
where
    A: AsRef<[u8]>,
    B: AsRef<[u8]>,
{
    let mut output = BTreeSet::new();
    let mut stream = left.op().add(right).difference();
    while let Some(prefix) = stream.next() {
        // Prefixes are 4 bytes or less
        if let Some(prefix) = MiniString::new(std::str::from_utf8(prefix)?) {
            output.insert(prefix);
        }
    }
    Ok(output)
}

/// Computes the `modified` prefixes from all the words that start with them.
#[tracing::instrument(
    level = "trace",
    skip_all,
    target = "indexing::post_processing",
    name = "prefix_from_sources"
)]
pub(crate) fn compute_prefix_database_from_sources(
    index: &Index,
    wtxn: &mut RwTxn,
    modified: &BTreeSet<MiniString>,
    deleted: &BTreeSet<MiniString>,
    progress: &Progress,
) -> Result<()> {
    let changes = PrefixChanges::full_only(modified.clone(), deleted);

    progress.update_progress(PostProcessingWords::WordPrefixDocids);
    compute_word_prefix_docids(wtxn, index, &changes)?;

    progress.update_progress(PostProcessingWords::ExactWordPrefixDocids);
    compute_exact_word_prefix_docids(wtxn, index, &changes)?;

    progress.update_progress(PostProcessingWords::WordPrefixFieldIdDocids);
    compute_word_prefix_fid_docids(wtxn, index, &changes)?;

    progress.update_progress(PostProcessingWords::WordPrefixPositionDocids);
    compute_word_prefix_position_docids(wtxn, index, &changes)?;

    Ok(())
}

/// Computes the `word_prefix_position_docids` of the `modified` prefixes from all the words
/// that start with them.
pub(crate) fn compute_word_prefix_position_docids_from_sources(
    index: &Index,
    wtxn: &mut RwTxn,
    modified: &BTreeSet<MiniString>,
    progress: &Progress,
) -> Result<()> {
    let removed = BTreeSet::new();
    let changes = PrefixChanges::full_only(modified.clone(), &removed);
    progress.update_progress(PostProcessingWords::WordPrefixPositionDocids);
    compute_word_prefix_position_docids(wtxn, index, &changes)
}

/// Computes the `word_prefix_fid_docids` of the `modified` prefixes from all the words
/// that start with them.
pub(crate) fn compute_word_prefix_fid_docids_from_sources(
    index: &Index,
    wtxn: &mut RwTxn,
    modified: &BTreeSet<MiniString>,
    progress: &Progress,
) -> Result<()> {
    let removed = BTreeSet::new();
    let changes = PrefixChanges::full_only(modified.clone(), &removed);
    progress.update_progress(PostProcessingWords::WordPrefixFieldIdDocids);
    compute_word_prefix_fid_docids(wtxn, index, &changes)
}

/// The words must be sorted.
fn compute_prefixes<'a, I>(prefix_fst: &fst::Set<&[u8]>, words: I) -> Result<BTreeSet<MiniString>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut iter = words.into_iter();
    let mut prefix_stream = prefix_fst.stream();
    let mut current_prefix = match prefix_stream.next() {
        Some(current) => current,
        None => return Ok(BTreeSet::new()),
    };
    let mut current_word = match iter.next() {
        Some(current) => current,
        None => return Ok(BTreeSet::new()),
    };

    let mut output = BTreeSet::new();
    loop {
        // Current prefixes are only inserted once and each prefix is only inserted once.
        if current_word.as_bytes().starts_with(current_prefix) {
            let current_prefix = std::str::from_utf8(current_prefix)?;
            // safety: Prefixes are 3 bytes or less
            let current_prefix = MiniString::new(current_prefix).unwrap();
            output.insert(current_prefix);
        }

        if current_word.as_bytes() < current_prefix {
            current_word = match iter.next() {
                Some(current) => current,
                None => break,
            };
        } else {
            current_prefix = match prefix_stream.next() {
                Some(current) => current,
                None => break,
            };
        }
    }

    Ok(output)
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing")]
fn compute_word_fst(
    index: &Index,
    wtxn: &mut RwTxn,
    word_delta: &WordDelta,
    progress: &Progress,
) -> Result<Option<PrefixData>> {
    progress.update_progress(PostProcessingWords::WordFst);

    let words_fst = index.words_fst(wtxn)?;
    let mut word_fst_builder = WordFstBuilder::new(&words_fst)?;
    let prefix_settings = index.prefix_settings(wtxn)?;
    word_fst_builder.with_prefix_settings(prefix_settings);

    // we ignore modifications when rebuilding the FST
    for either in word_delta.added_or_deleted_words() {
        match either {
            Either::Left(added_word) => {
                word_fst_builder.register_word(DelAdd::Addition, added_word.as_ref())?;
            }
            Either::Right(deleted_word) => {
                word_fst_builder.register_word(DelAdd::Deletion, deleted_word.as_ref())?;
            }
        }
    }

    let (word_fst_mmap, prefix_data) = word_fst_builder.build()?;
    index.main.remap_types::<Str, Bytes>().put(wtxn, WORDS_FST_KEY, &word_fst_mmap)?;

    if let Some(PrefixData { prefixes_fst_mmap }) = prefix_data {
        index.main.remap_types::<Str, Bytes>().put(
            wtxn,
            WORDS_PREFIXES_FST_KEY,
            &prefixes_fst_mmap,
        )?;
        Ok(Some(PrefixData { prefixes_fst_mmap }))
    } else {
        Ok(None)
    }
}

/// Keeps the stems FST in sync with the words that were added to and deleted from the words FST.
#[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing")]
fn compute_stems_fst(index: &Index, wtxn: &mut RwTxn, word_delta: &WordDelta) -> Result<()> {
    let mut added = Vec::new();
    let mut deleted = Vec::new();
    for either in word_delta.added_or_deleted_words() {
        match either {
            Either::Left(added_word) => added.push(added_word),
            Either::Right(deleted_word) => deleted.push(deleted_word),
        }
    }

    crate::stemming::update_stems_fst(index, wtxn, added, deleted)
}

pub fn recompute_word_fst_from_word_docids_database(
    index: &Index,
    wtxn: &mut RwTxn,
    progress: &Progress,
) -> Result<()> {
    progress.update_progress(PostProcessingWords::WordFst);
    let fst = fst::Set::default().map_data(std::borrow::Cow::Owned)?;
    let mut word_fst_builder = WordFstBuilder::new(&fst)?;
    let words = index.word_docids.iter(wtxn)?.remap_data_type::<DecodeIgnore>();
    for res in words {
        let (word, _) = res?;
        word_fst_builder.register_word(DelAdd::Addition, word.as_ref())?;
    }
    let (word_fst_mmap, _) = word_fst_builder.build()?;
    index.main.remap_types::<Str, Bytes>().put(wtxn, WORDS_FST_KEY, &word_fst_mmap)?;

    Ok(())
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    target = "indexing::post_processing",
    name = "facet_search"
)]
fn compute_facet_search_database(
    index: &Index,
    wtxn: &mut RwTxn,
    mut global_fields_ids_map: GlobalFieldsIdsMap,
    delta: Option<FacetSearchDelta>,
    progress: &Progress,
) -> Result<()> {
    progress.update_progress(PostProcessingFacets::FacetSearch);

    // if the facet search is not enabled, we can clear the
    // facet search data structures and skip the rest of the function
    if !index.facet_search(wtxn)? {
        index.facet_id_string_fst.clear(wtxn)?;
        index.facet_id_normalized_string_strings.clear(wtxn)?;
        return Ok(());
    }

    let localized_attributes_rules = index.localized_attributes_rules(wtxn)?;
    let filterable_attributes_rules = index.filterable_attributes_rules(wtxn)?;

    let is_searchable = |metadata: Metadata| {
        metadata.filterable_attributes_features(&filterable_attributes_rules).is_facet_searchable()
    };
    let facet_searchable_fids = match delta {
        Some(FacetSearchDelta::Values(values)) => {
            // The merger already compared these keys with the previous snapshot.
            // Use the same normalization, collision handling and FST builder as a scan.
            let mut builder = FacetSearchBuilder::new(
                global_fields_ids_map,
                localized_attributes_rules.unwrap_or_default(),
                filterable_attributes_rules,
            );
            for (field_id, change, value) in values {
                let left_bound = std::str::from_utf8(&value)?;
                builder
                    .register_from_key(change, FacetGroupKey { field_id, level: 0, left_bound })?;
            }
            let rtxn = index.read_txn()?;
            return builder.merge_and_write(index, wtxn, &rtxn);
        }
        Some(FacetSearchDelta::Scan(mut fields)) => {
            fields.retain(|&fid| global_fields_ids_map.metadata(fid).is_some_and(is_searchable));
            fields
        }
        None => {
            let mut fields = BTreeSet::new();
            global_fields_ids_map.for_each_metadata(|fid, _, metadata| {
                if is_searchable(metadata) {
                    fields.insert(fid);
                }
            });
            fields
        }
    };

    if facet_searchable_fids.is_empty() {
        return Ok(());
    }
    let rtxn = index.read_txn()?;
    // Enabling facet search must treat all current values as additions.
    let empty_facet_searchable_fids;
    let old_facet_searchable_fids = if index.facet_search(&rtxn)? {
        &facet_searchable_fids
    } else {
        empty_facet_searchable_fids = BTreeSet::new();
        &empty_facet_searchable_fids
    };

    fn level_0_searchable_facets<'a>(
        txn: &'a impl TxnRead,
        index: &'a Index,
        facet_searchable_field_ids: &'a BTreeSet<FieldId>,
    ) -> impl Iterator<Item = Result<(FacetGroupKey<&'a str>, ()), zerodb_typed::Error>> + 'a {
        facet_searchable_field_ids.iter().flat_map(|&field_id| {
            index
                .facet_id_string_docids
                .remap_types::<FacetGroupKeyCodec<Unit>, DecodeIgnore>()
                .prefix_iter(txn, &FacetGroupKey { field_id, level: 0, left_bound: () })
                .map_or_else(
                    |e| Either::Left(iter::once(Err(e))),
                    |it| Either::Right(it.remap_key_type::<FacetGroupKeyCodec<StrRefCodec>>()),
                )
        })
    }

    let previous_facet_id_string =
        level_0_searchable_facets(&rtxn, index, old_facet_searchable_fids);
    let current_facet_id_string = level_0_searchable_facets(wtxn, index, &facet_searchable_fids);

    let mut facet_search_builder = FacetSearchBuilder::new(
        global_fields_ids_map,
        localized_attributes_rules.unwrap_or_default(),
        filterable_attributes_rules,
    );

    for eob in merge_join_by(previous_facet_id_string, current_facet_id_string, |lhs, rhs| {
        match (lhs, rhs) {
            (Ok((l, _)), Ok((r, _))) => l.cmp(r),
            (Err(_), _) | (_, Err(_)) => Ordering::Equal,
        }
    }) {
        match eob {
            EitherOrBoth::Both(lhs, rhs) => {
                let (_, _) = lhs?;
                let (_, _) = rhs?;
            }
            EitherOrBoth::Left(result) => {
                let (key, _) = result?;
                facet_search_builder.register_from_key(DelAdd::Deletion, key)?;
            }
            EitherOrBoth::Right(result) => {
                let (key, _) = result?;
                facet_search_builder.register_from_key(DelAdd::Addition, key)?;
            }
        }
    }

    facet_search_builder.merge_and_write(index, wtxn, &rtxn)
}

/// Returns a bulk delta for a field that has no level above level 0, so that a field that
/// now needs its levels (after a settings change) gets them all at once. The bulk of a
/// field too small to have levels only reads its level 0.
fn missing_levels_as_bulk(
    wtxn: &RwTxn,
    db: Database<FacetGroupKeyCodec<BytesRefCodec>, DecodeIgnore>,
    fid: FieldId,
    delta: FacetFieldIdDelta,
) -> Result<FacetFieldIdDelta> {
    match delta {
        FacetFieldIdDelta::Incremental(_) if get_highest_level(wtxn, db, fid)? == 0 => {
            Ok(FacetFieldIdDelta::Bulk)
        }
        delta => Ok(delta),
    }
}

/// Deletes the facet levels above level 0 of a field, left by an indexing that built them.
fn delete_facet_levels(
    wtxn: &mut RwTxn,
    db: Database<FacetGroupKeyCodec<BytesRefCodec>, DecodeIgnore>,
    fid: FieldId,
) -> Result<()> {
    if get_highest_level(wtxn, db, fid)? == 0 {
        return Ok(());
    }
    let db = db.remap_key_type::<Bytes>();
    let mut iter = db.prefix_iter_mut(wtxn, &fid.to_be_bytes())?;
    while let Some((key, ())) = iter.next().transpose()? {
        // The first two bytes are the field id and the third one is the level.
        if key.get(2).copied() != Some(0) {
            iter.del_current()?;
        }
    }
    Ok(())
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    target = "indexing::post_processing",
    name = "facet_field_ids"
)]
fn compute_facet_level_database(
    index: &Index,
    wtxn: &mut RwTxn,
    mut facet_field_ids_delta: FacetFieldIdsDelta,
    global_fields_ids_map: &mut GlobalFieldsIdsMap,
    equality_only_number_levels: bool,
    progress: &Progress,
) -> Result<()> {
    let filterable_attributes_rules = index.filterable_attributes_rules(wtxn)?;
    let mut deltas: Vec<_> = facet_field_ids_delta.consume_facet_string_delta().collect();
    // We move all bulks at the front and incrementals (others) at the end.
    deltas.sort_by_key(|(_, delta)| if let FacetFieldIdDelta::Bulk = delta { 0 } else { 1 });

    for (fid, delta) in deltas {
        // skip field ids that should not be facet leveled
        let Some(metadata) = global_fields_ids_map.metadata(fid) else {
            continue;
        };

        // Note in case of a settings change we will recompute the facet level database if the
        // user only enabled the facet search and the field is marked as comparable or sortable.
        if !metadata.require_facet_level_database(&filterable_attributes_rules) {
            continue;
        }

        let delta = if equality_only_number_levels {
            missing_levels_as_bulk(wtxn, index.facet_id_string_docids.remap_types(), fid, delta)?
        } else {
            delta
        };

        let span =
            tracing::trace_span!(target: "indexing::post_processing::facet_field_ids", "string");
        let _entered = span.enter();
        match delta {
            FacetFieldIdDelta::Bulk => {
                progress.update_progress(PostProcessingFacets::StringsBulk);
                tracing::debug!(%fid, "bulk string facet processing in parallel");
                generate_facet_levels(index, wtxn, fid, FacetType::String)?
            }
            FacetFieldIdDelta::Incremental(delta_data) => {
                progress.update_progress(PostProcessingFacets::StringsIncremental);
                tracing::debug!(%fid, len=%delta_data.len(), "incremental string facet processing");
                FacetsUpdateIncremental::new(
                    index,
                    FacetType::String,
                    fid,
                    delta_data,
                    FACET_GROUP_SIZE,
                    FACET_MIN_LEVEL_SIZE,
                    FACET_MAX_GROUP_SIZE,
                )
                .execute(wtxn)?
            }
        }
    }

    let mut deltas: Vec<_> = facet_field_ids_delta.consume_facet_number_delta().collect();
    // We move all bulks at the front and incrementals (others) at the end.
    deltas.sort_by_key(|(_, delta)| if let FacetFieldIdDelta::Bulk = delta { 0 } else { 1 });

    for (fid, delta) in deltas {
        let delta = if equality_only_number_levels {
            let Some(metadata) = global_fields_ids_map.metadata(fid) else {
                continue;
            };
            let db = index.facet_id_f64_docids.remap_types();
            // Equality filters only read level 0. The geo fields keep their levels for the
            // geo bounding box, which compares the coordinates.
            if !metadata.require_facet_level_database(&filterable_attributes_rules)
                && metadata.is_geo() != PatternMatch::Match
            {
                delete_facet_levels(wtxn, db, fid)?;
                continue;
            }
            missing_levels_as_bulk(wtxn, db, fid, delta)?
        } else {
            delta
        };

        let span =
            tracing::trace_span!(target: "indexing::post_processing::facet_field_ids", "number");
        let _entered = span.enter();
        match delta {
            FacetFieldIdDelta::Bulk => {
                progress.update_progress(PostProcessingFacets::NumbersBulk);
                tracing::debug!(%fid, "bulk number facet processing");
                FacetsUpdateBulk::new_not_updating_level_0(index, vec![fid], FacetType::Number)
                    .execute(wtxn)?
            }
            FacetFieldIdDelta::Incremental(delta_data) => {
                progress.update_progress(PostProcessingFacets::NumbersIncremental);
                tracing::debug!(%fid, len=%delta_data.len(), "incremental number facet processing");
                FacetsUpdateIncremental::new(
                    index,
                    FacetType::Number,
                    fid,
                    delta_data,
                    FACET_GROUP_SIZE,
                    FACET_MIN_LEVEL_SIZE,
                    FACET_MAX_GROUP_SIZE,
                )
                .execute(wtxn)?
            }
        }
        debug_assert!(crate::update::facet::sanity_checks(
            index,
            wtxn,
            fid,
            FacetType::Number,
            FACET_GROUP_SIZE as usize,
            FACET_MIN_LEVEL_SIZE as usize,
            FACET_MAX_GROUP_SIZE as usize,
        )
        .is_ok());
    }

    Ok(())
}
