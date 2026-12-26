//! Bidirectional cross-engine interoperability test suite verifying `rupdf-barcode`
//! against `rxing` (external third-party ISO/IEC barcode encoder and decoder).
//!
//! Exercises:
//! 1. `RuPDF` Encode -> `rxing` Decode across all 14 active ISO formats (`Pdf417` text/digits/binary,
//!    `QrCode`, `MicroQrCode`, `DataMatrix`, `Aztec`, `Code128`, `Code93`, `Code39`, `Codabar`,
//!    `Itf`, `Ean13`, `Ean8`, `UpcA`, `UpcE`).
//! 2. `rxing` Encode -> `RuPDF` Decode across all 13 `rxing::MultiFormatWriter` formats (`Pdf417`
//!    text/digits/mixed/Latin-1, `QrCode`, `DataMatrix`, `Aztec`, `Code128`, `Code93`, `Code39`,
//!    `Codabar`, `Itf`, `Ean13`, `Ean8`, `UpcA`, `UpcE`).

use std::collections::HashSet;

use rupdf_barcode::{
    AztecStyle, BarcodeFormat, DataMatrixShape, DecodeOptions, EccLevel, EncodeOptions,
    MaxiCodeMode, StackedMode, decode_pixmap, encode, encode_bytes,
};
use rupdf_color::ColorSpace;
use rupdf_core::IntRect;
use rupdf_render::{PixelFormat, Pixmap, Samples};
use rxing::common::HybridBinarizer;
use rxing::{
    BarcodeFormat as RxFormat, BinaryBitmap, DecodeHints, EncodeHints, Luma8LuminanceSource,
    MultiFormatReader, MultiFormatWriter, RGBLuminanceSource, Reader, Writer,
};

/// Decodes an 8-bit RGB [`Pixmap`] using `rxing::MultiFormatReader` + `RGBLuminanceSource`
/// (and `Luma8LuminanceSource` when rotation support is needed) with `HybridBinarizer`.
fn decode_with_rxing(pm: &Pixmap, expected_format: RxFormat) -> rxing::RXingResult {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    let rgb = match pm.samples() {
        Samples::Eight(bytes) => bytes,
        Samples::Sixteen(_) => panic!("expected 8-bit RGB pixmap"),
    };

    let mut argb = Vec::with_capacity(w * h);
    let mut luma = Vec::with_capacity(w * h);
    for px in rgb.as_chunks::<3>().0 {
        let r = u32::from(px[0]);
        let g = u32::from(px[1]);
        let b = u32::from(px[2]);
        argb.push(0xFF00_0000 | (r << 16) | (g << 8) | b);
        luma.push(((r + 2 * g + b) / 4) as u8);
    }

    let mut possible = HashSet::new();
    possible.insert(expected_format);
    let hints = DecodeHints {
        PossibleFormats: Some(possible.clone()),
        TryHarder: Some(true),
        ReturnCodabarStartEnd: Some(true),
        ..DecodeHints::default()
    };

    // Use Luma8LuminanceSource with TryHarder (supports 90-degree rotation views; rxing 0.9.4's
    // RGBLuminanceSource::rotate_counter_clockwise panics with `not implemented` under TryHarder),
    // falling back to upright RGBLuminanceSource without TryHarder if needed.
    let mut reader = MultiFormatReader::default();
    let luma_src =
        Luma8LuminanceSource::new(luma, pm.width(), pm.height()).expect("Luma8LuminanceSource");
    let mut luma_bmp = BinaryBitmap::new(HybridBinarizer::new(luma_src));
    if let Ok(res) = reader.decode_with_hints(&mut luma_bmp, &hints) {
        return res;
    }

    let upright_hints = DecodeHints {
        PossibleFormats: Some(possible),
        TryHarder: Some(false),
        ReturnCodabarStartEnd: Some(true),
        ..DecodeHints::default()
    };
    let rgb_src =
        RGBLuminanceSource::new_with_width_height_pixels(w, h, &argb).expect("RGBLuminanceSource");
    let mut rgb_bmp = BinaryBitmap::new(HybridBinarizer::new(rgb_src));
    reader
        .decode_with_hints(&mut rgb_bmp, &upright_hints)
        .unwrap_or_else(|e| panic!("rxing failed to decode {expected_format:?} ({w}x{h}): {e}"))
}

