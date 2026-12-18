use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ops::BitOr;

use hashbrown::HashMap;
use memmap2::Mmap;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use roaring::RoaringBitmap;
use zerodb_typed::types::Bytes;
use zerodb_typed::{Database, RoTxn};

use super::channel::*;
use super::extract::{
    merge_caches_by_source, merge_caches_sorted, transpose_and_freeze_caches, BalancedCaches,
    DelAddRoaringBitmap, FacetKind, FrozenCache, GeoExtractorData,
};
use super::words_prefix_docids::PrefixEdits;
use crate::update::del_add::DelAdd;
use crate::update::facet::new_incremental::FacetFieldIdChange;
use crate::{
    CboRoaringBitmapCodec, FieldId, GeoPoint, Index, InternalError, MustStopProcessing, Result,
};

#[tracing::instrument(level = "trace", skip_all, target = "indexing::merge")]
pub fn merge_and_send_rtree<'extractor>(
    datastore: impl IntoIterator<Item = RefCell<GeoExtractorData<'extractor>>>,
    rtxn: &RoTxn,
    index: &Index,
    geo_sender: GeoSender<'_, '_>,
    must_stop_processing: &MustStopProcessing,
) -> Result<()> {
    let mut rtree = index.geo_rtree(rtxn)?.unwrap_or_default();
    let mut faceted = index.geo_faceted_documents_ids(rtxn)?;

    for data in datastore {
        if must_stop_processing.get() {
            return Err(InternalError::AbortedIndexation.into());
        }

        let mut frozen = data.into_inner().freeze()?;
        for result in frozen.iter_and_clear_removed()? {
            let extracted_geo_point = result?;
            let removed = rtree.remove(&GeoPoint::from(extracted_geo_point));
            debug_assert!(removed.is_some());
            let removed = faceted.remove(extracted_geo_point.docid);
            debug_assert!(removed);
        }

        for result in frozen.iter_and_clear_inserted()? {
            let extracted_geo_point = result?;
            rtree.insert(GeoPoint::from(extracted_geo_point));
            let inserted = faceted.insert(extracted_geo_point.docid);
            debug_assert!(inserted);
        }
    }

    let mut file = tempfile::tempfile()?;
    bincode::serialize_into(&mut file, &rtree).map_err(InternalError::BincodeError)?;
    file.sync_all()?;

    let rtree_mmap = unsafe { Mmap::map(&file)? };
    geo_sender.set_rtree(rtree_mmap).unwrap();
    geo_sender.set_geo_faceted(&faceted)?;

    Ok(())
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::merge")]
pub fn merge_and_send_docids<D>(
    caches: Vec<BalancedCaches<'_>>,
    database: Database<Bytes, Bytes>,
    index: &Index,
    docids_sender: WordDocidsSender<D>,
    must_stop_processing: &MustStopProcessing,
    parallel_cache_freeze: bool,
    ordered_index_writes: bool,
) -> Result<()>
where
    D: DatabaseType + Sync,
{
    merge_scan_and_send_docids(
        caches,
        database,
        index,
        docids_sender,
        // bool: BitOr + Default + Send + Sync
        |_: &mut bool, _, _| Ok(()),
        None,
        must_stop_processing,
        parallel_cache_freeze,
        ordered_index_writes,
    )
    .map(drop)
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::merge")]
#[allow(clippy::too_many_arguments)]
pub fn merge_scan_and_send_docids<D, CP, St>(
    mut caches: Vec<BalancedCaches<'_>>,
    database: Database<Bytes, Bytes>,
    index: &Index,
    docids_sender: WordDocidsSender<D>,
    scan: CP,
    prefix_edits: Option<&mut PrefixEdits>,
    must_stop_processing: &MustStopProcessing,
    parallel_cache_freeze: bool,
    ordered_index_writes: bool,
) -> Result<St>
where
    D: DatabaseType + Sync,
    St: Default + BitOr<Output = St> + Sync + Send,
    CP: Fn(&mut St, &[u8], &Operation) -> Result<()> + Sync + Send,
{
    let buckets = transpose_and_freeze_caches(&mut caches, parallel_cache_freeze)?;
    let collect_prefixes = prefix_edits.is_some();
    let merge = |(left, mut prefixes): (St, PrefixEdits), (right, other)| {
        prefixes.merge(other);
        (left | right, prefixes)
    };
    let finish = |(state, edits)| {
        if let Some(output) = prefix_edits {
            *output = edits;
        }
        state
    };
    if !ordered_index_writes {
        return buckets
            .into_par_iter()
            .map(|frozen| -> Result<_> {
                let rtxn = index.read_txn()?;
                if must_stop_processing.get() {
                    return Err(InternalError::AbortedIndexation.into());
                }

                let mut output = St::default();
                let mut edits = PrefixEdits::default();
                merge_caches_by_source(frozen, |key, data| {
                    if collect_prefixes {
                        edits.record(key, &data);
                    }
                    let DelAddRoaringBitmap { del, add } = data;
                    let current = database.get(&rtxn, key)?;
                    let operation = merge_cbo_bitmaps(current, del, add)?;
                    scan(&mut output, key, &operation)?;
                    match operation {
                        Operation::Write { bitmap, status: _ } => docids_sender.write(key, &bitmap),
                        Operation::Delete => docids_sender.delete(key),
                        Operation::Ignore => Ok(()),
                    }
                })?;

                Ok((output, edits))
            })
            .try_reduce(Default::default, |left, right| Ok(merge(left, right)))
            .map(finish);
    }

    let mut batch = docids_sender.batch();
    let states = merge_buckets_in_key_order(
        buckets,
        |frozen, out| -> Result<_> {
            let rtxn = index.read_txn()?;
            if must_stop_processing.get() {
                return Err(InternalError::AbortedIndexation.into());
            }

            let mut output = St::default();
            let mut edits = PrefixEdits::default();
            merge_caches_sorted(frozen, |key, data| {
                if collect_prefixes {
                    edits.record(key, &data);
                }
                let DelAddRoaringBitmap { del, add } = data;
                let current = database.get(&rtxn, key)?;
                let operation = merge_cbo_bitmaps(current, del, add)?;
                scan(&mut output, key, &operation)?;
                match operation {
                    Operation::Write { bitmap, status: _ } => out.write_bitmap(key, None, &bitmap),
                    Operation::Delete => out.delete(key),
                    Operation::Ignore => Ok(()),
                }
            })?;

            Ok((output, edits))
        },
        |key, value| match value {
            Some(value) => batch.put(D::DATABASE, key, value),
            None => batch.delete(D::DATABASE, key),
        },
    )?;
    batch.flush()?;

    Ok(finish(states.into_iter().fold(Default::default(), merge)))
}

#[tracing::instrument(level = "trace", skip_all, target = "indexing::merge")]
pub fn merge_and_send_facet_docids(
    mut caches: Vec<BalancedCaches<'_>>,
    database: FacetDatabases,
    index: &Index,
    rtxn: &RoTxn,
    docids_sender: FacetDocidsSender,
    parallel_cache_freeze: bool,
    ordered_index_writes: bool,
) -> Result<FacetFieldIdsDelta> {
    let max_string_count = (index.facet_id_string_docids.len(rtxn)? / 500) as usize;
    let max_number_count = (index.facet_id_f64_docids.len(rtxn)? / 500) as usize;
    let max_string_count = max_string_count.clamp(1000, 100_000);
    let max_number_count = max_number_count.clamp(1000, 100_000);
    let buckets = transpose_and_freeze_caches(&mut caches, parallel_cache_freeze)?;
    if !ordered_index_writes {
        return buckets
            .into_par_iter()
            .map(|frozen| {
                let mut facet_field_ids_delta =
                    FacetFieldIdsDelta::new(max_string_count, max_number_count);
                let rtxn = index.read_txn()?;
                merge_caches_by_source(frozen, |key, DelAddRoaringBitmap { del, add }| {
                    let current = database.get_cbo_roaring_bytes_value(&rtxn, key)?;
                    match merge_cbo_bitmaps(current, del, add)? {
                        Operation::Write { bitmap, status } => {
                            facet_field_ids_delta.register_from_key(
                                key,
                                matches!(status, EntryStatus::Created).then_some(DelAdd::Addition),
                            );
                            docids_sender.write(key, &bitmap)?;
                            Ok(())
                        }
                        Operation::Delete => {
                            facet_field_ids_delta.register_from_key(key, Some(DelAdd::Deletion));
                            docids_sender.delete(key)?;
                            Ok(())
                        }
                        Operation::Ignore => Ok(()),
                    }
                })?;
                Ok(facet_field_ids_delta)
            })
            .reduce(
                || Ok(FacetFieldIdsDelta::new(max_string_count, max_number_count)),
                |lhs, rhs| Ok(lhs?.merge(rhs?)),
            );
    }

    let mut batch = docids_sender.batch();
    let deltas = merge_buckets_in_key_order(
        buckets,
        |frozen, out| -> Result<FacetFieldIdsDelta> {
            let mut facet_field_ids_delta =
                FacetFieldIdsDelta::new(max_string_count, max_number_count);
            let rtxn = index.read_txn()?;
            merge_caches_sorted(frozen, |key, DelAddRoaringBitmap { del, add }| {
                let current = database.get_cbo_roaring_bytes_value(&rtxn, key)?;
                match merge_cbo_bitmaps(current, del, add)? {
                    Operation::Write { bitmap, status } => {
                        facet_field_ids_delta.register_from_key(
                            key,
                            matches!(status, EntryStatus::Created).then_some(DelAdd::Addition),
                        );
                        // Strings and numbers are stored after their group size.
                        let group_size = match FacetKind::from(key[0]) {
                            FacetKind::String | FacetKind::Number => Some(1),
                            FacetKind::Null | FacetKind::Empty | FacetKind::Exists => None,
                        };
                        out.write_bitmap(key, group_size, &bitmap)
                    }
                    Operation::Delete => {
                        facet_field_ids_delta.register_from_key(key, Some(DelAdd::Deletion));
                        out.delete(key)
                    }
                    Operation::Ignore => Ok(()),
                }
            })?;
            Ok(facet_field_ids_delta)
        },
        |key, value| {
            // Like `FacetDocidsSender::delete`, the facet kind picks the database.
            let (facet_kind, key) = FacetKind::extract_from_key(key);
            let database = super::channel::Database::from(facet_kind);
            match value {
                Some(value) => batch.put(database, key, value),
                None => batch.delete(database, key),
            }
        },
    )?;
    batch.flush()?;

    Ok(deltas.into_iter().fold(
        FacetFieldIdsDelta::new(max_string_count, max_number_count),
        FacetFieldIdsDelta::merge,
    ))
}

/// How many bytes of entries a merging thread groups before handing them to the sequencer.
const CHUNK_SIZE: usize = 256 * 1024;
/// How many chunks of a bucket can wait for the sequencer before its merging thread blocks.
const CHUNKS_IN_FLIGHT: usize = 4;

/// Merges every bucket on a thread of its own and sends the entries
/// to the writer in ascending key order.
///
/// The buckets split the keys by hash, so each one holds an ascending stream of keys
/// spread over the whole key space. Sending them as they come would interleave these
/// streams and the writer would insert keys at random places of the tree. Instead,
/// each bucket thread serializes its entries into a few bounded chunks, and the calling
/// thread merges the heads of the buckets and sends the smallest key first, so that a
/// database receives its keys in order and ZeroDB appends them without a descent.
///
/// The bucket threads must all run at the same time, since the calling thread waits for
/// the head of every bucket: they are scoped threads rather than tasks of the rayon pool.
/// The calling thread must be a thread of the indexing pool, as it sends to the writer.
fn merge_buckets_in_key_order<'f, St, M, W>(
    buckets: Vec<Vec<FrozenCache<'_, '_>>>,
    merge_bucket: M,
    mut write: W,
) -> Result<Vec<St>>
where
    St: Send,
    M: for<'c> Fn(Vec<FrozenCache<'c, '_>>, &mut ChunkWriter) -> Result<St> + Sync,
    W: FnMut(&[u8], Option<&[u8]>) -> Result<()>,
{
    std::thread::scope(|scope| {
        let mut readers = Vec::with_capacity(buckets.len());
        let mut handles = Vec::with_capacity(buckets.len());
        for frozen in buckets {
            let (sender, receiver) = std::sync::mpsc::sync_channel(CHUNKS_IN_FLIGHT);
            readers.push(ChunkReader::new(receiver));
            let merge_bucket = &merge_bucket;
            let handle = std::thread::Builder::new()
                .name(String::from("indexing-merge"))
                .spawn_scoped(scope, move || {
                    let mut writer = ChunkWriter::new(sender);
                    let state = merge_bucket(frozen, &mut writer)?;
                    writer.flush()?;
                    Ok(state)
                })?;
            handles.push(handle);
        }

        let sequenced = send_in_key_order(&mut readers, &mut write);
        // Unblocks the bucket threads if the sequencing stopped early.
        drop(readers);

        let mut states = Vec::with_capacity(handles.len());
        let mut first_error = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(state)) => states.push(state),
                Ok(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        sequenced?;
        match first_error {
            Some(error) => Err(error),
            None => Ok(states),
        }
    })
}

/// Repeatedly sends the smallest head among the readers, until all of them are done.
fn send_in_key_order<W>(readers: &mut [ChunkReader], write: &mut W) -> Result<()>
where
    W: FnMut(&[u8], Option<&[u8]>) -> Result<()>,
{
    // A binary min-heap of reader indexes, ordered by their current key.
    // The buckets split the keys by hash, so two readers never hold the same key.
    let mut heap: Vec<usize> = Vec::with_capacity(readers.len());
    for index in 0..readers.len() {
        if readers[index].advance()? {
            heap.push(index);
            let last = heap.len() - 1;
            sift_up(&mut heap, readers, last);
        }
    }

    while let Some(&smallest) = heap.first() {
        let (key, value) = readers[smallest].current();
        write(key, value)?;
        if readers[smallest].advance()? {
            sift_down(&mut heap, readers, 0);
        } else {
            let last = heap.pop().unwrap();
            if !heap.is_empty() {
                heap[0] = last;
                sift_down(&mut heap, readers, 0);
            }
        }
    }

    Ok(())
}

fn sift_up(heap: &mut [usize], readers: &[ChunkReader], mut position: usize) {
    while position > 0 {
        let parent = (position - 1) / 2;
        if readers[heap[position]].current_key() >= readers[heap[parent]].current_key() {
            break;
        }
        heap.swap(position, parent);
        position = parent;
    }
}

fn sift_down(heap: &mut [usize], readers: &[ChunkReader], mut position: usize) {
    loop {
        let left = 2 * position + 1;
        if left >= heap.len() {
            break;
        }
        let right = left + 1;
        let mut child = left;
        if right < heap.len()
            && readers[heap[right]].current_key() < readers[heap[left]].current_key()
        {
            child = right;
        }
        if readers[heap[position]].current_key() <= readers[heap[child]].current_key() {
            break;
        }
        heap.swap(position, child);
        position = child;
    }
}

/// The header of an entry in a chunk: a tag (1 to write, 0 to delete),
/// the key length on two bytes and the value length on four bytes.
const ENTRY_HEADER_SIZE: usize = 1 + 2 + 4;

/// Serializes the entries of a bucket, in the order they are given, into chunks
/// sent to the sequencer.
pub struct ChunkWriter {
    chunk: Vec<u8>,
    sender: std::sync::mpsc::SyncSender<Vec<u8>>,
}

impl ChunkWriter {
    fn new(sender: std::sync::mpsc::SyncSender<Vec<u8>>) -> Self {
        Self { chunk: Vec::with_capacity(CHUNK_SIZE), sender }
    }

    /// Writes the bitmap as a `CboRoaringBitmap`, after the `prefix` byte if any.
    fn write_bitmap(
        &mut self,
        key: &[u8],
        prefix: Option<u8>,
        bitmap: &RoaringBitmap,
    ) -> Result<()> {
        let value_length =
            prefix.is_some() as usize + CboRoaringBitmapCodec::serialized_size(bitmap);
        self.push_header(1, key, value_length)?;
        self.chunk.extend_from_slice(key);
        self.chunk.extend(prefix);
        CboRoaringBitmapCodec::serialize_into_writer(bitmap, &mut self.chunk)?;
        self.flush_if_full()
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        self.push_header(0, key, 0)?;
        self.chunk.extend_from_slice(key);
        self.flush_if_full()
    }

    /// Writes the header of an entry. The header stores the key length on two bytes and the
    /// value length on four, so a longer key or value is an error: written with a wrong
    /// length, it would make the reader misparse the rest of the chunk.
    fn push_header(&mut self, tag: u8, key: &[u8], value_length: usize) -> Result<()> {
        let too_long = || InternalError::MergedEntryTooLong { key_length: key.len(), value_length };
        let key_length = u16::try_from(key.len()).map_err(|_| too_long())?;
        let value_length = u32::try_from(value_length).map_err(|_| too_long())?;
        self.chunk.push(tag);
        self.chunk.extend_from_slice(&key_length.to_le_bytes());
        self.chunk.extend_from_slice(&value_length.to_le_bytes());
        Ok(())
    }

    fn flush_if_full(&mut self) -> Result<()> {
        if self.chunk.len() >= CHUNK_SIZE {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.chunk, Vec::with_capacity(CHUNK_SIZE));
        // The sequencer is gone only when it stopped on an error that it reports itself.
        self.sender.send(chunk).map_err(|_| InternalError::AbortedIndexation.into())
    }
}

/// Reads the entries of a bucket back from the chunks of its [`ChunkWriter`].
struct ChunkReader {
    receiver: std::sync::mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    /// Where the current entry starts in `chunk`.
    start: usize,
    /// Where the next entry starts in `chunk`.
    end: usize,
}

impl ChunkReader {
    fn new(receiver: std::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self { receiver, chunk: Vec::new(), start: 0, end: 0 }
    }

    /// Moves to the next entry, waiting for the next chunk if needed,
    /// and returns whether there is one.
    fn advance(&mut self) -> Result<bool> {
        if self.end == self.chunk.len() {
            match self.receiver.recv() {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.end = 0;
                }
                // The bucket thread is done, or failed and reports its error when joined.
                Err(_) => return Ok(false),
            }
        }
        self.start = self.end;
        let (key_length, value_length) = self.lengths();
        self.end = self.start + ENTRY_HEADER_SIZE + key_length + value_length;
        Ok(true)
    }

    fn lengths(&self) -> (usize, usize) {
        let header = &self.chunk[self.start..self.start + ENTRY_HEADER_SIZE];
        let key_length = u16::from_le_bytes([header[1], header[2]]) as usize;
        let value_length = u32::from_le_bytes([header[3], header[4], header[5], header[6]]);
        (key_length, value_length as usize)
    }

    fn current_key(&self) -> &[u8] {
        let (key_length, _) = self.lengths();
        let key_start = self.start + ENTRY_HEADER_SIZE;
        &self.chunk[key_start..key_start + key_length]
    }

    /// The current key, and its value or `None` for a deletion.
    fn current(&self) -> (&[u8], Option<&[u8]>) {
        let key = self.current_key();
        let value_start = self.start + ENTRY_HEADER_SIZE + key.len();
        let value = (self.chunk[self.start] == 1).then(|| &self.chunk[value_start..self.end]);
        (key, value)
    }
}

