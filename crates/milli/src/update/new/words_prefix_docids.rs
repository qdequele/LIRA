use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufReader, BufWriter, Read as _, Seek as _};
use std::iter;
use std::num::NonZeroU32;

use hashbrown::HashMap;
use itertools::{merge_join_by, EitherOrBoth};
use rayon::iter::{IndexedParallelIterator as _, IntoParallelIterator, ParallelIterator as _};
use rayon::slice::ParallelSlice as _;
use roaring::{MultiOps, RoaringBitmap};
use zerodb_typed::types::{Bytes, DecodeIgnore};
use zerodb_typed::{Database, RwTxn};

use crate::codec::StrBEU16Codec;
use crate::update::del_add::DelAdd;
use crate::update::new::extract::DelAddRoaringBitmap;
use crate::update::new::indexer::MiniString;
use crate::{CboRoaringBitmapCodec, Index, Result};

/// The longest prefix that can be stored, in bytes.
const MAX_PREFIX_LENGTH: usize = 4;

/// Keep small prefix updates in memory. Larger batches spill to disk per worker.
const PREFIX_BUFFER_BYTES: usize = 64 * 1024;

/// Document changes can update each of the four prefix databases directly
/// when the vocabulary stays the same and all four sets fit in memory.
#[derive(Default, Debug)]
pub(super) struct PrefixBatch {
    pub words: PrefixEdits,
    pub exact: PrefixEdits,
    pub fields: PrefixEdits,
    pub positions: PrefixEdits,
}

impl PrefixBatch {
    pub(super) fn for_documents(count: usize) -> Option<Self> {
        (count <= PrefixEdits::LIMIT).then(Self::default)
    }

    pub(super) fn complete(&self) -> bool {
        [&self.words, &self.exact, &self.fields, &self.positions]
            .iter()
            .all(|edits| edits.0.is_some())
    }
}

type PostingEdit = (Box<[u8]>, u32, DelAdd);

/// Pending changes before individual word postings are merged. For a changed
/// document the extractor emits *all* old and new searchable tokens, even a
/// word present on both sides. We need the unchanged occurrences too.
/// Removing "airport" must keep "air" if the document still has "airline".
#[derive(Debug)]
pub(super) struct PrefixEdits(Option<Vec<PostingEdit>>);

impl Default for PrefixEdits {
    fn default() -> Self {
        Self(Some(Vec::new()))
    }
}

impl PrefixEdits {
    // Bound the extra work per merge bucket and again across the whole batch.
    // An overflow discards all partial edits and falls back to the word trees.
    const LIMIT: usize = 128;

    pub(super) fn record(&mut self, key: &[u8], docids: &DelAddRoaringBitmap) {
        let Some(entries) = &mut self.0 else { return };
        for (op, docs) in [(DelAdd::Deletion, &docids.del), (DelAdd::Addition, &docids.add)] {
            let Some(docs) = docs else { continue };
            if docs.len() > (Self::LIMIT - entries.len()) as u64 {
                self.0 = None;
                return;
            }
            entries.extend(docs.iter().map(|doc| (Box::from(key), doc, op)));
        }
    }

    pub(super) fn merge(&mut self, other: Self) {
        match (&mut self.0, other.0) {
            (Some(left), Some(right)) if left.len() + right.len() <= Self::LIMIT => {
                left.extend(right)
            }
            _ => self.0 = None,
        }
    }

    /// Apply a complete set to an unchanged prefix dictionary. The suffix is
    /// either empty or a NUL and a big-endian field ID or position bucket.
    pub(super) fn apply<const SUFFIX: usize>(
        &self,
        db: Database<Bytes, CboRoaringBitmapCodec>,
        wtxn: &mut RwTxn,
        prefixes: &fst::Set<&[u8]>,
    ) -> Result<()> {
        let entries = self.0.as_ref().expect("checked by PrefixBatch::complete");
        let mut edits = BTreeMap::<Vec<u8>, (RoaringBitmap, RoaringBitmap)>::new();
        for (key, doc, side) in entries {
            let n = key.len() - SUFFIX;
            let (word, suffix) = key.split_at(n);
            for len in 1..=MAX_PREFIX_LENGTH.min(word.len()) {
                let prefix = &word[..len];
                if prefixes.contains(prefix) {
                    let (old, new) = edits.entry([prefix, suffix].concat()).or_default();
                    match side {
                        DelAdd::Deletion => old.insert(*doc),
                        DelAdd::Addition => new.insert(*doc),
                    };
                }
            }
        }
        for (key, (old, new)) in edits {
            if old == new {
                continue;
            }
            let mut docs = db.get(wtxn, &key)?.unwrap_or_default();
            docs -= old;
            docs |= new;
            if docs.is_empty() {
                db.delete(wtxn, &key)?;
            } else {
                db.put(wtxn, &key, &docs)?;
            }
        }
        Ok(())
    }
}