/// Converts an `rxing::common::BitMatrix` to an 8-bit RGB [`Pixmap`], upscaling each bit cell
/// by `scale` pixels and adding `pad_px` white quiet-zone pixels on all four sides.
fn rxing_bitmatrix_to_pixmap(bm: &rxing::common::BitMatrix, scale: u32, pad_px: u32) -> Pixmap {
    let bw = bm.getWidth();
    let bh = bm.getHeight();
    let pw = bw * scale + pad_px * 2;
    let ph = bh * scale + pad_px * 2;
    let mut rgb = vec![255_u8; (pw as usize) * (ph as usize) * 3];

    for by in 0..bh {
        for bx in 0..bw {
            if !bm.get(bx, by) {
                continue;
            }
            let x0 = pad_px + bx * scale;
            let y0 = pad_px + by * scale;
            for dy in 0..scale {
                let row_off = ((y0 + dy) as usize) * (pw as usize) * 3;
                for dx in 0..scale {
                    let idx = row_off + ((x0 + dx) as usize) * 3;
                    rgb[idx] = 0;
                    rgb[idx + 1] = 0;
                    rgb[idx + 2] = 0;
                }
            }
        }
    }

    Pixmap::from_samples(
        IntRect::new(0, 0, pw as i32, ph as i32),
        PixelFormat::new(ColorSpace::device_rgb()),
        (pw as usize) * 3,
        Samples::Eight(rgb),
    )
    .expect("pixmap from rxing BitMatrix")
}

fn assert_rupdf_to_rxing(
    rupdf_fmt: BarcodeFormat,
    rx_fmt: RxFormat,
    payload: &str,
    expected_text: &str,
    opts: &EncodeOptions,
) {
    let sym = encode(rupdf_fmt, payload, opts)
        .unwrap_or_else(|e| panic!("RuPDF encode({rupdf_fmt:?}, {payload:?}) failed: {e}"));
    let pm = sym.to_pixmap(5).expect("RuPDF to_pixmap");
    let rx_res = decode_with_rxing(&pm, rx_fmt);
    assert_eq!(
        *rx_res.getBarcodeFormat(),
        rx_fmt,
        "rxing format mismatch for {rupdf_fmt:?}"
    );
    assert_eq!(
        rx_res.getText(),
        expected_text,
        "rxing payload mismatch for {rupdf_fmt:?} ({payload:?})"
    );
}

fn assert_rxing_to_rupdf(
    rx_fmt: RxFormat,
    rupdf_fmt: BarcodeFormat,
    payload: &str,
    expected_text: &str,
    w: i32,
    h: i32,
    hints: &EncodeHints,
) {
    let writer = MultiFormatWriter;
    let bm = writer
        .encode_with_hints(payload, &rx_fmt, w, h, hints)
        .unwrap_or_else(|e| panic!("rxing encode({rx_fmt:?}, {payload:?}) failed: {e}"));
    let pm = rxing_bitmatrix_to_pixmap(&bm, 4, 32);

    // Verify targeted single-format decode.
    let mut dec = DecodeOptions::default();
    dec.formats = vec![rupdf_fmt];
    let found = decode_pixmap(&pm, &dec)
        .unwrap_or_else(|e| panic!("RuPDF decode({rupdf_fmt:?}) error: {e}"));
    assert!(
        !found.is_empty(),
        "RuPDF failed to decode rxing-generated {rx_fmt:?} for payload {payload:?}"
    );
    assert_eq!(found[0].format, rupdf_fmt);
    assert_eq!(
        found[0].text, expected_text,
        "RuPDF decoded text mismatch on rxing {rx_fmt:?} ({payload:?})"
    );
}

