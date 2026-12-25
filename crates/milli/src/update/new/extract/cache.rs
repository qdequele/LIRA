//! # How the Merge Algorithm works
//!
//! Each extractor create #Threads caches and balances the entries
//! based on the hash of the keys. To do that we can use the
//! hashbrown::hash_map::RawEntryBuilderMut::from_key_hashed_nocheck.
//! This way we can compute the hash on our own, decide on the cache to
//! target, and insert it into the right HashMap.
//!
//! #Thread  -> caches
//! t1       -> [t1c1, t1c2, t1c3]
//! t2       -> [t2c1, t2c2, t2c3]
//! t3       -> [t3c1, t3c2, t3c3]
//!
//! When the extractors are done filling the caches, we want to merge
//! the content of all the caches. We do a transpose and each thread is
//! assigned the associated cache. By doing that we know that every key
//! is put in a known cache and will collide with keys in the other
//! caches of the other threads.
//!
//! #Thread  -> caches
//! t1       -> [t1c1, t2c1, t3c1]
//! t2       -> [t1c2, t2c2, t3c2]
//! t3       -> [t1c3, t2c3, t3c3]
//!
//! ## More Detailled Algorithm
//!
//! Each sub-cache has an in-memory HashMap and some spilled
//! lexicographically ordered entries on disk (grenad). A bucket is
//! merged into a single stream in ascending key order, so that the
//! database receives its keys in order and can append them.
//!
//! The spilled entries of every source are merged with a heap. The
//! keys of the HashMaps are not sorted all at once: they are split into
//! ranges of key values, chosen from a sample of the keys, and the keys
//! of one range of every map are sorted and pushed into the same heap
//! before that range is emitted. Equal keys from different sources are
//! merged together before being handed to the caller.
//!
//! ## Memory Control
//!
//! We can detect that there are no more memory available when the
//! bump allocator reaches a threshold. When this is the case we
//! freeze the cache. There is one bump allocator by thread and the
//! memory must be well balanced as we manage one type of extraction
//! at a time with well-balanced documents.
//!
//! It means that the unknown new keys added to the
//! cache are directly spilled to disk: basically a key followed by a
//! del/add bitmap. For the known keys we can keep modifying them in
//! the materialized version in the cache: update the del/add bitmaps.
//!
//! For now we can use a grenad sorter for spilling even thought I think
//! it's not the most efficient way (too many files open, sorting entries).

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::binary_heap::PeekMut;
use std::collections::BinaryHeap;
use std::fs::File;
use std::hash::BuildHasher;
use std::io::BufReader;
use std::{io, iter, mem};

use bumpalo::Bump;
use bumparaw_collections::bbbul::{BitPacker, BitPacker4x};
use bumparaw_collections::frozen::Freezable;
use bumparaw_collections::map::FrozenMap;
use bumparaw_collections::{Bbbul, FrozenBbbul};
use grenad::ReaderCursor;
use hashbrown::hash_map::RawEntryMut;
use hashbrown::HashMap;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use roaring::RoaringBitmap;
use rustc_hash::FxBuildHasher;

use super::numeric_keys::{
    bucket_hash, cmp_keys, render_key, InternedWord, NumericKey, NumericKeyKind,
};
use crate::update::del_add::{DelAdd, KvWriterDelAdd};
use crate::update::new::thread_local::MostlySend;
use crate::update::new::KvReaderDelAdd;
use crate::update::MergeDeladdCboRoaringBitmaps;
use crate::{CboRoaringBitmapCodec, Result};

/// A cache that stores bytes keys associated to CboDelAddRoaringBitmaps.
///
/// Internally balances the content over `N` buckets for future merging.
pub struct BalancedCaches<'extractor> {
    hasher: FxBuildHasher,
    alloc: &'extractor Bump,
    max_memory: Option<usize>,
    caches: InnerCaches<'extractor>,
}