pub struct FacetDatabases<'a> {
    index: &'a Index,
}

impl<'a> FacetDatabases<'a> {
    pub fn new(index: &'a Index) -> Self {
        Self { index }
    }

    fn get_cbo_roaring_bytes_value<'t>(
        &self,
        rtxn: &'t RoTxn<'_>,
        key: &[u8],
    ) -> zerodb_typed::Result<Option<&'t [u8]>> {
        let (facet_kind, key) = FacetKind::extract_from_key(key);

        let value =
            super::channel::Database::from(facet_kind).database(self.index).get(rtxn, key)?;
        match facet_kind {
            // skip level group size
            FacetKind::String | FacetKind::Number => Ok(value.map(|v| &v[1..])),
            _ => Ok(value),
        }
    }
}

#[derive(Debug)]
pub enum FacetFieldIdDelta {
    Bulk,
    Incremental(Vec<FacetFieldIdChange>),
}

impl FacetFieldIdDelta {
    fn push(&mut self, facet_value: &[u8], max_count: usize) {
        *self = match std::mem::replace(self, FacetFieldIdDelta::Bulk) {
            FacetFieldIdDelta::Bulk => FacetFieldIdDelta::Bulk,
            FacetFieldIdDelta::Incremental(mut v) => {
                if v.len() >= max_count {
                    FacetFieldIdDelta::Bulk
                } else {
                    v.push(FacetFieldIdChange { facet_value: facet_value.into() });
                    FacetFieldIdDelta::Incremental(v)
                }
            }
        }
    }