#[test]
fn rupdf_encode_to_rxing_decode_pdf417_text_digits_and_binary() {
    let default = EncodeOptions::default();

    // 1. Text compaction across Alpha, Lower, Mixed, and Punctuation sub-modes.
    for text in [
        "HELLO ISO 15438 PDF417",
        "RuPDF -> rxing: PDF417 Interop #2026! (OK)",
        "MixedCase 12345 & Symbols: [alpha/beta] = 99.5%",
        "Line1\nLine2\tTabbed: 'quoted' {braces}",
    ] {
        assert_rupdf_to_rxing(
            BarcodeFormat::Pdf417,
            RxFormat::PDF_417,
            text,
            text,
            &default,
        );
    }

    // 2. Numeric compaction (>= 13 digits, single and multi-44-digit chunks).
    for digits in [
        "01234567890123456789",
        "000213298174000987654321012345678901234567890123456789",
    ] {
        assert_rupdf_to_rxing(
            BarcodeFormat::Pdf417,
            RxFormat::PDF_417,
            digits,
            digits,
            &default,
        );
    }

    // 3. Binary byte compaction (BAR-07: exercising both 924 mod-6 and 901 non-mod-6 including 5 & 11 bytes).
    for len in [1_usize, 4, 5, 6, 7, 11, 12, 17, 18, 23] {
        let raw: Vec<u8> = (0..len).map(|i| ((i * 29 + 0x81) & 0xFF) as u8).collect();
        let sym = encode_bytes(BarcodeFormat::Pdf417, &raw, &default)
            .unwrap_or_else(|e| panic!("RuPDF PDF417 binary encode len={len} failed: {e}"));
        let pm = sym.to_pixmap(5).expect("PDF417 binary pixmap");
        let rx_res = decode_with_rxing(&pm, RxFormat::PDF_417);
        // Without an ECI, ISO/IEC 15438 interprets byte-compacted data as ISO-8859-1 1:1 codepoints.
        let rx_bytes: Vec<u8> = rx_res.getText().chars().map(|c| c as u8).collect();
        assert_eq!(
            rx_bytes,
            raw,
            "rxing binary mismatch on RuPDF PDF417 at len={len} (len % 6 = {})",
            len % 6
        );
    }

    // 4. UTF-8 ECI (ECI 26) + multi-ECC levels & explicit column counts.
    let mut eci_opts = EncodeOptions::default();
    eci_opts.eci = Some(26);
    eci_opts.ecc = EccLevel::Level(4);
    eci_opts.pdf417_columns = Some(5);
    assert_rupdf_to_rxing(
        BarcodeFormat::Pdf417,
        RxFormat::PDF_417,
        "Caf\u{00e9} PDF417 \u{00df}",
        "Caf\u{00e9} PDF417 \u{00df}",
        &eci_opts,
    );
}

#[test]
fn rupdf_encode_to_rxing_decode_all_other_active_2d_and_1d_formats() {
    let default = EncodeOptions::default();

    // 2D Matrix formats: QR, MicroQR, DataMatrix (square + rectangular), Aztec (compact + full-range).
    assert_rupdf_to_rxing(
        BarcodeFormat::QrCode,
        RxFormat::QR_CODE,
        "https://rupdf.example/interop?q=rxing&ok=1",
        "https://rupdf.example/interop?q=rxing&ok=1",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::MicroQrCode,
        RxFormat::MICRO_QR_CODE,
        "MQR2026",
        "MQR2026",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::DataMatrix,
        RxFormat::DATA_MATRIX,
        "DataMatrix ISO-16022 ECC200!",
        "DataMatrix ISO-16022 ECC200!",
        &default,
    );
    let mut dm_rect = EncodeOptions::default();
    dm_rect.data_matrix_shape = DataMatrixShape::Rectangular;
    assert_rupdf_to_rxing(
        BarcodeFormat::DataMatrix,
        RxFormat::DATA_MATRIX,
        "RECT-DM-16022",
        "RECT-DM-16022",
        &dm_rect,
    );

    assert_rupdf_to_rxing(
        BarcodeFormat::Aztec,
        RxFormat::AZTEC,
        "Aztec Compact 24778!",
        "Aztec Compact 24778!",
        &default,
    );
    let mut az_full = EncodeOptions::default();
    az_full.aztec_style = AztecStyle::FullRange;
    assert_rupdf_to_rxing(
        BarcodeFormat::Aztec,
        RxFormat::AZTEC,
        "Aztec Full-Range Symbol Interoperability Verification 0123456789",
        "Aztec Full-Range Symbol Interoperability Verification 0123456789",
        &az_full,
    );

    // 1D Linear formats: Code128, Code93, Code39, Codabar, ITF, EAN-13, EAN-8, UPC-A, UPC-E.
    assert_rupdf_to_rxing(
        BarcodeFormat::Code128,
        RxFormat::CODE_128,
        "RuPDF-128-99887766",
        "RuPDF-128-99887766",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::Code93,
        RxFormat::CODE_93,
        "CODE93-ISO-OK",
        "CODE93-ISO-OK",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::Code39,
        RxFormat::CODE_39,
        "RUPDF-CODE39",
        "RUPDF-CODE39",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::Codabar,
        RxFormat::CODABAR,
        "A40156-99$B",
        "A40156-99$B",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::Itf,
        RxFormat::ITF,
        "15400141288763",
        "15400141288763",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::Ean13,
        RxFormat::EAN_13,
        "5901234123457",
        "5901234123457",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::Ean8,
        RxFormat::EAN_8,
        "96385074",
        "96385074",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::UpcA,
        RxFormat::UPC_A,
        "036000291452",
        "036000291452",
        &default,
    );
    assert_rupdf_to_rxing(
        BarcodeFormat::UpcE,
        RxFormat::UPC_E,
        "04252614",
        "04252614",
        &default,
    );
}

