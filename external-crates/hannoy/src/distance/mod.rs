use std::fmt;

pub use binary_quantized_cosine::{BinaryQuantizedCosine, NodeHeaderBinaryQuantizedCosine};
pub use binary_quantized_euclidean::BinaryQuantizedEuclidean;
pub use binary_quantized_manhattan::BinaryQuantizedManhattan;
use bytemuck::{Pod, Zeroable};
pub use cosine::{Cosine, NodeHeaderCosine};
pub use euclidean::{Euclidean, NodeHeaderEuclidean};
pub use hamming::{Hamming, HammingQuery};
pub use manhattan::Manhattan;
pub use scalar_quantized_cosine::{NodeHeaderScalarQuantizedCosine, ScalarQuantizedCosine};

use crate::node::Item;
use crate::unaligned_vector::{UnalignedVector, UnalignedVectorCodec};

mod binary_quantized_cosine;
mod binary_quantized_euclidean;
mod binary_quantized_manhattan;
mod cosine;
mod euclidean;
mod hamming;
mod manhattan;
mod scalar_quantized_cosine;

/// A trait used by hannoy to compute the distances,
/// compute the split planes, and normalize user vectors.
#[allow(missing_docs)]
pub trait Distance: Send + Sync + Sized + Clone + fmt::Debug + 'static {
    /// A header structure with informations related to the
    type Header: Pod + Zeroable + fmt::Debug;
    type VectorCodec: UnalignedVectorCodec;

    /// The name of the distance.
    ///
    /// Note that the name is used to identify the distance and will help some performance improvements.
    /// For example, the "cosine" distance is matched against the "binary quantized cosine" to avoid
    /// recomputing links when moving from the former to the latter distance.
    fn name() -> &'static str;

    fn new_header(vector: &UnalignedVector<Self::VectorCodec>) -> Self::Header;

    /// Returns a non-normalized distance.
    fn distance(p: &Item<Self>, q: &Item<Self>) -> f32;

    fn norm(item: &Item<Self>) -> f32 {
        Self::norm_no_header(&item.vector)
    }

    fn norm_no_header(v: &UnalignedVector<Self::VectorCodec>) -> f32;
}

/// A distance that can compare a full-precision query with quantized items.
///
/// The usual search quantizes the query like the stored vectors, which loses
/// the same precision on both sides of the comparison. An asymmetric distance
/// keeps the query as it was sent and only pays for the precision the stored
/// vectors lost. It reads the same stored vectors and the same graph as the
/// symmetric distance: nothing changes on disk.
pub trait AsymmetricDistance: Distance {
    /// The query, prepared once per search.
    type Query: Send + Sync;

    /// Prepares a query whose length is the number of dimensions of the items.
    fn prepare_query(query: &[f32]) -> Self::Query;

    /// Returns a distance on the same scale as [`Distance::distance`].
    fn asymmetric_distance(query: &Self::Query, item: &Item<Self>) -> f32;
}