    fn merge(&mut self, rhs: Option<Self>, max_count: usize) {
        let Some(rhs) = rhs else {
            return;
        };
        *self = match (std::mem::replace(self, FacetFieldIdDelta::Bulk), rhs) {
            (FacetFieldIdDelta::Bulk, _) | (_, FacetFieldIdDelta::Bulk) => FacetFieldIdDelta::Bulk,
            (
                FacetFieldIdDelta::Incremental(mut left),
                FacetFieldIdDelta::Incremental(mut right),
            ) => {
                if left.len() + right.len() >= max_count {
                    FacetFieldIdDelta::Bulk
                } else {
                    left.append(&mut right);
                    FacetFieldIdDelta::Incremental(left)
                }
            }
        };
    }
}

/// Keep the first and last occurrences of string values for small updates.
/// Once a batch exceeds the bound, only remember which fields need a scan.
#[derive(Debug)]
pub(super) enum FacetSearchDelta {
    Values(Vec<(FieldId, DelAdd, Box<[u8]>)>),
    Scan(BTreeSet<FieldId>),
}

impl FacetSearchDelta {
    // Limit the extra key copies per merge bucket, even with many fields.
    const MAX_VALUES: usize = 1_000;

    fn register(&mut self, fid: FieldId, change: DelAdd, value: &[u8]) {
        match self {
            Self::Values(values) if values.len() < Self::MAX_VALUES => {
                values.push((fid, change, value.into()));
            }
            Self::Values(values) => {
                let mut fields: BTreeSet<_> = values.iter().map(|(fid, ..)| *fid).collect();
                fields.insert(fid);
                *self = Self::Scan(fields);
            }
            Self::Scan(fields) => {
                fields.insert(fid);
            }
        }
    }