#[test]
fn bidirectional_stress_modes_multiregion_and_multiformat_autodetect() {
    let default = EncodeOptions::default();
    let no_hints = EncodeHints::default();

    // 1. MicroQR M1 (numeric), M2 (alphanumeric), M3 (half-codeword byte/alnum), M4 (byte) -> rxing.
    for payload in ["12345", "M2AB12", "M3-84BIT", "MicroQR-M4-OK"] {
        assert_rupdf_to_rxing(
            BarcodeFormat::MicroQrCode,
            RxFormat::MICRO_QR_CODE,
            payload,
            payload,
            &default,
        );
    }

    // 2. Multi-block QR (Version >= 6 with alignment patterns) + all 4 ECC levels in both directions.
    let long_qr = "https://rupdf.example/verify/iso-18004-multi-block-qr-code-payload-with-alignment-patterns-0123456789-ABCDEF";
    for ecc in [
        EccLevel::Low,
        EccLevel::Medium,
        EccLevel::Quartile,
        EccLevel::High,
    ] {
        let mut opts = EncodeOptions::default();
        opts.ecc = ecc;
        assert_rupdf_to_rxing(
            BarcodeFormat::QrCode,
            RxFormat::QR_CODE,
            long_qr,
            long_qr,
            &opts,
        );
    }
    assert_rxing_to_rupdf(
        RxFormat::QR_CODE,
        BarcodeFormat::QrCode,
        long_qr,
        long_qr,
        0,
        0,
        &no_hints,
    );

    // 3. DataMatrix C40, Text, X12, EDIFACT, ASCII, and multi-region (32x32+) in both directions.
    let dm_cases = [
        "123456",
        "UPPERCASE C40 MODE 1234567890 TEST DATA",
        "lowercase text mode 1234567890 test data",
        "ABC123*DEF456*GHI789",
        "EDIFACT TEST PAYLOAD WITH PUNCTUATION?! ()-./ 0123456789",
        "Multi-region DataMatrix ECC200 32x32+ symbol verification across 4 quadrants 0123456789!",
    ];
    for payload in dm_cases {
        assert_rupdf_to_rxing(
            BarcodeFormat::DataMatrix,
            RxFormat::DATA_MATRIX,
            payload,
            payload,
            &default,
        );
        assert_rxing_to_rupdf(
            RxFormat::DATA_MATRIX,
            BarcodeFormat::DataMatrix,
            payload,
            payload,
            0,
            0,
            &no_hints,
        );
    }

    // 4. Aztec large multi-layer Full-Range (crossing +/-16 reference grid lines) in both directions.
    let large_aztec = "ISO/IEC 24778 Full-Range Multi-Layer Aztec Symbol Crossing Reference Grid Lines (+/-16) 0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ abcdefghijklmnopqrstuvwxyz [ok]!";
    assert_rupdf_to_rxing(
        BarcodeFormat::Aztec,
        RxFormat::AZTEC,
        large_aztec,
        large_aztec,
        &default,
    );
    assert_rxing_to_rupdf(
        RxFormat::AZTEC,
        BarcodeFormat::Aztec,
        large_aztec,
        large_aztec,
        0,
        0,
        &no_hints,
    );

    // 5. Large PDF417 across ECC levels 0..=5 in both directions.
    let large_pdf417 = "ISO/IEC 15438 Large Multi-Row Multi-Column PDF417 Interoperability Check: 01234567890123456789 & Punctuation (!@#$%^&*)";
    for lvl in 0..=5_u8 {
        let mut opts = EncodeOptions::default();
        opts.ecc = EccLevel::Level(lvl);
        assert_rupdf_to_rxing(
            BarcodeFormat::Pdf417,
            RxFormat::PDF_417,
            large_pdf417,
            large_pdf417,
            &opts,
        );
    }
    assert_rxing_to_rupdf(
        RxFormat::PDF_417,
        BarcodeFormat::Pdf417,
        large_pdf417,
        large_pdf417,
        0,
        0,
        &no_hints,
    );

    // 6. Code 128 Set A (control chars), Set B, Set C (pure even digits), and Code 93 lowercaseshifts.
    for payload in [
        "00112233445566778899",
        "CTRL\r\nTAB\t128",
        "Mix-12345678-End",
    ] {
        assert_rupdf_to_rxing(
            BarcodeFormat::Code128,
            RxFormat::CODE_128,
            payload,
            payload,
            &default,
        );
        assert_rxing_to_rupdf(
            RxFormat::CODE_128,
            BarcodeFormat::Code128,
            payload,
            payload,
            0,
            24,
            &no_hints,
        );
    }
    assert_rupdf_to_rxing(
        BarcodeFormat::Code93,
        RxFormat::CODE_93,
        "Code93/Full+ASCII!",
        "Code93/Full+ASCII!",
        &default,
    );
    assert_rxing_to_rupdf(
        RxFormat::CODE_93,
        BarcodeFormat::Code93,
        "Code93/Full+ASCII!",
        "Code93/Full+ASCII!",
        0,
        24,
        &no_hints,
    );

    // 7. Unfiltered multi-format DecodeOptions::default() (empty formats) auto-detects rxing symbols
    //    without false matches from any gated format.
    let writer = MultiFormatWriter;
    for (rx_fmt, rupdf_fmt, payload, h) in [
        (
            RxFormat::PDF_417,
            BarcodeFormat::Pdf417,
            "AUTODETECT-PDF417",
            0,
        ),
        (RxFormat::QR_CODE, BarcodeFormat::QrCode, "AUTODETECT-QR", 0),
        (
            RxFormat::DATA_MATRIX,
            BarcodeFormat::DataMatrix,
            "AUTODETECT-DM",
            0,
        ),
        (RxFormat::AZTEC, BarcodeFormat::Aztec, "AUTODETECT-AZTEC", 0),
        (
            RxFormat::CODE_128,
            BarcodeFormat::Code128,
            "AUTODETECT-128",
            24,
        ),
        (RxFormat::EAN_13, BarcodeFormat::Ean13, "4006381333931", 24),
    ] {
        let bm = writer
            .encode(payload, &rx_fmt, 0, h)
            .expect("rxing multi-format encode");
        let pm = rxing_bitmatrix_to_pixmap(&bm, 4, 32);
        let found = decode_pixmap(&pm, &DecodeOptions::default()).expect("multi-format decode");
        assert!(
            found
                .iter()
                .any(|d| d.format == rupdf_fmt && d.text == payload),
            "multi-format auto-detect missed {rupdf_fmt:?} ({payload:?}), got {found:?}"
        );
    }
}

