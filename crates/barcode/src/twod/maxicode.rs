//! `MaxiCode` (ISO/IEC 16023) -- gated behind [`BarcodeError::Unsupported`].

use crate::image::BitMatrix;
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
};

/// Gated `MaxiCode` encoder.
pub(crate) fn encode(
    _payload: &[u8],
    _options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::MaxiCode))
}

/// Gated `MaxiCode` detector and decoder.
pub(crate) fn detect_and_decode(
    _matrix: &BitMatrix,
    _options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::MaxiCode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MaxiCodeMode, decode_pixmap, encode as encode_barcode};

    #[test]
    fn maxicode_modes_are_gated_behind_unsupported() {
        for mode in [
            MaxiCodeMode::Mode2,
            MaxiCodeMode::Mode3,
            MaxiCodeMode::Mode4,
            MaxiCodeMode::Mode5,
            MaxiCodeMode::Mode6,
        ] {
            let enc = EncodeOptions {
                maxicode_mode: mode,
                ..EncodeOptions::default()
            };
            assert!(matches!(
                encode_barcode(BarcodeFormat::MaxiCode, "MAXICODE", &enc),
                Err(BarcodeError::Unsupported(BarcodeFormat::MaxiCode))
            ));
        }
        let pm = encode_barcode(BarcodeFormat::QrCode, "PROBE", &EncodeOptions::default())
            .expect("qr")
            .to_pixmap(4)
            .expect("pixmap");
        let dec = DecodeOptions {
            formats: vec![BarcodeFormat::MaxiCode],
            ..DecodeOptions::default()
        };
        assert!(matches!(
            decode_pixmap(&pm, &dec),
            Err(BarcodeError::Unsupported(BarcodeFormat::MaxiCode))
        ));
    }
}
