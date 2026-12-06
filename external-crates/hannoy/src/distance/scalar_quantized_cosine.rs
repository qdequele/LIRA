use std::fmt;

use bytemuck::{Pod, Zeroable};

use crate::distance::Distance;
use crate::node::Item;
use crate::unaligned_vector::scalar::quantized;
use crate::unaligned_vector::{Scalar, UnalignedVector};

/// The Cosine similarity between vectors stored with one signed byte per
/// dimension (see [`Scalar`]).
///
/// The cosine ignores the length of the vectors, so the bytes of two vectors
/// are compared directly even though each vector was quantized with its own
/// scale.
///
/// /!\ This distance function is quantized: each value keeps 8 bits out of
///     32, which changes the cosine by a small amount.
#[derive(Debug, Clone)]
pub enum ScalarQuantizedCosine {}

/// The header of ScalarQuantizedCosine item nodes.
#[repr(C)]
#[derive(Pod, Zeroable, Clone, Copy)]
pub struct NodeHeaderScalarQuantizedCosine {
    /// The norm of the quantized values, not of the original vector.
    norm: f32,
}
impl fmt::Debug for NodeHeaderScalarQuantizedCosine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeHeaderScalarQuantizedCosine")
            .field("norm", &format!("{:.4}", self.norm))
            .finish()
    }
}

impl Distance for ScalarQuantizedCosine {
    type Header = NodeHeaderScalarQuantizedCosine;
    type VectorCodec = Scalar;

    fn name() -> &'static str {
        "scalar quantized cosine"
    }

    fn new_header(vector: &UnalignedVector<Self::VectorCodec>) -> Self::Header {
        NodeHeaderScalarQuantizedCosine { norm: Self::norm_no_header(vector) }
    }

    fn distance(p: &Item<Self>, q: &Item<Self>) -> f32 {
        let pn = p.header.norm;
        let qn = q.header.norm;
        let pq = dot_product(quantized(&p.vector), quantized(&q.vector)) as f32;
        let pnqn = pn * qn;
        if pnqn > f32::EPSILON {
            let cos = pq / pnqn;
            let cos = cos.clamp(-1.0, 1.0);
            // cos is [-1; 1]
            // cos =  0. -> 0.5
            // cos = -1. -> 1.0
            // cos =  1. -> 0.0
            (1.0 - cos) / 2.0
        } else {
            0.0
        }
    }

    fn norm_no_header(v: &UnalignedVector<Self::VectorCodec>) -> f32 {
        let v = quantized(v);
        (dot_product(v, v) as f32).sqrt()
    }
}

/// The dot product of two vectors of signed bytes.
///
/// A product is at most `127 * 127`, so an `i32` holds the sum of more than
/// 100,000 dimensions. The loop has no branch, which lets the compiler
/// vectorize it.
#[inline]
fn dot_product(u: &[i8], v: &[i8]) -> i32 {
    assert_eq!(u.len(), v.len());
    u.iter().zip(v).map(|(&u, &v)| u as i32 * v as i32).sum()
}