#[test]
fn rxing_encode_to_rupdf_decode_all_supported_formats() {
    let no_hints = EncodeHints::default();

    // 1. PDF417 generated by rxing (text, digits, mixed compaction, SHIFT_TO_BYTE 913, and BYTE mode).
    for payload in [
        "Hello from rxing PDF417 -> RuPDF!",
        "901234567890123456789012345",
        "Order #0001234567890123456 shipped: [OK]",
        "hellos\u{00e9}world",
        "Caf\u{00e9}\u{00df}\u{00ff}12345",
    ] {
        assert_rxing_to_rupdf(
            RxFormat::PDF_417,
            BarcodeFormat::Pdf417,
            payload,
            payload,
            0,
            0,
            &no_hints,
        );
    }

    // Force rxing PDF417 BYTE compaction (Compaction::BYTE = 2) for lengths 5, 6, and 11 (BAR-07 external verification).
    let byte_hints = EncodeHints {
        Pdf417Compaction: Some(String::from("2")),
        ..EncodeHints::default()
    };
    for payload in ["5BYTE", "6BYTES", "11BYTES_RAW"] {
        assert_rxing_to_rupdf(
            RxFormat::PDF_417,
            BarcodeFormat::Pdf417,
            payload,
            payload,
            0,
            0,
            &byte_hints,
        );
    }

    // 2. 2D Matrix formats generated by rxing: QR, DataMatrix, Aztec.
    assert_rxing_to_rupdf(
        RxFormat::QR_CODE,
        BarcodeFormat::QrCode,
        "https://rxing.example/to-rupdf?v=2026",
        "https://rxing.example/to-rupdf?v=2026",
        0,
        0,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::DATA_MATRIX,
        BarcodeFormat::DataMatrix,
        "rxing DataMatrix ECC200 -> RuPDF 12345!",
        "rxing DataMatrix ECC200 -> RuPDF 12345!",
        0,
        0,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::AZTEC,
        BarcodeFormat::Aztec,
        "rxing Aztec 24778 -> RuPDF!",
        "rxing Aztec 24778 -> RuPDF!",
        0,
        0,
        &no_hints,
    );

    // 3. 1D Linear formats generated by rxing: Code128, Code93, Code39, Codabar, ITF, EAN-13, EAN-8, UPC-A, UPC-E.
    assert_rxing_to_rupdf(
        RxFormat::CODE_128,
        BarcodeFormat::Code128,
        "rxing-Code128-987654",
        "rxing-Code128-987654",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::CODE_93,
        BarcodeFormat::Code93,
        "RXING-CODE93",
        "RXING-CODE93",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::CODE_39,
        BarcodeFormat::Code39,
        "RXING-39",
        "RXING-39",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::CODABAR,
        BarcodeFormat::Codabar,
        "A98765-43B",
        "A98765-43B",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::ITF,
        BarcodeFormat::Itf,
        "00123456789012",
        "00123456789012",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::EAN_13,
        BarcodeFormat::Ean13,
        "4006381333931",
        "4006381333931",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::EAN_8,
        BarcodeFormat::Ean8,
        "96385074",
        "96385074",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::UPC_A,
        BarcodeFormat::UpcA,
        "036000291452",
        "036000291452",
        0,
        24,
        &no_hints,
    );
    assert_rxing_to_rupdf(
        RxFormat::UPC_E,
        BarcodeFormat::UpcE,
        "04252614",
        "04252614",
        0,
        24,
        &no_hints,
    );
}

