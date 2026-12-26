//! HTML/CSS Story pagination, streaming DocumentWriter, Barcode, and OCR classes:
//! `Story`, `Placement`, `DocumentWriter`, `Barcode`, `BarcodeResult`, `OcrEngine`, and `OcrResult`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use rupdf::{
    DocumentInfo, DocumentWriter, OutputFormat, SharedBuffer, Sink, WriterOptions,
    create_pdf_writer, create_writer,
};
use rupdf_barcode::{
    BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions, decode_page,
    decode_pixmap, encode,
};
use rupdf_core::{Matrix, Rect};
use rupdf_display::DisplayList;
use rupdf_font::FontLibrary;
use rupdf_ocr::{ModelStore, NeuralOcrEngine, OcrEngine, OcrOptions, OcrResult, TemplateOcrEngine};
use rupdf_pdf::writer::PdfWriteOptions;
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{Fit, HtmlSource, Placement, Story};

use crate::document::{PyArchive, PyCancelToken, PyPage};
use crate::error::{map_barcode_err, map_ocr_err, map_output_err, map_rupdf_err, map_story_err};
use crate::geometry::{PyMatrix, PyQuad, PyRect};
use crate::graphics::{PyDisplayList, PyPixmap};

// =========================================================================
// Story & Placement
// =========================================================================

/// Result of one `Story.place(...)` layout call.
#[pyclass(name = "Placement")]
#[derive(Debug, Clone, Copy)]
pub struct PyPlacement {
    inner: Placement,
}

#[pymethods]
impl PyPlacement {
    #[getter]
    fn area(&self) -> PyRect {
        PyRect::from(self.inner.area)
    }

    #[getter]
    fn filled(&self) -> PyRect {
        PyRect::from(self.inner.filled)
    }

    #[getter]
    const fn scale(&self) -> f32 {
        self.inner.scale
    }

    #[getter]
    const fn more(&self) -> bool {
        self.inner.more
    }

    fn __repr__(&self) -> String {
        format!(
            "Placement(filled={:?}, scale={}, more={})",
            self.inner.filled, self.inner.scale, self.inner.more
        )
    }
}

/// HTML/CSS reflowable Story engine with DOM editing and multi-page pagination.
#[pyclass(name = "Story")]
pub struct PyStory {
    inner: Story,
}

#[pymethods]
impl PyStory {
    /// Creates a new HTML/CSS Story.
    #[new]
    #[pyo3(signature = (html, user_css = None, font_size = 12.0, archive = None))]
    fn new(
        html: &str,
        user_css: Option<&str>,
        font_size: f32,
        archive: Option<&PyArchive>,
    ) -> Self {
        let mut opts = ReflowOpenOptions::default();
        opts.fonts = Arc::new(FontLibrary::bundled().with_system_fonts());
        if font_size.is_finite() && font_size > 0.0 {
            opts.layout.font_size = font_size;
        }
        if let Some(css) = user_css {
            opts.layout.user_css = css.to_owned();
        }
        if let Some(arch) = archive {
            opts.resources = Some(Arc::clone(&arch.inner));
        }
        Self {
            inner: Story::new(HtmlSource::new(html, ""), &opts),
        }
    }

    /// Appends a new `<tag>` element to `<body>` with optional text and inline CSS property.
    #[pyo3(signature = (tag, text = None, style_prop = None, style_val = None))]
    fn append_element(
        &mut self,
        tag: &str,
        text: Option<&str>,
        style_prop: Option<&str>,
        style_val: Option<&str>,
    ) -> PyResult<()> {
        let dom = self.inner.dom_mut();
        let body = dom.body();
        let elem = dom.create_element(tag);
        if let Some(t) = text {
            dom.append_text(elem, t)
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
        }
        if let (Some(p), Some(v)) = (style_prop, style_val) {
            dom.set_style(elem, p, v)
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
        }
        dom.append(body, elem)
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        Ok(())
    }

    /// Places the next slice of story content into `area`.
    fn place(&mut self, area: PyRect) -> PyResult<PyPlacement> {
        let placement = self.inner.place(area.inner).map_err(map_story_err)?;
        Ok(PyPlacement { inner: placement })
    }