enum InnerCaches<'extractor> {
    Normal(NormalCaches<'extractor>),
    Spilling(SpillingCaches<'extractor>),
    /// Keyed on word numbers, see [`super::numeric_keys`].
    Numeric(NumericCaches<'extractor>),
}

impl<'extractor> BalancedCaches<'extractor> {
    pub fn new_in(buckets: usize, max_memory: Option<usize>, alloc: &'extractor Bump) -> Self {
        Self {
            hasher: FxBuildHasher,
            max_memory,
            caches: InnerCaches::Normal(NormalCaches {
                caches: iter::repeat_with(|| HashMap::with_hasher_in(FxBuildHasher, alloc))
                    .take(buckets)
                    .collect(),
            }),
            alloc,
        }
    }

    /// A cache keyed on the word numbers of its extraction thread, whose keys have the
    /// layout of `kind`. Its entries are added with [`Self::insert_add_numeric`] and
    /// [`Self::insert_del_numeric`], and the words must be given with [`Self::set_words`]
    /// before the cache is frozen.
    pub fn new_numeric_in(
        kind: NumericKeyKind,
        buckets: usize,
        max_memory: Option<usize>,
        alloc: &'extractor Bump,
    ) -> Self {
        Self {
            hasher: FxBuildHasher,
            max_memory,
            caches: InnerCaches::Numeric(NumericCaches {
                kind,
                maps: iter::repeat_with(|| HashMap::with_hasher_in(FxBuildHasher, alloc))
                    .take(buckets)
                    .collect(),
                spilled_entries: Vec::new(),
                words: &[],
                key_buffer: Vec::new(),
                deladd_buffer: Vec::new(),
                cbo_buffer: Vec::new(),
            }),
            alloc,
        }
    }

    fn buckets(&self) -> usize {
        match &self.caches {
            InnerCaches::Normal(caches) => caches.caches.len(),
            InnerCaches::Spilling(caches) => caches.caches.len(),
            InnerCaches::Numeric(caches) => caches.maps.len(),
        }
    }

    /// Gives a numeric cache the words its keys are numbered with, once the extraction
    /// of its thread is over. Does nothing on a cache keyed on bytes.
    pub fn set_words(&mut self, words: &'extractor [InternedWord<'extractor>]) {
        if let InnerCaches::Numeric(caches) = &mut self.caches {
            caches.words = words;
        }
    }

    /// Adds `n` to the deletions of `key`, a key of a numeric cache whose words are `words`.
    pub fn insert_del_numeric(
        &mut self,
        key: NumericKey,
        words: &[InternedWord],
        n: u32,
    ) -> Result<()> {
        self.insert_numeric(key, words, DelAdd::Deletion, n)
    }

    /// Adds `n` to the additions of `key`, a key of a numeric cache whose words are `words`.
    pub fn insert_add_numeric(
        &mut self,
        key: NumericKey,
        words: &[InternedWord],
        n: u32,
    ) -> Result<()> {
        self.insert_numeric(key, words, DelAdd::Addition, n)
    }

    fn insert_numeric(
        &mut self,
        key: NumericKey,
        words: &[InternedWord],
        side: DelAdd,
        n: u32,
    ) -> Result<()> {
        let InnerCaches::Numeric(caches) = &mut self.caches else {
            unreachable!("a numeric key inserted in a cache keyed on bytes")
        };
        if caches.spilled_entries.is_empty()
            && self.max_memory.is_some_and(|mm| self.alloc.allocated_bytes() >= mm)
        {
            caches.start_spilling();
        }
        caches.insert(&self.hasher, self.alloc, key, words, side, n)
    }

    pub fn insert_del_u32(&mut self, key: &[u8], n: u32) -> Result<()> {
        if self.max_memory.is_some_and(|mm| self.alloc.allocated_bytes() >= mm) {
            self.start_spilling()?;
        }

        let buckets = self.buckets();
        match &mut self.caches {
            InnerCaches::Normal(normal) => {
                normal.insert_del_u32(&self.hasher, self.alloc, buckets, key, n);
                Ok(())
            }
            InnerCaches::Spilling(spilling) => {
                spilling.insert_del_u32(&self.hasher, self.alloc, buckets, key, n)
            }
            InnerCaches::Numeric(_) => unreachable!("a byte key inserted in a numeric cache"),
        }
    }

    pub fn insert_add_u32(&mut self, key: &[u8], n: u32) -> Result<()> {
        if self.max_memory.is_some_and(|mm| self.alloc.allocated_bytes() >= mm) {
            self.start_spilling()?;
        }

        let buckets = self.buckets();
        match &mut self.caches {
            InnerCaches::Normal(normal) => {
                normal.insert_add_u32(&self.hasher, self.alloc, buckets, key, n);
                Ok(())
            }
            InnerCaches::Spilling(spilling) => {
                spilling.insert_add_u32(&self.hasher, self.alloc, buckets, key, n)
            }
            InnerCaches::Numeric(_) => unreachable!("a byte key inserted in a numeric cache"),
        }
    }

    /// Make sure the cache is no longer allocating data
    /// and writes every new and unknow entry to disk.
    fn start_spilling(&mut self) -> Result<()> {
        let BalancedCaches { hasher: _, alloc, max_memory: _, caches } = self;

        if let InnerCaches::Normal(normal_caches) = caches {
            tracing::trace!(
                "We are spilling after we allocated {} bytes on thread #{}",
                alloc.allocated_bytes(),
                rayon::current_thread_index().unwrap_or(0)
            );

            let allocated: usize = normal_caches.caches.iter().map(|m| m.allocation_size()).sum();
            tracing::trace!("The last allocated HashMap took {allocated} bytes");

            let dummy = NormalCaches { caches: Vec::new() };
            let NormalCaches { caches: cache_maps } = mem::replace(normal_caches, dummy);
            *caches = InnerCaches::Spilling(SpillingCaches::from_cache_maps(cache_maps));
        }

        Ok(())
    }

    /// Takes the sorters holding the spilled entries, one per bucket.
    ///
    /// Returns nothing when the cache never spilled.
    fn take_spilled_entries(&mut self) -> Vec<grenad::Sorter<MergeDeladdCboRoaringBitmaps>> {
        match &mut self.caches {
            InnerCaches::Normal(_) => Vec::new(),
            InnerCaches::Spilling(SpillingCaches { spilled_entries, .. })
            | InnerCaches::Numeric(NumericCaches { spilled_entries, .. }) => {
                mem::take(spilled_entries)
            }
        }
    }

    /// Freezes the in-memory maps and pairs each bucket with its spilled entries,
    /// as returned by [`finish_spilled_entries`] for the sorters of this cache.
    fn freeze(
        &mut self,
        source_id: usize,
        spilled: Vec<Vec<grenad::Reader<BufReader<File>>>>,
    ) -> Vec<FrozenCache<'_, 'extractor>> {
        let mut spilled = spilled.into_iter();
        let maps = match &mut self.caches {
            InnerCaches::Normal(NormalCaches { caches }) => caches,
            InnerCaches::Spilling(SpillingCaches { caches, .. }) => caches,
            InnerCaches::Numeric(NumericCaches { kind, maps, words, .. }) => {
                let (kind, words) = (*kind, *words);
                debug_assert!(
                    !words.is_empty() || maps.iter().all(|map| map.is_empty()),
                    "a numeric cache frozen before it was given its words"
                );
                return maps
                    .iter_mut()
                    .enumerate()
                    .map(|(bucket_id, map)| FrozenCache {
                        source_id,
                        bucket_id,
                        cache: FrozenMapOf::Numeric { map: FrozenMap::new(map), kind, words },
                        spilled: spilled.next().unwrap_or_default(),
                    })
                    .collect();
            }
        };

        maps.iter_mut()
            .enumerate()
            .map(|(bucket_id, map)| FrozenCache {
                source_id,
                bucket_id,
                cache: FrozenMapOf::Bytes(FrozenMap::new(map)),
                spilled: spilled.next().unwrap_or_default(),
            })
            .collect()
    }
}

/// Sorts the entries a sorter still holds in memory, writes them to disk
/// and returns a reader for each of its chunks.
fn finish_spilled_entries(
    sorter: grenad::Sorter<MergeDeladdCboRoaringBitmaps>,
) -> Result<Vec<grenad::Reader<BufReader<File>>>> {
    sorter
        .into_reader_cursors()?
        .into_iter()
        .map(ReaderCursor::into_inner)
        .map(BufReader::new)
        .map(|bufreader| grenad::Reader::new(bufreader).map_err(Into::into))
        .collect()
}

/// SAFETY: No Thread-Local inside
unsafe impl MostlySend for BalancedCaches<'_> {}

struct NormalCaches<'extractor> {
    caches: Vec<
        HashMap<
            &'extractor [u8],
            DelAddBbbul<'extractor, BitPacker4x>,
            FxBuildHasher,
            &'extractor Bump,
        >,
    >,
}

impl<'extractor> NormalCaches<'extractor> {
    pub fn insert_del_u32(
        &mut self,
        hasher: &FxBuildHasher,
        alloc: &'extractor Bump,
        buckets: usize,
        key: &[u8],
        n: u32,
    ) {
        let hash = hasher.hash_one(key);
        let bucket = compute_bucket_from_hash(buckets, hash);

        match self.caches[bucket].raw_entry_mut().from_hash(hash, |&k| k == key) {
            RawEntryMut::Occupied(mut entry) => {
                entry.get_mut().del.get_or_insert_with(|| Bbbul::new_in(alloc)).insert(n);
            }
            RawEntryMut::Vacant(entry) => {
                entry.insert_hashed_nocheck(
                    hash,
                    alloc.alloc_slice_copy(key),
                    DelAddBbbul::new_del_u32_in(n, alloc),
                );
            }
        }
    }