#[test]
fn rupdf_and_rxing_interop_for_databar_rmqr_maxicode_dxfilmedge_and_dm144() {
    let default = EncodeOptions::default();

    // 1. BAR-06: GS1 DataBar Omnidirectional (RuPDF -> rxing RSS_14, and rxing vector -> RuPDF).
    for gtin in ["00012345678905", "09501101530003", "24012345678905"] {
        assert_rupdf_to_rxing(
            BarcodeFormat::DataBar,
            RxFormat::RSS_14,
            gtin,
            gtin,
            &default,
        );
    }

    // GS1 DataBar Expanded single-row and stacked (RuPDF -> rxing RSS_EXPANDED).
    for expanded in [
        "(01)09501101530003(10)ABC123",
        "(01)00012345678905(17)261231(10)LOT99",
        "(10)BATCH-2026",
    ] {
        assert_rupdf_to_rxing(
            BarcodeFormat::DataBarExpanded,
            RxFormat::RSS_EXPANDED,
            expanded,
            expanded,
            &default,
        );
    }
    let mut stacked_exp = EncodeOptions::default();
    stacked_exp.stacked = StackedMode::Stacked;
    assert_rupdf_to_rxing(
        BarcodeFormat::DataBarExpanded,
        RxFormat::RSS_EXPANDED,
        "(01)09501101530003(17)261231(10)STACKED7",
        "(01)09501101530003(17)261231(10)STACKED7",
        &stacked_exp,
    );

    // GS1 DataBar Limited (ISO/IEC 24724 Clause 5.3 + Mod-89 check character round-trip).
    let mut lim_opts = DecodeOptions::default();
    lim_opts.formats = vec![BarcodeFormat::DataBarLimited];
    for lim_gtin in ["00012345678905", "15012345678907"] {
        let lim_sym =
            encode(BarcodeFormat::DataBarLimited, lim_gtin, &default).expect("encode limited");
        assert_eq!(lim_sym.width(), 79);
        let lim_pm = lim_sym.to_pixmap(5).expect("limited pixmap");
        let lim_dec = decode_pixmap(&lim_pm, &lim_opts).expect("decode limited");
        assert_eq!(lim_dec[0].text, lim_gtin);
    }

    // 2. BAR-05: Rectangular Micro QR (ISO/IEC 23941) Levels M and H -> rxing RECTANGULAR_MICRO_QR_CODE.
    for (payload, ecc) in [
        ("01234567890123456789", EccLevel::Medium),
        ("RMQR-ISO-23941-INTEROP", EccLevel::High),
        ("https://rupdf.example/rmqr/23941?ok=true", EccLevel::Medium),
    ] {
        let mut opts = EncodeOptions::default();
        opts.ecc = ecc;
        assert_rupdf_to_rxing(
            BarcodeFormat::RmQrCode,
            RxFormat::RECTANGULAR_MICRO_QR_CODE,
            payload,
            payload,
            &opts,
        );
    }

    // Also verify rxing ISO 23941 rMQR BitMatrix test vector -> RuPDF decode.
    let rmqr_bm = rxing::common::BitMatrix::parse_strings(
        "XXXXXXX X X X X X X XXX X X X X X X X X XXX\n\
         X     X  X XXX  XXXXX XXX      X X XX   X X\n\
         X XXX X X XXX X X X XXXX XXXX X  X XXXXXXXX\n\
         X XXX X  XX    XXXXX   XXXXXX   X X   X   X\n\
         X XXX X   XX  XXX   XXXXXXX  X X  XX  X X X\n\
         X     X XXXXX XXX XXX XXXXX    XXXXXX X   X\n\
         XXXXXXX X X X X X X XXX X X X X X X X XXXXX\n",
        "X",
        " ",
    )
    .expect("parse rMQR vector");
    let rmqr_pm = rxing_bitmatrix_to_pixmap(&rmqr_bm, 4, 16);
    let mut rmqr_opts = DecodeOptions::default();
    rmqr_opts.formats = vec![BarcodeFormat::RmQrCode];
    let rmqr_got = decode_pixmap(&rmqr_pm, &rmqr_opts).expect("RuPDF decode rMQR vector");
    assert_eq!(rmqr_got[0].text, "ABCDEFG");

    // 3. BAR-04: MaxiCode Modes 2, 3, 4, and 5 (RuPDF -> rxing MAXICODE).
    for (mode, payload) in [
        (
            MaxiCodeMode::Mode2,
            "[)>\x1E01\x1D96152382802\x1D840\x1D001\x1D1Z00004951\x1DUPSN\x1D06X610",
        ),
        (
            MaxiCodeMode::Mode3,
            "AB12CD\x1D826\x1D002\x1DINTL-PARCEL-2026",
        ),
        (MaxiCodeMode::Mode4, "MaxiCode Mode 4 -> rxing 0123456789!"),
        (MaxiCodeMode::Mode5, "MaxiCode Mode 5 Full-ECC OK"),
    ] {
        let mut opts = EncodeOptions::default();
        opts.maxicode_mode = mode;
        let sym = encode(BarcodeFormat::MaxiCode, payload, &opts).expect("encode maxicode");
        let pm = sym.to_pixmap(8).expect("maxicode pixmap");
        let rx_res = decode_with_rxing(&pm, RxFormat::MAXICODE);
        assert_eq!(*rx_res.getBarcodeFormat(), RxFormat::MAXICODE);
        assert_eq!(rx_res.getText(), payload, "MaxiCode {mode:?} mismatch");
    }

    // 4. BAR-14: SMPTE 254M DX Film Edge (RuPDF -> rxing DXFilmEdge).
    for dx in ["115-10/11A", "64-3/0", "127-15"] {
        assert_rupdf_to_rxing(
            BarcodeFormat::DxFilmEdge,
            RxFormat::DXFilmEdge,
            dx,
            dx,
            &default,
        );
    }

    // 5. BAR-17: Data Matrix 144x144 10-block (8x156 + 2x155) bidirectional RuPDF <-> rxing.
    let dm144_payload: String = (0..1400).map(|i| (b'A' + (i % 26) as u8) as char).collect();
    assert_rupdf_to_rxing(
        BarcodeFormat::DataMatrix,
        RxFormat::DATA_MATRIX,
        &dm144_payload,
        &dm144_payload,
        &default,
    );
    assert_rxing_to_rupdf(
        RxFormat::DATA_MATRIX,
        BarcodeFormat::DataMatrix,
        &dm144_payload,
        &dm144_payload,
        0,
        0,
        &EncodeHints::default(),
    );
}
