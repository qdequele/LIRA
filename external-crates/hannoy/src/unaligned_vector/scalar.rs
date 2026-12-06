use std::borrow::Cow;
use std::mem::{size_of, transmute};

use super::{SizeMismatch, UnalignedVector, UnalignedVectorCodec};

/// The number of bytes of the scale stored in front of the quantized values.
const SCALE_BYTES: usize = size_of::<f32>();
/// The largest magnitude a quantized value takes. The range is symmetric
/// (`-127..=127`), so that a value and its opposite quantize to opposites.
const MAX_LEVEL: f32 = 127.0;

/// Stores one signed byte per dimension, a quarter of the size of `f32`.
///
/// Each vector is quantized on its own: its largest magnitude maps to 127 and
/// every other value is rounded on the same linear scale. The scale is stored
/// as an `f32` in front of the bytes, so that the approximate values can be
/// read back:
///
/// ```text
/// [ scale: f32, native endian ][ dimension 0: i8 ][ dimension 1: i8 ] ...
/// value ≈ byte * scale
/// ```
///
/// Because the scale differs from one vector to the next, the bytes of two
/// vectors can only be compared by a distance that ignores the length of the
/// vectors, such as the cosine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scalar {}

impl UnalignedVectorCodec for Scalar {
    fn from_bytes(bytes: &[u8]) -> Result<Cow<'_, UnalignedVector<Self>>, SizeMismatch> {
        if bytes.len() >= SCALE_BYTES {
            // safety: `UnalignedVector` is transparent
            Ok(Cow::Borrowed(unsafe { transmute::<&[u8], &UnalignedVector<Self>>(bytes) }))
        } else {
            Err(SizeMismatch { vector_codec: "scalar", rem: bytes.len() })
        }
    }

    fn from_slice(slice: &[f32]) -> Cow<'static, UnalignedVector<Self>> {
        Cow::Owned(quantize(slice))
    }

    fn from_vec(vec: Vec<f32>) -> Cow<'static, UnalignedVector<Self>> {
        Cow::Owned(quantize(&vec))
    }

    fn to_vec(vec: &UnalignedVector<Self>) -> Vec<f32> {
        Self::iter(vec).collect()
    }

    fn iter(vec: &UnalignedVector<Self>) -> impl ExactSizeIterator<Item = f32> + '_ {
        let scale = scale(vec);
        quantized(vec).iter().map(move |&level| level as f32 * scale)
    }

    fn len(vec: &UnalignedVector<Self>) -> usize {
        vec.vector.len() - SCALE_BYTES
    }

    fn is_zero(vec: &UnalignedVector<Self>) -> bool {
        quantized(vec).iter().all(|&level| level == 0)
    }
}

/// The quantized values of a vector, one per dimension.
pub(crate) fn quantized(vec: &UnalignedVector<Scalar>) -> &[i8] {
    bytemuck::cast_slice(&vec.vector[SCALE_BYTES..])
}

/// The factor that turns a quantized value back into an approximate `f32`.
fn scale(vec: &UnalignedVector<Scalar>) -> f32 {
    f32::from_ne_bytes(vec.vector[..SCALE_BYTES].try_into().unwrap())
}

fn quantize(slice: &[f32]) -> Vec<u8> {
    // NaN is ignored by `f32::max`, and quantizes to 0 below.
    let max = slice.iter().fold(0.0f32, |max, value| max.max(value.abs()));
    let scale = if max.is_finite() { max / MAX_LEVEL } else { 0.0 };

    let mut output = Vec::with_capacity(SCALE_BYTES + slice.len());
    output.extend_from_slice(&scale.to_ne_bytes());
    if scale > 0.0 {
        let inverse = 1.0 / scale;
        // `as i8` saturates and maps NaN to 0.
        output.extend(slice.iter().map(|value| (value * inverse).round() as i8 as u8));
    } else {
        output.resize(SCALE_BYTES + slice.len(), 0);
    }
    output
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn round_trip_is_within_half_a_level() {
        let original = [0.5, -1.0, 0.25, 0.0, 0.999, -0.003];
        let vector = Scalar::from_slice(&original);
        assert_eq!(vector.len(), original.len());

        let half_level = 1.0 / MAX_LEVEL / 2.0;
        for (read, original) in vector.to_vec().iter().zip(original) {
            assert!((read - original).abs() <= half_level + f32::EPSILON, "{read} vs {original}");
        }
    }

    #[test]
    fn largest_magnitude_takes_the_last_level() {
        let vector = Scalar::from_slice(&[0.02, -0.04, 0.01]);
        assert_eq!(quantized(&vector), &[64, -127, 32]);
    }

    #[test]
    fn zero_and_non_finite_vectors() {
        let zero = Scalar::from_slice(&[0.0, 0.0]);
        assert!(zero.is_zero());
        assert_eq!(zero.to_vec(), vec![0.0, 0.0]);

        let nan = Scalar::from_slice(&[f32::NAN, 1.0]);
        assert_eq!(quantized(&nan), &[0, 127]);

        let infinite = Scalar::from_slice(&[f32::INFINITY, 1.0]);
        assert!(infinite.is_zero());
    }

    #[test]
    fn bytes_too_short_for_the_scale_are_rejected() {
        assert!(Scalar::from_bytes(&[0, 0, 0]).is_err());
        assert_eq!(Scalar::from_bytes(&[0, 0, 0, 0]).unwrap().len(), 0);
    }
}
