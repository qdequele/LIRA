//! Fixed-size keys for the extraction caches of the word databases.
//!
//! Each extraction thread gives each distinct word it sees a number, in the order the
//! words first appear ([`WordInterner`]). The caches of that thread are then keyed on
//! these numbers ([`NumericKey`]) instead of on the bytes of the words, so that an
//! insertion hashes and compares a few integers rather than a byte string.
//!
//! The numbers only mean something inside one thread. Everything that leaves a cache
//! uses the bytes the old keys had, rendered from the numbers ([`render_key`]):
//!
//! - an entry spilled to disk is written with its bytes;
//! - the bucket of a key is chosen from a hash of the bytes of its words, so that the
//!   same key falls in the same bucket on every thread;
//! - the merge orders the keys by their bytes ([`cmp_keys`]) and hands their bytes to
//!   the database writer.

use std::cmp::Ordering;
use std::hash::{BuildHasher, Hasher};

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use hashbrown::hash_map::RawEntryMut;
use hashbrown::HashMap;
use rustc_hash::{FxBuildHasher, FxHasher};

/// A word of a [`WordInterner`]: its bytes and a hash of them.
#[derive(Debug, Clone, Copy)]
pub struct InternedWord<'a> {
    pub bytes: &'a [u8],
    /// A hash of `bytes` that does not depend on the thread, used to choose buckets.
    pub hash: u64,
}

/// Numbers the distinct words one extraction thread sees, in the order they first appear.
///
/// The words are copied once into the allocator of the thread.
pub struct WordInterner<'extractor> {
    alloc: &'extractor Bump,
    ids: HashMap<&'extractor [u8], u32, FxBuildHasher, &'extractor Bump>,
    words: BumpVec<'extractor, InternedWord<'extractor>>,
}

impl<'extractor> WordInterner<'extractor> {
    pub fn new_in(alloc: &'extractor Bump) -> Self {
        WordInterner {
            alloc,
            ids: HashMap::with_hasher_in(FxBuildHasher, alloc),
            words: BumpVec::new_in(alloc),
        }
    }

    /// Returns the number of a word, giving it the next number if it is new.
    pub fn intern(&mut self, word: &[u8]) -> u32 {
        let hash = FxBuildHasher.hash_one(word);
        match self.ids.raw_entry_mut().from_key_hashed_nocheck(hash, word) {
            RawEntryMut::Occupied(entry) => *entry.get(),
            RawEntryMut::Vacant(entry) => {
                let bytes: &'extractor [u8] = self.alloc.alloc_slice_copy(word);
                let id = u32::try_from(self.words.len())
                    .expect("more than u32::MAX distinct words on one thread");
                self.words.push(InternedWord { bytes, hash });
                entry.insert_hashed_nocheck(hash, bytes, id);
                id
            }
        }
    }

    /// The words, indexed by their number.
    pub fn words(&self) -> &[InternedWord<'extractor>] {
        &self.words
    }

    /// Gives up the lookup table and keeps the words, indexed by their number.
    pub fn into_words(self) -> &'extractor [InternedWord<'extractor>] {
        self.words.into_bump_slice()
    }
}

/// How the bytes of a [`NumericKey`] are laid out in its database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericKeyKind {
    /// The word: `word_docids`, `exact_word_docids`.
    Word,
    /// The word, a zero byte and a big-endian `u16`: `word_fid_docids`, `word_position_docids`.
    WordSuffix,
    /// The proximity, the first word, a zero byte and the second word:
    /// `word_pair_proximity_docids`.
    WordPair,
}

/// A cache key made of word numbers. Its meaning depends on the [`NumericKeyKind`] of the
/// cache that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NumericKey {
    /// The number of the (first) word.
    first: u32,
    /// The number of the second word of a pair.
    second: u32,
    /// The suffix of a [`NumericKeyKind::WordSuffix`] or the proximity of a pair.
    extra: u16,
}

impl NumericKey {
    pub fn word(word: u32) -> Self {
        NumericKey { first: word, second: 0, extra: 0 }
    }

    pub fn word_suffix(word: u32, suffix: u16) -> Self {
        NumericKey { first: word, second: 0, extra: suffix }
    }

    pub fn word_pair(proximity: u8, first: u32, second: u32) -> Self {
        NumericKey { first, second, extra: proximity as u16 }
    }
}

