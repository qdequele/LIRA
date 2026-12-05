//! The positions of the words of one document, and the word pair proximities
//! that the search computes from them.
//!
//! With the `ByPosition` proximity precision the index does not store the
//! word pair proximity database. It stores, for each document, the words of
//! the document with their positions. The search then computes, for the
//! documents it ranks, the proximities that the word pair proximity database
//! would hold.
//!
//! # Format
//!
//! ```text
//! wide: u8             1 when the offsets are u32, 0 when they are u16
//! count: varint        number of words
//! [offset; count]      little endian, the place of each entry after the offsets
//! entries, sorted by word:
//!   len: u8            length of the word
//!   [u8; len]          the word
//!   len: varint        length in bytes of the positions that follow
//!   [varint]           the positions, sorted, each as the difference with the previous one
//! ```
//!
//! A position is `field_id << 16 | position_in_field`. The offsets make the
//! lookup of a word a binary search.

use crate::proximity::MAX_DISTANCE;
use crate::FieldId;

/// The position of a word in a document.
pub fn absolute_position(field_id: FieldId, position: u16) -> u32 {
    (field_id as u32) << 16 | position as u32
}

fn push_varint(mut value: u32, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> Option<u32> {
    let mut value = 0u32;
    let mut shift = 0;
    loop {
        let byte = *bytes.get(*cursor)?;
        *cursor += 1;
        value |= ((byte & 0x7f) as u32).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
}

/// Encodes the words of a document and their positions.
///
/// Sorts `words`. Words longer than 255 bytes are not accepted: the indexer never produces them.
pub fn encode(words: &mut [(&str, u32)], out: &mut Vec<u8>) {
    words.sort_unstable();

    let mut entries = Vec::new();
    let mut offsets: Vec<u32> = Vec::new();
    let mut scratch = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let word = words[i].0;
        debug_assert!(word.len() <= u8::MAX as usize);

        scratch.clear();
        let mut previous_position = None;
        while i < words.len() && words[i].0 == word {
            let position = words[i].1;
            match previous_position {
                Some(previous) if previous == position => (),
                Some(previous) => push_varint(position - previous, &mut scratch),
                None => push_varint(position, &mut scratch),
            }
            previous_position = Some(position);
            i += 1;
        }

        offsets.push(entries.len() as u32);
        entries.push(word.len() as u8);
        entries.extend_from_slice(word.as_bytes());
        push_varint(scratch.len() as u32, &mut entries);
        entries.extend_from_slice(&scratch);
    }

    let wide = entries.len() > u16::MAX as usize;
    out.push(wide as u8);
    push_varint(offsets.len() as u32, out);
    for offset in offsets {
        if wide {
            out.extend_from_slice(&offset.to_le_bytes());
        } else {
            out.extend_from_slice(&(offset as u16).to_le_bytes());
        }
    }
    out.extend_from_slice(&entries);
}

/// Reads the entries of an encoded document.
///
/// A value that is cut short reads as a document with fewer words, or none.
#[derive(Clone, Copy)]
pub struct Reader<'a> {
    wide: bool,
    count: usize,
    offsets: &'a [u8],
    entries: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        let empty = Reader { wide: false, count: 0, offsets: &[], entries: &[] };
        let Some(&wide) = bytes.first() else { return empty };
        let wide = wide != 0;
        let mut cursor = 1;
        let Some(count) = read_varint(bytes, &mut cursor) else { return empty };
        let count = count as usize;
        let width = if wide { 4 } else { 2 };
        let Some(offsets) = bytes.get(cursor..cursor + count * width) else { return empty };
        Reader { wide, count, offsets, entries: &bytes[cursor + count * width..] }
    }

    /// The number of words.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The word and the encoded positions of the entry `index`.
    pub fn entry(&self, index: usize) -> Option<(&'a [u8], &'a [u8])> {
        let offset = if self.wide {
            u32::from_le_bytes(self.offsets.get(index * 4..index * 4 + 4)?.try_into().ok()?)
                as usize
        } else {
            u16::from_le_bytes(self.offsets.get(index * 2..index * 2 + 2)?.try_into().ok()?)
                as usize
        };
        let len = *self.entries.get(offset)? as usize;
        let word = self.entries.get(offset + 1..offset + 1 + len)?;
        let mut cursor = offset + 1 + len;
        let len = read_varint(self.entries, &mut cursor)? as usize;
        let positions = self.entries.get(cursor..cursor + len)?;
        Some((word, positions))
    }

    /// The index of the first entry whose word is not before `word`.
    fn lower_bound(&self, word: &[u8]) -> usize {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            match self.entry(middle) {
                Some((current, _)) if current < word => low = middle + 1,
                _ => high = middle,
            }
        }
        low
    }

    /// The encoded positions of `word`.
    pub fn positions(&self, word: &[u8]) -> Option<&'a [u8]> {
        match self.entry(self.lower_bound(word))? {
            (current, positions) if current == word => Some(positions),
            _ => None,
        }
    }

    /// The encoded positions of the words that start with `prefix`.
    pub fn prefix_positions(&self, prefix: &'a [u8]) -> impl Iterator<Item = &'a [u8]> + 'a {
        let this = *self;
        (this.lower_bound(prefix)..this.count)
            .map_while(move |index| this.entry(index))
            .take_while(move |(word, _)| word.starts_with(prefix))
            .map(|(_, positions)| positions)
    }
}

