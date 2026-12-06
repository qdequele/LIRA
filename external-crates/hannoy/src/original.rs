//! Full-precision copies of item vectors, kept next to a quantized index so
//! that search results can be rescored with the exact distance.
//!
//! A quantized distance such as [`crate::distances::Hamming`] stores one bit per
//! dimension, which is enough to walk the graph but loses the ordering among
//! close neighbours. When the writer keeps originals, each item's `f32` vector is
//! also stored under [`crate::NodeMode::Original`]; the graph never reads it, so it
//! stays cold on disk and is only touched for the candidates being rescored.

use zerodb_typed::types::Bytes;
use zerodb_typed::{RwTxn, TxnRead};

use crate::distance::Distance;
use crate::{Database, ItemId, Key, Result};

/// Encodes a vector as little-endian `f32` bytes.
pub(crate) fn encode(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vector.len() * size_of::<f32>());
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// Decodes little-endian `f32` bytes. Trailing bytes that do not form a whole
/// `f32` are ignored.
pub(crate) fn decode(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(size_of::<f32>())
        .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap()))
        .collect()
}

pub(crate) fn put<D: Distance>(
    database: Database<D>,
    wtxn: &mut RwTxn,
    index: u16,
    item: ItemId,
    vector: &[f32],
) -> Result<()> {
    database.remap_data_type::<Bytes>().put(
        wtxn,
        &Key::original(index, item),
        encode(vector).as_slice(),
    )?;
    Ok(())
}

pub(crate) fn delete<D: Distance>(
    database: Database<D>,
    wtxn: &mut RwTxn,
    index: u16,
    item: ItemId,
) -> Result<bool> {
    Ok(database.remap_data_type::<Bytes>().delete(wtxn, &Key::original(index, item))?)
}

pub(crate) fn get<D: Distance>(
    database: Database<D>,
    rtxn: &impl TxnRead,
    index: u16,
    item: ItemId,
) -> Result<Option<Vec<f32>>> {
    Ok(database.remap_data_type::<Bytes>().get(rtxn, &Key::original(index, item))?.map(decode))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn round_trip() {
        let vector = [0.0, -1.5, f32::MAX, f32::MIN_POSITIVE, 3.25];
        assert_eq!(decode(&encode(&vector)), vector);
    }
}