/// The hash that chooses the bucket of a key.
///
/// It depends only on the bytes of the key, through the hashes of its words, so that a key
/// falls in the same bucket on every thread.
pub fn bucket_hash(kind: NumericKeyKind, words: &[InternedWord], key: NumericKey) -> u64 {
    match kind {
        NumericKeyKind::Word => words[key.first as usize].hash,
        NumericKeyKind::WordSuffix => {
            let mut hasher = FxHasher::default();
            hasher.write_u64(words[key.first as usize].hash);
            hasher.write_u16(key.extra);
            hasher.finish()
        }
        NumericKeyKind::WordPair => {
            let mut hasher = FxHasher::default();
            hasher.write_u16(key.extra);
            hasher.write_u64(words[key.first as usize].hash);
            hasher.write_u64(words[key.second as usize].hash);
            hasher.finish()
        }
    }
}

/// Writes the bytes of a key, as the cache without numbers would have keyed it.
pub fn render_key<'b>(
    kind: NumericKeyKind,
    words: &[InternedWord],
    key: NumericKey,
    buffer: &'b mut Vec<u8>,
) -> &'b [u8] {
    buffer.clear();
    match kind {
        NumericKeyKind::Word => buffer.extend_from_slice(words[key.first as usize].bytes),
        NumericKeyKind::WordSuffix => {
            buffer.extend_from_slice(words[key.first as usize].bytes);
            buffer.push(0);
            buffer.extend_from_slice(&key.extra.to_be_bytes());
        }
        NumericKeyKind::WordPair => {
            buffer.push(key.extra as u8);
            buffer.extend_from_slice(words[key.first as usize].bytes);
            buffer.push(0);
            buffer.extend_from_slice(words[key.second as usize].bytes);
        }
    }
    buffer
}

/// Compares two keys of the same thread in the order of their bytes.
pub fn cmp_keys(
    kind: NumericKeyKind,
    words: &[InternedWord],
    a: NumericKey,
    b: NumericKey,
) -> Ordering {
    let word = |id: u32| words[id as usize].bytes;
    match kind {
        NumericKeyKind::Word => word(a.first).cmp(word(b.first)),
        NumericKeyKind::WordSuffix => {
            if a.first == b.first {
                // Big-endian bytes compare like the numbers.
                return a.extra.cmp(&b.extra);
            }
            let (sa, sb) = (a.extra.to_be_bytes(), b.extra.to_be_bytes());
            cmp_parts([word(a.first), &[0], &sa], [word(b.first), &[0], &sb])
        }
        NumericKeyKind::WordPair => {
            let by_proximity = a.extra.cmp(&b.extra);
            if by_proximity.is_ne() {
                return by_proximity;
            }
            if a.first == b.first {
                return word(a.second).cmp(word(b.second));
            }
            cmp_parts([word(a.first), &[0], word(a.second)], [word(b.first), &[0], word(b.second)])
        }
    }
}

/// Compares the concatenations of the parts of `a` and of `b`, byte by byte.
fn cmp_parts(a: [&[u8]; 3], b: [&[u8]; 3]) -> Ordering {
    // The first parts are different words. Unless one is a prefix of the other, the first
    // byte that differs is in them.
    let len = a[0].len().min(b[0].len());
    let by_prefix = a[0][..len].cmp(&b[0][..len]);
    if by_prefix.is_ne() {
        return by_prefix;
    }
    a.iter().flat_map(|part| part.iter()).cmp(b.iter().flat_map(|part| part.iter()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_compare_like_their_bytes() {
        let alloc = Bump::new();
        let mut interner = WordInterner::new_in(&alloc);
        let texts: &[&[u8]] =
            &[b"a", b"ab", b"a\0", b"a\0\x01", b"b", b"", b"abc", b"\xff", b"a\x01", b"zz"];
        let ids: Vec<u32> = texts.iter().map(|t| interner.intern(t)).collect();
        assert_eq!(interner.intern(b"ab"), ids[1]);
        let words = interner.words();

        let mut keys = Vec::new();
        for &first in &ids {
            keys.push((NumericKeyKind::Word, NumericKey::word(first)));
            for suffix in [0, 1, 256, u16::MAX] {
                keys.push((NumericKeyKind::WordSuffix, NumericKey::word_suffix(first, suffix)));
            }
            for &second in &ids {
                for proximity in [1, 2, 7] {
                    keys.push((
                        NumericKeyKind::WordPair,
                        NumericKey::word_pair(proximity, first, second),
                    ));
                }
            }
        }

        let (mut ba, mut bb) = (Vec::new(), Vec::new());
        for &(kind, a) in &keys {
            for &(other_kind, b) in &keys {
                if kind != other_kind {
                    continue;
                }
                let expected =
                    render_key(kind, words, a, &mut ba).cmp(render_key(kind, words, b, &mut bb));
                assert_eq!(cmp_keys(kind, words, a, b), expected, "{kind:?} {ba:?} {bb:?}");
            }
        }
    }
}