    fn into_fields(self) -> BTreeSet<FieldId> {
        match self {
            Self::Values(values) => values.into_iter().map(|(fid, ..)| fid).collect(),
            Self::Scan(fields) => fields,
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Values(mut left), Self::Values(right))
                if left.len() + right.len() <= Self::MAX_VALUES =>
            {
                left.extend(right);
                Self::Values(left)
            }
            (left, right) => {
                let mut fields = left.into_fields();
                fields.extend(right.into_fields());
                Self::Scan(fields)
            }
        }
    }
}

#[derive(Debug)]
pub struct FacetFieldIdsDelta {
    facet_search: FacetSearchDelta,
    /// The field ids that have been modified
    modified_facet_string_ids: HashMap<FieldId, FacetFieldIdDelta, rustc_hash::FxBuildHasher>,
    modified_facet_number_ids: HashMap<FieldId, FacetFieldIdDelta, rustc_hash::FxBuildHasher>,
    max_string_count: usize,
    max_number_count: usize,
}

impl FacetFieldIdsDelta {
    pub(super) fn take_facet_search(&mut self) -> FacetSearchDelta {
        std::mem::replace(&mut self.facet_search, FacetSearchDelta::Values(Vec::new()))
    }

    pub fn new(max_string_count: usize, max_number_count: usize) -> Self {
        Self {
            facet_search: FacetSearchDelta::Values(Vec::new()),
            max_string_count,
            max_number_count,
            modified_facet_string_ids: Default::default(),
            modified_facet_number_ids: Default::default(),
        }
    }