/// What a batch changes in a prefix database.
pub struct PrefixChanges<'a> {
    /// The stored prefixes to compute from all the words that start with them.
    pub full: BTreeSet<MiniString>,
    /// The prefixes that are no longer stored. Their entries are deleted.
    pub removed: &'a BTreeSet<MiniString>,
    /// The words that have entries written by the batch, sorted.
    ///
    /// The stored prefixes of these words that are not in `full` are updated from the entries
    /// of these words alone. This is correct when no entry of a word that starts with the
    /// prefix lost a document or was deleted; a prefix for which this does not hold is
    /// computed from all its words.
    pub written_words: Vec<&'a str>,
    /// All the stored prefixes. Required when `written_words` is not empty.
    pub stored_prefixes: Option<&'a fst::Set<&'a [u8]>>,
}

impl<'a> PrefixChanges<'a> {
    /// Computes the `full` prefixes from all their words and updates no other prefix.
    pub fn full_only(full: BTreeSet<MiniString>, removed: &'a BTreeSet<MiniString>) -> Self {
        PrefixChanges { full, removed, written_words: Vec::new(), stored_prefixes: None }
    }

    /// The stored prefixes of `word` that can be updated from the written words.
    fn updatable_prefixes(&self, word: &str) -> Vec<MiniString> {
        let Some(stored_prefixes) = self.stored_prefixes else { return Vec::new() };
        (1..=MAX_PREFIX_LENGTH)
            .filter_map(|length| word.get(..length))
            .filter(|prefix| stored_prefixes.contains(prefix))
            .filter_map(MiniString::new)
            .filter(|prefix| !self.full.contains(prefix))
            .collect()
    }

    /// Runs `update` on chunks of the written words, each with a view of the write transaction.
    fn for_each_chunk_of_written_words<T, F>(&self, wtxn: &RwTxn, update: F) -> Result<Vec<T>>
    where
        T: Send,
        F: Fn(&zerodb_typed::NestedRoTxn<'_>, &[&str]) -> Result<T> + Sync,
    {
        let thread_count = rayon::current_num_threads().max(1);
        let chunk_size = self.written_words.len().div_ceil(thread_count).max(1);
        let chunk_count = self.written_words.len().div_ceil(chunk_size);
        let rtxns = iter::repeat_with(|| wtxn.nested_read_txn())
            .take(chunk_count)
            .collect::<zerodb_typed::Result<Vec<_>>>()?;

        rtxns
            .into_par_iter()
            .zip(self.written_words.par_chunks(chunk_size))
            .map(|(rtxn, words)| update(&rtxn, words))
            .collect()
    }
}

struct WordPrefixDocids<'i> {
    index: &'i Index,
    database: Database<Bytes, CboRoaringBitmapCodec>,
    prefix_database: Database<Bytes, CboRoaringBitmapCodec>,
}

impl<'i> WordPrefixDocids<'i> {
    fn new(
        index: &'i Index,
        database: Database<Bytes, CboRoaringBitmapCodec>,
        prefix_database: Database<Bytes, CboRoaringBitmapCodec>,
    ) -> Self {
        WordPrefixDocids { index, database, prefix_database }
    }

    fn execute(self, wtxn: &mut zerodb_typed::RwTxn, changes: &PrefixChanges) -> Result<()> {
        for prefix in changes.removed {
            self.prefix_database.delete(wtxn, prefix.as_bytes())?;
        }

        // Without words there are no prefixes.
        if self.database.is_empty(wtxn)? {
            if !self.prefix_database.is_empty(wtxn)? {
                self.prefix_database.clear(wtxn)?;
            }
            return Ok(());
        }

        let mut full = changes.full.clone();
        if !changes.written_words.is_empty() {
            full.extend(self.update_from_written_words(wtxn, changes)?);
        }
        self.recompute_modified_prefixes_no_frozen(wtxn, &full)
    }

    /// Adds the documents that the written words gained to the entries of their prefixes.
    ///
    /// Returns the prefixes that could not be updated this way.
    #[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
    fn update_from_written_words(
        &self,
        wtxn: &mut RwTxn,
        changes: &PrefixChanges,
    ) -> Result<BTreeSet<MiniString>> {
        let outputs = changes.for_each_chunk_of_written_words(wtxn, |rtxn, words| {
            // The index as it was before the batch.
            let old_rtxn = self.index.read_txn()?;
            let mut additions: HashMap<MiniString, RoaringBitmap> = HashMap::new();
            let mut failed = BTreeSet::new();

            for word in words {
                let prefixes = changes.updatable_prefixes(word);
                if prefixes.is_empty() {
                    continue;
                }

                let new = self.database.get(rtxn, word.as_bytes())?;
                let old = self.database.get(&old_rtxn, word.as_bytes())?;
                let added = match (new, old) {
                    (Some(new), Some(old)) if old.is_subset(&new) => new - old,
                    (Some(new), None) => new,
                    (Some(_), Some(_)) | (None, _) => {
                        failed.extend(prefixes);
                        continue;
                    }
                };
                for prefix in prefixes {
                    *additions.entry(prefix).or_default() |= &added;
                }
            }

            Ok((additions, failed))
        })?;

        let mut failed = BTreeSet::new();
        let mut additions: HashMap<MiniString, RoaringBitmap> = HashMap::new();
        for (chunk_additions, chunk_failed) in outputs {
            failed.extend(chunk_failed);
            for (prefix, added) in chunk_additions {
                *additions.entry(prefix).or_default() |= added;
            }
        }

        for (prefix, added) in additions {
            if failed.contains(&prefix) {
                continue;
            }
            match self.prefix_database.get(wtxn, prefix.as_bytes())? {
                Some(current) => {
                    self.prefix_database.put(wtxn, prefix.as_bytes(), &(current | added))?;
                }
                None => {
                    failed.insert(prefix);
                }
            }
        }

        Ok(failed)
    }