    /// Places content fitted into `area` (`mode`: `"scale"`, `"width"`, or `"height"`).
    #[pyo3(signature = (area, mode = "scale", min_val = 0.5, max_val = 1.0))]
    fn place_fitted(
        &mut self,
        area: PyRect,
        mode: &str,
        min_val: f32,
        max_val: f32,
    ) -> PyResult<PyPlacement> {
        let fit = match mode.trim().to_ascii_lowercase().as_str() {
            "scale" => Fit::Scale {
                least: min_val,
                most: max_val,
            },
            "width" => Fit::Width {
                least: min_val,
                most: max_val,
            },
            "height" => Fit::Height { most: max_val },
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown story fit mode: {other}"
                )));
            }
        };
        let placement = self
            .inner
            .place_fitted(area.inner, fit)
            .map_err(map_story_err)?;
        Ok(PyPlacement { inner: placement })
    }

    /// Draws the last placement into a [`PyDisplayList`].
    #[pyo3(signature = (bounds, matrix = None))]
    fn draw_to_display_list(
        &self,
        bounds: PyRect,
        matrix: Option<PyMatrix>,
    ) -> PyResult<PyDisplayList> {
        let mut builder = DisplayList::builder(bounds.inner);
        self.inner
            .draw(&mut builder, matrix.map_or(Matrix::IDENTITY, |m| m.inner))
            .map_err(map_story_err)?;
        Ok(PyDisplayList {
            inner: Arc::new(builder.finish()),
        })
    }

    /// Draws the last placement directly onto a new page in `writer`.
    #[pyo3(signature = (writer, page_bounds, matrix = None))]
    fn draw_to_writer(
        &self,
        writer: &mut PyDocumentWriter,
        page_bounds: PyRect,
        matrix: Option<PyMatrix>,
    ) -> PyResult<()> {
        let w = writer.require_active()?;
        let dev = w.begin_page(page_bounds.inner).map_err(map_output_err)?;
        self.inner
            .draw(dev, matrix.map_or(Matrix::IDENTITY, |m| m.inner))
            .map_err(map_story_err)?;
        w.end_page().map_err(map_output_err)?;
        Ok(())
    }

    /// Advances pagination past the last placement.
    fn advance(&mut self) {
        self.inner.advance();
    }

    /// Resets pagination back to the start of the story.
    fn restart(&mut self) {
        self.inner.restart();
    }

    #[getter]
    fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    #[getter]
    fn cancel_token(&self) -> PyCancelToken {
        PyCancelToken {
            inner: self.inner.cancel_token(),
        }
    }

    /// Paginates the entire story into PDF bytes using `page_bounds` and `content_rect`
    /// (releases the GIL).
    #[pyo3(signature = (page_bounds = None, content_rect = None))]
    fn write_pdf_bytes<'py>(
        &mut self,
        py: Python<'py>,
        page_bounds: Option<PyRect>,
        content_rect: Option<PyRect>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let page_r = page_bounds.map_or(Rect::new(0.0, 0.0, 595.0, 842.0), |r| r.inner);
        let content_r = content_rect.map_or(Rect::new(50.0, 50.0, 545.0, 792.0), |r| r.inner);
        let (sink, buf) = Sink::memory();
        let mut writer =
            create_pdf_writer(PdfWriteOptions::default(), sink).map_err(map_rupdf_err)?;
        let mut guard = 0_usize;
        while !self.inner.is_finished() && guard < 10_000 {
            self.inner.place(content_r).map_err(map_story_err)?;
            let dev = writer.begin_page(page_r).map_err(map_output_err)?;
            self.inner
                .draw(dev, Matrix::IDENTITY)
                .map_err(map_story_err)?;
            writer.end_page().map_err(map_output_err)?;
            self.inner.advance();
            guard += 1;
        }
        writer.finish().map_err(map_output_err)?;
        let bytes = buf.take();
        Ok(PyBytes::new(py, &bytes))
    }

    fn __repr__(&self) -> String {
        format!("Story(finished={})", self.inner.is_finished())
    }
}

// =========================================================================
// DocumentWriter
// =========================================================================

/// Streaming multi-format document writer (`PDF`, `PNG`, `SVG`, `DOCX`, `EPUB`, `Markdown`,
/// `Text`, `CBZ`, `PCL`, `PWG`, etc.) with context-manager support.
#[pyclass(name = "DocumentWriter")]
pub struct PyDocumentWriter {
    inner: Mutex<Option<Box<dyn DocumentWriter>>>,
    memory: Option<SharedBuffer>,
}

impl PyDocumentWriter {
    pub(crate) fn require_active(&mut self) -> PyResult<&mut Box<dyn DocumentWriter>> {
        self.inner
            .get_mut()
            .expect("writer lock poisoned")
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DocumentWriter is already closed"))
    }
}