    pub fn insert_add_u32(
        &mut self,
        hasher: &FxBuildHasher,
        alloc: &'extractor Bump,
        buckets: usize,
        key: &[u8],
        n: u32,
    ) {
        let hash = hasher.hash_one(key);
        let bucket = compute_bucket_from_hash(buckets, hash);
        match self.caches[bucket].raw_entry_mut().from_hash(hash, |&k| k == key) {
            RawEntryMut::Occupied(mut entry) => {
                entry.get_mut().add.get_or_insert_with(|| Bbbul::new_in(alloc)).insert(n);
            }
            RawEntryMut::Vacant(entry) => {
                entry.insert_hashed_nocheck(
                    hash,
                    alloc.alloc_slice_copy(key),
                    DelAddBbbul::new_add_u32_in(n, alloc),
                );
            }
        }
    }
}

struct SpillingCaches<'extractor> {
    caches: Vec<
        HashMap<
            &'extractor [u8],
            DelAddBbbul<'extractor, BitPacker4x>,
            FxBuildHasher,
            &'extractor Bump,
        >,
    >,
    spilled_entries: Vec<grenad::Sorter<MergeDeladdCboRoaringBitmaps>>,
    deladd_buffer: Vec<u8>,
    cbo_buffer: Vec<u8>,
}

impl<'extractor> SpillingCaches<'extractor> {
    fn from_cache_maps(
        caches: Vec<
            HashMap<
                &'extractor [u8],
                DelAddBbbul<'extractor, BitPacker4x>,
                FxBuildHasher,
                &'extractor Bump,
            >,
        >,
    ) -> SpillingCaches<'extractor> {
        SpillingCaches {
            spilled_entries: iter::repeat_with(|| {
                let mut builder = grenad::SorterBuilder::new(MergeDeladdCboRoaringBitmaps);
                builder.dump_threshold(0);
                builder.allow_realloc(false);
                builder.build()
            })
            .take(caches.len())
            .collect(),
            caches,
            deladd_buffer: Vec::new(),
            cbo_buffer: Vec::new(),
        }
    }

    pub fn insert_del_u32(
        &mut self,
        hasher: &FxBuildHasher,
        alloc: &'extractor Bump,
        buckets: usize,
        key: &[u8],
        n: u32,
    ) -> Result<()> {
        let hash = hasher.hash_one(key);
        let bucket = compute_bucket_from_hash(buckets, hash);
        match self.caches[bucket].raw_entry_mut().from_hash(hash, |&k| k == key) {
            RawEntryMut::Occupied(mut entry) => {
                entry.get_mut().del.get_or_insert_with(|| Bbbul::new_in(alloc)).insert(n);
                Ok(())
            }
            RawEntryMut::Vacant(_entry) => spill_entry_to_sorter(
                &mut self.spilled_entries[bucket],
                &mut self.deladd_buffer,
                &mut self.cbo_buffer,
                key,
                DelAddRoaringBitmap::new_del_u32(n),
            ),
        }
    }

    pub fn insert_add_u32(
        &mut self,
        hasher: &FxBuildHasher,
        alloc: &'extractor Bump,
        buckets: usize,
        key: &[u8],
        n: u32,
    ) -> Result<()> {
        let hash = hasher.hash_one(key);
        let bucket = compute_bucket_from_hash(buckets, hash);
        match self.caches[bucket].raw_entry_mut().from_hash(hash, |&k| k == key) {
            RawEntryMut::Occupied(mut entry) => {
                entry.get_mut().add.get_or_insert_with(|| Bbbul::new_in(alloc)).insert(n);
                Ok(())
            }
            RawEntryMut::Vacant(_entry) => spill_entry_to_sorter(
                &mut self.spilled_entries[bucket],
                &mut self.deladd_buffer,
                &mut self.cbo_buffer,
                key,
                DelAddRoaringBitmap::new_add_u32(n),
            ),
        }
    }
}

type NumericCacheHashMap<'extractor> =
    HashMap<NumericKey, DelAddBbbul<'extractor, BitPacker4x>, FxBuildHasher, &'extractor Bump>;

/// The maps of a cache keyed on word numbers, and its spilled entries once it spills.
///
/// The maps hash the numbers. The bucket of a key is chosen from the bytes of its words
/// ([`bucket_hash`]), so that it is the same on every thread, and a spilled entry is
/// written with the bytes of its key.
struct NumericCaches<'extractor> {
    kind: NumericKeyKind,
    maps: Vec<NumericCacheHashMap<'extractor>>,
    /// Empty until the cache spills, then one sorter per bucket.
    spilled_entries: Vec<grenad::Sorter<MergeDeladdCboRoaringBitmaps>>,
    /// The words of the keys, given once the extraction is over.
    words: &'extractor [InternedWord<'extractor>],
    key_buffer: Vec<u8>,
    deladd_buffer: Vec<u8>,
    cbo_buffer: Vec<u8>,
}

impl<'extractor> NumericCaches<'extractor> {
    fn start_spilling(&mut self) {
        tracing::trace!(
            "A numeric cache spills on thread #{}",
            rayon::current_thread_index().unwrap_or(0)
        );
        self.spilled_entries = iter::repeat_with(|| {
            let mut builder = grenad::SorterBuilder::new(MergeDeladdCboRoaringBitmaps);
            builder.dump_threshold(0);
            builder.allow_realloc(false);
            builder.build()
        })
        .take(self.maps.len())
        .collect();
    }

    fn insert(
        &mut self,
        hasher: &FxBuildHasher,
        alloc: &'extractor Bump,
        key: NumericKey,
        words: &[InternedWord],
        side: DelAdd,
        n: u32,
    ) -> Result<()> {
        let bucket = compute_bucket_from_hash(self.maps.len(), bucket_hash(self.kind, words, key));
        let hash = hasher.hash_one(key);
        match self.maps[bucket].raw_entry_mut().from_key_hashed_nocheck(hash, &key) {
            RawEntryMut::Occupied(mut entry) => {
                let deladd = entry.get_mut();
                let bbbul = match side {
                    DelAdd::Deletion => &mut deladd.del,
                    DelAdd::Addition => &mut deladd.add,
                };
                bbbul.get_or_insert_with(|| Bbbul::new_in(alloc)).insert(n);
                Ok(())
            }
            RawEntryMut::Vacant(entry) if self.spilled_entries.is_empty() => {
                let value = match side {
                    DelAdd::Deletion => DelAddBbbul::new_del_u32_in(n, alloc),
                    DelAdd::Addition => DelAddBbbul::new_add_u32_in(n, alloc),
                };
                entry.insert_hashed_nocheck(hash, key, value);
                Ok(())
            }
            RawEntryMut::Vacant(_entry) => {
                let deladd = match side {
                    DelAdd::Deletion => DelAddRoaringBitmap::new_del_u32(n),
                    DelAdd::Addition => DelAddRoaringBitmap::new_add_u32(n),
                };
                let key = render_key(self.kind, words, key, &mut self.key_buffer);
                spill_entry_to_sorter(
                    &mut self.spilled_entries[bucket],
                    &mut self.deladd_buffer,
                    &mut self.cbo_buffer,
                    key,
                    deladd,
                )
            }
        }
    }
}

