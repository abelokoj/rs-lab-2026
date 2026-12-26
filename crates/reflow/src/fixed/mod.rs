//! Formats whose pages are already laid out: XPS, SVG, comics, and image files.

pub mod comics;
pub mod djvu;
pub(crate) mod geometry;
pub(crate) mod gradient;
pub mod images;
pub mod ofd;
pub(crate) mod picture;
pub mod svg;
#[cfg(test)]
mod testing;
pub(crate) mod uri;
pub mod xps;

use rupdf_codec::{CodecError, Filter, Predictor};

use crate::ReflowError;

/// Returns whether data is compressed with gzip.
#[must_use]
pub fn is_gzip(data: &[u8]) -> bool {
    data.starts_with(b"\x1f\x8b\x08")
}

/// Unpacks a gzip file, such as an `.svgz` drawing, to at most `limit` bytes.
///
/// A damaged file gives the part before the damage. Checksums are not compared.
///
/// # Errors
///
/// Fails if the data is not a gzip file, holds nothing readable, or is larger than `limit`.
pub fn gunzip(data: &[u8], limit: usize) -> Result<Vec<u8>, ReflowError> {
    let body = gzip_body(data).ok_or(ReflowError::Corrupt("gzip header"))?;
    let decoded = rupdf_codec::decode(body, &Filter::Flate(Predictor::default()), limit);
    match decoded.error {
        Some(CodecError::LimitExceeded) => Err(ReflowError::LimitExceeded("unpacked gzip data")),
        Some(error) if decoded.data.is_empty() => Err(error.into()),
        _ => Ok(decoded.data),
    }
}

/// Finds the compressed data behind the header (RFC 1952).
fn gzip_body(data: &[u8]) -> Option<&[u8]> {
    const HAS_HEADER_CHECKSUM: u8 = 2;
    const HAS_EXTRA: u8 = 4;
    const HAS_NAME: u8 = 8;
    const HAS_COMMENT: u8 = 16;
    if !is_gzip(data) {
        return None;
    }
    let flags = *data.get(3)?;
    let mut rest = data.get(10..)?;
    if flags & HAS_EXTRA != 0 {
        let length = u16::from_le_bytes([*rest.first()?, *rest.get(1)?]);
        rest = rest.get(2 + usize::from(length)..)?;
    }
    for text in [HAS_NAME, HAS_COMMENT] {
        if flags & text != 0 {
            let end = rest.iter().position(|&byte| byte == 0)?;
            rest = &rest[end + 1..];
        }
    }
    if flags & HAS_HEADER_CHECKSUM != 0 {
        rest = rest.get(2..)?;
    }
    Some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_headers_are_skipped() {
        // One stored block with the text "hi", behind a file name.
        let file = b"\x1f\x8b\x08\x08\0\0\0\0\0\x03a.svg\0\x01\x02\0\xfd\xffhi\0\0\0\0\x02\0\0\0";
        assert_eq!(gunzip(file, 100).expect("a valid file"), b"hi");
        assert!(gunzip(b"plain", 100).is_err());
        assert!(gunzip(&file[..12], 100).is_err());
        assert!(matches!(
            gunzip(file, 1),
            Err(ReflowError::LimitExceeded(_))
        ));
    }
}
