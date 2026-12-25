//! Decoded barcode results and orientation metadata.

use rupdf_core::Quad;

use crate::{BarcodeFormat, EccLevel};

/// Detected orientation of a decoded barcode relative to the input image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SymbolOrientation {
    /// Upright (0° clockwise).
    #[default]
    Deg0,
    /// Rotated 90° clockwise.
    Deg90,
    /// Upside down (180°).
    Deg180,
    /// Rotated 270° clockwise (90° counter-clockwise).
    Deg270,
    /// Arbitrary angle in degrees clockwise (`0..360`).
    Angle(i16),
}

impl SymbolOrientation {
    /// Returns the clockwise orientation angle in degrees (`0.0..360.0`).
    #[must_use]
    pub fn degrees(self) -> f32 {
        match self {
            Self::Deg0 => 0.0,
            Self::Deg90 => 90.0,
            Self::Deg180 => 180.0,
            Self::Deg270 => 270.0,
            Self::Angle(deg) => f32::from(deg.rem_euclid(360)),
        }
    }

    /// Composes two cardinal or arbitrary orientations.
    #[must_use]
    pub fn combine(self, extra: Self) -> Self {
        let sum = ((self.degrees() + extra.degrees()).round() as i32).rem_euclid(360);
        match sum {
            0 => Self::Deg0,
            90 => Self::Deg90,
            180 => Self::Deg180,
            270 => Self::Deg270,
            other => Self::Angle(other as i16),
        }
    }
}

/// A barcode detected and decoded from a pixmap, image, or document page.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedBarcode {
    /// Symbology that produced this result.
    pub format: BarcodeFormat,
    /// Decoded payload as UTF-8 text.
    pub text: String,
    /// Raw decoded payload bytes.
    pub raw_bytes: Vec<u8>,
    /// Four-corner location in pixel space (`decode_pixmap`/`decode_image`) or page space (`decode_page`).
    pub quad: Quad,
    /// Clockwise orientation of the symbol in the source image.
    pub orientation: SymbolOrientation,
    /// Error correction level reported by the symbol, if applicable.
    pub ecc_level: Option<EccLevel>,
    /// Symbology version or geometry tag (e.g., `"V2"`, `"M3"`, `"R11x43"`, `"16x16"`).
    pub version: Option<String>,
    /// Extended Channel Interpretation (ECI) designator, if present.
    pub eci: Option<u32>,
    /// Decoded 2-digit or 5-digit add-on supplement (`Ean13` / `UpcA`), if present.
    pub addon: Option<String>,
    /// Number of symbol codewords repaired by error correction.
    pub errors_corrected: usize,
}
