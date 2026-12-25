//! Barcode (`rupdf_barcode`) and OCR (`rupdf_ocr_engine`, `rupdf_ocr_result`) C ABI.

use std::ffi::c_char;
use std::path::PathBuf;
use std::sync::Arc;

use rupdf_barcode::{
    BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions, decode_page,
    decode_pixmap, encode,
};
use rupdf_core::Rect;
use rupdf_ocr::{ModelStore, NeuralOcrEngine, OcrEngine, OcrOptions, OcrResult, TemplateOcrEngine};

use crate::document::{RupdfDisplayList, RupdfPage};
use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_ptr, ffi_try_string, free_box,
    opt_cstr_to_str, require_ref,
};
use crate::pixmap::RupdfPixmap;
use crate::{RupdfQuad, RupdfRect};

/// Opaque encoded barcode symbol handle (all 20 1D & 2D symbologies).
#[derive(Debug, Clone)]
pub struct RupdfBarcode {
    pub(crate) symbol: BarcodeSymbol,
}

/// Opaque list of decoded barcodes from a pixmap or page.
#[derive(Debug, Clone)]
pub struct RupdfBarcodeResult {
    pub(crate) items: Vec<DecodedBarcode>,
}

/// Opaque thread-safe OCR engine handle (`TemplateOcrEngine` or `NeuralOcrEngine`).
pub struct RupdfOcrEngine {
    pub(crate) inner: Arc<dyn OcrEngine>,
}

/// Opaque structured OCR recognition result handle.
#[derive(Debug, Clone)]
pub struct RupdfOcrResult {
    pub(crate) inner: OcrResult,
}

// =========================================================================
// Barcode C ABI
// =========================================================================

/// Encodes `payload` using symbology `format_name` (e.g. `"qrcode"`, `"code128"`, `"ean13"`,
/// `"datamatrix"`, `"aztec"`, `"pdf417"`, `"maxicode"`).
///
/// # Safety
///
/// `format_name` and `payload` must be valid NUL-terminated UTF-8; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_encode(
    format_name: *const c_char,
    payload: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfBarcode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let fmt_str = cstr_to_str(format_name, "format_name")?;
            let payload = cstr_to_str(payload, "payload")?;
            let fmt = BarcodeFormat::from_name(fmt_str).ok_or_else(|| {
                FfiError::invalid_arg(format!("unknown barcode format: {fmt_str}"))
            })?;
            let symbol = encode(fmt, payload, &EncodeOptions::default())?;
            Ok(RupdfBarcode { symbol })
        })
    }
}

/// Returns the module width (excluding quiet zones) of `barcode`.
///
/// # Safety
///
/// `barcode` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_width(barcode: *const RupdfBarcode) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { barcode.as_ref() }.map_or(0, |b| b.symbol.width())
    })
}

/// Returns the module height (excluding quiet zones) of `barcode`.
///
/// # Safety
///
/// `barcode` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_height(barcode: *const RupdfBarcode) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { barcode.as_ref() }.map_or(0, |b| b.symbol.height())
    })
}

/// Renders `barcode` to an sRGB [`RupdfPixmap`] at `scale` pixels per module (`0` = default).
///
/// # Safety
///
/// `barcode` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_to_pixmap(
    barcode: *const RupdfBarcode,
    scale: u32,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let b = require_ref(barcode, "barcode")?;
            let pixmap = b.symbol.to_pixmap(scale)?;
            Ok(RupdfPixmap { inner: pixmap })
        })
    }
}

/// Renders `barcode` into a standalone SVG XML string. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `barcode` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_to_svg(
    barcode: *const RupdfBarcode,
    module_px: f32,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let b = require_ref(barcode, "barcode")?;
            Ok(Some(b.symbol.to_svg(module_px)))
        })
    }
}

/// Converts `barcode` into a resolution-independent vector [`RupdfDisplayList`] inside `rect`.
///
/// # Safety
///
/// `barcode` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_to_display_list(
    barcode: *const RupdfBarcode,
    rect: RupdfRect,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDisplayList {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let b = require_ref(barcode, "barcode")?;
            let list = b.symbol.to_display_list(Rect::from(rect));
            Ok(RupdfDisplayList {
                inner: Arc::new(list),
            })
        })
    }
}

/// Decodes all barcodes detected in `pixmap`.
///
/// # Safety
///
/// `pixmap` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_decode_pixmap(
    pixmap: *const RupdfPixmap,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfBarcodeResult {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let items = decode_pixmap(&p.inner, &DecodeOptions::default())?;
            Ok(RupdfBarcodeResult { items })
        })
    }
}

/// Decodes all barcodes detected on `page`.
///
/// # Safety
///
/// `page` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_decode_page(
    page: *const RupdfPage,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfBarcodeResult {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(page, "page")?;
            let list = p.inner.display_list()?;
            let items = decode_page(&list, &DecodeOptions::default())?;
            Ok(RupdfBarcodeResult { items })
        })
    }
}