    fn register_facet_string_id(&mut self, field_id: FieldId, facet_value: &[u8]) {
        self.modified_facet_string_ids
            .entry(field_id)
            .or_insert(FacetFieldIdDelta::Incremental(Default::default()))
            .push(facet_value, self.max_string_count);
    }

    fn register_facet_number_id(&mut self, field_id: FieldId, facet_value: &[u8]) {
        self.modified_facet_number_ids
            .entry(field_id)
            .or_insert(FacetFieldIdDelta::Incremental(Default::default()))
            .push(facet_value, self.max_number_count);
    }

    fn register_from_key(&mut self, key: &[u8], key_change: Option<DelAdd>) {
        let (facet_kind, field_id, facet_value) = self.extract_key_data(key);
        match (facet_kind, facet_value) {
            (FacetKind::Number, Some(facet_value)) => {
                self.register_facet_number_id(field_id, facet_value)
            }
            (FacetKind::String, Some(facet_value)) => {
                if let Some(change) = key_change {
                    self.facet_search.register(field_id, change, facet_value);
                }
                self.register_facet_string_id(field_id, facet_value)
            }
            _ => (),
        }
    }

    fn extract_key_data<'key>(&self, key: &'key [u8]) -> (FacetKind, FieldId, Option<&'key [u8]>) {
        let facet_kind = FacetKind::from(key[0]);
        let field_id = FieldId::from_be_bytes([key[1], key[2]]);
        let facet_value = if key.len() >= 4 {
            // level is also stored in the key at [3] (always 0)
            Some(&key[4..])
        } else {
            None
        };

        (facet_kind, field_id, facet_value)
    }

    pub fn consume_facet_string_delta(
        &mut self,
    ) -> impl Iterator<Item = (FieldId, FacetFieldIdDelta)> + '_ {
        self.modified_facet_string_ids.drain()
    }

    pub fn consume_facet_number_delta(
        &mut self,
    ) -> impl Iterator<Item = (FieldId, FacetFieldIdDelta)> + '_ {
        self.modified_facet_number_ids.drain()
    }

    pub fn merge(mut self, rhs: Self) -> Self {
        // rhs.max_xx_count is assumed to be equal to self.max_xx_count, and so gets unused
        let Self { modified_facet_number_ids, modified_facet_string_ids, facet_search, .. } = rhs;
        self.facet_search = self.facet_search.merge(facet_search);
        modified_facet_number_ids.into_iter().for_each(|(fid, mut delta)| {
            let old_delta = self.modified_facet_number_ids.remove(&fid);
            delta.merge(old_delta, self.max_number_count);
            self.modified_facet_number_ids.insert(fid, delta);
        });
        modified_facet_string_ids.into_iter().for_each(|(fid, mut delta)| {
            let old_delta = self.modified_facet_string_ids.remove(&fid);
            delta.merge(old_delta, self.max_string_count);
            self.modified_facet_string_ids.insert(fid, delta);
        });
        self
    }
}