#[inline]
fn compute_bucket_from_hash(buckets: usize, hash: u64) -> usize {
    hash as usize % buckets
}

fn spill_entry_to_sorter(
    spilled_entries: &mut grenad::Sorter<MergeDeladdCboRoaringBitmaps>,
    deladd_buffer: &mut Vec<u8>,
    cbo_buffer: &mut Vec<u8>,
    key: &[u8],
    deladd: DelAddRoaringBitmap,
) -> Result<()> {
    deladd_buffer.clear();
    let mut value_writer = KvWriterDelAdd::new(deladd_buffer);

    match deladd {
        DelAddRoaringBitmap { del: Some(del), add: None } => {
            cbo_buffer.clear();
            CboRoaringBitmapCodec::serialize_into_vec(&del, cbo_buffer);
            value_writer.insert(DelAdd::Deletion, &cbo_buffer)?;
        }
        DelAddRoaringBitmap { del: None, add: Some(add) } => {
            cbo_buffer.clear();
            CboRoaringBitmapCodec::serialize_into_vec(&add, cbo_buffer);
            value_writer.insert(DelAdd::Addition, &cbo_buffer)?;
        }
        DelAddRoaringBitmap { del: Some(del), add: Some(add) } => {
            cbo_buffer.clear();
            CboRoaringBitmapCodec::serialize_into_vec(&del, cbo_buffer);
            value_writer.insert(DelAdd::Deletion, &cbo_buffer)?;

            cbo_buffer.clear();
            CboRoaringBitmapCodec::serialize_into_vec(&add, cbo_buffer);
            value_writer.insert(DelAdd::Addition, &cbo_buffer)?;
        }
        DelAddRoaringBitmap { del: None, add: None } => return Ok(()),
    }

    let bytes = value_writer.into_inner().unwrap();
    spilled_entries.insert(key, bytes).map_err(Into::into)
}

pub struct FrozenCache<'a, 'extractor> {
    bucket_id: usize,
    source_id: usize,
    cache: FrozenMapOf<'a, 'extractor>,
    spilled: Vec<grenad::Reader<BufReader<File>>>,
}

/// The frozen map of one bucket of a cache, keyed on bytes or on word numbers.
enum FrozenMapOf<'a, 'extractor> {
    Bytes(CacheMap<'a, 'extractor>),
    Numeric {
        map: NumericCacheMap<'a, 'extractor>,
        kind: NumericKeyKind,
        words: &'extractor [InternedWord<'extractor>],
    },
}

impl FrozenMapOf<'_, '_> {
    fn len(&self) -> usize {
        match self {
            FrozenMapOf::Bytes(map) => map.len(),
            FrozenMapOf::Numeric { map, .. } => map.len(),
        }
    }

    /// The bytes of the first `n` keys the map iterates over.
    fn sample_keys(&self, n: usize) -> Vec<Cow<'_, [u8]>> {
        match self {
            FrozenMapOf::Bytes(map) => map.keys().take(n).map(|key| Cow::Borrowed(*key)).collect(),
            FrozenMapOf::Numeric { map, kind, words } => {
                let mut buffer = Vec::new();
                map.keys()
                    .take(n)
                    .map(|key| Cow::Owned(render_key(*kind, words, *key, &mut buffer).to_vec()))
                    .collect()
            }
        }
    }
}

/// Freezes the caches of every extraction thread and groups them by bucket.
///
/// Sorting and writing the spilled entries is most of the work of a freeze. With
/// `parallel`, the sorters of all the caches are finished on the current thread pool;
/// without it, one after the other on the calling thread. The sorters own their
/// data, unlike the maps that live in the allocator of their extraction thread.
pub fn transpose_and_freeze_caches<'a, 'extractor>(
    caches: &'a mut [BalancedCaches<'extractor>],
    parallel: bool,
) -> Result<Vec<Vec<FrozenCache<'a, 'extractor>>>> {
    let width = caches.first().map(BalancedCaches::buckets).unwrap_or(0);
    let mut bucket_caches: Vec<_> = iter::repeat_with(Vec::new).take(width).collect();

    let sorters: Vec<_> = caches.iter_mut().map(BalancedCaches::take_spilled_entries).collect();
    let spilled: Vec<Vec<_>> = if parallel {
        sorters
            .into_par_iter()
            .map(|sorters| sorters.into_par_iter().map(finish_spilled_entries).collect())
            .collect::<Result<_>>()?
    } else {
        sorters
            .into_iter()
            .map(|sorters| sorters.into_iter().map(finish_spilled_entries).collect())
            .collect::<Result<_>>()?
    };

    for ((thread_index, thread_cache), spilled) in caches.iter_mut().enumerate().zip(spilled) {
        for frozen in thread_cache.freeze(thread_index, spilled) {
            bucket_caches[frozen.bucket_id].push(frozen);
        }
    }

    Ok(bucket_caches)
}

