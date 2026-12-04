use std::borrow::Cow;

use geo::Geometry;
use zerodb_typed::BoxedError;
use zerometry::Zerometry;

pub struct ZerometryCodec;

impl<'a> zerodb_typed::BytesDecode<'a> for ZerometryCodec {
    type DItem = Zerometry<'a>;

    fn bytes_decode(bytes: &'a [u8]) -> Result<Self::DItem, BoxedError> {
        // ZeroDB port: ZeroDB promises only 2-byte value alignment (SPEC 02
        // §9), so check the 64-bit alignment `from_bytes` requires instead of
        // assuming it. A misaligned value is an error, not undefined behavior.
        if bytes.as_ptr().align_offset(std::mem::align_of::<u64>()) != 0 {
            return Err("zerometry value is not 64-bit aligned".into());
        }
        // SAFETY: the bytes were written by `write_from_geometry` (the
        // encoder below) and are 64-bit aligned (checked above).
        unsafe { Zerometry::from_bytes(bytes).map_err(Into::into) }
    }
}

impl zerodb_typed::BytesEncode<'_> for ZerometryCodec {
    type EItem = Geometry;

    fn bytes_encode(item: &Self::EItem) -> Result<Cow<'_, [u8]>, BoxedError> {
        let mut bytes = Vec::new();
        Zerometry::write_from_geometry(&mut bytes, item)?;
        Ok(Cow::Owned(bytes))
    }
}
