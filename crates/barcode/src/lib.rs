//! Pure-Rust barcode encoding and decoding for `RuPDF` across 14 ISO/IEC 1D and 2D symbologies.
//!
//! Supports encoding to resolution-independent vector [`DisplayList`]s, [`Pixmap`]s,
//! [`ImageData`], and SVG documents, as well as multi-barcode detection and decoding from
//! grayscale, RGB, CMYK, or arbitrary-space pixmaps, images, and rendered document pages.
//!
//! # Supported Symbologies
//!
//! - **1D linear (9):** `Codabar`, `Code39`, `Code93`, `Code128`, `Ean8`, `Ean13`, `Itf`,
//!   `UpcA`, `UpcE`.
//! - **2D matrix & stacked (5):** `Aztec`, `DataMatrix`, `Pdf417`, `QrCode`, `MicroQrCode`.
//! - **Gated formats (6):** `DataBar`, `DataBarExpanded`, `DataBarLimited`, `MaxiCode`,
//!   `MicroPdf417`, and `RmQrCode` are recognized by [`BarcodeFormat`] but gated behind
//!   [`BarcodeError::Unsupported`]. `DX Film Edge` (`dxfilmedge`) is intentionally omitted.
//!
//! # Examples
//!
//! ```
//! use rupdf_barcode::{BarcodeFormat, DecodeOptions, EncodeOptions, decode_pixmap, encode};
//!
//! # fn main() -> Result<(), rupdf_barcode::BarcodeError> {
//! let symbol = encode(BarcodeFormat::QrCode, "HELLO RUPDF", &EncodeOptions::default())?;
//! let pixmap = symbol.to_pixmap(4)?;
//! let found = decode_pixmap(&pixmap, &DecodeOptions::default())?;
//! assert_eq!(found[0].text, "HELLO RUPDF");
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod eci;
mod error;
mod format;
mod gf;
mod gs1;
mod hri;
mod image;
mod oned;
mod options;
mod result;
mod rs;
mod symbol;
mod twod;

use rupdf_codec::image::ImageData;
use rupdf_core::{Point, Quad, Rect};
use rupdf_display::DisplayList;
use rupdf_render::{AntiAliasing, Pixmap, RenderOptions, Renderer};

pub use error::{BarcodeError, ParseFormatError};
pub use format::{BarcodeFamily, BarcodeFormat};
pub use options::{
    AsciiMode, AztecStyle, BarcodeColor, BinarizerMode, ChecksumMode, DataMatrixShape,
    DecodeOptions, EccLevel, EncodeOptions, Gs1Mode, HriMode, MaxiCodeMode, RotationMode,
    ScanEffort, StackedMode,
};
pub use result::{DecodedBarcode, SymbolOrientation};
pub use symbol::{BarcodeSymbol, SymbolGeometry};

use crate::image::{BitMatrix, GrayImage, unrotate_quad};

/// Encodes a UTF-8 string payload into a [`BarcodeSymbol`] for `format`.
///
/// # Errors
///
/// Returns [`BarcodeError::InvalidInput`] if `payload` violates symbology rules,
/// [`BarcodeError::CapacityExceeded`] if it exceeds maximum symbol capacity, or
/// [`BarcodeError::InvalidOptions`] for invalid options.
pub fn encode(
    format: BarcodeFormat,
    payload: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    encode_bytes(format, payload.as_bytes(), options)
}

/// Encodes arbitrary payload bytes into a [`BarcodeSymbol`] for `format`.
///
/// Linear symbologies require valid UTF-8/ASCII payloads; active 2D matrix and stacked
/// symbologies (`QrCode`, `MicroQrCode`, `DataMatrix`, `Aztec`, `Pdf417`) accept arbitrary
/// binary byte slices.
///
/// # Errors
///
/// Returns [`BarcodeError::Unsupported`] if `format` is gated, [`BarcodeError::InvalidInput`]
/// or [`BarcodeError::CapacityExceeded`] if encoding fails.
pub fn encode_bytes(
    format: BarcodeFormat,
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    if !format.is_supported() {
        return Err(BarcodeError::unsupported(format));
    }
    if format.is_linear() {
        oned::encode_linear(format, payload, options)
    } else {
        twod::encode_2d(format, payload, options)
    }
}

