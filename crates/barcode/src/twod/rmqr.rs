//! Rectangular Micro QR Code (`rMQR`, ISO/IEC 23941) -- gated behind [`BarcodeError::Unsupported`].

use crate::image::BitMatrix;
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
};

/// Gated `rMQR` encoder.
pub(crate) fn encode(
    _payload: &[u8],
    _options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::RmQrCode))
}

/// Gated `rMQR` detector and decoder.
pub(crate) fn detect_and_decode(
    _matrix: &BitMatrix,
    _options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    Err(BarcodeError::unsupported(BarcodeFormat::RmQrCode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_pixmap, encode as encode_barcode};

    #[test]
    fn rmqr_is_gated_behind_unsupported() {
        let enc = EncodeOptions::default();
        assert!(matches!(
            encode_barcode(BarcodeFormat::RmQrCode, "RMQR-TEST", &enc),
            Err(BarcodeError::Unsupported(BarcodeFormat::RmQrCode))
        ));
        let pm = encode_barcode(BarcodeFormat::QrCode, "PROBE", &enc)
            .expect("qr")
            .to_pixmap(4)
            .expect("pixmap");
        let dec = DecodeOptions {
            formats: vec![BarcodeFormat::RmQrCode],
            ..DecodeOptions::default()
        };
        assert!(matches!(
            decode_pixmap(&pm, &dec),
            Err(BarcodeError::Unsupported(BarcodeFormat::RmQrCode))
        ));
    }
}