/// Merges the caches that must be all associated to the same bucket
/// and calls `f` once per key, in ascending key order.
///
/// The spilled entries of every source and the in-memory map of every source
/// are merged together, so the whole bucket comes out as one sorted stream.
/// The keys of the maps are sorted range by range, so that only the keys of
/// one range of every map are held in sorted vectors at a time.
///
/// # Panics
///
/// - If the bucket IDs in these frozen caches are not exactly the same.
pub fn merge_caches_sorted<F>(frozen: Vec<FrozenCache>, mut f: F) -> Result<()>
where
    F: for<'a> FnMut(&'a [u8], DelAddRoaringBitmap) -> Result<()>,
{
    let mut maps = Vec::new();
    let mut heap = BinaryHeap::new();
    let mut current_bucket = None;
    for FrozenCache { source_id, bucket_id, cache, spilled } in frozen {
        assert_eq!(*current_bucket.get_or_insert(bucket_id), bucket_id);
        maps.push((source_id, cache));
        for reader in spilled {
            let mut cursor = reader.into_cursor()?;
            if cursor.move_on_next()?.is_some() {
                heap.push(Entry { source: Source::Spilled(cursor), source_id });
            }
        }
    }

    let upper_bounds = map_key_ranges(&maps);
    // The range of each key of the numeric maps, in the order the maps iterate, so that
    // their keys are rendered once to be placed in a range instead of once per range.
    let numeric_key_ranges: Vec<Vec<u32>> = maps
        .iter()
        .map(|(_, map)| match map {
            FrozenMapOf::Numeric { map, kind, words } if !upper_bounds.is_empty() => {
                let mut buffer = Vec::new();
                map.keys()
                    .map(|key| {
                        let key = render_key(*kind, words, *key, &mut buffer);
                        upper_bounds.partition_point(|bound| bound.as_slice() <= key) as u32
                    })
                    .collect()
            }
            _ => Vec::new(),
        })
        .collect();
    let mut lower_bound: Option<&[u8]> = None;
    for (range, upper_bound) in upper_bounds.iter().map(Some).chain(iter::once(None)).enumerate() {
        let in_range = |key: &[u8]| {
            lower_bound.is_none_or(|lower| key >= lower)
                && upper_bound.is_none_or(|upper| key < upper.as_slice())
        };
        for (map_index, (source_id, map)) in maps.iter().enumerate() {
            let source = match map {
                FrozenMapOf::Bytes(map) => {
                    let mut keys: Vec<&[u8]> =
                        map.keys().copied().filter(|key| in_range(key)).collect();
                    if keys.is_empty() {
                        continue;
                    }
                    keys.sort_unstable();
                    Source::Map { keys, position: 0, map_index }
                }
                FrozenMapOf::Numeric { map, kind, words } => {
                    let ranges = &numeric_key_ranges[map_index];
                    let mut keys: Vec<NumericKey> = if ranges.is_empty() {
                        map.keys().copied().collect()
                    } else {
                        map.keys()
                            .zip(ranges)
                            .filter(|(_, &key_range)| key_range as usize == range)
                            .map(|(key, _)| *key)
                            .collect()
                    };
                    if keys.is_empty() {
                        continue;
                    }
                    keys.sort_unstable_by(|a, b| cmp_keys(*kind, words, *a, *b));
                    let mut current = Vec::new();
                    render_key(*kind, words, keys[0], &mut current);
                    Source::NumericMap { keys, position: 0, map_index, kind: *kind, words, current }
                }
            };
            heap.push(Entry { source, source_id: *source_id });
        }

        // The spilled entries stay in the heap from one range to the next,
        // the keys of the maps in this range are all consumed by this loop.
        while let Some(mut first_entry) = heap.pop() {
            let Some(first_key) = first_entry.source.current_key() else { continue };
            if !in_range(first_key) {
                heap.push(first_entry);
                break;
            }

            let mut output = DelAddRoaringBitmap::empty();
            first_entry.source.merge_current_into(&mut output, &mut maps)?;
            while let Some(mut entry) = heap.peek_mut() {
                if entry.source.current_key() != Some(first_key) {
                    break;
                }
                entry.source.merge_current_into(&mut output, &mut maps)?;
                // Move this source forward and let the heap reorganize itself (on drop).
                if !entry.source.move_on_next()? {
                    PeekMut::pop(entry);
                }
            }

            // We send the merged entry outside.
            (f)(first_key, output)?;

            // Don't forget to put the first entry back into the heap.
            if first_entry.source.move_on_next()? {
                heap.push(first_entry);
            }
        }

        lower_bound = upper_bound.map(Vec::as_slice);
    }

    debug_assert!(heap.is_empty());
    Ok(())
}

/// How many keys of the maps of a bucket are sorted at a time, at most, roughly.
///
/// The tests use small ranges, so that their few keys are split into several ranges.
const MAP_KEYS_PER_RANGE: usize = if cfg!(test) { 1 << 10 } else { 1 << 17 };
/// How many keys are sampled per range to choose the bounds of the ranges.
const SAMPLES_PER_RANGE: usize = 32;

/// Splits the keys of the maps into ranges of about [`MAP_KEYS_PER_RANGE`] keys and
/// returns the exclusive upper bound of every range but the last, which is unbounded.
///
/// The bounds are taken from a sample of the keys. The maps iterate in hash order,
/// so the first keys of every map are a fair sample of all of them.
fn map_key_ranges(maps: &[(usize, FrozenMapOf<'_, '_>)]) -> Vec<Vec<u8>> {
    let total: usize = maps.iter().map(|(_, map)| map.len()).sum();
    let ranges = total.div_ceil(MAP_KEYS_PER_RANGE);
    if ranges <= 1 {
        return Vec::new();
    }
    let samples_per_map = (ranges * SAMPLES_PER_RANGE).div_ceil(maps.len());
    let mut samples: Vec<Cow<'_, [u8]>> =
        maps.iter().flat_map(|(_, map)| map.sample_keys(samples_per_map)).collect();
    samples.sort_unstable();
    samples.dedup();
    let mut bounds: Vec<Vec<u8>> =
        (1..ranges).map(|i| samples[i * samples.len() / ranges].to_vec()).collect();
    bounds.dedup();
    bounds
}

type CacheMap<'a, 'extractor> = FrozenMap<
    'a,
    'extractor,
    &'extractor [u8],
    DelAddBbbul<'extractor, BitPacker4x>,
    FxBuildHasher,
>;

type NumericCacheMap<'a, 'extractor> =
    FrozenMap<'a, 'extractor, NumericKey, DelAddBbbul<'extractor, BitPacker4x>, FxBuildHasher>;

/// A sorted input of [`merge_caches_sorted`]: the entries one source spilled
/// to disk, or the keys of its in-memory map, sorted beforehand.
enum Source<'extractor> {
    Spilled(ReaderCursor<BufReader<File>>),
    Map {
        keys: Vec<&'extractor [u8]>,
        position: usize,
        map_index: usize,
    },
    /// The keys of a numeric map, sorted by their bytes, with the bytes of the current key.
    NumericMap {
        keys: Vec<NumericKey>,
        position: usize,
        map_index: usize,
        kind: NumericKeyKind,
        words: &'extractor [InternedWord<'extractor>],
        current: Vec<u8>,
    },
}

impl<'extractor> Source<'extractor> {
    fn current_key(&self) -> Option<&[u8]> {
        match self {
            Source::Spilled(cursor) => cursor.current().map(|(key, _)| key),
            Source::Map { keys, position, .. } => keys.get(*position).copied(),
            Source::NumericMap { keys, position, current, .. } => {
                (*position < keys.len()).then_some(current.as_slice())
            }
        }
    }

    fn merge_current_into(
        &self,
        output: &mut DelAddRoaringBitmap,
        maps: &mut [(usize, FrozenMapOf<'_, 'extractor>)],
    ) -> Result<()> {
        match self {
            Source::Spilled(cursor) => {
                if let Some((_, value)) = cursor.current() {
                    let new = DelAddRoaringBitmap::from_bytes(value)?;
                    *output = mem::take(output).merge(new);
                }
            }
            Source::Map { keys, position, map_index } => {
                if let FrozenMapOf::Bytes(map) = &mut maps[*map_index].1 {
                    if let Some(bbbul) = map.get_mut(keys[*position]) {
                        output.union_and_clear_bbbul(bbbul);
                    }
                }
            }
            Source::NumericMap { keys, position, map_index, .. } => {
                if let FrozenMapOf::Numeric { map, .. } = &mut maps[*map_index].1 {
                    if let Some(bbbul) = map.get_mut(&keys[*position]) {
                        output.union_and_clear_bbbul(bbbul);
                    }
                }
            }
        }
        Ok(())
    }

