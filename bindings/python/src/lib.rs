//! Native Python extension module (`rupdf._rupdf`) exposing all 34 parity-ledger classes plus
//! office, OCR, signature, and comparison extensions with GIL release on heavy work.

#![deny(unsafe_code)]

mod document;
mod error;
mod geometry;
mod graphics;
mod pdf;
mod story_writer;
mod text;

use std::path::PathBuf;
use std::sync::Arc;

use pyo3::prelude::*;
use rupdf::{
    CompareOptions, Document, OpenOptions, ReflowMode, ReflowOptions, compare_documents,
    reflow_document_with, validate_pdf_detailed,
};
use rupdf_display::Layout;

use crate::document::{
    PyArchive, PyCancelToken, PyComparisonReport, PyDocument, PyLink, PyOfficeDocument,
    PyOutlineItem, PyPage, PyValidationReport, build_open_options, parse_compare_mode,
    parse_conformance,
};
use crate::error::map_rupdf_err;
use crate::geometry::{PyIRect, PyMatrix, PyPoint, PyQuad, PyRect};
use crate::graphics::{
    PyColorSpace, PyDevice, PyDisplayList, PyDrawDevice, PyFont, PyImage, PyPath, PyPixmap,
    PyShade, PyStrokeState, PyText,
};
use crate::pdf::{
    PyAnnotation, PyPdfDocument, PyPdfGraftMap, PyPdfObject, PyPdfPage, PySignatureReport, PyWidget,
};
use crate::story_writer::{
    PyBarcode, PyBarcodeResult, PyDocumentWriter, PyOcrEngine, PyOcrResult, PyPlacement, PyStory,
};
use crate::text::{PySearchHit, PyTable, PyTextPage};

/// Returns the RuPDF library version string.
#[pyfunction]
const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Opens a document from a filesystem path (`str` or `os.PathLike`), raw bytes (`stream`), or
/// creates an empty PDF when called with no arguments (releases the GIL).
#[pyfunction]
#[pyo3(signature = (
    path = None,
    *,
    stream = None,
    filetype = None,
    password = None,
    width = None,
    height = None,
    font_size = None,
    user_css = None,
    max_memory = None,
    cancel = None,
))]
#[allow(clippy::too_many_arguments)]
fn open(
    py: Python<'_>,
    path: Option<PathBuf>,
    stream: Option<&[u8]>,
    filetype: Option<String>,
    password: Option<String>,
    width: Option<f32>,
    height: Option<f32>,
    font_size: Option<f32>,
    user_css: Option<String>,
    max_memory: Option<usize>,
    cancel: Option<&PyCancelToken>,
) -> PyResult<PyDocument> {
    let opts = build_open_options(
        password, width, height, font_size, user_css, max_memory, cancel,
    );
    let doc = if let Some(raw) = stream {
        let shared: Arc<[u8]> = Arc::from(raw);
        py.allow_threads(move || Document::from_bytes(shared, filetype.as_deref(), &opts))
            .map_err(map_rupdf_err)?
    } else if let Some(p) = path {
        py.allow_threads(move || Document::open_with(p, &opts))
            .map_err(map_rupdf_err)?
    } else {
        Document::from_pdf_file(rupdf_pdf::syntax::File::empty(), &opts)
    };
    Ok(PyDocument { inner: Some(doc) })
}

/// Opens a document from raw bytes with an optional filename, extension, or MIME `hint`
/// (releases the GIL).
#[pyfunction]
#[pyo3(signature = (data, hint = None, *, password = None, cancel = None))]
fn open_bytes(
    py: Python<'_>,
    data: &[u8],
    hint: Option<String>,
    password: Option<String>,
    cancel: Option<&PyCancelToken>,
) -> PyResult<PyDocument> {
    let opts = build_open_options(password, None, None, None, None, None, cancel);
    let shared: Arc<[u8]> = Arc::from(data);
    let doc = py
        .allow_threads(move || Document::from_bytes(shared, hint.as_deref(), &opts))
        .map_err(map_rupdf_err)?;
    Ok(PyDocument { inner: Some(doc) })
}

/// Compares two documents in parallel by text and/or visual appearance (releases the GIL).
#[pyfunction]
#[pyo3(name = "compare_documents", signature = (left, right, mode = "both", dpi = 150.0))]
fn py_compare_documents(
    py: Python<'_>,
    left: &PyDocument,
    right: &PyDocument,
    mode: &str,
    dpi: f32,
) -> PyResult<PyComparisonReport> {
    let l = left.require_open()?.clone();
    let r = right.require_open()?.clone();
    let compare_mode = parse_compare_mode(mode)?;
    let report = py
        .allow_threads(move || {
            let mut opts = CompareOptions::default();
            opts.mode = compare_mode;
            if dpi.is_finite() && dpi > 0.0 {
                opts.dpi = dpi;
            }
            compare_documents(&l, &r, &opts)
        })
        .map_err(map_rupdf_err)?;
    Ok(PyComparisonReport { inner: report })
}