    #[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
    fn recompute_modified_prefixes_no_frozen(
        &self,
        wtxn: &mut RwTxn,
        prefix_to_compute: &BTreeSet<MiniString>,
    ) -> Result<()> {
        if prefix_to_compute.is_empty() {
            return Ok(());
        }
        let thread_count = rayon::current_num_threads().min(prefix_to_compute.len());
        let rtxns = iter::repeat_with(|| wtxn.nested_read_txn())
            .take(thread_count)
            .collect::<zerodb_typed::Result<Vec<_>>>()?;

        let outputs = rtxns
            .into_par_iter()
            .enumerate()
            .map(|(thread_id, rtxn)| {
                // Represents the offsets at which prefixes computations were stored in the `values` file.
                let mut entries = Vec::new();
                let mut values = BufWriter::new(tempfile::spooled_tempfile(PREFIX_BUFFER_BYTES));

                for (prefix_index, prefix) in prefix_to_compute.iter().enumerate() {
                    // Is prefix for another thread?
                    if prefix_index % thread_count != thread_id {
                        continue;
                    }

                    let output = self
                        .database
                        .prefix_iter(&rtxn, prefix.as_bytes())?
                        .map(|result| result.map(|(_word, bitmap)| bitmap))
                        .union()?;

                    let serialized_length = CboRoaringBitmapCodec::serialized_size(&output);
                    // safety: the serialized length will never exceed u32::MAX (4GiB).
                    let serialized_length = serialized_length.try_into().unwrap();

                    CboRoaringBitmapCodec::serialize_into_writer(&output, &mut values)?;
                    entries.push(PrefixEntry {
                        prefix: prefix.clone(),
                        serialized_length: NonZeroU32::new(serialized_length),
                    });
                }

                Ok((entries, values))
            })
            .collect::<Result<Vec<_>>>()?;

        // We iterate over all the collected and serialized bitmaps
        // to eventually put them in the final database.
        for (index, values) in outputs {
            let mut values = values.into_inner().map_err(|e| e.into_error())?;
            values.rewind()?;
            let mut values = BufReader::new(values);
            for PrefixEntry { prefix, serialized_length } in index {
                match serialized_length {
                    Some(serialized_length) => {
                        let values = &mut values;
                        let serialized_length = serialized_length.get() as u64;
                        self.prefix_database.remap_data_type::<Bytes>().put_reserved(
                            wtxn,
                            prefix.as_bytes(),
                            serialized_length as usize,
                            |space| io::copy(&mut values.take(serialized_length), space).map(drop),
                        )?;
                    }
                    None => {
                        self.prefix_database.delete(wtxn, prefix.as_bytes())?;
                    }
                }
            }
        }

        Ok(())
    }
}

/// Represents a prefix and the lenght the bitmap takes on disk.
struct PrefixEntry {
    prefix: MiniString,
    // The size of the serialized bitmap in bytes cannot be larger than u32::MAX (4GiB) anyway.
    serialized_length: Option<NonZeroU32>,
}

struct WordPrefixIntegerDocids<'i> {
    index: &'i Index,
    database: Database<Bytes, CboRoaringBitmapCodec>,
    prefix_database: Database<Bytes, CboRoaringBitmapCodec>,
}

impl<'i> WordPrefixIntegerDocids<'i> {
    fn new(
        index: &'i Index,
        database: Database<Bytes, CboRoaringBitmapCodec>,
        prefix_database: Database<Bytes, CboRoaringBitmapCodec>,
    ) -> Self {
        WordPrefixIntegerDocids { index, database, prefix_database }
    }