pub enum EntryStatus {
    Created,
    Updated,
}

pub enum Operation {
    Write { bitmap: RoaringBitmap, status: EntryStatus },
    Delete,
    Ignore,
}

/// A function that merges the DelAdd CboRoaringBitmaps with the current bitmap.
fn merge_cbo_bitmaps(
    current: Option<&[u8]>,
    del: Option<RoaringBitmap>,
    add: Option<RoaringBitmap>,
) -> Result<Operation> {
    use EntryStatus::{Created, Updated};

    let current = current.map(CboRoaringBitmapCodec::deserialize_from).transpose()?;
    match (current, del, add) {
        (None, None, None) => Ok(Operation::Ignore), // but it's strange
        (None, None, Some(add)) => Ok(Operation::Write { bitmap: add, status: Created }),
        (None, Some(_del), None) => Ok(Operation::Ignore), // but it's strange
        (None, Some(_del), Some(add)) => Ok(Operation::Write { bitmap: add, status: Created }),
        (Some(_current), None, None) => Ok(Operation::Ignore), // but it's strange
        (Some(current), None, Some(add)) => {
            Ok(Operation::Write { bitmap: current | add, status: Updated })
        }
        (Some(current), Some(del), add) => {
            debug_assert!(
                del.is_subset(&current),
                "del is not a subset of current, which must be impossible."
            );
            let output = match add {
                Some(add) => (&current - (&del - &add)) | (add - del),
                None => &current - del,
            };
            if output.is_empty() {
                Ok(Operation::Delete)
            } else if current == output {
                Ok(Operation::Ignore)
            } else {
                Ok(Operation::Write { bitmap: output, status: Updated })
            }
        }
    }
}

