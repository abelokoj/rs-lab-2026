//! End-to-end round-trip, rotation, noise/damage recovery, and multi-barcode page tests
//! for `rupdf-barcode` across all 21 active ISO/IEC and SMPTE formats.

use rupdf_barcode::{
    AsciiMode, AztecStyle, BarcodeColor, BarcodeError, BarcodeFormat, ChecksumMode,
    DataMatrixShape, DecodeOptions, EccLevel, EncodeOptions, Gs1Mode, HriMode, MaxiCodeMode,
    RotationMode, ScanEffort, StackedMode, decode_image, decode_page, decode_pixmap, encode,
    encode_bytes,
};
use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::{CancelToken, IntRect, Limits, Rect};
use rupdf_display::{DisplayList, ReplayOptions};
use rupdf_render::{PixelFormat, Pixmap, Samples};

/// Rotates an 8-bit RGB [`Pixmap`] clockwise by 90, 180, or 270 degrees.
fn rotate_rgb_pixmap(pm: &Pixmap, quarter_turns_cw: u8) -> Pixmap {
    let w = pm.width();
    let h = pm.height();
    let src = match pm.samples() {
        Samples::Eight(bytes) => bytes,
        Samples::Sixteen(_) => panic!("expected 8-bit RGB pixmap"),
    };
    let (nw, nh) = if quarter_turns_cw % 2 == 1 {
        (h, w)
    } else {
        (w, h)
    };
    let mut dst = vec![255_u8; (nw as usize) * (nh as usize) * 3];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match quarter_turns_cw % 4 {
                0 => (x, y),
                1 => (h - 1 - y, x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (y, w - 1 - x),
            };
            let s = ((y as usize) * (w as usize) + (x as usize)) * 3;
            let d = ((ny as usize) * (nw as usize) + (nx as usize)) * 3;
            dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
        }
    }
    Pixmap::from_samples(
        IntRect::new(0, 0, nw as i32, nh as i32),
        PixelFormat::new(ColorSpace::device_rgb()),
        (nw as usize) * 3,
        Samples::Eight(dst),
    )
    .expect("rotated pixmap must construct")
}

/// Applies a solid white occlusion patch (simulating physical damage/smudge) to an 8-bit RGB pixmap.
fn corrupt_patch(pm: &Pixmap, x0: u32, y0: u32, w_patch: u32, h_patch: u32) -> Pixmap {
    let w = pm.width();
    let h = pm.height();
    let mut buf = match pm.samples() {
        Samples::Eight(bytes) => bytes.clone(),
        Samples::Sixteen(_) => panic!("expected 8-bit RGB pixmap"),
    };
    for y in y0..(y0 + h_patch).min(h) {
        for x in x0..(x0 + w_patch).min(w) {
            let idx = ((y as usize) * (w as usize) + (x as usize)) * 3;
            buf[idx] = 255;
            buf[idx + 1] = 255;
            buf[idx + 2] = 255;
        }
    }
    Pixmap::from_samples(
        IntRect::new(0, 0, w as i32, h as i32),
        PixelFormat::new(ColorSpace::device_rgb()),
        (w as usize) * 3,
        Samples::Eight(buf),
    )
    .expect("damaged pixmap must construct")
}

/// Helper for a single format encode -> pixmap -> decode round trip.
fn assert_roundtrip(format: BarcodeFormat, input: &str, expected: &str, enc: &EncodeOptions) {
    let sym = encode(format, input, enc).expect("encode must succeed");
    assert_eq!(sym.format(), format);
    let pm = sym.to_pixmap(4).expect("to_pixmap must succeed");
    let mut dec = DecodeOptions::default();
    dec.formats = vec![format];
    dec.ascii = enc.ascii;
    dec.verify_code39_checksum = enc.checksum;
    let found = decode_pixmap(&pm, &dec).expect("decode_pixmap must succeed");
    assert!(
        !found.is_empty(),
        "expected decoded {format:?} for payload {input:?}"
    );
    assert_eq!(found[0].format, format, "format mismatch for {input:?}");
    assert_eq!(
        found[0].text, expected,
        "payload mismatch for {format:?} input {input:?}"
    );
    assert!(found[0].quad.is_valid() && !found[0].quad.is_empty());
}