/// Decodes the positions of an entry into `out`.
pub fn decode_positions(encoded: &[u8], out: &mut Vec<u32>) {
    out.clear();
    let mut cursor = 0;
    let mut position = 0u32;
    while let Some(delta) = read_varint(encoded, &mut cursor) {
        position = position.wrapping_add(delta);
        out.push(position);
    }
}

/// The smallest distance from a position of `left` to a later position of
/// `right` in the same field, when it is under [`MAX_DISTANCE`].
///
/// This is the proximity that the word pair proximity database stores for
/// the pair of words in this order. Both slices are sorted.
pub fn forward_proximity(left: &[u32], right: &[u32]) -> Option<u8> {
    let mut best: Option<u32> = None;
    let mut j = 0;
    for &l in left {
        while j < right.len() && right[j] <= l {
            j += 1;
        }
        let Some(&r) = right.get(j) else { break };
        if r >> 16 == l >> 16 {
            let distance = r - l;
            if distance < MAX_DISTANCE && best.is_none_or(|b| distance < b) {
                if distance == 1 {
                    return Some(1);
                }
                best = Some(distance);
            }
        }
    }
    best.map(|b| b as u8)
}

/// Buffers that [`word_pair_proximity`] and [`word_prefix_pair_proximities`] reuse.
#[derive(Default)]
pub struct Scratch {
    left: Vec<u32>,
    right: Vec<u32>,
}

/// The proximity of `left` followed by `right` in an encoded document.
pub fn word_pair_proximity(
    document: &[u8],
    left: &[u8],
    right: &[u8],
    scratch: &mut Scratch,
) -> Option<u8> {
    let reader = Reader::new(document);
    let left_positions = reader.positions(left)?;
    let right_positions = if left == right { left_positions } else { reader.positions(right)? };
    decode_positions(left_positions, &mut scratch.left);
    decode_positions(right_positions, &mut scratch.right);
    forward_proximity(&scratch.left, &scratch.right)
}

/// The proximities of `left` followed by each word that starts with `right_prefix`.
///
/// Bit `p` of the result is set when a word that starts with the prefix has the proximity `p`.
pub fn word_prefix_pair_proximities(
    document: &[u8],
    left: &[u8],
    right_prefix: &[u8],
    scratch: &mut Scratch,
) -> u8 {
    let reader = Reader::new(document);
    let Some(left_positions) = reader.positions(left) else { return 0 };
    decode_positions(left_positions, &mut scratch.left);

    let mut mask = 0u8;
    for positions in reader.prefix_positions(right_prefix) {
        decode_positions(positions, &mut scratch.right);
        if let Some(proximity) = forward_proximity(&scratch.left, &scratch.right) {
            mask |= 1 << proximity;
        }
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(words: &[(&str, FieldId, u16)]) -> Vec<u8> {
        let mut words: Vec<_> =
            words.iter().map(|(w, fid, pos)| (*w, absolute_position(*fid, *pos))).collect();
        let mut out = Vec::new();
        encode(&mut words, &mut out);
        out
    }

    #[test]
    fn round_trip() {
        let doc = document(&[("sun", 0, 0), ("flower", 0, 1), ("sun", 1, 300), ("sunny", 0, 9)]);
        let reader = Reader::new(&doc);
        let mut seen = Vec::new();
        let mut positions = Vec::new();
        for index in 0..reader.len() {
            let (word, encoded) = reader.entry(index).unwrap();
            decode_positions(encoded, &mut positions);
            seen.push((String::from_utf8(word.to_vec()).unwrap(), positions.clone()));
        }
        assert_eq!(
            seen,
            vec![
                ("flower".to_string(), vec![1]),
                ("sun".to_string(), vec![0, (1 << 16) | 300]),
                ("sunny".to_string(), vec![9]),
            ]
        );
    }

    #[test]
    fn proximities() {
        let doc = document(&[
            ("the", 0, 0),
            ("sun", 0, 1),
            ("flower", 0, 3),
            ("sun", 0, 10),
            ("flowers", 0, 11),
            ("moon", 1, 2),
        ]);
        let mut scratch = Scratch::default();
        assert_eq!(word_pair_proximity(&doc, b"sun", b"flower", &mut scratch), Some(2));
        assert_eq!(word_pair_proximity(&doc, b"flower", b"sun", &mut scratch), None);
        assert_eq!(word_pair_proximity(&doc, b"the", b"flower", &mut scratch), Some(3));
        assert_eq!(word_pair_proximity(&doc, b"the", b"flowers", &mut scratch), None);
        // Words of two fields are never close.
        assert_eq!(word_pair_proximity(&doc, b"sun", b"moon", &mut scratch), None);
        assert_eq!(word_pair_proximity(&doc, b"sun", b"absent", &mut scratch), None);
        assert_eq!(word_pair_proximity(&doc, b"sun", b"sun", &mut scratch), None);
        assert_eq!(
            word_prefix_pair_proximities(&doc, b"sun", b"flo", &mut scratch),
            (1 << 1) | (1 << 2)
        );
        assert_eq!(word_prefix_pair_proximities(&doc, b"moon", b"flo", &mut scratch), 0);
    }

    #[test]
    fn same_word_twice() {
        let doc = document(&[("ha", 0, 0), ("ha", 0, 1), ("ha", 0, 5)]);
        let mut scratch = Scratch::default();
        assert_eq!(word_pair_proximity(&doc, b"ha", b"ha", &mut scratch), Some(1));
    }
}