#[cfg(test)]
mod test {
    use roaring::RoaringBitmap;

    use std::collections::BTreeMap;

    use zerodb_typed::types::Bytes;

    use super::{ChunkReader, ChunkWriter, FacetSearchDelta, CHUNKS_IN_FLIGHT};
    use crate::documents::mmap_from_objects;
    use crate::index::tests::TempIndex;
    use crate::update::del_add::DelAdd;
    use crate::{Error, FilterableAttributesRule, InternalError, ThreadPoolNoAbortBuilder};

    #[test]
    fn facet_search_fallback_keeps_all_changed_fields_across_buckets() {
        let bucket = |fid, count| {
            let mut delta = FacetSearchDelta::Values(Vec::new());
            for i in 0..count {
                delta.register(fid, DelAdd::Addition, i.to_string().as_bytes());
            }
            delta
        };
        let limit = FacetSearchDelta::MAX_VALUES;
        let mut full = bucket(1, limit - 1).merge(bucket(2, 1));
        assert!(matches!(&full, FacetSearchDelta::Values(v) if v.len() == limit));
        full.register(3, DelAdd::Deletion, b"old");
        meili_snap::snapshot!(format!("{full:?}"), @"Scan({1, 2, 3})");

        let merged = bucket(4, limit).merge(bucket(5, 1)).merge(full);
        meili_snap::snapshot!(format!("{merged:?}"), @"Scan({1, 2, 3, 4, 5})");
    }

    /// Indexes the same documents twice, with ordered index writes off and on, on
    /// several threads so that the merges have several buckets, and returns every
    /// entry of the databases that the merges write.
    fn indexed_entries(
        ordered_index_writes: bool,
    ) -> BTreeMap<&'static str, Vec<(Vec<u8>, Vec<u8>)>> {
        let mut index = TempIndex::new();
        index.indexer_config.thread_pool =
            ThreadPoolNoAbortBuilder::new_for_indexing().num_threads(4).build().unwrap();
        index.indexer_config.max_threads = Some(4);
        index.indexer_config.ordered_index_writes = ordered_index_writes;
        index
            .update_settings(|settings| {
                settings.set_filterable_fields(vec![
                    FilterableAttributesRule::Field("tag".to_string()),
                    FilterableAttributesRule::Field("rank".to_string()),
                ]);
            })
            .unwrap();