#[test]
fn roundtrip_all_21_active_iso_and_smpte_formats() {
    assert_eq!(BarcodeFormat::ALL.len(), 21);
    assert_eq!(BarcodeFormat::SUPPORTED.len(), 21);
    for fmt in BarcodeFormat::ALL {
        assert!(fmt.is_supported(), "{fmt:?} must be supported");
    }

    let default = EncodeOptions::default();

    // 1-13: All 13 active 1D linear symbologies (ISO/IEC + GS1 DataBar + SMPTE 254M DX Film Edge).
    assert_roundtrip(
        BarcodeFormat::Codabar,
        "A12345-67$B",
        "A12345-67$B",
        &default,
    );
    assert_roundtrip(BarcodeFormat::Code39, "RUPDF-39", "RUPDF-39", &default);
    assert_roundtrip(
        BarcodeFormat::Code93,
        "CODE93-TEST",
        "CODE93-TEST",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::Code128,
        "RuPDF-128-9876543210",
        "RuPDF-128-9876543210",
        &default,
    );
    assert_roundtrip(BarcodeFormat::Ean8, "96385074", "96385074", &default);
    assert_roundtrip(
        BarcodeFormat::Ean13,
        "4006381333931",
        "4006381333931",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::Itf,
        "00012345678905",
        "00012345678905",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::UpcA,
        "036000291452",
        "036000291452",
        &default,
    );
    assert_roundtrip(BarcodeFormat::UpcE, "01234565", "01234565", &default);
    assert_roundtrip(
        BarcodeFormat::DataBar,
        "00012345678905",
        "00012345678905",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::DataBarLimited,
        "15012345678907",
        "15012345678907",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::DataBarExpanded,
        "(01)09501101530003(10)AB123",
        "(01)09501101530003(10)AB123",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::DxFilmEdge,
        "115-10/11A",
        "115-10/11A",
        &default,
    );

    // 14-21: All 8 active 2D matrix & stacked symbologies.
    assert_roundtrip(
        BarcodeFormat::Aztec,
        "Aztec-RuPDF-2026!",
        "Aztec-RuPDF-2026!",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::DataMatrix,
        "DataMatrix ECC200 123456",
        "DataMatrix ECC200 123456",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::Pdf417,
        "PDF417 Stacked Symbology 12345",
        "PDF417 Stacked Symbology 12345",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::MicroPdf417,
        "MicroPDF417-24728-OK",
        "MicroPDF417-24728-OK",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::QrCode,
        "https://rupdf.example/doc?id=42",
        "https://rupdf.example/doc?id=42",
        &default,
    );
    assert_roundtrip(BarcodeFormat::MicroQrCode, "MQR1234", "MQR1234", &default);
    assert_roundtrip(
        BarcodeFormat::RmQrCode,
        "RMQR-23941-TEST",
        "RMQR-23941-TEST",
        &default,
    );
    assert_roundtrip(
        BarcodeFormat::MaxiCode,
        "MAXICODE-MODE4-RUPDF",
        "MAXICODE-MODE4-RUPDF",
        &default,
    );

    // Multi-format decode (empty formats filter) cleanly auto-detects across all 21 active formats.
    let probe_pm = encode(BarcodeFormat::QrCode, "MULTI-FORMAT-OK", &default)
        .expect("probe qr")
        .to_pixmap(4)
        .expect("probe pixmap");
    let multi = decode_pixmap(&probe_pm, &DecodeOptions::default()).expect("multi-format decode");
    assert_eq!(multi.len(), 1);
    assert_eq!(multi[0].format, BarcodeFormat::QrCode);
    assert_eq!(multi[0].text, "MULTI-FORMAT-OK");
}