#[pymethods]
impl PyDocumentWriter {
    /// Creates a streaming writer targeting `path` (or in-memory when `path=None`).
    #[new]
    #[pyo3(signature = (path = None, *, format = None, options = None))]
    fn new(path: Option<PathBuf>, format: Option<&str>, options: Option<&str>) -> PyResult<Self> {
        let opts = match options {
            Some(s) if !s.trim().is_empty() => {
                WriterOptions::parse(s).map_err(|e| map_rupdf_err(rupdf::Error::from(e)))?
            }
            _ => WriterOptions::default(),
        };
        if let Some(p) = path {
            let fmt = match format {
                Some(name) if !name.trim().is_empty() => {
                    OutputFormat::from_name(name).map_err(map_output_err)?
                }
                _ => OutputFormat::from_path(&p).map_err(map_output_err)?,
            };
            let writer = create_writer(fmt, opts, Sink::path(p)).map_err(map_rupdf_err)?;
            Ok(Self {
                inner: Mutex::new(Some(writer)),
                memory: None,
            })
        } else {
            let fmt_name = format
                .ok_or_else(|| PyValueError::new_err("format is required for in-memory writer"))?;
            let fmt = OutputFormat::from_name(fmt_name).map_err(map_output_err)?;
            let (sink, buf) = Sink::memory();
            let writer = create_writer(fmt, opts, sink).map_err(map_rupdf_err)?;
            Ok(Self {
                inner: Mutex::new(Some(writer)),
                memory: Some(buf),
            })
        }
    }

    /// Sets output document metadata (`title`, `author`, `subject`).
    #[pyo3(signature = (title = None, author = None, subject = None))]
    fn set_info(
        &mut self,
        title: Option<String>,
        author: Option<String>,
        subject: Option<String>,
    ) -> PyResult<()> {
        let w = self.require_active()?;
        let mut info = DocumentInfo::default();
        info.title = title;
        info.author = author;
        info.subject = subject;
        w.set_info(&info);
        Ok(())
    }

    /// Writes a [`PyDisplayList`] page into this writer.
    fn add_page(&mut self, display_list: &PyDisplayList) -> PyResult<()> {
        self.require_active()?
            .add_page(&display_list.inner)
            .map_err(map_output_err)
    }

    /// Finalizes the writer and flushes output to disk or its memory buffer.
    fn finish(&mut self) -> PyResult<()> {
        if let Some(w) = self.inner.get_mut().expect("writer lock poisoned").take() {
            w.finish().map_err(map_output_err)?;
        }
        Ok(())
    }

    /// Alias for [`Self::finish`].
    fn close(&mut self) -> PyResult<()> {
        self.finish()
    }

    /// Finalizes an in-memory writer and returns its output `bytes`.
    fn finish_bytes<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        self.finish()?;
        let buf = self.memory.as_ref().ok_or_else(|| {
            PyValueError::new_err("DocumentWriter was not created in memory mode")
        })?;
        Ok(PyBytes::new(py, &buf.take()))
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type = None, _exc_val = None, _exc_tb = None))]
    fn __exit__(
        &mut self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        self.finish()?;
        Ok(false)
    }

    fn __repr__(&self) -> String {
        format!(
            "DocumentWriter(open={})",
            self.inner.lock().expect("writer lock poisoned").is_some()
        )
    }
}

// =========================================================================
// Barcode & BarcodeResult
// =========================================================================

/// One decoded barcode found in a pixmap or page.
#[pyclass(name = "BarcodeResult")]
#[derive(Debug, Clone)]
pub struct PyBarcodeResult {
    inner: DecodedBarcode,
}

#[pymethods]
impl PyBarcodeResult {
    #[getter]
    fn format(&self) -> &'static str {
        self.inner.format.mutool_name()
    }

    #[getter]
    fn text(&self) -> &str {
        &self.inner.text
    }

    #[getter]
    fn quad(&self) -> PyQuad {
        PyQuad::from(self.inner.quad)
    }

    #[getter]
    fn rect(&self) -> PyRect {
        PyRect::from(self.inner.quad.bounds())
    }

    fn __repr__(&self) -> String {
        format!(
            "BarcodeResult(format={:?}, text={:?})",
            self.format(),
            self.inner.text
        )
    }
}

/// 1D & 2D barcode encoder and decoder supporting all 20 symbologies.
#[pyclass(name = "Barcode")]
#[derive(Debug, Clone)]
pub struct PyBarcode {
    symbol: BarcodeSymbol,
}

#[pymethods]
impl PyBarcode {
    /// Encodes `payload` using `format` (`"qrcode"`, `"code128"`, `"ean13"`, `"datamatrix"`,
    /// `"aztec"`, `"pdf417"`, `"maxicode"`, etc.).
    #[staticmethod]
    fn encode(format: &str, payload: &str) -> PyResult<Self> {
        let fmt = BarcodeFormat::from_name(format)
            .ok_or_else(|| PyValueError::new_err(format!("unknown barcode format: {format}")))?;
        let symbol = encode(fmt, payload, &EncodeOptions::default()).map_err(map_barcode_err)?;
        Ok(Self { symbol })
    }

    /// Decodes all barcodes detected in `pixmap` (releases the GIL).
    #[staticmethod]
    fn decode_pixmap(py: Python<'_>, pixmap: &PyPixmap) -> PyResult<Vec<PyBarcodeResult>> {
        let pm = pixmap.inner.clone();
        let items = py
            .allow_threads(move || decode_pixmap(&pm, &DecodeOptions::default()))
            .map_err(map_barcode_err)?;
        Ok(items
            .into_iter()
            .map(|inner| PyBarcodeResult { inner })
            .collect())
    }

