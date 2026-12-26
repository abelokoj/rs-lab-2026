//! Stream filters, compression, and cryptography.

mod ascii;
mod bits;
mod ccitt;
pub mod crypto;
mod flate;
pub mod image;
pub mod jbig2;
mod lzw;
mod predictor;
mod run_length;
mod stream;
pub mod tiff;
mod zopfli;

use std::error::Error;
use std::fmt;

pub use ascii::{encode_ascii_hex, encode_ascii85};
pub use ccitt::{encode_ccitt_g3_1d, encode_ccitt_g4};
pub use flate::{encode_brotli, encode_flate};
pub use predictor::apply_png_predictor;
pub use run_length::{decode_packbits, encode_packbits, encode_run_length};
pub use stream::FilterReader;
pub use zopfli::{encode_deflate_optimal, encode_zlib_optimal};

/// Why decoding stopped early.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecError {
    /// The input is damaged or ends too soon.
    Corrupt(&'static str),
    /// The decoded data would be larger than the caller allows.
    LimitExceeded,
    /// The filter, or an option it uses, is not supported.
    Unsupported(&'static str),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt(what) => write!(f, "corrupt data: {what}"),
            Self::LimitExceeded => f.write_str("decoded data exceeds the size limit"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
        }
    }
}

impl Error for CodecError {}

/// Decoded bytes, plus the reason decoding stopped early, if it did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decoded {
    /// Every byte decoded before the end of the data or the error.
    pub data: Vec<u8>,
    /// The error that ended decoding, or `None` when the input was sound.
    ///
    /// When `data` is complete in spite of a fault, such as a wrong checksum or a missing end
    /// marker, that fault is reported here as [`CodecError::Corrupt`].
    pub error: Option<CodecError>,
}

impl Decoded {
    /// The result when nothing could be decoded.
    pub(crate) fn failed(error: CodecError) -> Self {
        Self {
            data: Vec::new(),
            error: Some(error),
        }
    }
}

/// PNG or TIFF prediction applied before compression (`/DecodeParms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Predictor {
    /// `1` for none, `2` for TIFF, `10` to `15` for PNG.
    pub kind: u8,
    /// Color components per sample.
    pub colors: u32,
    /// Bits per component: 1, 2, 4, 8 or 16.
    pub bits_per_component: u32,
    /// Samples per row.
    pub columns: u32,
}

impl Default for Predictor {
    fn default() -> Self {
        Self {
            kind: 1,
            colors: 1,
            bits_per_component: 8,
            columns: 1,
        }
    }
}

/// CCITT fax options (`/DecodeParms` of `CCITTFaxDecode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CcittParams {
    /// Below 0 for Group 4, 0 for Group 3 1-D, above 0 for mixed Group 3.
    pub k: i32,
    /// Whether lines start with an end-of-line code.
    pub end_of_line: bool,
    /// Whether each line starts on a byte boundary.
    pub encoded_byte_align: bool,
    /// Pixels per row.
    pub columns: u32,
    /// Rows, or `0` when unknown.
    pub rows: u32,
    /// Whether an end-of-block code ends the data.
    pub end_of_block: bool,
    /// Whether 1 bits are black.
    pub black_is_1: bool,
    /// Damaged rows tolerated before an error.
    pub damaged_rows_before_error: u32,
}

impl Default for CcittParams {
    fn default() -> Self {
        Self {
            k: 0,
            end_of_line: false,
            encoded_byte_align: false,
            columns: 1728,
            rows: 0,
            end_of_block: true,
            black_is_1: false,
            damaged_rows_before_error: 0,
        }
    }
}

/// A PDF stream filter with its options.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Filter {
    /// `ASCIIHexDecode`.
    AsciiHex,
    /// `ASCII85Decode`.
    Ascii85,
    /// `RunLengthDecode`.
    RunLength,
    /// `LZWDecode`.
    Lzw {
        /// Whether code lengths grow one code early.
        early_change: bool,
        /// Prediction to undo.
        predictor: Predictor,
    },
    /// `FlateDecode`.
    Flate(Predictor),
    /// `BrotliDecode`.
    Brotli(Predictor),
    /// `CCITTFaxDecode`.
    CcittFax(CcittParams),
    /// `JBIG2Decode`, with the contents of `/JBIG2Globals`.
    Jbig2 {
        /// Shared segments, when present.
        globals: Option<Vec<u8>>,
    },
}

/// Decodes `data`, producing at most `limit` bytes.
///
/// Damaged input still returns every byte decoded before the error. Fax and JBIG2 images come out
/// with one bit per pixel and each row padded to a whole byte; JBIG2 uses 0 for black, as PDF
/// requires. Use [`FilterReader`] for data too large to hold in memory.
///
/// # Examples
///
/// ```
/// use rupdf_codec::{Filter, decode};
///
/// let decoded = decode(b"87cURDZ~>", &Filter::Ascii85, 1024);
/// assert_eq!(decoded.data, b"Hello");
/// assert_eq!(decoded.error, None);
/// ```
#[must_use]
pub fn decode(data: &[u8], filter: &Filter, limit: usize) -> Decoded {
    match filter {
        Filter::CcittFax(params) => ccitt::decode(data, params, limit),
        Filter::Jbig2 { globals } => {
            let page = jbig2::decode_embedded(data, globals.as_deref(), limit);
            Decoded {
                data: page.data.iter().map(|byte| !byte).collect(),
                error: page.error,
            }
        }
        _ => stream::decode(data, filter, limit),
    }
}