/// Detects and decodes all matching barcodes in a [`Pixmap`].
///
/// Returned [`DecodedBarcode::quad`] coordinates are in pixel space relative to the pixmap's
/// top-left origin `(0, 0)`.
///
/// # Errors
///
/// Returns [`BarcodeError::Cancelled`] if `options.cancel` fires, [`BarcodeError::LimitExceeded`]
/// if image conversion exceeds `options.limits.max_bitmap`, or [`BarcodeError::Pixmap`] /
/// [`BarcodeError::DecodeFailed`] on unusable pixel data.
pub fn decode_pixmap(
    pixmap: &Pixmap,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    options.cancel.check()?;
    validate_decode_formats(options)?;
    let gray = GrayImage::from_pixmap(pixmap, &options.limits)?;
    decode_gray(&gray, options)
}

/// Detects and decodes all matching barcodes in an [`ImageData`] buffer.
///
/// Returned [`DecodedBarcode::quad`] coordinates are in pixel space `(0..width, 0..height)`.
///
/// # Errors
///
/// Returns [`BarcodeError::Unsupported`] if an unsupported format is explicitly requested,
/// [`BarcodeError::Cancelled`], [`BarcodeError::LimitExceeded`], or
/// [`BarcodeError::DecodeFailed`] on unsupported sample formats.
pub fn decode_image(
    image: &ImageData,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    options.cancel.check()?;
    validate_decode_formats(options)?;
    let gray = GrayImage::from_image_data(image, &options.limits)?;
    decode_gray(&gray, options)
}

/// Renders a [`DisplayList`] and decodes all matching barcodes, mapping [`DecodedBarcode::quad`]
/// back into page coordinates (points, top-left origin, y pointing down).
///
/// # Errors
///
/// Returns [`BarcodeError::Unsupported`] if an unsupported format is explicitly requested,
/// [`BarcodeError::Render`] if rendering fails, [`BarcodeError::Cancelled`] if cancelled,
/// or [`BarcodeError::LimitExceeded`] if limits are exceeded.
pub fn decode_page(
    list: &DisplayList,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    options.cancel.check()?;
    validate_decode_formats(options)?;
    let dpi = if options.render_dpi.is_finite() && options.render_dpi >= 36.0 {
        options.render_dpi.min(1200.0)
    } else {
        200.0
    };
    let mut render_opts = RenderOptions::for_resolution(dpi);
    render_opts.anti_aliasing = AntiAliasing::Off;
    render_opts.limits = options.limits;
    render_opts.cancel = options.cancel.clone();
    render_opts.diagnostics = options.diagnostics.clone();

    let renderer = Renderer::new(render_opts);
    let pixmap = renderer.render(list)?;
    let area = pixmap.area();
    let inv_scale = 72.0 / dpi;

    let mut found = decode_pixmap(&pixmap, options)?;
    for item in &mut found {
        let map_pt = |p: Point| {
            Point::new(
                (p.x + area.x0 as f32) * inv_scale,
                (p.y + area.y0 as f32) * inv_scale,
            )
        };
        item.quad = Quad {
            ul: map_pt(item.quad.ul),
            ur: map_pt(item.quad.ur),
            ll: map_pt(item.quad.ll),
            lr: map_pt(item.quad.lr),
        };
    }
    Ok(found)
}

/// Alias for [`decode_page`] matching `fz_decode_barcode_from_display_list`.
///
/// # Errors
///
/// Same failure modes as [`decode_page`].
pub fn decode_display_list(
    list: &DisplayList,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    decode_page(list, options)
}