#[test]
fn special_symbology_modes_and_variants() {
    // Code 39 Mod-43 + Full ASCII
    let mut c39 = EncodeOptions::default();
    c39.checksum = ChecksumMode::Include;
    c39.ascii = AsciiMode::FullAscii;
    assert_roundtrip(BarcodeFormat::Code39, "Hello@39!", "Hello@39!", &c39);

    // Code 93 Full ASCII
    let mut c93 = EncodeOptions::default();
    c93.ascii = AsciiMode::FullAscii;
    assert_roundtrip(
        BarcodeFormat::Code93,
        "lower_Case!93",
        "lower_Case!93",
        &c93,
    );

    // Code 128 GS1-128 with FNC1
    let mut gs1 = EncodeOptions::default();
    gs1.gs1 = Gs1Mode::Gs1;
    assert_roundtrip(
        BarcodeFormat::Code128,
        "010123456789012817261231",
        "010123456789012817261231",
        &gs1,
    );

    // EAN-13 with 5-digit add-on
    let mut ean_addon = EncodeOptions::default();
    ean_addon.addon = Some(String::from("51999"));
    let sym = encode(BarcodeFormat::Ean13, "9780201379624", &ean_addon).expect("ean13+5");
    let pm = sym.to_pixmap(4).expect("pixmap");
    let mut dec = DecodeOptions::default();
    dec.formats = vec![BarcodeFormat::Ean13];
    let found = decode_pixmap(&pm, &dec).expect("decode");
    assert_eq!(found[0].text, "9780201379624");
    assert_eq!(found[0].addon.as_deref(), Some("51999"));

    // PDF417 Numeric (>= 13 digits) and Byte (5 and 11 bytes, BAR-07) compaction modes
    assert_roundtrip(
        BarcodeFormat::Pdf417,
        "9876543210123456789012345",
        "9876543210123456789012345",
        &EncodeOptions::default(),
    );
    for raw_len in [5_usize, 6, 11, 12, 17] {
        let raw: Vec<u8> = (0..raw_len).map(|i| 0x80 | (i as u8 * 7)).collect();
        let sym = encode_bytes(BarcodeFormat::Pdf417, &raw, &EncodeOptions::default())
            .expect("pdf417 binary");
        let pm = sym.to_pixmap(4).expect("pdf417 pixmap");
        let mut pdf_dec = DecodeOptions::default();
        pdf_dec.formats = vec![BarcodeFormat::Pdf417];
        let got = decode_pixmap(&pm, &pdf_dec).expect("pdf417 decode");
        assert_eq!(got[0].raw_bytes, raw, "len={raw_len}");
    }

    // Aztec Full-Range + Data Matrix Rectangular
    let mut az_full = EncodeOptions::default();
    az_full.aztec_style = AztecStyle::FullRange;
    assert_roundtrip(
        BarcodeFormat::Aztec,
        "Full-Range Aztec Symbol Payload 0123456789",
        "Full-Range Aztec Symbol Payload 0123456789",
        &az_full,
    );

    let mut dm_rect = EncodeOptions::default();
    dm_rect.data_matrix_shape = DataMatrixShape::Rectangular;
    assert_roundtrip(
        BarcodeFormat::DataMatrix,
        "RECT-DM-01",
        "RECT-DM-01",
        &dm_rect,
    );

    // Stacked GS1 DataBar + Stacked DataBar Expanded + MaxiCode Modes 2/3/5 + DX Film Edge 23-mod
    let mut stacked = EncodeOptions::default();
    stacked.stacked = StackedMode::Stacked;
    assert_roundtrip(
        BarcodeFormat::DataBar,
        "00012345678905",
        "00012345678905",
        &stacked,
    );
    assert_roundtrip(
        BarcodeFormat::DataBarExpanded,
        "(01)09501101530003(17)261231(10)LOT42",
        "(01)09501101530003(17)261231(10)LOT42",
        &stacked,
    );

    let mut maxi2 = EncodeOptions::default();
    maxi2.maxicode_mode = MaxiCodeMode::Mode2;
    assert_roundtrip(
        BarcodeFormat::MaxiCode,
        "[)>\x1E01\x1D96152382802\x1D840\x1D001\x1D1Z00004951\x1DUPSN",
        "[)>\x1E01\x1D96152382802\x1D840\x1D001\x1D1Z00004951\x1DUPSN",
        &maxi2,
    );

    let mut maxi3 = EncodeOptions::default();
    maxi3.maxicode_mode = MaxiCodeMode::Mode3;
    assert_roundtrip(
        BarcodeFormat::MaxiCode,
        "AB12CD\x1D826\x1D002\x1DINTL-MODE3",
        "AB12CD\x1D826\x1D002\x1DINTL-MODE3",
        &maxi3,
    );

    let mut maxi5 = EncodeOptions::default();
    maxi5.maxicode_mode = MaxiCodeMode::Mode5;
    assert_roundtrip(
        BarcodeFormat::MaxiCode,
        "SECURE-MODE5",
        "SECURE-MODE5",
        &maxi5,
    );

    assert_roundtrip(
        BarcodeFormat::DxFilmEdge,
        "64-3",
        "64-3",
        &EncodeOptions::default(),
    );
}

