//! `MicroPDF417` (ISO/IEC 24728) -- gated behind [`BarcodeError::Unsupported`].

use crate::image::BitMatrix;
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
};

/// Gated `MicroPDF417` encoder.
pub(crate) fn encode(
    _payload: &[u8],
    _options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::MicroPdf417))
}

/// Gated `MicroPDF417` detector and decoder.
pub(crate) fn detect_and_decode(
    _matrix: &BitMatrix,
    _options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::MicroPdf417))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_pixmap, encode as encode_barcode};

    #[test]
    fn micro_pdf417_is_gated_behind_unsupported() {
        let enc = EncodeOptions::default();
        assert!(matches!(
            encode_barcode(BarcodeFormat::MicroPdf417, "MicroPDF417", &enc),
            Err(BarcodeError::Unsupported(BarcodeFormat::MicroPdf417))
        ));
        let pm = encode_barcode(BarcodeFormat::QrCode, "PROBE", &enc)
            .expect("qr")
            .to_pixmap(4)
            .expect("pixmap");
        let dec = DecodeOptions {
            formats: vec![BarcodeFormat::MicroPdf417],
            ..DecodeOptions::default()
        };
        assert!(matches!(
            decode_pixmap(&pm, &dec),
            Err(BarcodeError::Unsupported(BarcodeFormat::MicroPdf417))
        ));
    }
}