    /// Moves to the next entry and returns whether there is one.
    fn move_on_next(&mut self) -> Result<bool> {
        match self {
            Source::Spilled(cursor) => Ok(cursor.move_on_next()?.is_some()),
            Source::Map { keys, position, .. } => {
                *position += 1;
                Ok(*position < keys.len())
            }
            Source::NumericMap { keys, position, kind, words, current, .. } => {
                *position += 1;
                match keys.get(*position) {
                    Some(key) => {
                        render_key(*kind, words, *key, current);
                        Ok(true)
                    }
                    None => Ok(false),
                }
            }
        }
    }
}

struct Entry<'extractor> {
    source: Source<'extractor>,
    source_id: usize,
}

impl Ord for Entry<'_> {
    fn cmp(&self, other: &Entry<'_>) -> Ordering {
        let skey = self.source.current_key();
        let okey = other.source.current_key();
        skey.cmp(&okey).then(self.source_id.cmp(&other.source_id)).reverse()
    }
}

impl Eq for Entry<'_> {}

impl PartialEq for Entry<'_> {
    fn eq(&self, other: &Entry<'_>) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl PartialOrd for Entry<'_> {
    fn partial_cmp(&self, other: &Entry<'_>) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Merges the caches of one bucket and calls `f` once per key, without a global order.
///
/// The spilled entries of every source come first, in ascending key order, and then
/// the keys left in each in-memory map, sorted map by map. This is the merge used when
/// ordered index writes are off (see [`crate::update::set_ordered_index_writes`]).
///
/// # Panics
///
/// - If the bucket IDs in these frozen caches are not exactly the same.
///
/// The numeric caches cannot look up a key by its bytes: their buckets are merged with
/// [`merge_caches_sorted`], which gives the same entries in ascending key order.
pub fn merge_caches_by_source<F>(frozen: Vec<FrozenCache>, mut f: F) -> Result<()>
where
    F: for<'a> FnMut(&'a [u8], DelAddRoaringBitmap) -> Result<()>,
{
    if frozen.iter().any(|cache| matches!(cache.cache, FrozenMapOf::Numeric { .. })) {
        return merge_caches_sorted(frozen, f);
    }

    let mut maps = Vec::new();
    let mut heap = BinaryHeap::new();
    let mut current_bucket = None;
    for FrozenCache { source_id, bucket_id, cache, spilled } in frozen {
        assert_eq!(*current_bucket.get_or_insert(bucket_id), bucket_id);
        let FrozenMapOf::Bytes(cache) = cache else { unreachable!("checked above") };
        maps.push((source_id, cache));
        for reader in spilled {
            let mut cursor = reader.into_cursor()?;
            if cursor.move_on_next()?.is_some() {
                heap.push(CursorEntry { cursor, source_id });
            }
        }
    }

    loop {
        let mut first_entry = match heap.pop() {
            Some(entry) => entry,
            None => break,
        };

        let (first_key, first_value) = match first_entry.cursor.current() {
            Some((key, value)) => (key, value),
            None => break,
        };

        let mut output = DelAddRoaringBitmap::from_bytes(first_value)?;
        while let Some(mut entry) = heap.peek_mut() {
            if let Some((key, value)) = entry.cursor.current() {
                if first_key != key {
                    break;
                }

                let new = DelAddRoaringBitmap::from_bytes(value)?;
                output = output.merge(new);
                // When we are done we the current value of this entry move make
                // it move forward and let the heap reorganize itself (on drop)
                if entry.cursor.move_on_next()?.is_none() {
                    PeekMut::pop(entry);
                }
            }
        }

        // Once we merged all of the spilled bitmaps we must also
        // fetch the entries from the non-spilled entries (the HashMaps).
        for (source_id, map) in maps.iter_mut() {
            debug_assert!(
                !(map.get_mut(first_key).is_some() && first_entry.source_id == *source_id),
                "A thread should not have spiled a key that has been inserted in the cache"
            );
            if first_entry.source_id != *source_id {
                if let Some(new) = map.get_mut(first_key) {
                    output.union_and_clear_bbbul(new);
                }
            }
        }

        // We send the merged entry outside.
        (f)(first_key, output)?;

        // Don't forget to put the first entry back into the heap.
        if first_entry.cursor.move_on_next()?.is_some() {
            heap.push(first_entry);
        }
    }

    // Then manage the content on the HashMap entries that weren't taken (mem::take).
    while let Some((_, mut map)) = maps.pop() {
        // Make sure we don't try to work with entries already managed by the spilled
        let mut ordered_entries: Vec<_> =
            map.iter_mut().filter(|(_, bbbul)| !bbbul.is_empty()).collect();
        ordered_entries.sort_unstable_by_key(|(key, _)| *key);

        for (key, bbbul) in ordered_entries {
            let mut output = DelAddRoaringBitmap::empty();
            output.union_and_clear_bbbul(bbbul);

            for (_, rhs) in maps.iter_mut() {
                if let Some(new) = rhs.get_mut(key) {
                    output.union_and_clear_bbbul(new);
                }
            }

            // We send the merged entry outside.
            (f)(key, output)?;
        }
    }

    Ok(())
}

struct CursorEntry<R> {
    cursor: ReaderCursor<R>,
    source_id: usize,
}

impl<R> Ord for CursorEntry<R> {
    fn cmp(&self, other: &CursorEntry<R>) -> Ordering {
        let skey = self.cursor.current().map(|(k, _)| k);
        let okey = other.cursor.current().map(|(k, _)| k);
        skey.cmp(&okey).then(self.source_id.cmp(&other.source_id)).reverse()
    }
}

impl<R> Eq for CursorEntry<R> {}

impl<R> PartialEq for CursorEntry<R> {
    fn eq(&self, other: &CursorEntry<R>) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<R> PartialOrd for CursorEntry<R> {
    fn partial_cmp(&self, other: &CursorEntry<R>) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub struct DelAddBbbul<'bump, B> {
    pub del: Option<Bbbul<'bump, B>>,
    pub add: Option<Bbbul<'bump, B>>,
}

impl<'bump, B: BitPacker> DelAddBbbul<'bump, B> {
    pub fn new_del_u32_in(n: u32, bump: &'bump Bump) -> Self {
        let mut bbbul = Bbbul::new_in(bump);
        bbbul.insert(n);
        DelAddBbbul { del: Some(bbbul), add: None }
    }

    pub fn new_add_u32_in(n: u32, bump: &'bump Bump) -> Self {
        let mut bbbul = Bbbul::new_in(bump);
        bbbul.insert(n);
        DelAddBbbul { del: None, add: Some(bbbul) }
    }
}

unsafe impl<'a, 'bump: 'a, B: 'static> Freezable<'a> for DelAddBbbul<'bump, B> {
    type Frozen = FrozenDelAddBbbul<'a, 'bump, B>;

    fn freeze(&'a mut self) -> FrozenDelAddBbbul<'a, 'bump, B> {
        let DelAddBbbul { del, add } = self;
        let del = del.as_mut().map(|del| del.freeze());
        let add = add.as_mut().map(|add| add.freeze());
        Self::Frozen { del, add }
    }
}

pub struct FrozenDelAddBbbul<'a, 'bump, B> {
    pub del: Option<FrozenBbbul<'a, 'bump, B>>,
    pub add: Option<FrozenBbbul<'a, 'bump, B>>,
}

impl<'a, B> FrozenDelAddBbbul<'a, '_, B> {
    fn is_empty(&self) -> bool {
        self.del.as_ref().is_none_or(|del| del.is_empty())
            && self.add.as_ref().is_none_or(|add| add.is_empty())
    }
}

#[derive(Debug, Default, Clone)]
pub struct DelAddRoaringBitmap {
    pub del: Option<RoaringBitmap>,
    pub add: Option<RoaringBitmap>,
}

impl DelAddRoaringBitmap {
    fn from_bytes(bytes: &[u8]) -> io::Result<DelAddRoaringBitmap> {
        let reader = KvReaderDelAdd::from_slice(bytes);

        let del = match reader.get(DelAdd::Deletion) {
            Some(bytes) => CboRoaringBitmapCodec::deserialize_from(bytes).map(Some)?,
            None => None,
        };

        let add = match reader.get(DelAdd::Addition) {
            Some(bytes) => CboRoaringBitmapCodec::deserialize_from(bytes).map(Some)?,
            None => None,
        };

        Ok(DelAddRoaringBitmap { del, add })
    }

    pub fn empty() -> DelAddRoaringBitmap {
        DelAddRoaringBitmap { del: None, add: None }
    }

    pub fn insert_del_u32(&mut self, n: u32) {
        self.del.get_or_insert_with(RoaringBitmap::new).insert(n);
    }

    pub fn insert_add_u32(&mut self, n: u32) {
        self.add.get_or_insert_with(RoaringBitmap::new).insert(n);
    }

    pub fn new_del_u32(n: u32) -> Self {
        DelAddRoaringBitmap { del: Some(RoaringBitmap::from([n])), add: None }
    }

    pub fn new_add_u32(n: u32) -> Self {
        DelAddRoaringBitmap { del: None, add: Some(RoaringBitmap::from([n])) }
    }

    pub fn union_and_clear_bbbul<B: BitPacker>(&mut self, bbbul: FrozenDelAddBbbul<'_, '_, B>) {
        let FrozenDelAddBbbul { mut del, mut add } = bbbul;

        if let Some(ref mut bbbul) = del.take().filter(|del| !del.is_empty()) {
            let del = self.del.get_or_insert_with(RoaringBitmap::new);
            let mut iter = bbbul.iter_and_clear();
            while let Some(block) = iter.next_block() {
                del.extend(block);
            }
        }

        if let Some(ref mut bbbul) = add.take().filter(|add| !add.is_empty()) {
            let add = self.add.get_or_insert_with(RoaringBitmap::new);
            let mut iter = bbbul.iter_and_clear();
            while let Some(block) = iter.next_block() {
                add.extend(block);
            }
        }
    }

    pub fn merge(self, rhs: DelAddRoaringBitmap) -> DelAddRoaringBitmap {
        let DelAddRoaringBitmap { del, add } = self;
        let DelAddRoaringBitmap { del: ndel, add: nadd } = rhs;

        let del = match (del, ndel) {
            (None, None) => None,
            (None, Some(del)) | (Some(del), None) => Some(del),
            (Some(del), Some(ndel)) => Some(del | ndel),
        };

        let add = match (add, nadd) {
            (None, None) => None,
            (None, Some(add)) | (Some(add), None) => Some(add),
            (Some(add), Some(nadd)) => Some(add | nadd),
        };

        DelAddRoaringBitmap { del, add }
    }

    pub fn apply_to(&self, documents_ids: &mut RoaringBitmap, modified_docids: &mut RoaringBitmap) {
        let DelAddRoaringBitmap { del, add } = self;

        if let Some(del) = del {
            *documents_ids -= del;
            *modified_docids |= del;
        }

        if let Some(add) = add {
            *documents_ids |= add;
            *modified_docids |= add;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// Fills one cache per thread, lets them spill, and merges them with both kinds of freeze.
    fn merged_entries(
        buckets: usize,
        parallel: bool,
        max_memory: Option<usize>,
    ) -> BTreeMap<Vec<u8>, Vec<u32>> {
        let allocs: Vec<Bump> = iter::repeat_with(Bump::new).take(4).collect();
        let mut caches: Vec<_> =
            allocs.iter().map(|alloc| BalancedCaches::new_in(buckets, max_memory, alloc)).collect();

        for (thread, cache) in caches.iter_mut().enumerate() {
            for docid in 0..2_000u32 {
                // Some keys are shared by every thread, others belong to one thread.
                let shared = format!("shared-{:03}", docid % 50);
                let own = format!("thread-{thread}-{:03}", docid % 70);
                cache.insert_add_u32(shared.as_bytes(), docid * 4 + thread as u32).unwrap();
                cache.insert_add_u32(own.as_bytes(), docid).unwrap();
            }
        }

        let mut entries = BTreeMap::new();
        for frozen in transpose_and_freeze_caches(&mut caches, parallel).unwrap() {
            merge_caches_sorted(frozen, |key, DelAddRoaringBitmap { del, add }| {
                assert!(del.is_none_or(|del| del.is_empty()));
                let docids = add.unwrap().into_iter().collect();
                assert!(entries.insert(key.to_vec(), docids).is_none(), "a key comes out once");
                Ok(())
            })
            .unwrap();
        }
        entries
    }

    #[test]
    fn parallel_freeze_merges_the_same_entries() {
        // With no memory at all, every entry is spilled from the first insertion.
        let in_memory = merged_entries(8, false, None);
        let serial = merged_entries(3, false, Some(0));
        let parallel = merged_entries(4, true, Some(0));

        assert_eq!(in_memory.len(), 50 + 4 * 70);
        assert_eq!(in_memory[b"shared-000".as_slice()].len(), 4 * 40);
        assert_eq!(serial, in_memory);
        assert_eq!(parallel, in_memory);
    }

    /// Merges more keys than one range holds, from several sources, one of
    /// which spills, and checks that the keys come out once each, in ascending
    /// order, with the union of what every source recorded for them.
    #[test]
    fn merged_buckets_are_sorted_and_complete() {
        const SOURCES: u32 = 3;
        const BUCKETS: usize = 2;
        const KEYS: u32 = 300_000;

        let allocs: Vec<Bump> = (0..SOURCES).map(|_| Bump::new()).collect();
        let mut caches: Vec<BalancedCaches> = allocs
            .iter()
            .enumerate()
            // The first source spills after a few kilobytes.
            .map(|(i, alloc)| BalancedCaches::new_in(BUCKETS, (i == 0).then_some(64 * 1024), alloc))
            .collect();

        let mut expected: BTreeMap<Vec<u8>, (RoaringBitmap, RoaringBitmap)> = BTreeMap::new();
        for key in 0..KEYS {
            // Spreads the keys so their byte order differs from insertion order.
            let bytes = key.wrapping_mul(2_654_435_761).to_be_bytes().to_vec();
            for source in 0..SOURCES {
                if (key + source) % 2 == 0 {
                    continue;
                }
                let (del, add) = expected.entry(bytes.clone()).or_default();
                let cache = &mut caches[source as usize];
                if key % 5 == 0 {
                    cache.insert_del_u32(&bytes, source).unwrap();
                    del.insert(source);
                } else {
                    cache.insert_add_u32(&bytes, key).unwrap();
                    add.insert(key);
                }
            }
        }

        let buckets = transpose_and_freeze_caches(&mut caches, false).unwrap();
        let mut merged = BTreeMap::new();
        for frozen in buckets {
            let mut previous: Option<Vec<u8>> = None;
            merge_caches_sorted(frozen, |key, bitmap| {
                assert!(previous.as_deref().is_none_or(|previous| previous < key));
                previous = Some(key.to_vec());
                let entry = (bitmap.del.unwrap_or_default(), bitmap.add.unwrap_or_default());
                assert!(merged.insert(key.to_vec(), entry).is_none());
                Ok(())
            })
            .unwrap();
        }

        assert_eq!(merged.len(), expected.len());
        assert!(merged == expected);
    }

    /// Fills one numeric cache and one cache keyed on bytes per thread with the same entries,
    /// each thread numbering its words in its own order, and merges them. Each thread spills
    /// after `max_memory` bytes, and the first merge splits the keys into several ranges.
    fn numeric_and_byte_entries(
        kind: NumericKeyKind,
        max_memory: Option<usize>,
        sorted: bool,
    ) -> [BTreeMap<Vec<u8>, (Vec<u32>, Vec<u32>)>; 2] {
        use super::super::numeric_keys::WordInterner;

        const THREADS: usize = 3;
        const BUCKETS: usize = 2;
        // Words that are prefixes of one another, or contain zero bytes, test the order.
        let vocabulary: Vec<Vec<u8>> = (0..400u32)
            .map(|i| match i % 4 {
                0 => format!("w{}", i / 4).into_bytes(),
                1 => format!("w{}x", i / 4).into_bytes(),
                2 => [b"w".as_slice(), &(i / 4).to_string().into_bytes(), b"\0z"].concat(),
                _ => format!("{}", i * 7919).into_bytes(),
            })
            .collect();

        let mut results = Vec::new();
        for numeric in [true, false] {
            let allocs: Vec<Bump> = iter::repeat_with(Bump::new).take(THREADS).collect();
            let mut interners: Vec<_> = allocs.iter().map(WordInterner::new_in).collect();
            let mut caches: Vec<BalancedCaches> = allocs
                .iter()
                .map(|alloc| match numeric {
                    true => BalancedCaches::new_numeric_in(kind, BUCKETS, max_memory, alloc),
                    false => BalancedCaches::new_in(BUCKETS, max_memory, alloc),
                })
                .collect();

            for (thread, (cache, interner)) in caches.iter_mut().zip(&mut interners).enumerate() {
                for docid in 0..3_000u32 {
                    // Each thread sees the words in a different order.
                    let pick = |salt: u32| {
                        let i = (docid.wrapping_mul(2_654_435_761) ^ salt) as usize;
                        &vocabulary[(i + thread * 131) % vocabulary.len()]
                    };
                    let (first, second) = (pick(1), pick(2));
                    let suffix = (docid % 5) as u16 * 300;
                    let proximity = (docid % 7) as u8 + 1;
                    let key = if numeric {
                        let (a, b) = (interner.intern(first), interner.intern(second));
                        match kind {
                            NumericKeyKind::Word => NumericKey::word(a),
                            NumericKeyKind::WordSuffix => NumericKey::word_suffix(a, suffix),
                            NumericKeyKind::WordPair => NumericKey::word_pair(proximity, a, b),
                        }
                    } else {
                        NumericKey::word(0)
                    };
                    let bytes = match kind {
                        NumericKeyKind::Word => first.clone(),
                        NumericKeyKind::WordSuffix => {
                            [first.as_slice(), &[0], &suffix.to_be_bytes()].concat()
                        }
                        NumericKeyKind::WordPair => {
                            [&[proximity][..], first, &[0], second].concat()
                        }
                    };
                    let n = docid * THREADS as u32 + thread as u32;
                    let del = docid % 11 == 0;
                    match (numeric, del) {
                        (true, true) => cache.insert_del_numeric(key, interner.words(), n),
                        (true, false) => cache.insert_add_numeric(key, interner.words(), n),
                        (false, true) => cache.insert_del_u32(&bytes, n),
                        (false, false) => cache.insert_add_u32(&bytes, n),
                    }
                    .unwrap();
                }
            }
            for (cache, interner) in caches.iter_mut().zip(interners) {
                cache.set_words(interner.into_words());
            }

            let mut entries = BTreeMap::new();
            for frozen in transpose_and_freeze_caches(&mut caches, false).unwrap() {
                let mut previous: Option<Vec<u8>> = None;
                let mut record = |key: &[u8], bitmap: DelAddRoaringBitmap| {
                    if sorted {
                        assert!(previous.as_deref().is_none_or(|previous| previous < key));
                        previous = Some(key.to_vec());
                    }
                    let del = bitmap.del.unwrap_or_default().into_iter().collect();
                    let add = bitmap.add.unwrap_or_default().into_iter().collect();
                    assert!(entries.insert(key.to_vec(), (del, add)).is_none());
                    Ok(())
                };
                if sorted {
                    merge_caches_sorted(frozen, &mut record).unwrap();
                } else {
                    merge_caches_by_source(frozen, &mut record).unwrap();
                }
            }
            results.push(entries);
        }
        results.try_into().unwrap()
    }

    #[test]
    fn numeric_caches_merge_the_same_entries() {
        for kind in [NumericKeyKind::Word, NumericKeyKind::WordSuffix, NumericKeyKind::WordPair] {
            for max_memory in [None, Some(0), Some(32 * 1024)] {
                for sorted in [true, false] {
                    let [numeric, bytes] = numeric_and_byte_entries(kind, max_memory, sorted);
                    assert!(numeric.len() > 100, "{kind:?}: {} keys", numeric.len());
                    assert!(numeric == bytes, "{kind:?} {max_memory:?} sorted {sorted}");
                }
            }
        }
    }
}