#[test]
fn cardinal_rotations_0_90_180_270_decode_cleanly() {
    let enc = EncodeOptions::default();
    let cases = [
        (BarcodeFormat::Code128, "ROTATE-128"),
        (BarcodeFormat::Pdf417, "ROTATE-PDF417-15438"),
        (BarcodeFormat::QrCode, "ROTATE-QR-CODE"),
        (BarcodeFormat::DataMatrix, "ROTATE-DM"),
        (BarcodeFormat::Aztec, "ROTATE-AZTEC"),
    ];
    for (format, payload) in cases {
        let sym = encode(format, payload, &enc).expect("encode");
        let pm = sym.to_pixmap(4).expect("pixmap");
        for turns in 0..4_u8 {
            let rotated = rotate_rgb_pixmap(&pm, turns);
            let mut dec = DecodeOptions::default();
            dec.formats = vec![format];
            dec.rotation = RotationMode::Auto;
            let found = decode_pixmap(&rotated, &dec).expect("decode rotated");
            assert!(
                !found.is_empty(),
                "failed {format:?} at {} deg",
                u16::from(turns) * 90
            );
            assert_eq!(found[0].text, payload);
        }
    }
}

#[test]
fn error_correction_recovers_damaged_2d_symbols() {
    let mut qr_opts = EncodeOptions::default();
    qr_opts.ecc = EccLevel::High;
    let qr = encode(BarcodeFormat::QrCode, "RECOVER-ME-QR-HIGH", &qr_opts).expect("qr encode");
    let pm = qr.to_pixmap(6).expect("qr pixmap");
    // Blank out a small interior data patch well away from the three finder patterns.
    let damaged = corrupt_patch(&pm, pm.width() / 2, pm.height() / 2, 12, 12);
    let mut dec = DecodeOptions::default();
    dec.formats = vec![BarcodeFormat::QrCode];
    let found = decode_pixmap(&damaged, &dec).expect("decode damaged qr");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].text, "RECOVER-ME-QR-HIGH");
    assert!(found[0].errors_corrected > 0);
}