    fn execute(self, wtxn: &mut zerodb_typed::RwTxn, changes: &PrefixChanges) -> Result<()> {
        // The key of an entry is the prefix, a nul byte and the integer.
        for prefix in changes.removed {
            let prefix_key = [prefix.as_bytes(), &[0]].concat();
            let mut iter = self
                .prefix_database
                .remap_data_type::<DecodeIgnore>()
                .prefix_iter_mut(wtxn, &prefix_key)?;
            while iter.next().transpose()?.is_some() {
                iter.del_current()?;
            }
        }

        // Without words there are no prefixes.
        if self.database.is_empty(wtxn)? {
            if !self.prefix_database.is_empty(wtxn)? {
                self.prefix_database.clear(wtxn)?;
            }
            return Ok(());
        }

        let mut full = changes.full.clone();
        if !changes.written_words.is_empty() {
            full.extend(self.update_from_written_words(wtxn, changes)?);
        }
        self.recompute_modified_prefixes_no_frozen(wtxn, &full)
    }

    /// Adds the documents that the entries of the written words gained to the entries of
    /// their prefixes.
    ///
    /// Returns the prefixes that could not be updated this way.
    #[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
    fn update_from_written_words(
        &self,
        wtxn: &mut RwTxn,
        changes: &PrefixChanges,
    ) -> Result<BTreeSet<MiniString>> {
        let database = self.database.remap_data_type::<Bytes>();
        let outputs = changes.for_each_chunk_of_written_words(wtxn, |rtxn, words| {
            // The index as it was before the batch.
            let old_rtxn = self.index.read_txn()?;
            let mut additions: HashMap<(MiniString, u16), RoaringBitmap> = HashMap::new();
            let mut failed = BTreeSet::new();
            let mut word_key = Vec::new();
            let mut word_additions = Vec::new();

            for word in words {
                let prefixes = changes.updatable_prefixes(word);
                if prefixes.is_empty() {
                    continue;
                }

                word_key.clear();
                word_key.extend_from_slice(word.as_bytes());
                word_key.push(0);
                word_additions.clear();
                let mut only_gained_documents = true;

                let new_entries = database.prefix_iter(rtxn, &word_key)?;
                let old_entries = database.prefix_iter(&old_rtxn, &word_key)?;
                let entries =
                    merge_join_by(new_entries, old_entries, |new, old| match (new, old) {
                        (Ok((new_key, _)), Ok((old_key, _))) => new_key.cmp(old_key),
                        (Err(_), _) | (_, Err(_)) => Ordering::Equal,
                    });
                for entry in entries {
                    let (key, added) = match entry {
                        EitherOrBoth::Both(new, old) => {
                            let (key, new) = new?;
                            let (_, old) = old?;
                            if new == old {
                                continue;
                            }
                            let new = CboRoaringBitmapCodec::deserialize_from(new)?;
                            let old = CboRoaringBitmapCodec::deserialize_from(old)?;
                            if !old.is_subset(&new) {
                                only_gained_documents = false;
                                break;
                            }
                            (key, new - old)
                        }
                        EitherOrBoth::Left(new) => {
                            let (key, new) = new?;
                            (key, CboRoaringBitmapCodec::deserialize_from(new)?)
                        }
                        EitherOrBoth::Right(old) => {
                            old?;
                            only_gained_documents = false;
                            break;
                        }
                    };
                    let Some(&[high, low]) = key.last_chunk::<2>() else { continue };
                    word_additions.push((u16::from_be_bytes([high, low]), added));
                }

                if !only_gained_documents {
                    failed.extend(prefixes);
                    continue;
                }
                for (integer, added) in word_additions.drain(..) {
                    for prefix in &prefixes {
                        *additions.entry((prefix.clone(), integer)).or_default() |= &added;
                    }
                }
            }

            Ok((additions, failed))
        })?;

        let mut failed = BTreeSet::new();
        let mut additions: HashMap<(MiniString, u16), RoaringBitmap> = HashMap::new();
        for (chunk_additions, chunk_failed) in outputs {
            failed.extend(chunk_failed);
            for (key, added) in chunk_additions {
                *additions.entry(key).or_default() |= added;
            }
        }

        let mut key_buffer = Vec::new();
        for ((prefix, integer), added) in additions {
            if failed.contains(&prefix) {
                continue;
            }
            key_buffer.clear();
            key_buffer.extend_from_slice(prefix.as_bytes());
            key_buffer.push(0);
            key_buffer.extend_from_slice(&integer.to_be_bytes());
            let current = self.prefix_database.get(wtxn, &key_buffer)?.unwrap_or_default();
            self.prefix_database.put(wtxn, &key_buffer, &(current | added))?;
        }

        Ok(failed)
    }

