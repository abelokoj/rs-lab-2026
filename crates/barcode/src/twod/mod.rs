//! 2D matrix and stacked barcode encoding and decoding dispatcher.

pub(crate) mod aztec;
pub(crate) mod datamatrix;
pub(crate) mod maxicode;
pub(crate) mod micro_pdf417;
pub(crate) mod micro_qr;
pub(crate) mod pdf417;
pub(crate) mod qr;
pub(crate) mod rmqr;

use crate::image::BitMatrix;
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
};

/// Dispatches 2D encoding for all 8 matrix and stacked symbologies.
pub(crate) fn encode_2d(
    format: BarcodeFormat,
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    match format {
        BarcodeFormat::QrCode => qr::encode(payload, options),
        BarcodeFormat::MicroQrCode => micro_qr::encode(payload, options),
        BarcodeFormat::RmQrCode => rmqr::encode(payload, options),
        BarcodeFormat::DataMatrix => datamatrix::encode(payload, options),
        BarcodeFormat::Aztec => aztec::encode(payload, options),
        BarcodeFormat::Pdf417 => pdf417::encode(payload, options),
        BarcodeFormat::MicroPdf417 => micro_pdf417::encode(payload, options),
        BarcodeFormat::MaxiCode => maxicode::encode(payload, options),
        _ => Err(BarcodeError::InvalidOptions(format!(
            "{} is not a 2D symbology",
            format.canonical_name()
        ))),
    }
}

/// Runs enabled 2D detectors on an upright binary image.
pub(crate) fn decode_matrix_2d(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    let mut results = Vec::new();
    let push_capped = |out: &mut Vec<DecodedBarcode>, batch: Vec<DecodedBarcode>| {
        for item in batch {
            if out.len() >= options.max_results {
                break;
            }
            out.push(item);
        }
    };

    if options.allows(BarcodeFormat::QrCode) {
        push_capped(&mut results, qr::detect_and_decode(matrix, options)?);
    }
    if options.allows(BarcodeFormat::MicroQrCode) && results.len() < options.max_results {
        push_capped(&mut results, micro_qr::detect_and_decode(matrix, options)?);
    }
    if options.allows(BarcodeFormat::RmQrCode) && results.len() < options.max_results {
        push_capped(&mut results, rmqr::detect_and_decode(matrix, options)?);
    }
    if options.allows(BarcodeFormat::Aztec) && results.len() < options.max_results {
        push_capped(&mut results, aztec::detect_and_decode(matrix, options)?);
    }
    if options.allows(BarcodeFormat::DataMatrix) && results.len() < options.max_results {
        push_capped(
            &mut results,
            datamatrix::detect_and_decode(matrix, options)?,
        );
    }
    if options.allows(BarcodeFormat::MaxiCode) && results.len() < options.max_results {
        push_capped(&mut results, maxicode::detect_and_decode(matrix, options)?);
    }
    if options.allows(BarcodeFormat::Pdf417) && results.len() < options.max_results {
        push_capped(&mut results, pdf417::detect_and_decode(matrix, options)?);
    }
    if options.allows(BarcodeFormat::MicroPdf417) && results.len() < options.max_results {
        push_capped(
            &mut results,
            micro_pdf417::detect_and_decode(matrix, options)?,
        );
    }
    Ok(results)
}
