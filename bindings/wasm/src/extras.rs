//! WebAssembly bindings for `RuPDF` superset modules: pure-Rust `Barcode` (all 20 1D & 2D
//! symbologies) and built-in `OcrEngine`.

use rupdf_barcode::{
    BarcodeFormat, DecodeOptions as BarcodeDecodeOptions, EncodeOptions as BarcodeEncodeOptions,
    decode_page, decode_pixmap, encode,
};
use rupdf_ocr::{OcrEngine as CoreOcrEngine, OcrOptions, TemplateOcrEngine};
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::document::Page;
use crate::error::{WasmError, WasmResult, to_js_error};
use crate::graphics::Pixmap;
use crate::history::{quad_to_array, rect_to_array};

// ---------------------------------------------------------------------------
// Barcode
// ---------------------------------------------------------------------------

/// Pure-Rust barcode encoder & decoder supporting all 20 1D and 2D symbologies.
#[wasm_bindgen]
pub struct Barcode;

#[wasm_bindgen]
impl Barcode {
    /// Encodes `payload` using `format` (e.g., `"qr"`, `"code128"`, `"ean13"`, `"datamatrix"`)
    /// and returns a crisp sRGB [`Pixmap`].
    #[wasm_bindgen(js_name = encodeToPixmap)]
    pub fn encode_to_pixmap(format: &str, payload: &str, scale: u32) -> Result<Pixmap, JsError> {
        Self::encode_to_pixmap_inner(format, payload, scale).map_err(to_js_error)
    }

    /// Encodes `payload` and returns standalone SVG markup.
    #[wasm_bindgen(js_name = encodeToSvg)]
    pub fn encode_to_svg(format: &str, payload: &str, scale: f32) -> Result<String, JsError> {
        Self::encode_to_svg_inner(format, payload, scale).map_err(to_js_error)
    }

    /// Decodes all barcodes visible in `pixmap` and returns JSON `[{format, text, quad, orientation_degrees, errors_corrected}]`.
    #[wasm_bindgen(js_name = decodePixmapJson)]
    pub fn decode_pixmap_json(pixmap: &Pixmap) -> Result<String, JsError> {
        Self::decode_pixmap_json_inner(pixmap).map_err(to_js_error)
    }

    /// Decodes all barcodes present on `page` and returns JSON.
    #[wasm_bindgen(js_name = decodePageJson)]
    pub fn decode_page_json(page: &Page) -> Result<String, JsError> {
        Self::decode_page_json_inner(page).map_err(to_js_error)
    }
}

#[derive(Serialize)]
struct BarcodeDto {
    format: &'static str,
    text: String,
    quad: [f32; 8],
    orientation_degrees: f32,
    errors_corrected: usize,
}

impl Barcode {
    /// Pure-Rust barcode encoding to [`Pixmap`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unknown format or payload error.
    pub fn encode_to_pixmap_inner(format: &str, payload: &str, scale: u32) -> WasmResult<Pixmap> {
        let fmt = BarcodeFormat::from_name(format).ok_or_else(|| {
            WasmError::InvalidArgument(format!("unknown barcode format: {format}"))
        })?;
        let sym = encode(fmt, payload, &BarcodeEncodeOptions::default())?;
        Ok(Pixmap::from_core(sym.to_pixmap(scale.max(1))?))
    }