/// Returns the number of decoded barcodes in `result`.
///
/// # Safety
///
/// `result` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_result_count(result: *const RupdfBarcodeResult) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { result.as_ref() }.map_or(0, |r| r.items.len())
    })
}

/// Returns the canonical format name of decoded barcode `index`. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `result` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_result_format(
    result: *const RupdfBarcodeResult,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let r = require_ref(result, "result")?;
            let item = r.items.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("barcode result index {index} out of range"))
            })?;
            Ok(Some(item.format.mutool_name().to_owned()))
        })
    }
}

/// Returns the UTF-8 payload text of decoded barcode `index`. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `result` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_result_text(
    result: *const RupdfBarcodeResult,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let r = require_ref(result, "result")?;
            let item = r.items.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("barcode result index {index} out of range"))
            })?;
            Ok(Some(item.text.clone()))
        })
    }
}

/// Returns the quadrilateral location of decoded barcode `index`.
///
/// # Safety
///
/// `result` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_result_quad(
    result: *const RupdfBarcodeResult,
    index: usize,
) -> RupdfQuad {
    ffi_catch(RupdfQuad::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { result.as_ref() }
            .and_then(|r| r.items.get(index))
            .map_or_else(RupdfQuad::default, |item| item.quad.into())
    })
}

/// Frees a [`RupdfBarcode`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `barcode` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_free(barcode: *mut RupdfBarcode) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(barcode) };
}

/// Frees a [`RupdfBarcodeResult`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `result` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_barcode_result_free(result: *mut RupdfBarcodeResult) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(result) };
}

// =========================================================================
// OCR Engine (`rupdf_ocr_engine`, `rupdf_ocr_result`) C ABI
// =========================================================================

/// Creates the built-in zero-download Latin/ASCII template OCR engine.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_ocr_engine_new_builtin() -> *mut RupdfOcrEngine {
    ffi_catch(std::ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfOcrEngine {
            inner: Arc::new(TemplateOcrEngine::builtin_latin()),
        }))
    })
}

/// Creates a neural OCR engine loading models from local directory `model_dir` (never downloads).
///
/// # Safety
///
/// `model_dir` must be valid UTF-8; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_engine_new_neural(
    model_dir: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfOcrEngine {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let dir = cstr_to_str(model_dir, "model_dir")?;
            let mut store = ModelStore::new();
            store.add_directory(PathBuf::from(dir));
            Ok(RupdfOcrEngine {
                inner: Arc::new(NeuralOcrEngine::new(store)),
            })
        })
    }
}

/// Returns the human-readable name of `engine`. Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `engine` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_engine_name(
    engine: *const RupdfOcrEngine,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let e = require_ref(engine, "engine")?;
            Ok(Some(e.inner.name().to_owned()))
        })
    }
}

/// Recognizes text in `pixmap` using optional `language` (e.g. `"eng"`, `"eng+deu"`).
///
/// # Safety
///
/// `engine` and `pixmap` must be valid; `language` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_recognize_pixmap(
    engine: *const RupdfOcrEngine,
    pixmap: *const RupdfPixmap,
    language: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfOcrResult {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let e = require_ref(engine, "engine")?;
            let p = require_ref(pixmap, "pixmap")?;
            let opts = match opt_cstr_to_str(language, "language")? {
                Some(lang) if !lang.trim().is_empty() => OcrOptions::for_language(lang)?,
                _ => OcrOptions::default(),
            };
            let res = e.inner.recognize_pixmap(&p.inner, &opts)?;
            Ok(RupdfOcrResult { inner: res })
        })
    }
}

/// Returns the concatenated plain text of `result`. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `result` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_result_text(
    result: *const RupdfOcrResult,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let r = require_ref(result, "result")?;
            Ok(Some(r.inner.plain_text()))
        })
    }
}

/// Returns the mean word confidence in `[0.0, 1.0]` of `result`.
///
/// # Safety
///
/// `result` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_result_confidence(result: *const RupdfOcrResult) -> f32 {
    ffi_catch(0.0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { result.as_ref() }.map_or(0.0, |r| r.inner.mean_confidence())
    })
}

/// Returns the number of recognized text blocks in `result`.
///
/// # Safety
///
/// `result` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_result_block_count(result: *const RupdfOcrResult) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { result.as_ref() }.map_or(0, |r| r.inner.blocks.len())
    })
}

/// Frees a [`RupdfOcrEngine`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `engine` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_engine_free(engine: *mut RupdfOcrEngine) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(engine) };
}

/// Frees a [`RupdfOcrResult`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `result` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_ocr_result_free(result: *mut RupdfOcrResult) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(result) };
}