#[test]
fn image_data_cmyk_pixmap_svg_and_display_list_page_roundtrip() {
    let mut enc = EncodeOptions::default();
    enc.hri = HriMode::Below;
    enc.foreground = BarcodeColor::cmyk(0.0, 0.0, 0.0, 1.0);
    enc.background = BarcodeColor::cmyk(0.0, 0.0, 0.0, 0.0);

    let sym = encode(BarcodeFormat::Code128, "PAGE-VECTOR-128", &enc).expect("encode");
    let svg = sym.to_svg(3.0);
    assert!(svg.starts_with("<svg ") && svg.contains("<path "));

    // ImageData decode path.
    let img = sym.to_image_data(4).expect("to_image_data");
    let mut dec = DecodeOptions::default();
    dec.formats = vec![BarcodeFormat::Code128];
    let from_img = decode_image(&img, &dec).expect("decode_image");
    assert_eq!(from_img[0].text, "PAGE-VECTOR-128");

    // CMYK Pixmap decode path.
    let rgb_pm = sym.to_pixmap(4).expect("to_pixmap");
    let cmyk_pm = rgb_pm
        .convert(&ColorSpace::device_cmyk(), ColorParams::default())
        .expect("convert to cmyk");
    let from_cmyk = decode_pixmap(&cmyk_pm, &dec).expect("decode cmyk");
    assert_eq!(from_cmyk[0].text, "PAGE-VECTOR-128");

    // Multi-barcode vector DisplayList -> decode_page with page-space Quad verification.
    let qr_sym = encode(
        BarcodeFormat::QrCode,
        "MULTI-PAGE-QR",
        &EncodeOptions::default(),
    )
    .expect("qr encode");
    let mut page = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 300.0));
    let qr_rect = Rect::new(20.0, 20.0, 140.0, 140.0);
    let c128_rect = Rect::new(20.0, 180.0, 360.0, 260.0);
    let qr_list = qr_sym.to_display_list(qr_rect);
    let c128_list = sym.to_display_list(c128_rect);
    qr_list
        .replay(&mut page, &ReplayOptions::default())
        .expect("replay qr");
    c128_list
        .replay(&mut page, &ReplayOptions::default())
        .expect("replay c128");
    let full_page = page.finish();

    let mut page_dec = DecodeOptions::default();
    page_dec.formats = vec![BarcodeFormat::QrCode, BarcodeFormat::Code128];
    page_dec.effort = ScanEffort::Normal;
    page_dec.render_dpi = 144.0;
    let found = decode_page(&full_page, &page_dec).expect("decode_page");
    assert!(
        found
            .iter()
            .any(|b| b.format == BarcodeFormat::QrCode && b.text == "MULTI-PAGE-QR"),
        "expected QR on multi-barcode page, got {found:?}"
    );
    assert!(
        found
            .iter()
            .any(|b| b.format == BarcodeFormat::Code128 && b.text == "PAGE-VECTOR-128"),
        "expected Code128 on multi-barcode page, got {found:?}"
    );
    for b in &found {
        let bounds = b.quad.bounds();
        assert!(bounds.x0 >= 0.0 && bounds.x1 <= 405.0);
        assert!(bounds.y0 >= 0.0 && bounds.y1 <= 305.0);
    }
}

#[test]
fn cancellation_and_memory_limits_are_enforced() {
    let sym = encode(
        BarcodeFormat::QrCode,
        "LIMIT-TEST",
        &EncodeOptions::default(),
    )
    .expect("qr");
    let pm = sym.to_pixmap(4).expect("pixmap");

    // Pre-cancelled token must abort immediately.
    let token = CancelToken::new();
    token.cancel();
    let mut dec = DecodeOptions::default();
    dec.cancel = token;
    assert!(matches!(
        decode_pixmap(&pm, &dec),
        Err(BarcodeError::Cancelled)
    ));

    // Tiny bitmap limit must fail before allocating.
    let mut tiny_limits = Limits::default();
    tiny_limits.max_bitmap = 16;
    let mut enc = EncodeOptions::default();
    enc.limits = tiny_limits;
    let sym_limited = encode(BarcodeFormat::QrCode, "LIMIT-TEST", &enc).expect("encode");
    assert!(matches!(
        sym_limited.to_pixmap(4),
        Err(BarcodeError::LimitExceeded(_))
    ));
}