/// Validates a PDF document against structural PDF rules and optional `PDF/A` / `PDF/UA`
/// conformance profiles (releases the GIL).
#[pyfunction]
#[pyo3(name = "validate_pdf", signature = (doc, pdf_a = None, pdf_ua = None))]
fn py_validate_pdf(
    py: Python<'_>,
    doc: &PyDocument,
    pdf_a: Option<String>,
    pdf_ua: Option<String>,
) -> PyResult<PyValidationReport> {
    let d = doc.require_open()?.clone();
    let target = parse_conformance(pdf_a.as_deref(), pdf_ua.as_deref())?;
    let report = py
        .allow_threads(move || validate_pdf_detailed(&d, target))
        .map_err(map_rupdf_err)?;
    Ok(PyValidationReport { inner: report })
}

/// Reflows any fixed or reflowable document into an HTML book laid out to `(width, height,
/// font_size)` (releases the GIL).
#[pyfunction]
#[pyo3(name = "reflow_document", signature = (doc, width = 420.0, height = 595.0, font_size = 12.0, continuous = false))]
fn py_reflow_document(
    py: Python<'_>,
    doc: &PyDocument,
    width: f32,
    height: f32,
    font_size: f32,
    continuous: bool,
) -> PyResult<PyDocument> {
    let d = doc.require_open()?.clone();
    let lay = Layout {
        width,
        height,
        font_size,
        ..Layout::default()
    };
    let mut opts = ReflowOptions::default();
    opts.mode = if continuous {
        ReflowMode::Continuous
    } else {
        ReflowMode::PerPage
    };
    let open_opts = OpenOptions::default();
    let out = py
        .allow_threads(move || reflow_document_with(&d, &lay, &open_opts, &opts))
        .map_err(map_rupdf_err)?;
    Ok(PyDocument { inner: Some(out) })
}

/// Native RuPDF Python extension module.
#[pymodule]
fn _rupdf(m: &Bound<'_, PyModule>) -> PyResult<()> {
    error::register(m)?;

    // All 34 parity/api.tsv Python classes:
    m.add_class::<PyAnnotation>()?;
    m.add_class::<PyArchive>()?;
    m.add_class::<PyBarcode>()?;
    m.add_class::<PyCancelToken>()?;
    m.add_class::<PyColorSpace>()?;
    m.add_class::<PyComparisonReport>()?;
    m.add_class::<PyDevice>()?;
    m.add_class::<PyDisplayList>()?;
    m.add_class::<PyDocument>()?;
    m.add_class::<PyDocumentWriter>()?;
    m.add_class::<PyDrawDevice>()?;
    m.add_class::<PyFont>()?;
    m.add_class::<PyIRect>()?;
    m.add_class::<PyImage>()?;
    m.add_class::<PyLink>()?;
    m.add_class::<PyMatrix>()?;
    m.add_class::<PyOutlineItem>()?;
    m.add_class::<PyPage>()?;
    m.add_class::<PyPath>()?;
    m.add_class::<PyPdfDocument>()?;
    m.add_class::<PyPdfGraftMap>()?;
    m.add_class::<PyPdfObject>()?;
    m.add_class::<PyPixmap>()?;
    m.add_class::<PyPoint>()?;
    m.add_class::<PyQuad>()?;
    m.add_class::<PyRect>()?;
    m.add_class::<PyShade>()?;
    m.add_class::<PyStory>()?;
    m.add_class::<PyStrokeState>()?;
    m.add_class::<PyTable>()?;
    m.add_class::<PyText>()?;
    m.add_class::<PyTextPage>()?;
    m.add_class::<PyValidationReport>()?;
    m.add_class::<PyWidget>()?;

    // Superset extensions:
    m.add_class::<PyOfficeDocument>()?;
    m.add_class::<PySearchHit>()?;
    m.add_class::<PyPlacement>()?;
    m.add_class::<PyBarcodeResult>()?;
    m.add_class::<PyOcrEngine>()?;
    m.add_class::<PyOcrResult>()?;
    m.add_class::<PyPdfPage>()?;
    m.add_class::<PySignatureReport>()?;

    // Top-level functions:
    m.add_function(wrap_pyfunction!(version, m)?)?;
    m.add_function(wrap_pyfunction!(open, m)?)?;
    m.add_function(wrap_pyfunction!(open_bytes, m)?)?;
    m.add_function(wrap_pyfunction!(py_compare_documents, m)?)?;
    m.add_function(wrap_pyfunction!(py_validate_pdf, m)?)?;
    m.add_function(wrap_pyfunction!(py_reflow_document, m)?)?;

    Ok(())
}