        let words = |i: u32| -> String {
            (0..12).map(|j| format!("w{}", (i * 7 + j * 13) % 997)).collect::<Vec<_>>().join(" ")
        };
        let batch = |ids: std::ops::Range<u32>, salt: u32| {
            mmap_from_objects(ids.map(|i| {
                let document = serde_json::json!({
                    "id": i,
                    "text": words(i + salt),
                    "tag": format!("t{}", (i + salt) % 37),
                    "rank": (i * 3 + salt) % 101,
                });
                document.as_object().unwrap().clone()
            }))
        };
        // An import into an empty index, then an update that replaces half of the
        // documents and adds new ones, so that keys land inside the trees.
        index.add_documents(batch(0..3_000, 0)).unwrap();
        index.add_documents(batch(1_500..4_500, 5)).unwrap();

        let rtxn = index.read_txn().unwrap();
        let databases = [
            ("word_docids", index.word_docids.remap_types::<Bytes, Bytes>()),
            ("exact_word_docids", index.exact_word_docids.remap_types::<Bytes, Bytes>()),
            (
                "word_pair_proximity_docids",
                index.word_pair_proximity_docids.remap_types::<Bytes, Bytes>(),
            ),
            ("word_position_docids", index.word_position_docids.remap_types::<Bytes, Bytes>()),
            ("word_fid_docids", index.word_fid_docids.remap_types::<Bytes, Bytes>()),
            (
                "field_id_word_count_docids",
                index.field_id_word_count_docids.remap_types::<Bytes, Bytes>(),
            ),
            ("facet_id_f64_docids", index.facet_id_f64_docids.remap_types::<Bytes, Bytes>()),
            ("facet_id_string_docids", index.facet_id_string_docids.remap_types::<Bytes, Bytes>()),
            ("facet_id_string_fst", index.facet_id_string_fst.remap_types::<Bytes, Bytes>()),
            (
                "facet_id_normalized_string_strings",
                index.facet_id_normalized_string_strings.remap_types::<Bytes, Bytes>(),
            ),
            ("facet_id_exists_docids", index.facet_id_exists_docids.remap_types::<Bytes, Bytes>()),
        ];
        databases
            .into_iter()
            .map(|(name, database)| {
                let entries = database
                    .iter(&rtxn)
                    .unwrap()
                    .map(|entry| entry.map(|(k, v)| (k.to_vec(), v.to_vec())))
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                (name, entries)
            })
            .collect()
    }

    #[test]
    fn ordered_index_writes_store_the_same_entries() {
        let unordered = indexed_entries(false);
        let ordered = indexed_entries(true);
        assert!(unordered["word_docids"].len() > 900);
        assert!(!unordered["facet_id_string_docids"].is_empty());
        for (name, entries) in &unordered {
            assert!(entries == &ordered[name], "{name} differs");
        }
    }

    /// A key whose length does not fit the two bytes of the entry header is refused
    /// with an error that names its length, and leaves the chunk readable.
    #[test]
    fn a_key_too_long_for_the_chunk_header_is_an_error() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(CHUNKS_IN_FLIGHT);
        let mut writer = ChunkWriter::new(sender);

        let long_key = vec![b'k'; u16::MAX as usize + 1];
        let bitmap = RoaringBitmap::from_iter([1, 2, 3]);
        for result in [writer.delete(&long_key), writer.write_bitmap(&long_key, None, &bitmap)] {
            match result {
                Err(Error::InternalError(InternalError::MergedEntryTooLong {
                    key_length, ..
                })) => assert_eq!(key_length, u16::MAX as usize + 1),
                other => panic!("expected MergedEntryTooLong, got {other:?}"),
            }
        }

        writer.write_bitmap(b"short", None, &bitmap).unwrap();
        writer.delete(b"gone").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader = ChunkReader::new(receiver);
        let mut entries = Vec::new();
        while reader.advance().unwrap() {
            let (key, value) = reader.current();
            entries.push((key.to_vec(), value.is_some()));
        }
        assert_eq!(entries, [(b"short".to_vec(), true), (b"gone".to_vec(), false)]);
    }
}