    /// Computes the same as `recompute_modified_prefixes`.
    ///
    /// ...but without aggregating the prefixes mmap pointers into a static HashMap
    /// beforehand and rather use an experimental LMDB feature to read the subset
    /// of prefixes in parallel from the uncommitted transaction.
    #[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
    fn recompute_modified_prefixes_no_frozen(
        &self,
        wtxn: &mut RwTxn,
        prefixes: &BTreeSet<MiniString>,
    ) -> Result<()> {
        if prefixes.is_empty() {
            return Ok(());
        }
        let thread_count = rayon::current_num_threads().min(prefixes.len());
        let rtxns = iter::repeat_with(|| wtxn.nested_read_txn())
            .take(thread_count)
            .collect::<zerodb_typed::Result<Vec<_>>>()?;

        let outputs = rtxns
            .into_par_iter()
            .enumerate()
            .map(|(thread_id, rtxn)| {
                // Represents the offsets at which prefixes computations were stored in the `values` file.
                let mut entries = Vec::new();
                let mut values = BufWriter::new(tempfile::spooled_tempfile(PREFIX_BUFFER_BYTES));

                for (prefix_index, prefix) in prefixes.iter().enumerate() {
                    // Is prefix for another thread?
                    if prefix_index % thread_count != thread_id {
                        continue;
                    }

                    let mut bitmap_bytes_at_positions = HashMap::new();
                    for result in self
                        .database
                        .prefix_iter(&rtxn, prefix.as_bytes())?
                        .remap_types::<StrBEU16Codec, Bytes>()
                    {
                        let ((_word, pos), bitmap_bytes) = result?;
                        bitmap_bytes_at_positions
                            .entry(pos)
                            .or_insert_with(Vec::new)
                            .push(bitmap_bytes);
                    }

                    // We track positions with no corresponding bitmap bytes,
                    // these means that the prefix no longer exists in the database
                    // and must, therefore, be removed from the index.
                    let prefix_key = [prefix.as_bytes(), &[0]].concat();
                    for result in self
                        .prefix_database
                        .prefix_iter(&rtxn, &prefix_key)?
                        .remap_types::<StrBEU16Codec, DecodeIgnore>()
                    {
                        let ((_word, pos), ()) = result?;
                        // They are represented by an empty set of bitmaps.
                        bitmap_bytes_at_positions.entry(pos).or_insert_with(Vec::new);
                    }

                    for (pos, bitmaps_bytes) in bitmap_bytes_at_positions {
                        if bitmaps_bytes.is_empty() {
                            entries.push(PrefixIntegerEntry {
                                prefix: prefix.clone(),
                                pos,
                                serialized_length: None,
                            });
                        } else {
                            let output = bitmaps_bytes
                                .into_iter()
                                .map(CboRoaringBitmapCodec::deserialize_from)
                                .union()?;

                            let serialized_length = CboRoaringBitmapCodec::serialized_size(&output);
                            // safety: the serialized length will never exceed u32::MAX (4GiB).
                            let serialized_length = serialized_length.try_into().unwrap();

                            CboRoaringBitmapCodec::serialize_into_writer(&output, &mut values)?;
                            entries.push(PrefixIntegerEntry {
                                prefix: prefix.clone(),
                                pos,
                                serialized_length: NonZeroU32::new(serialized_length),
                            });
                        }
                    }
                }

                Ok((entries, values))
            })
            .collect::<Result<Vec<_>>>()?;

        // We iterate over all the collected and serialized bitmaps through
        // the files and entries to eventually put them in the final database.
        let mut tmp_key_buffer = Vec::new();
        for (index, values) in outputs {
            let mut values = values.into_inner().map_err(|e| e.into_error())?;
            values.rewind()?;
            let mut values = BufReader::new(values);
            for PrefixIntegerEntry { prefix, pos, serialized_length } in index {
                tmp_key_buffer.clear();
                tmp_key_buffer.extend_from_slice(prefix.as_bytes());
                tmp_key_buffer.push(0);
                tmp_key_buffer.extend_from_slice(&pos.to_be_bytes());
                match serialized_length {
                    Some(serialized_length) => {
                        let values = &mut values;
                        let serialized_length = serialized_length.get() as u64;
                        self.prefix_database.put_reserved(
                            wtxn,
                            &tmp_key_buffer,
                            serialized_length as usize,
                            |space| io::copy(&mut values.take(serialized_length), space).map(drop),
                        )?;
                    }
                    None => {
                        self.prefix_database.delete(wtxn, &tmp_key_buffer)?;
                    }
                }
            }
        }

        Ok(())
    }
}