    /// Decodes all barcodes detected on `page` (releases the GIL).
    #[staticmethod]
    fn decode_page(py: Python<'_>, page: &PyPage) -> PyResult<Vec<PyBarcodeResult>> {
        let p = page.inner.clone();
        let items = py.allow_threads(move || -> Result<Vec<DecodedBarcode>, PyErr> {
            let list = p.display_list().map_err(map_rupdf_err)?;
            decode_page(&list, &DecodeOptions::default()).map_err(map_barcode_err)
        })?;
        Ok(items
            .into_iter()
            .map(|inner| PyBarcodeResult { inner })
            .collect())
    }

    #[getter]
    fn width(&self) -> u32 {
        self.symbol.width()
    }

    #[getter]
    fn height(&self) -> u32 {
        self.symbol.height()
    }

    /// Renders this barcode symbol into a [`PyPixmap`] at `scale` pixels per module.
    #[pyo3(signature = (scale = 4))]
    fn to_pixmap(&self, scale: u32) -> PyResult<PyPixmap> {
        self.symbol
            .to_pixmap(scale)
            .map(|inner| PyPixmap { inner })
            .map_err(map_barcode_err)
    }

    /// Renders this barcode symbol as standalone SVG markup.
    #[pyo3(signature = (module_px = 4.0))]
    fn to_svg(&self, module_px: f32) -> String {
        self.symbol.to_svg(module_px)
    }

    /// Converts this barcode symbol into a vector [`PyDisplayList`] placed inside `rect`.
    fn to_display_list(&self, rect: PyRect) -> PyDisplayList {
        PyDisplayList {
            inner: Arc::new(self.symbol.to_display_list(rect.inner)),
        }
    }

    fn __repr__(&self) -> String {
        format!("Barcode(width={}, height={})", self.width(), self.height())
    }
}

// =========================================================================
// OcrEngine & OcrResult
// =========================================================================

/// Structured optical character recognition result.
#[pyclass(name = "OcrResult")]
#[derive(Debug, Clone)]
pub struct PyOcrResult {
    inner: OcrResult,
}

#[pymethods]
impl PyOcrResult {
    #[getter]
    fn text(&self) -> String {
        self.inner.plain_text()
    }

    #[getter]
    fn confidence(&self) -> f32 {
        self.inner.mean_confidence()
    }

    #[getter]
    fn block_count(&self) -> usize {
        self.inner.blocks.len()
    }

    fn __str__(&self) -> String {
        self.inner.plain_text()
    }

    fn __repr__(&self) -> String {
        format!(
            "OcrResult(blocks={}, confidence={:.3})",
            self.inner.blocks.len(),
            self.inner.mean_confidence()
        )
    }
}

/// Pure-Rust OCR engine (`TemplateOcrEngine` built-in or local `NeuralOcrEngine`).
#[pyclass(name = "OcrEngine")]
#[derive(Clone)]
pub struct PyOcrEngine {
    inner: Arc<dyn OcrEngine>,
}

#[pymethods]
impl PyOcrEngine {
    /// Creates the built-in zero-download Latin/ASCII template OCR engine.
    #[staticmethod]
    fn builtin() -> Self {
        Self {
            inner: Arc::new(TemplateOcrEngine::builtin_latin()),
        }
    }

    /// Creates a neural OCR engine loading ONNX models from local directory `model_dir`.
    #[staticmethod]
    fn neural(model_dir: PathBuf) -> Self {
        let mut store = ModelStore::new();
        store.add_directory(model_dir);
        Self {
            inner: Arc::new(NeuralOcrEngine::new(store)),
        }
    }

    #[getter]
    fn name(&self) -> &str {
        self.inner.name()
    }

    /// Recognizes text in `pixmap` (releases the GIL).
    #[pyo3(signature = (pixmap, language = None))]
    fn recognize(
        &self,
        py: Python<'_>,
        pixmap: &PyPixmap,
        language: Option<&str>,
    ) -> PyResult<PyOcrResult> {
        let opts = match language {
            Some(lang) if !lang.trim().is_empty() => {
                OcrOptions::for_language(lang).map_err(map_ocr_err)?
            }
            _ => OcrOptions::default(),
        };
        let engine = Arc::clone(&self.inner);
        let pm = pixmap.inner.clone();
        let res = py
            .allow_threads(move || engine.recognize_pixmap(&pm, &opts))
            .map_err(map_ocr_err)?;
        Ok(PyOcrResult { inner: res })
    }

    fn __repr__(&self) -> String {
        format!("OcrEngine(name={:?})", self.inner.name())
    }
}