fn validate_decode_formats(options: &DecodeOptions) -> Result<(), BarcodeError> {
    if let Some(&unsupported) = options.formats.iter().find(|f| !f.is_supported()) {
        return Err(BarcodeError::unsupported(unsupported));
    }
    Ok(())
}

/// Core multi-pass grayscale decoder: binarizer selection, rotations, sub-region scanning,
/// and result deduplication.
fn decode_gray(
    gray: &GrayImage,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    validate_decode_formats(options)?;
    if options.max_results == 0 {
        return Ok(Vec::new());
    }
    let mut results: Vec<DecodedBarcode> = Vec::new();
    let binarizers: Vec<BitMatrix> = match options.binarizer {
        BinarizerMode::GlobalOtsu => vec![gray.binarize_otsu()],
        BinarizerMode::LocalAdaptive => vec![gray.binarize_adaptive()],
        BinarizerMode::Auto => {
            let otsu = gray.binarize_otsu();
            let adaptive = gray.binarize_adaptive();
            vec![otsu, adaptive]
        }
    };

    let rotations: &[SymbolOrientation] = match options.rotation {
        RotationMode::UprightOnly => &[SymbolOrientation::Deg0],
        RotationMode::Cardinal | RotationMode::Auto => &[
            SymbolOrientation::Deg0,
            SymbolOrientation::Deg90,
            SymbolOrientation::Deg180,
            SymbolOrientation::Deg270,
        ],
    };

    let orig_w = gray.width as f32;
    let orig_h = gray.height as f32;

    for (bin_idx, binary) in binarizers.iter().enumerate() {
        options.cancel.check()?;
        // In Fast/Normal mode, skip second binarizer once we already decoded symbols on the first pass.
        if bin_idx > 0 && options.effort != ScanEffort::TryHarder && !results.is_empty() {
            break;
        }

        // Pass 1: Whole-image scan across requested rotations.
        scan_matrix_rotations(binary, orig_w, orig_h, rotations, options, &mut results)?;

        // Pass 2: Multi-barcode connected-component sub-region scan so pages containing
        // multiple symbols (mixed 1D and 2D) locate every region cleanly.
        if results.len() < options.max_results {
            let regions = binary.candidate_regions(&options.cancel)?;
            if regions.len() > 1 {
                for rect in regions {
                    options.cancel.check()?;
                    if results.len() >= options.max_results {
                        break;
                    }
                    // Skip regions already covered by an existing decoded barcode.
                    let already_covered = results.iter().any(|r| {
                        let b = r.quad.bounds();
                        rect_iou(b, rect) > 0.55
                    });
                    if already_covered {
                        continue;
                    }
                    let x0 = rect.x0.floor().max(0.0) as u32;
                    let y0 = rect.y0.floor().max(0.0) as u32;
                    let x1 = rect.x1.ceil().min(binary.width as f32) as u32;
                    let y1 = rect.y1.ceil().min(binary.height as f32) as u32;
                    if x1 <= x0 + 8 || y1 <= y0 + 8 {
                        continue;
                    }
                    let sub = binary.crop(x0, y0, x1, y1);
                    let mut sub_found = Vec::new();
                    scan_matrix_rotations(
                        &sub,
                        sub.width as f32,
                        sub.height as f32,
                        rotations,
                        options,
                        &mut sub_found,
                    )?;
                    for mut item in sub_found {
                        item.quad = item.quad.translate(x0 as f32, y0 as f32);
                        push_dedup(&mut results, item, options.max_results);
                    }
                }
            }
        }

        // Pass 3 (TryHarder): Inverted polarity (white-on-black symbols).
        if options.effort == ScanEffort::TryHarder && results.is_empty() {
            let inverted = binary.inverted();
            scan_matrix_rotations(&inverted, orig_w, orig_h, rotations, options, &mut results)?;
        }
    }

    Ok(results)
}