/// Represents a prefix, its position in the field and the length the bitmap takes on disk.
struct PrefixIntegerEntry {
    prefix: MiniString,
    pos: u16,
    serialized_length: Option<NonZeroU32>,
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
pub fn compute_word_prefix_docids(
    wtxn: &mut RwTxn,
    index: &Index,
    changes: &PrefixChanges,
) -> Result<()> {
    WordPrefixDocids::new(
        index,
        index.word_docids.remap_key_type(),
        index.word_prefix_docids.remap_key_type(),
    )
    .execute(wtxn, changes)
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
pub fn compute_exact_word_prefix_docids(
    wtxn: &mut RwTxn,
    index: &Index,
    changes: &PrefixChanges,
) -> Result<()> {
    WordPrefixDocids::new(
        index,
        index.exact_word_docids.remap_key_type(),
        index.exact_word_prefix_docids.remap_key_type(),
    )
    .execute(wtxn, changes)
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
pub fn compute_word_prefix_fid_docids(
    wtxn: &mut RwTxn,
    index: &Index,
    changes: &PrefixChanges,
) -> Result<()> {
    WordPrefixIntegerDocids::new(
        index,
        index.word_fid_docids.remap_key_type(),
        index.word_prefix_fid_docids.remap_key_type(),
    )
    .execute(wtxn, changes)
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::post_processing::prefix")]
pub fn compute_word_prefix_position_docids(
    wtxn: &mut RwTxn,
    index: &Index,
    changes: &PrefixChanges,
) -> Result<()> {
    WordPrefixIntegerDocids::new(
        index,
        index.word_position_docids.remap_key_type(),
        index.word_prefix_position_docids.remap_key_type(),
    )
    .execute(wtxn, changes)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use fst::Streamer as _;
    use roaring::RoaringBitmap;
    use zerodb_typed::types::Bytes;
    use zerodb_typed::Database;

    use crate::documents::mmap_from_objects;
    use crate::index::tests::TempIndex;
    use crate::{CboRoaringBitmapCodec, Index, Object};

    type Entries = BTreeMap<Vec<u8>, RoaringBitmap>;

    fn entries(
        index: &Index,
        database: Database<Bytes, CboRoaringBitmapCodec>,
        prefix: &[u8],
    ) -> Entries {
        let rtxn = index.read_txn().unwrap();
        database
            .prefix_iter(&rtxn, prefix)
            .unwrap()
            .map(|result| result.map(|(key, bitmap)| (key.to_vec(), bitmap)).unwrap())
            .collect()
    }

    /// The entries that a prefix database must hold: for each stored prefix, the union of the
    /// entries of the words that start with it. `suffix_len` is the length of what follows the
    /// word in a key: 0, or 3 for the databases whose key ends with a nul byte and an integer.
    fn expected_entries(
        index: &Index,
        database: Database<Bytes, CboRoaringBitmapCodec>,
        suffix_len: usize,
    ) -> Entries {
        let rtxn = index.read_txn().unwrap();
        let prefixes_fst = index.words_prefixes_fst(&rtxn).unwrap();
        let mut stream = prefixes_fst.stream();
        let mut expected = Entries::new();
        while let Some(prefix) = stream.next() {
            for (key, bitmap) in entries(index, database, prefix) {
                let suffix = &key[key.len() - suffix_len..];
                let prefix_key = [prefix, suffix].concat();
                *expected.entry(prefix_key).or_default() |= bitmap;
            }
        }
        expected
    }

    /// Checks that the prefix databases hold what a computation from the word databases gives.
    pub(crate) fn assert_prefix_databases_are_consistent(index: &Index) {
        let databases = [
            (
                "word",
                index.word_docids.remap_key_type(),
                index.word_prefix_docids.remap_key_type(),
                0,
            ),
            (
                "exact word",
                index.exact_word_docids.remap_key_type(),
                index.exact_word_prefix_docids.remap_key_type(),
                0,
            ),
            (
                "word fid",
                index.word_fid_docids.remap_key_type(),
                index.word_prefix_fid_docids.remap_key_type(),
                3,
            ),
            (
                "word position",
                index.word_position_docids.remap_key_type(),
                index.word_prefix_position_docids.remap_key_type(),
                3,
            ),
        ];
        for (name, database, prefix_database, suffix_len) in databases {
            let expected = expected_entries(index, database, suffix_len);
            let stored = entries(index, prefix_database, b"");
            let describe = |entries: &Entries| -> Vec<(String, u64)> {
                entries
                    .iter()
                    .map(|(key, bitmap)| (String::from_utf8_lossy(key).into_owned(), bitmap.len()))
                    .collect()
            };
            assert!(
                expected == stored,
                "the {name} prefix database is not consistent\nexpected: {:?}\nstored: {:?}",
                describe(&expected),
                describe(&stored),
            );
        }
    }

    fn document(id: usize, text: String) -> Object {
        let mut object = Object::new();
        object.insert("id".to_string(), id.into());
        object.insert("text".to_string(), text.into());
        object
    }

    /// 150 words that start with `zaa`: enough for `z`, `za` and `zaa` to be stored prefixes.
    fn index_with_stored_prefixes() -> TempIndex {
        let index = TempIndex::new();
        let documents = (0..150).map(|i| document(i, format!("zaa{i:03} common word {}", i % 7)));
        index.add_documents(mmap_from_objects(documents)).unwrap();
        assert_prefix_databases_are_consistent(&index);
        let rtxn = index.read_txn().unwrap();
        assert!(index.words_prefixes_fst(&rtxn).unwrap().contains("z"));
        drop(rtxn);
        index
    }

    #[test]
    fn deleting_a_word_keeps_the_entries_of_its_prefixes() {
        let index = index_with_stored_prefixes();
        index.add_documents(mmap_from_objects([document(999, "zzunique".to_string())])).unwrap();
        assert_prefix_databases_are_consistent(&index);

        // Removes the word `zzunique` and changes no other word that starts with `z`.
        index.delete_document("999");
        assert_prefix_databases_are_consistent(&index);
    }

    #[test]
    fn adding_documents_updates_the_prefixes() {
        let index = index_with_stored_prefixes();
        // Known and new words, in documents that are new: the prefixes only gain documents.
        index
            .add_documents(mmap_from_objects([
                document(200, "zaa001 zaa002 common".to_string()),
                document(201, "zab zzz word common".to_string()),
            ]))
            .unwrap();
        assert_prefix_databases_are_consistent(&index);

        let rtxn = index.read_txn().unwrap();
        let z = index.word_prefix_docids.get(&rtxn, "z").unwrap().unwrap();
        assert!(z.contains(150) && z.contains(151), "{z:?}");
    }

    #[test]
    fn unchanged_vocabulary_keeps_all_prefix_postings_current() {
        let index = index_with_stored_prefixes();
        index
            .update_settings(|settings| {
                settings.set_searchable_fields(vec!["text".into(), "exact".into()]);
                settings.set_exact_attributes(["exact".to_string()].into_iter().collect());
            })
            .unwrap();

        // Other documents keep both words in the dictionary throughout the edits.
        for (text, exact) in
            [("zaa001 zaa002", ""), ("zaa002", "zaa001"), ("common", "zaa001"), ("common", "")]
        {
            let mut object = document(400, text.to_string());
            object.insert("exact".to_string(), exact.into());
            index.add_documents(mmap_from_objects([object])).unwrap();
            assert_prefix_databases_are_consistent(&index);
        }

        // Re-enabling prefixes must rebuild them even though no words are new.
        index
            .update_settings(|s| s.set_prefix_search(crate::index::PrefixSearch::Disabled))
            .unwrap();
        index.add_documents(mmap_from_objects([document(400, "zaa001".into())])).unwrap();
        let rtxn = index.read_txn().unwrap();
        meili_snap::snapshot!(index.word_prefix_docids.len(&rtxn).unwrap(), @"0");
        drop(rtxn);
        index
            .update_settings(|s| s.set_prefix_search(crate::index::PrefixSearch::IndexingTime))
            .unwrap();
        let rtxn = index.read_txn().unwrap();
        meili_snap::snapshot!(index.words_prefixes_fst(&rtxn).unwrap().contains("zaa"), @"true");
        drop(rtxn);
        assert_prefix_databases_are_consistent(&index);
    }

    #[test]
    fn small_edits_keep_shared_prefixes_across_fields_and_positions() {
        for ordered in [false, true] {
            let mut index = index_with_stored_prefixes();
            index.indexer_config.ordered_index_writes = ordered;
            index
                .update_settings(|s| {
                    s.set_searchable_fields(vec!["text".into(), "other".into(), "exact".into()]);
                    s.set_exact_attributes(["exact".to_owned()].into_iter().collect());
                })
                .unwrap();
            let make = |id, text: &str, other: &str, exact: &str| {
                let mut doc = document(id, text.to_owned());
                doc.insert("other".to_string(), other.into());
                doc.insert("exact".to_string(), exact.into());
                doc
            };
            for batch in [
                [
                    make(200, "zaa001 zaa002", "zaa003", "zaa004 zaa005"),
                    make(201, "zaa001", "", ""),
                ],
                [
                    // zaa001 disappears from the first document while another
                    // word with the same prefix stays at the same position.
                    make(200, "common zaa002", "zaa003", "common zaa005"),
                    make(201, "common", "zaa001", "zaa004"),
                ],
                [make(200, "zaa003", "zaa002", "common"), make(201, "zaa001 zaa001", "", "zaa001")],
            ] {
                index.add_documents(mmap_from_objects(batch)).unwrap();
                assert_prefix_databases_are_consistent(&index);
            }
            index.delete_document("200");
            assert_prefix_databases_are_consistent(&index);
            // One document, enough positions to overflow the small-edit path.
            let many = (0..140).map(|i| format!("zaa{i:03}")).collect::<Vec<_>>().join(" ");
            index.add_documents(mmap_from_objects([document(201, many)])).unwrap();
            assert_prefix_databases_are_consistent(&index);
            index.add_documents(mmap_from_objects([document(201, "common".into())])).unwrap();
            assert_prefix_databases_are_consistent(&index);
        }
    }

    #[test]
    fn prefix_edit_overflow_discards_the_whole_partial_result() {
        use super::{DelAddRoaringBitmap, PrefixBatch, PrefixEdits};

        let limit = PrefixEdits::LIMIT;
        let mut batch = PrefixBatch::for_documents(limit).unwrap();
        meili_snap::snapshot!(PrefixBatch::for_documents(limit+1).is_none(), @"true");
        let mut rest = PrefixEdits::default();
        for n in 0..limit as u32 {
            rest.record(b"z", &DelAddRoaringBitmap::new_add_u32(n));
        }
        batch.words.merge(rest);
        meili_snap::snapshot!(batch.complete(), @"true");
        let mut one_more = PrefixEdits::default();
        one_more.record(b"z", &DelAddRoaringBitmap::new_del_u32(0));
        batch.words.merge(one_more);
        batch.words.merge(PrefixEdits::default());
        meili_snap::snapshot!(batch.complete(), @"false");
        let mut right = PrefixEdits::default();
        right.record(
            b"z",
            &DelAddRoaringBitmap {
                del: Some((0..limit as u32).collect()),
                add: Some(RoaringBitmap::from([0])),
            },
        );
        let mut second = PrefixBatch::default();
        second.positions.merge(right);
        meili_snap::snapshot!(second.complete(), @"false");
    }

    #[test]
    fn moving_a_word_updates_the_prefixes() {
        let index = index_with_stored_prefixes();
        // The words of the document are the same, at other positions: the word docids
        // database does not change, the word position docids database does.
        index
            .add_documents(mmap_from_objects([document(3, "common word 3 zaa003".to_string())]))
            .unwrap();
        assert_prefix_databases_are_consistent(&index);
    }

    #[test]
    fn replacing_and_deleting_documents_updates_the_prefixes() {
        let index = index_with_stored_prefixes();
        index
            .add_documents(mmap_from_objects([
                document(1, "zab001 other".to_string()),
                document(2, "zaa002 zaa001 common".to_string()),
                document(300, "zaa001 new".to_string()),
            ]))
            .unwrap();
        assert_prefix_databases_are_consistent(&index);

        index.delete_documents(vec!["2".to_string(), "300".to_string(), "17".to_string()]);
        assert_prefix_databases_are_consistent(&index);
    }

    #[test]
    fn prefixes_that_stop_being_stored_are_deleted() {
        let index = index_with_stored_prefixes();
        // `zaa0` has 100 words, the minimum for a prefix to be stored.
        let rtxn = index.read_txn().unwrap();
        assert!(index.words_prefixes_fst(&rtxn).unwrap().contains("zaa0"));
        drop(rtxn);

        index.delete_document("5");
        let rtxn = index.read_txn().unwrap();
        assert!(!index.words_prefixes_fst(&rtxn).unwrap().contains("zaa0"));
        drop(rtxn);
        assert_prefix_databases_are_consistent(&index);

        // And it is stored again when it has enough words.
        index.add_documents(mmap_from_objects([document(5, "zaa005".to_string())])).unwrap();
        assert_prefix_databases_are_consistent(&index);
    }

    #[test]
    fn exact_attributes_update_the_prefixes() {
        let index = index_with_stored_prefixes();
        index
            .update_settings(|settings| {
                settings.set_exact_attributes(["exact".to_string()].into_iter().collect());
            })
            .unwrap();
        let mut object = document(400, "zaa001".to_string());
        object.insert("exact".to_string(), "zaa002 zaaexact".into());
        index.add_documents(mmap_from_objects([object])).unwrap();
        assert_prefix_databases_are_consistent(&index);

        index.delete_document("400");
        assert_prefix_databases_are_consistent(&index);
    }

    #[test]
    fn many_batches_keep_the_prefixes_consistent() {
        use rand::rngs::StdRng;
        use rand::{RngExt as _, SeedableRng as _};

        let index = index_with_stored_prefixes();
        let mut rng = StdRng::seed_from_u64(42);
        for _ in 0..40 {
            let text = |rng: &mut StdRng| {
                (0..rng.random_range(1..6))
                    .map(|_| match rng.random_range(0..4) {
                        0 => format!("zaa{:03}", rng.random_range(0..160)),
                        1 => format!("zb{}", rng.random_range(0..300)),
                        2 => "common".to_string(),
                        _ => format!("y{}", rng.random_range(0..5)),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            if rng.random_bool(0.7) {
                let documents: Vec<_> = (0..rng.random_range(1..8))
                    .map(|_| document(rng.random_range(0..220), text(&mut rng)))
                    .collect();
                index.add_documents(mmap_from_objects(documents)).unwrap();
            } else {
                let ids = (0..rng.random_range(1..5)).map(|_| rng.random_range(0..220).to_string());
                let rtxn = index.read_txn().unwrap();
                let external_ids = index.external_documents_ids();
                let ids: Vec<_> = ids
                    .filter(|id| external_ids.get(&rtxn, id).unwrap().is_some())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                drop(rtxn);
                if !ids.is_empty() {
                    index.delete_documents(ids);
                }
            }
            assert_prefix_databases_are_consistent(&index);
        }
    }
}
