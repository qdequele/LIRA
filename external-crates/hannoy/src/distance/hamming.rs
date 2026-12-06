use std::fmt;

use bytemuck::{Pod, Zeroable};

use crate::distance::{AsymmetricDistance, Distance};
use crate::node::Item;
use crate::unaligned_vector::{Binary, UnalignedVector};

/// The Hamming distance between two vectors is the number of positions at
/// which the corresponding symbols are different.
///
/// `d(u,v) = ||u ^ v||₁`
///
/// /!\ This distance function is binary, which means it loses all its precision
///     and their scalar values are converted to `0` or `1` under the rule
///     `x > 0.0 => 1`, otherwise `0`
#[derive(Debug, Clone)]
pub enum Hamming {}

/// The header of BinaryEuclidean Item nodes.
#[repr(C)]
#[derive(Pod, Zeroable, Clone, Copy)]
pub struct NodeHeaderHamming {
    idx: usize,
}
impl fmt::Debug for NodeHeaderHamming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeHeaderHamming ").field("idx", &format!("{}", self.idx)).finish()
    }
}

impl Distance for Hamming {
    type Header = NodeHeaderHamming;
    type VectorCodec = Binary;

    fn name() -> &'static str {
        "hamming"
    }

    fn new_header(_vector: &UnalignedVector<Self::VectorCodec>) -> Self::Header {
        NodeHeaderHamming { idx: 0 }
    }

    fn distance(p: &Item<Self>, q: &Item<Self>) -> f32 {
        let dist = hamming_bitwise_fast(p.vector.as_bytes(), q.vector.as_bytes());
        dist / (p.vector.len() as f32)
    }

    fn norm_no_header(v: &UnalignedVector<Self::VectorCodec>) -> f32 {
        v.as_bytes().iter().map(|b| b.count_ones() as i32).sum::<i32>() as f32
    }
}

/// A full-precision query prepared to be compared with binary vectors.
///
/// A stored bit stands for `+1` when set and `-1` otherwise, and the distance
/// is `(1 - cos(query, signs)) / 2`, the share of bits that differ when the
/// query is itself a vector of signs. Like [`Hamming::distance`], it is then
/// multiplied by `dimensions / stored bits`, because the stored vectors are
/// padded to whole words: the two distances are on the same scale.
///
/// With `S` the sum of the query values whose bit is set in the item,
/// `query · signs = 2 * S - sum(query)`. `S` is read from two tables per stored
/// byte, one per half: a table holds the sum for each of the 16 values the
/// half can take, so a comparison costs one lookup per 4 dimensions.
pub struct HammingQuery {
    /// The tables of the low and high halves of each stored byte, already
    /// multiplied by the scale of the distance.
    tables: Vec<[[f32; 16]; 2]>,
    /// The distance of an item with no bit set.
    offset: f32,
}

impl AsymmetricDistance for Hamming {
    type Query = HammingQuery;

    fn prepare_query(query: &[f32]) -> Self::Query {
        const WORD_BYTES: usize = std::mem::size_of::<u64>();

        let norm = query.iter().map(|v| v * v).sum::<f32>().sqrt();
        let sum: f32 = query.iter().sum();
        let scale = norm * (query.len() as f32).sqrt();
        // A zero or non-finite query is at the same distance of every item.
        let factor = if scale.is_finite() && scale > 0.0 { 1.0 / scale } else { 0.0 };

        let n_bytes = query.len().div_ceil(u64::BITS as usize) * WORD_BYTES;
        // The share of the stored bits that are dimensions and not padding.
        let filled = if n_bytes == 0 { 0.0 } else { query.len() as f32 / (n_bytes * 8) as f32 };
        let factor = factor * filled;
        let mut tables = vec![[[0.0f32; 16]; 2]; n_bytes];
        for (position, table) in tables.iter_mut().enumerate() {
            // The words are stored in native endianness: find the bits of the
            // word that this byte holds.
            let byte_in_word = position % WORD_BYTES;
            let byte_in_word = if cfg!(target_endian = "big") {
                WORD_BYTES - 1 - byte_in_word
            } else {
                byte_in_word
            };
            let first_dimension = (position / WORD_BYTES) * u64::BITS as usize + byte_in_word * 8;

            for (half, table) in table.iter_mut().enumerate() {
                for value in 1..16usize {
                    let lowest_bit = value.trailing_zeros() as usize;
                    // The dimensions past the end of the query are padding.
                    let dimension = first_dimension + half * 4 + lowest_bit;
                    let scalar = query.get(dimension).copied().unwrap_or(0.0);
                    table[value] = table[value & (value - 1)] + scalar * factor;
                }
            }
        }

        HammingQuery { tables, offset: 0.5 * filled + 0.5 * sum * factor }
    }

    fn asymmetric_distance(query: &Self::Query, item: &Item<Self>) -> f32 {
        let bytes = item.vector.as_bytes();
        assert_eq!(bytes.len(), query.tables.len());
        let set: f32 = query
            .tables
            .iter()
            .zip(bytes)
            .map(|(table, &byte)| table[0][(byte & 15) as usize] + table[1][(byte >> 4) as usize])
            .sum();
        // filled * (1 - cos) / 2, with cos = (2 * set - sum) / (|query| * sqrt(dimensions))
        query.offset - set
    }
}

#[inline]
pub fn hamming_bitwise_fast(u: &[u8], v: &[u8]) -> f32 {
    // based on : https://github.com/emschwartz/hamming-bitwise-fast
    // Explicitly structuring the code as below lends itself to SIMD optimizations by
    // the compiler -> https://matklad.github.io/2023/04/09/can-you-trust-a-compiler-to-optimize-your-code.html
    assert_eq!(u.len(), v.len());

    type BitPackedWord = u64;
    const CHUNK_SIZE: usize = std::mem::size_of::<BitPackedWord>();

    let mut distance = u
        .chunks_exact(CHUNK_SIZE)
        .zip(v.chunks_exact(CHUNK_SIZE))
        .map(|(u_chunk, v_chunk)| {
            let u_val = BitPackedWord::from_ne_bytes(u_chunk.try_into().unwrap());
            let v_val = BitPackedWord::from_ne_bytes(v_chunk.try_into().unwrap());
            (u_val ^ v_val).count_ones()
        })
        .sum::<u32>();

    if !u.len().is_multiple_of(CHUNK_SIZE) {
        distance += u
            .chunks_exact(CHUNK_SIZE)
            .remainder()
            .iter()
            .zip(v.chunks_exact(CHUNK_SIZE).remainder())
            .map(|(u_byte, v_byte)| (u_byte ^ v_byte).count_ones())
            .sum::<u32>();
    }

    distance as f32
}