fn scan_matrix_rotations(
    matrix: &BitMatrix,
    orig_w: f32,
    orig_h: f32,
    rotations: &[SymbolOrientation],
    options: &DecodeOptions,
    results: &mut Vec<DecodedBarcode>,
) -> Result<(), BarcodeError> {
    for &rot in rotations {
        options.cancel.check()?;
        if results.len() >= options.max_results {
            break;
        }
        let work = if rot == SymbolOrientation::Deg0 {
            matrix.clone()
        } else {
            matrix.rotated(rot)
        };
        let mut batch = twod::decode_matrix_2d(&work, options)?;
        if results.len() + batch.len() < options.max_results {
            batch.extend(oned::decode_matrix_1d(&work, options)?);
        }
        for mut item in batch {
            if rot != SymbolOrientation::Deg0 {
                item.quad = unrotate_quad(item.quad, orig_w, orig_h, rot);
                // Rotating the image clockwise by `rot` to make the symbol upright means the
                // original symbol was rotated by `-rot` (inverse).
                let inv_rot = match rot {
                    SymbolOrientation::Deg90 => SymbolOrientation::Deg270,
                    SymbolOrientation::Deg180 => SymbolOrientation::Deg180,
                    SymbolOrientation::Deg270 => SymbolOrientation::Deg90,
                    other => other,
                };
                item.orientation = inv_rot.combine(item.orientation);
            }
            push_dedup(results, item, options.max_results);
        }
        // In Fast mode, stop rotating once a symbol is found.
        if options.effort == ScanEffort::Fast && !results.is_empty() {
            break;
        }
    }
    Ok(())
}

fn push_dedup(results: &mut Vec<DecodedBarcode>, candidate: DecodedBarcode, max_results: usize) {
    if results.len() >= max_results {
        return;
    }
    let cand_bounds = candidate.quad.bounds();
    let is_dup = results.iter().any(|existing| {
        if existing.format == candidate.format && existing.text == candidate.text {
            let ex_bounds = existing.quad.bounds();
            rect_iou(ex_bounds, cand_bounds) > 0.25 || !ex_bounds.intersect(cand_bounds).is_empty()
        } else {
            false
        }
    });
    if !is_dup {
        results.push(candidate);
    }
}

fn rect_iou(a: Rect, b: Rect) -> f32 {
    let inter = a.intersect(b);
    if inter.is_empty() {
        return 0.0;
    }
    let ia = inter.width() * inter.height();
    let ua = a.width() * a.height() + b.width() * b.height() - ia;
    if ua <= 0.0 { 0.0 } else { ia / ua }
}

const _: () = {
    const fn assert_send_sync_static<T: Send + Sync + 'static>() {}
    assert_send_sync_static::<AsciiMode>();
    assert_send_sync_static::<AztecStyle>();
    assert_send_sync_static::<BarcodeColor>();
    assert_send_sync_static::<BarcodeError>();
    assert_send_sync_static::<BarcodeFamily>();
    assert_send_sync_static::<BarcodeFormat>();
    assert_send_sync_static::<BarcodeSymbol>();
    assert_send_sync_static::<BinarizerMode>();
    assert_send_sync_static::<ChecksumMode>();
    assert_send_sync_static::<DataMatrixShape>();
    assert_send_sync_static::<DecodeOptions>();
    assert_send_sync_static::<DecodedBarcode>();
    assert_send_sync_static::<EccLevel>();
    assert_send_sync_static::<EncodeOptions>();
    assert_send_sync_static::<Gs1Mode>();
    assert_send_sync_static::<HriMode>();
    assert_send_sync_static::<MaxiCodeMode>();
    assert_send_sync_static::<ParseFormatError>();
    assert_send_sync_static::<RotationMode>();
    assert_send_sync_static::<ScanEffort>();
    assert_send_sync_static::<StackedMode>();
    assert_send_sync_static::<SymbolGeometry>();
    assert_send_sync_static::<SymbolOrientation>();
};