    /// Pure-Rust barcode encoding to SVG.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unknown format or payload error.
    pub fn encode_to_svg_inner(format: &str, payload: &str, scale: f32) -> WasmResult<String> {
        let fmt = BarcodeFormat::from_name(format).ok_or_else(|| {
            WasmError::InvalidArgument(format!("unknown barcode format: {format}"))
        })?;
        let sym = encode(fmt, payload, &BarcodeEncodeOptions::default())?;
        Ok(sym.to_svg(if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            4.0
        }))
    }

    /// Pure-Rust pixmap barcode decoding.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on decode or serialization error.
    pub fn decode_pixmap_json_inner(pixmap: &Pixmap) -> WasmResult<String> {
        let inner_arc = pixmap.inner_arc();
        let guard = inner_arc.lock().expect("pixmap lock poisoned");
        let found = decode_pixmap(&guard, &BarcodeDecodeOptions::default())?;
        let dtos: Vec<BarcodeDto> = found
            .into_iter()
            .map(|b| BarcodeDto {
                format: b.format.mutool_name(),
                text: b.text,
                quad: quad_to_array(b.quad),
                orientation_degrees: b.orientation.degrees(),
                errors_corrected: b.errors_corrected,
            })
            .collect();
        Ok(serde_json::to_string(&dtos)?)
    }

    /// Pure-Rust page barcode decoding.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on decode or serialization error.
    pub fn decode_page_json_inner(page: &Page) -> WasmResult<String> {
        let list = page.core_page().display_list()?;
        let found = decode_page(&list, &BarcodeDecodeOptions::default())?;
        let dtos: Vec<BarcodeDto> = found
            .into_iter()
            .map(|b| BarcodeDto {
                format: b.format.mutool_name(),
                text: b.text,
                quad: quad_to_array(b.quad),
                orientation_degrees: b.orientation.degrees(),
                errors_corrected: b.errors_corrected,
            })
            .collect();
        Ok(serde_json::to_string(&dtos)?)
    }
}

// ---------------------------------------------------------------------------
// OcrEngine
// ---------------------------------------------------------------------------

/// Built-in pure-Rust OCR engine running directly in WebAssembly with zero model downloads.
#[wasm_bindgen]
pub struct OcrEngine {
    inner: TemplateOcrEngine,
}

#[wasm_bindgen]
impl OcrEngine {
    /// Creates the built-in Latin OCR engine.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: TemplateOcrEngine::builtin_latin(),
        }
    }

    /// Recognizes text on `pixmap` and returns JSON `{text, mean_confidence, skew_degrees, words}`.
    #[wasm_bindgen(js_name = recognizePixmapJson)]
    pub fn recognize_pixmap_json(
        &self,
        pixmap: &Pixmap,
        language: Option<String>,
    ) -> Result<String, JsError> {
        self.recognize_inner(pixmap, language.as_deref())
            .map_err(to_js_error)
    }
}

impl Default for OcrEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl OcrEngine {
    /// Pure-Rust OCR recognition helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on invalid language tag or recognition failure.
    pub fn recognize_inner(&self, pixmap: &Pixmap, language: Option<&str>) -> WasmResult<String> {
        #[derive(Serialize)]
        struct WordDto {
            text: String,
            bounds: [f32; 4],
            confidence: f32,
        }
        #[derive(Serialize)]
        struct ResultDto {
            text: String,
            mean_confidence: f32,
            skew_degrees: f32,
            words: Vec<WordDto>,
        }
        let opts = match language {
            Some(lang) if !lang.trim().is_empty() => OcrOptions::for_language(lang)?,
            _ => OcrOptions::default(),
        };
        let inner_arc = pixmap.inner_arc();
        let guard = inner_arc.lock().expect("pixmap lock poisoned");
        let res = self.inner.recognize_pixmap(&guard, &opts)?;
        let words = res
            .blocks
            .iter()
            .flat_map(|b| &b.lines)
            .flat_map(|l| &l.words)
            .map(|w| WordDto {
                text: w.text.clone(),
                bounds: rect_to_array(w.bounds),
                confidence: w.confidence,
            })
            .collect();
        Ok(serde_json::to_string(&ResultDto {
            text: res.plain_text(),
            mean_confidence: res.mean_confidence(),
            skew_degrees: res.skew_degrees,
            words,
        })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_barcode_round_trip_and_ocr_engine_work_on_host() {
        let pix = Barcode::encode_to_pixmap_inner("qr", "RuPDF-WASM", 4).expect("encode");
        let decoded = Barcode::decode_pixmap_json_inner(&pix).expect("decode");
        assert!(decoded.contains("RuPDF-WASM"));

        let svg = Barcode::encode_to_svg_inner("code128", "123456", 2.0).expect("svg");
        assert!(svg.starts_with("<svg"));

        let engine = OcrEngine::new();
        let res = engine.recognize_inner(&pix, Some("eng")).expect("ocr");
        assert!(res.contains("mean_confidence"));
    }
}
