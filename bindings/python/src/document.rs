//! Core document, page, navigation, cancellation, archive, office, comparison, and validation
//! classes: `CancelToken`, `Archive`, `Link`, `OutlineItem`, `Page`, `Document`, `OfficeDocument`,
//! `ComparisonReport`, and `ValidationReport`.

use std::path::PathBuf;
use std::sync::Arc;

use pyo3::exceptions::{PyIndexError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PySlice};
use rupdf::{
    CompareMode, CompareOptions, ComparisonReport, Conformance, Document, OpenOptions,
    OutputFormat, Page, PdfALevel, PdfUaLevel, ReflowMode, ReflowOptions, RenderConfig, Sink,
    ValidationReport, WriterOptions, compare_documents, convert_document, reflow_document_with,
    validate_pdf_detailed,
};
use rupdf_core::archive::{self, Archive, FolderArchive};
use rupdf_core::{CancelToken, DocumentFormat};
use rupdf_display::{Layout, Link, LinkTarget, MetadataKey, OutlineItem};
use rupdf_pdf::syntax::write::{Garbage, StreamMode, WriteMode, WriteOptions};
use rupdf_render::{AlphaChannel, AntiAliasing, Background, Depth};
use rupdf_stext::{SearchOptions, StextOptions};

use crate::error::{map_archive_err, map_output_err, map_rupdf_err};
use crate::geometry::{PyIRect, PyMatrix, PyQuad, PyRect};
use crate::graphics::{PyColorSpace, PyDisplayList, PyPixmap};
use crate::pdf::PyPdfDocument;
use crate::text::{PySearchHit, PyTextPage};

// =========================================================================
// CancelToken
// =========================================================================

/// Cooperative cancellation token shared across long-running operations.
#[pyclass(name = "CancelToken")]
#[derive(Debug, Clone)]
pub struct PyCancelToken {
    pub(crate) inner: CancelToken,
}

#[pymethods]
impl PyCancelToken {
    #[new]
    fn new() -> Self {
        Self {
            inner: CancelToken::new(),
        }
    }

    /// Signals cancellation to every operation observing this token.
    fn cancel(&self) {
        self.inner.cancel();
    }

    /// Returns `True` if [`Self::cancel`] has been called.
    #[getter]
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    fn __bool__(&self) -> bool {
        !self.inner.is_cancelled()
    }

    fn __repr__(&self) -> String {
        format!("CancelToken(cancelled={})", self.inner.is_cancelled())
    }
}

// =========================================================================
// Archive
// =========================================================================

/// Read-only archive resource container (directory, ZIP, TAR, CFB, RAR, 7z).
#[pyclass(name = "Archive")]
#[derive(Clone)]
pub struct PyArchive {
    pub(crate) inner: Arc<dyn Archive>,
}

#[pymethods]
impl PyArchive {
    /// Opens a filesystem directory as a resource archive.
    #[staticmethod]
    fn from_directory(path: PathBuf) -> PyResult<Self> {
        let folder = FolderArchive::open(path).map_err(map_archive_err)?;
        Ok(Self {
            inner: Arc::new(folder),
        })
    }

    /// Opens an in-memory ZIP, TAR, CFB, RAR, or 7z archive from `data`.
    #[staticmethod]
    fn from_bytes(data: &[u8]) -> PyResult<Self> {
        let shared: Arc<[u8]> = Arc::from(data);
        let boxed = archive::open(shared).map_err(map_archive_err)?;
        Ok(Self {
            inner: Arc::from(boxed),
        })
    }

    /// Returns all entry names in this archive.
    fn names(&self) -> Vec<String> {
        self.inner.names()
    }

    /// Returns `True` if `name` exists in this archive.
    fn contains(&self, name: &str) -> bool {
        self.inner.contains(name)
    }

    /// Reads the entry `name` (up to `limit` bytes, default 64 MiB).
    #[pyo3(signature = (name, limit = 67_108_864))]
    fn read<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        limit: usize,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let inner = Arc::clone(&self.inner);
        let name_owned = name.to_owned();
        let bytes = py
            .allow_threads(move || inner.read(&name_owned, limit))
            .map_err(map_archive_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    fn __contains__(&self, name: &str) -> bool {
        self.inner.contains(name)
    }

    fn __len__(&self) -> usize {
        self.inner.names().len()
    }

    fn __repr__(&self) -> String {
        format!("Archive(entries={})", self.inner.names().len())
    }
}

// =========================================================================
// Link & OutlineItem
// =========================================================================

fn link_target_info(target: &LinkTarget) -> (&'static str, Option<usize>, Option<String>) {
    match target {
        LinkTarget::Internal(dest) => ("internal", Some(dest.page), None),
        LinkTarget::Uri(uri) => ("uri", None, Some(uri.clone())),
        LinkTarget::File { path, .. } => ("file", None, Some(path.clone())),
        LinkTarget::Attachment { name, .. } => ("attachment", None, Some(name.clone())),
        LinkTarget::Named(name) => ("named", None, Some(name.clone())),
        LinkTarget::Command(cmd) => ("command", None, Some(cmd.clone())),
        LinkTarget::Launch(prog) => ("launch", None, Some(prog.clone())),
        LinkTarget::Script(src) => ("script", None, Some(src.clone())),
        _ => ("other", None, None),
    }
}

/// A hyperlink region on a page.
#[pyclass(name = "Link")]
#[derive(Debug, Clone)]
pub struct PyLink {
    inner: Link,
}

impl From<Link> for PyLink {
    fn from(inner: Link) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyLink {
    #[getter]
    fn kind(&self) -> &'static str {
        link_target_info(&self.inner.target).0
    }

    #[getter]
    fn page(&self) -> Option<usize> {
        link_target_info(&self.inner.target).1
    }

    #[getter]
    fn uri(&self) -> Option<String> {
        link_target_info(&self.inner.target).2
    }

    #[getter]
    fn description(&self) -> Option<String> {
        self.inner.description.clone()
    }

    #[getter]
    fn areas(&self) -> Vec<PyQuad> {
        self.inner.areas.iter().copied().map(PyQuad::from).collect()
    }

    #[getter]
    fn rect(&self) -> PyRect {
        let bounds = self
            .inner
            .areas
            .iter()
            .fold(rupdf_core::Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
        PyRect::from(if bounds.is_valid() {
            bounds
        } else {
            rupdf_core::Rect::default()
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "Link(kind={:?}, page={:?}, uri={:?})",
            self.kind(),
            self.page(),
            self.uri()
        )
    }
}

/// A table-of-contents / bookmark entry in a document outline tree.
#[pyclass(name = "OutlineItem")]
#[derive(Debug, Clone)]
pub struct PyOutlineItem {
    inner: OutlineItem,
}

impl From<OutlineItem> for PyOutlineItem {
    fn from(inner: OutlineItem) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyOutlineItem {
    #[getter]
    fn title(&self) -> &str {
        &self.inner.title
    }

    #[getter]
    fn page(&self) -> Option<usize> {
        self.inner
            .target
            .as_ref()
            .and_then(|t| link_target_info(t).1)
    }

    #[getter]
    fn uri(&self) -> Option<String> {
        self.inner
            .target
            .as_ref()
            .and_then(|t| link_target_info(t).2)
    }

    #[getter]
    const fn is_open(&self) -> bool {
        self.inner.open
    }

    #[getter]
    const fn is_bold(&self) -> bool {
        self.inner.bold
    }

    #[getter]
    const fn is_italic(&self) -> bool {
        self.inner.italic
    }

    #[getter]
    fn children(&self) -> Vec<Self> {
        self.inner
            .children
            .iter()
            .cloned()
            .map(Self::from)
            .collect()
    }

    fn __repr__(&self) -> String {
        format!(
            "OutlineItem(title={:?}, page={:?}, children={})",
            self.inner.title,
            self.page(),
            self.inner.children.len()
        )
    }
}

// =========================================================================
// Page
// =========================================================================

/// Handle to one numbered page of a [`PyDocument`].
#[pyclass(name = "Page")]
#[derive(Clone)]
pub struct PyPage {
    pub(crate) inner: Page,
}

#[pymethods]
impl PyPage {
    /// 0-based page number.
    #[getter]
    fn number(&self) -> usize {
        self.inner.index()
    }

    /// 0-based page index (alias of `number`).
    #[getter]
    fn index(&self) -> usize {
        self.inner.index()
    }

    /// Page bounding box in points (origin at top-left, y down).
    #[getter]
    fn rect(&self) -> PyRect {
        PyRect::from(self.inner.bounds())
    }

    /// Alias of `rect`.
    #[getter]
    fn bounds(&self) -> PyRect {
        PyRect::from(self.inner.bounds())
    }

    #[getter]
    fn width(&self) -> f32 {
        self.inner.bounds().width()
    }

    #[getter]
    fn height(&self) -> f32 {
        self.inner.bounds().height()
    }

    /// Returns the recorded [`PyDisplayList`] of this page (releases the GIL).
    fn display_list(&self, py: Python<'_>) -> PyResult<PyDisplayList> {
        let page = self.inner.clone();
        let list = py
            .allow_threads(move || page.display_list())
            .map_err(map_rupdf_err)?;
        Ok(PyDisplayList { inner: list })
    }

    /// Rasterizes this page into a [`PyPixmap`] (releases the GIL for multi-core scaling).
    #[pyo3(signature = (
        dpi = 72.0,
        rotation = 0.0,
        matrix = None,
        colorspace = None,
        alpha = false,
        transparent = false,
        clip = None,
        anti_aliasing = 8,
        bits_per_sample = 8,
        cancel = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn render(
        &self,
        py: Python<'_>,
        dpi: f32,
        rotation: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
        alpha: bool,
        transparent: bool,
        clip: Option<PyIRect>,
        anti_aliasing: u8,
        bits_per_sample: u8,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<PyPixmap> {
        let mut cfg = RenderConfig::for_dpi(dpi).with_rotation(rotation);
        if let Some(m) = matrix {
            cfg = cfg.with_transform(m.inner);
        }
        if let Some(cs) = colorspace {
            cfg = cfg.with_color_space(cs.inner.clone());
        }
        if alpha {
            cfg = cfg.with_alpha(AlphaChannel::Premultiplied);
        }
        if transparent {
            cfg = cfg.with_background(Background::Transparent);
        }
        if let Some(area) = clip {
            cfg = cfg.with_area(area.inner);
        }
        let aa = if anti_aliasing == 0 {
            AntiAliasing::Off
        } else {
            AntiAliasing::Bits(anti_aliasing.min(8))
        };
        cfg = cfg.with_anti_aliasing(aa);
        cfg = cfg.with_depth(match bits_per_sample {
            16 => Depth::Sixteen,
            _ => Depth::Eight,
        });
        if let Some(tok) = cancel {
            cfg = cfg.with_cancel(tok.inner.clone());
        }

        let page = self.inner.clone();
        let pixmap = py
            .allow_threads(move || page.render(&cfg))
            .map_err(map_rupdf_err)?;
        Ok(PyPixmap { inner: pixmap })
    }

    /// PyMuPDF-compatible alias for [`Self::render`].
    #[pyo3(signature = (dpi = 72.0, matrix = None, colorspace = None, alpha = false, clip = None))]
    fn get_pixmap(
        &self,
        py: Python<'_>,
        dpi: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
        alpha: bool,
        clip: Option<PyIRect>,
    ) -> PyResult<PyPixmap> {
        self.render(
            py, dpi, 0.0, matrix, colorspace, alpha, false, clip, 8, 8, None,
        )
    }

    /// Extracts structured text into a [`PyTextPage`] (releases the GIL).
    #[pyo3(signature = (preserve_whitespace = false, tables = true, cancel = None))]
    fn get_textpage(
        &self,
        py: Python<'_>,
        preserve_whitespace: bool,
        tables: bool,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<PyTextPage> {
        let mut opts = StextOptions::semantic();
        opts.preserve_whitespace = preserve_whitespace;
        opts.table_hunt = tables;
        let page = self.inner.clone();
        let page_index = page.index();
        let tok = cancel
            .map(|c| c.inner.clone())
            .unwrap_or_else(|| page.document().cancel_token().clone());
        let tp = py
            .allow_threads(move || page.text_with(&opts, &tok))
            .map_err(map_rupdf_err)?;
        Ok(PyTextPage {
            inner: tp,
            page_index,
        })
    }

    /// Extracts formatted text (`"text"`, `"flat"`, `"html"`, `"xhtml"`, `"xml"`, `"json"`,
    /// `"markdown"`, `"csv"`) from this page (releases the GIL).
    #[pyo3(signature = (format = "text", preserve_whitespace = false, tables = true))]
    fn get_text(
        &self,
        py: Python<'_>,
        format: &str,
        preserve_whitespace: bool,
        tables: bool,
    ) -> PyResult<String> {
        let tp = self.get_textpage(py, preserve_whitespace, tables, None)?;
        tp.extract(format)
    }

    /// Searches this page for `needle` (releases the GIL).
    #[pyo3(signature = (needle, options = None))]
    fn search_for(
        &self,
        py: Python<'_>,
        needle: &str,
        options: Option<&str>,
    ) -> PyResult<Vec<PySearchHit>> {
        let search_opts = match options {
            Some(s) if !s.trim().is_empty() => {
                SearchOptions::parse(s)
                    .map_err(|e| PyValueError::new_err(e.to_string()))?
                    .0
            }
            _ => SearchOptions::default(),
        };
        let page = self.inner.clone();
        let needle_owned = needle.to_owned();
        let hits = py
            .allow_threads(move || page.search([needle_owned], &search_opts))
            .map_err(map_rupdf_err)?;
        Ok(hits.into_iter().map(PySearchHit::from).collect())
    }

    /// Returns all links on this page.
    fn get_links(&self) -> PyResult<Vec<PyLink>> {
        self.inner
            .links()
            .map(|links| links.into_iter().map(PyLink::from).collect())
            .map_err(map_rupdf_err)
    }

    fn __repr__(&self) -> String {
        let b = self.inner.bounds();
        format!(
            "Page(index={}, width={}, height={})",
            self.inner.index(),
            b.width(),
            b.height()
        )
    }
}

// =========================================================================
// Document & Iterator
// =========================================================================

#[pyclass]
pub struct PyDocumentIter {
    doc: Document,
    index: usize,
    count: usize,
}

#[pymethods]
impl PyDocumentIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(mut slf: PyRefMut<'_, Self>) -> PyResult<Option<PyPage>> {
        if slf.index >= slf.count {
            return Ok(None);
        }
        let page = slf.doc.page(slf.index).map_err(map_rupdf_err)?;
        slf.index += 1;
        Ok(Some(PyPage { inner: page }))
    }
}

pub(crate) fn build_open_options(
    password: Option<String>,
    width: Option<f32>,
    height: Option<f32>,
    font_size: Option<f32>,
    user_css: Option<String>,
    max_memory: Option<usize>,
    cancel: Option<&PyCancelToken>,
) -> OpenOptions {
    let mut opts = OpenOptions::default();
    opts.password = password;
    if let Some(w) = width {
        opts.layout.width = w;
    }
    if let Some(h) = height {
        opts.layout.height = h;
    }
    if let Some(fs) = font_size {
        opts.layout.font_size = fs;
    }
    if let Some(css) = user_css {
        opts.layout.user_css = css;
    }
    if let Some(mem) = max_memory {
        opts.limits.max_bitmap = mem;
        opts.limits.max_decoded_stream = mem;
    }
    if let Some(tok) = cancel {
        opts.cancel = tok.inner.clone();
    }
    opts
}

fn format_name(fmt: DocumentFormat) -> &'static str {
    match fmt {
        DocumentFormat::Pdf => "pdf",
        DocumentFormat::Xps => "xps",
        DocumentFormat::Svg => "svg",
        DocumentFormat::Cbz => "cbz",
        DocumentFormat::Image => "image",
        DocumentFormat::Epub => "epub",
        DocumentFormat::Mobi => "mobi",
        DocumentFormat::Fb2 => "fb2",
        DocumentFormat::Html => "html",
        DocumentFormat::Xhtml => "xhtml",
        DocumentFormat::Markdown => "markdown",
        DocumentFormat::Text => "text",
        DocumentFormat::Docx => "docx",
        DocumentFormat::Xlsx => "xlsx",
        DocumentFormat::Pptx => "pptx",
        DocumentFormat::Odt => "odt",
        DocumentFormat::Ods => "ods",
        DocumentFormat::Odp => "odp",
        DocumentFormat::Hwpx => "hwpx",
        _ => "unknown",
    }
}

/// Unified multi-format document handle supporting context-manager, iteration, indexing, slicing,
/// rendering, text extraction, parallel search, conversion, reflow, validation, and comparison.
#[pyclass(name = "Document")]
#[derive(Clone)]
pub struct PyDocument {
    pub(crate) inner: Option<Document>,
}

impl PyDocument {
    pub(crate) fn require_open(&self) -> PyResult<&Document> {
        self.inner
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("Document is closed"))
    }
}

#[pymethods]
impl PyDocument {
    /// Opens a document from a filesystem path (`str` or `os.PathLike`), raw bytes (`stream`), or
    /// creates an empty in-memory PDF when neither is given (releases the GIL).
    #[new]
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
    fn new(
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
    ) -> PyResult<Self> {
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
        Ok(Self { inner: Some(doc) })
    }

    /// Opens a document from raw bytes with an optional filename/extension/MIME `hint`
    /// (releases the GIL).
    #[staticmethod]
    #[pyo3(signature = (data, hint = None, *, password = None, cancel = None))]
    fn from_bytes(
        py: Python<'_>,
        data: &[u8],
        hint: Option<String>,
        password: Option<String>,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<Self> {
        let opts = build_open_options(password, None, None, None, None, None, cancel);
        let shared: Arc<[u8]> = Arc::from(data);
        let doc = py
            .allow_threads(move || Document::from_bytes(shared, hint.as_deref(), &opts))
            .map_err(map_rupdf_err)?;
        Ok(Self { inner: Some(doc) })
    }

    /// Closes this document handle, releasing its underlying reference.
    fn close(&mut self) {
        self.inner = None;
    }

    #[getter]
    fn is_closed(&self) -> bool {
        self.inner.is_none()
    }

    #[getter]
    fn format(&self) -> PyResult<&'static str> {
        Ok(format_name(self.require_open()?.format()))
    }

    #[getter]
    fn page_count(&self) -> PyResult<usize> {
        Ok(self.require_open()?.page_count())
    }

    #[getter]
    fn needs_password(&self) -> PyResult<bool> {
        Ok(self.require_open()?.needs_password())
    }

    #[getter]
    fn is_encrypted(&self) -> PyResult<bool> {
        let doc = self.require_open()?;
        Ok(doc.needs_password() || doc.metadata(MetadataKey::Encryption).is_some())
    }

    #[getter]
    fn is_reflowable(&self) -> PyResult<bool> {
        Ok(self.require_open()?.is_reflowable())
    }

    #[getter]
    fn is_pdf(&self) -> PyResult<bool> {
        Ok(self.require_open()?.format() == DocumentFormat::Pdf)
    }

    #[getter]
    fn permissions(&self) -> PyResult<i32> {
        Ok(self.require_open()?.permissions().to_entry())
    }

    /// Authenticates an encrypted document in place. Returns `True` if unlocked.
    fn authenticate(&mut self, py: Python<'_>, password: &str) -> PyResult<bool> {
        let mut doc = self.require_open()?.clone();
        let pw = password.to_owned();
        let (doc, ok) = py
            .allow_threads(move || -> Result<(Document, bool), rupdf::Error> {
                let ok = doc.authenticate(&pw)?;
                Ok((doc, ok))
            })
            .map_err(map_rupdf_err)?;
        self.inner = Some(doc);
        Ok(ok)
    }

    /// Re-paginates a reflowable document to a new `(width, height, font_size)` layout,
    /// returning a new [`PyDocument`] snapshot (releases the GIL).
    #[pyo3(signature = (width = 420.0, height = 595.0, font_size = 12.0, user_css = None))]
    fn layout(
        &self,
        py: Python<'_>,
        width: f32,
        height: f32,
        font_size: f32,
        user_css: Option<String>,
    ) -> PyResult<Self> {
        let doc = self.require_open()?.clone();
        let mut lay = Layout {
            width,
            height,
            font_size,
            ..Layout::default()
        };
        if let Some(css) = user_css {
            lay.user_css = css;
        }
        let relaid = py
            .allow_threads(move || doc.with_layout(&lay))
            .ok_or_else(|| PyValueError::new_err("document is fixed-layout; use reflow()"))?;
        Ok(Self {
            inner: Some(relaid),
        })
    }

    /// Converts any fixed or reflowable document into a reflowable HTML book laid out to
    /// `(width, height, font_size)` (releases the GIL).
    #[pyo3(signature = (width = 420.0, height = 595.0, font_size = 12.0, continuous = false))]
    fn reflow(
        &self,
        py: Python<'_>,
        width: f32,
        height: f32,
        font_size: f32,
        continuous: bool,
    ) -> PyResult<Self> {
        let doc = self.require_open()?.clone();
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
            .allow_threads(move || reflow_document_with(&doc, &lay, &open_opts, &opts))
            .map_err(map_rupdf_err)?;
        Ok(Self { inner: Some(out) })
    }

    /// Returns document metadata as a Python `dict[str, str]`.
    #[getter]
    fn metadata<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let doc = self.require_open()?;
        let d = PyDict::new(py);
        let keys = [
            ("format", MetadataKey::Format),
            ("encryption", MetadataKey::Encryption),
            ("title", MetadataKey::Title),
            ("author", MetadataKey::Author),
            ("subject", MetadataKey::Subject),
            ("keywords", MetadataKey::Keywords),
            ("creator", MetadataKey::Creator),
            ("producer", MetadataKey::Producer),
            ("creationDate", MetadataKey::CreationDate),
            ("modDate", MetadataKey::ModificationDate),
            ("language", MetadataKey::Language),
        ];
        for (name, key) in keys {
            if let Some(val) = doc.metadata(key) {
                d.set_item(name, val)?;
            }
        }
        Ok(d)
    }

    /// Returns the document outline / table of contents as a tree of [`PyOutlineItem`].
    fn outline(&self) -> PyResult<Vec<PyOutlineItem>> {
        Ok(self
            .require_open()?
            .outline()
            .into_iter()
            .map(PyOutlineItem::from)
            .collect())
    }

    /// PyMuPDF-compatible flattened TOC `list[[level, title, page_1based]]`.
    fn get_toc(&self) -> PyResult<Vec<(usize, String, isize)>> {
        fn walk(items: &[OutlineItem], level: usize, out: &mut Vec<(usize, String, isize)>) {
            for item in items {
                let page = item
                    .target
                    .as_ref()
                    .and_then(|t| link_target_info(t).1)
                    .map_or(-1, |p| (p + 1) as isize);
                out.push((level, item.title.clone(), page));
                walk(&item.children, level + 1, out);
            }
        }
        let mut out = Vec::new();
        walk(&self.require_open()?.outline(), 1, &mut out);
        Ok(out)
    }

    /// Returns the display label of 0-based page `index`, or `None`.
    fn page_label(&self, index: usize) -> PyResult<Option<String>> {
        Ok(self.require_open()?.page_label(index))
    }

    /// Loads 0-based page `index` (supports negative indexing).
    fn load_page(&self, index: isize) -> PyResult<PyPage> {
        let doc = self.require_open()?;
        let count = doc.page_count();
        let resolved = resolve_index(index, count)?;
        doc.page(resolved)
            .map(|inner| PyPage { inner })
            .map_err(map_rupdf_err)
    }

    /// Searches every page in parallel for `needle` (releases the GIL).
    #[pyo3(signature = (needle, options = None, cancel = None))]
    fn search_all(
        &self,
        py: Python<'_>,
        needle: &str,
        options: Option<&str>,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<Vec<PySearchHit>> {
        let doc = self.require_open()?.clone();
        let search_opts = match options {
            Some(s) if !s.trim().is_empty() => {
                SearchOptions::parse(s)
                    .map_err(|e| PyValueError::new_err(e.to_string()))?
                    .0
            }
            _ => SearchOptions::default(),
        };
        let tok = cancel
            .map(|c| c.inner.clone())
            .unwrap_or_else(|| doc.cancel_token().clone());
        let needle_owned = needle.to_owned();
        let hits = py
            .allow_threads(move || {
                doc.search_all_with([needle_owned], &search_opts, &StextOptions::default(), &tok)
            })
            .map_err(map_rupdf_err)?;
        Ok(hits.into_iter().map(PySearchHit::from).collect())
    }

    /// Converts this document to another format and writes it to `out_path` (releases the GIL).
    #[pyo3(signature = (out_path, format = None, options = None, pages = None))]
    fn convert_to_file(
        &self,
        py: Python<'_>,
        out_path: PathBuf,
        format: Option<String>,
        options: Option<String>,
        pages: Option<Vec<usize>>,
    ) -> PyResult<()> {
        let doc = self.require_open()?.clone();
        let fmt = match format.as_deref() {
            Some(name) if !name.trim().is_empty() => {
                OutputFormat::from_name(name).map_err(map_output_err)?
            }
            _ => OutputFormat::from_path(&out_path).map_err(map_output_err)?,
        };
        let opts = match options.as_deref() {
            Some(s) if !s.trim().is_empty() => {
                WriterOptions::parse(s).map_err(|e| map_rupdf_err(rupdf::Error::from(e)))?
            }
            _ => WriterOptions::default(),
        };
        py.allow_threads(move || {
            convert_document(&doc, fmt, opts, Sink::path(out_path), pages.as_deref())
        })
        .map_err(map_rupdf_err)
    }

    /// Converts this document to `format` in memory and returns `bytes` (releases the GIL).
    #[pyo3(signature = (format, options = None, pages = None))]
    fn convert_to_bytes<'py>(
        &self,
        py: Python<'py>,
        format: &str,
        options: Option<String>,
        pages: Option<Vec<usize>>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let doc = self.require_open()?.clone();
        let fmt = OutputFormat::from_name(format).map_err(map_output_err)?;
        let opts = match options.as_deref() {
            Some(s) if !s.trim().is_empty() => {
                WriterOptions::parse(s).map_err(|e| map_rupdf_err(rupdf::Error::from(e)))?
            }
            _ => WriterOptions::default(),
        };
        let bytes = py
            .allow_threads(move || -> Result<Vec<u8>, rupdf::Error> {
                let (sink, buf) = Sink::memory();
                convert_document(&doc, fmt, opts, sink, pages.as_deref())?;
                Ok(buf.take())
            })
            .map_err(map_rupdf_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Saves a PDF document to `path` (releases the GIL).
    #[pyo3(signature = (path, incremental = false, garbage = 0, compress = true))]
    fn save(
        &self,
        py: Python<'_>,
        path: PathBuf,
        incremental: bool,
        garbage: u8,
        compress: bool,
    ) -> PyResult<()> {
        let doc = self.require_open()?.clone();
        let opts = make_write_options(incremental, garbage, compress);
        py.allow_threads(move || doc.save_pdf_to_path(path, &opts))
            .map_err(map_rupdf_err)
    }

    /// Serializes a PDF document into `bytes` (releases the GIL).
    #[pyo3(signature = (incremental = false, garbage = 0, compress = true))]
    fn tobytes<'py>(
        &self,
        py: Python<'py>,
        incremental: bool,
        garbage: u8,
        compress: bool,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let doc = self.require_open()?.clone();
        let opts = make_write_options(incremental, garbage, compress);
        let bytes = py
            .allow_threads(move || doc.save_pdf(&opts))
            .map_err(map_rupdf_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Opens a mutable [`PyPdfDocument`] editing session from this PDF document.
    fn as_pdf(&self) -> PyResult<PyPdfDocument> {
        PyPdfDocument::from_doc(self.require_open()?)
    }

    /// Validates this PDF document against structural rules and optional `PDF/A` / `PDF/UA`
    /// conformance profiles (releases the GIL).
    #[pyo3(signature = (pdf_a = None, pdf_ua = None))]
    fn validate_pdf(
        &self,
        py: Python<'_>,
        pdf_a: Option<String>,
        pdf_ua: Option<String>,
    ) -> PyResult<PyValidationReport> {
        let doc = self.require_open()?.clone();
        let target = parse_conformance(pdf_a.as_deref(), pdf_ua.as_deref())?;
        let report = py
            .allow_threads(move || validate_pdf_detailed(&doc, target))
            .map_err(map_rupdf_err)?;
        Ok(PyValidationReport { inner: report })
    }

    /// Compares this document against `other` in parallel by text and/or visual appearance
    /// (releases the GIL).
    #[pyo3(signature = (other, mode = "both", dpi = 150.0))]
    fn compare(
        &self,
        py: Python<'_>,
        other: &Self,
        mode: &str,
        dpi: f32,
    ) -> PyResult<PyComparisonReport> {
        let left = self.require_open()?.clone();
        let right = other.require_open()?.clone();
        let compare_mode = parse_compare_mode(mode)?;
        let report = py
            .allow_threads(move || {
                let mut opts = CompareOptions::default();
                opts.mode = compare_mode;
                if dpi.is_finite() && dpi > 0.0 {
                    opts.dpi = dpi;
                }
                compare_documents(&left, &right, &opts)
            })
            .map_err(map_rupdf_err)?;
        Ok(PyComparisonReport { inner: report })
    }

    /// Drains and returns collected non-fatal diagnostic warnings.
    fn take_warnings(&self) -> PyResult<Vec<String>> {
        Ok(self.require_open()?.take_warnings())
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        let _ = slf.require_open()?;
        Ok(slf)
    }

    #[pyo3(signature = (_exc_type = None, _exc_val = None, _exc_tb = None))]
    fn __exit__(
        &mut self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close();
        false
    }

    fn __len__(&self) -> PyResult<usize> {
        Ok(self.require_open()?.page_count())
    }

    fn __iter__(&self) -> PyResult<PyDocumentIter> {
        let doc = self.require_open()?.clone();
        let count = doc.page_count();
        Ok(PyDocumentIter {
            doc,
            index: 0,
            count,
        })
    }

    /// Supports integer indexing (`doc[0]`, `doc[-1]`) and slicing (`doc[0:5]`, `doc[::-1]`).
    fn __getitem__<'py>(
        &self,
        py: Python<'py>,
        item: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let doc = self.require_open()?;
        let count = doc.page_count();
        if let Ok(slice) = item.downcast::<PySlice>() {
            let indices = slice.indices(count as isize)?;
            let mut pages = Vec::with_capacity(indices.slicelength);
            let mut cur = indices.start;
            for _ in 0..indices.slicelength {
                let page = doc.page(cur as usize).map_err(map_rupdf_err)?;
                pages.push(PyPage { inner: page });
                cur += indices.step;
            }
            return Ok(pages.into_pyobject(py)?.into_any());
        }
        if let Ok(idx) = item.extract::<isize>() {
            let resolved = resolve_index(idx, count)?;
            let page = doc.page(resolved).map_err(map_rupdf_err)?;
            return Ok(Py::new(py, PyPage { inner: page })?
                .into_bound(py)
                .into_any());
        }
        Err(PyTypeError::new_err(
            "Document indices must be integers or slices",
        ))
    }

    fn __repr__(&self) -> String {
        match &self.inner {
            Some(doc) => format!(
                "Document(format={:?}, pages={})",
                format_name(doc.format()),
                doc.page_count()
            ),
            None => "Document(closed)".to_owned(),
        }
    }
}

fn resolve_index(index: isize, len: usize) -> PyResult<usize> {
    let signed_len = len as isize;
    let resolved = if index < 0 { signed_len + index } else { index };
    if resolved < 0 || resolved >= signed_len {
        return Err(PyIndexError::new_err(format!(
            "page index {index} out of range for {len} page(s)"
        )));
    }
    Ok(resolved as usize)
}

pub(crate) fn make_write_options(incremental: bool, garbage: u8, compress: bool) -> WriteOptions {
    WriteOptions {
        mode: if incremental {
            WriteMode::Incremental
        } else {
            WriteMode::Rewrite
        },
        streams: if compress {
            StreamMode::Compress
        } else {
            StreamMode::Keep
        },
        garbage: match garbage {
            1 => Garbage::Unused,
            2 => Garbage::Compact,
            3 => Garbage::MergeDuplicates,
            4 => Garbage::MergeStreams,
            _ => Garbage::None,
        },
        ..WriteOptions::default()
    }
}

pub(crate) fn parse_compare_mode(mode: &str) -> PyResult<CompareMode> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "text" | "text_only" => Ok(CompareMode::TextOnly),
        "visual" | "visual_only" => Ok(CompareMode::VisualOnly),
        "both" | "text_and_visual" => Ok(CompareMode::TextAndVisual),
        other => Err(PyValueError::new_err(format!(
            "unknown compare mode: {other}"
        ))),
    }
}

pub(crate) fn parse_conformance(
    pdf_a: Option<&str>,
    pdf_ua: Option<&str>,
) -> PyResult<Conformance> {
    let a = match pdf_a {
        None | Some("") | Some("none") => None,
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1b" | "pdf/a-1b" => Some(PdfALevel::A1b),
            "2b" | "pdf/a-2b" => Some(PdfALevel::A2b),
            "2u" | "pdf/a-2u" => Some(PdfALevel::A2u),
            "3b" | "pdf/a-3b" => Some(PdfALevel::A3b),
            "4" | "pdf/a-4" => Some(PdfALevel::A4),
            _ => return Err(PyValueError::new_err(format!("unknown PDF/A level: {s}"))),
        },
    };
    let ua = match pdf_ua {
        None | Some("") | Some("none") => None,
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "pdf/ua-1" => Some(PdfUaLevel::Ua1),
            "2" | "pdf/ua-2" => Some(PdfUaLevel::Ua2),
            _ => return Err(PyValueError::new_err(format!("unknown PDF/UA level: {s}"))),
        },
    };
    Ok(Conformance {
        pdf_a: a,
        pdf_ua: ua,
    })
}

// =========================================================================
// OfficeDocument (`mu-office-lib` parity)
// =========================================================================

/// Office-document facade for DOCX, XLSX, PPTX, ODT, ODS, ODP, and HWPX files.
#[pyclass(name = "OfficeDocument")]
#[derive(Clone)]
pub struct PyOfficeDocument {
    doc: PyDocument,
}

#[pymethods]
impl PyOfficeDocument {
    #[new]
    #[pyo3(signature = (path = None, *, stream = None, hint = None, width = 595.0, height = 842.0, font_size = 11.0))]
    fn new(
        py: Python<'_>,
        path: Option<PathBuf>,
        stream: Option<&[u8]>,
        hint: Option<String>,
        width: f32,
        height: f32,
        font_size: f32,
    ) -> PyResult<Self> {
        let doc = PyDocument::new(
            py,
            path,
            stream,
            hint,
            None,
            Some(width),
            Some(height),
            Some(font_size),
            None,
            None,
            None,
        )?;
        Ok(Self { doc })
    }

    #[getter]
    fn document(&self) -> PyDocument {
        self.doc.clone()
    }

    #[getter]
    fn format(&self) -> PyResult<&'static str> {
        self.doc.format()
    }

    #[getter]
    fn page_count(&self) -> PyResult<usize> {
        self.doc.page_count()
    }

    fn layout(&mut self, py: Python<'_>, width: f32, height: f32, font_size: f32) -> PyResult<()> {
        self.doc = self.doc.layout(py, width, height, font_size, None)?;
        Ok(())
    }

    fn load_page(&self, index: isize) -> PyResult<PyPage> {
        self.doc.load_page(index)
    }

    fn to_pdf_bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        self.doc.convert_to_bytes(py, "pdf", None, None)
    }

    fn save_pdf(&self, py: Python<'_>, out_path: PathBuf) -> PyResult<()> {
        self.doc
            .convert_to_file(py, out_path, Some("pdf".to_owned()), None, None)
    }

    fn close(&mut self) {
        self.doc.close();
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        let _ = slf.doc.require_open()?;
        Ok(slf)
    }

    #[pyo3(signature = (_exc_type = None, _exc_val = None, _exc_tb = None))]
    fn __exit__(
        &mut self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close();
        false
    }

    fn __len__(&self) -> PyResult<usize> {
        self.doc.page_count()
    }

    fn __repr__(&self) -> String {
        format!("OfficeDocument({})", self.doc.__repr__())
    }
}

// =========================================================================
// ComparisonReport & ValidationReport
// =========================================================================

/// Result of comparing two documents by text and/or visual appearance.
#[pyclass(name = "ComparisonReport")]
#[derive(Debug, Clone)]
pub struct PyComparisonReport {
    pub(crate) inner: ComparisonReport,
}

#[pymethods]
impl PyComparisonReport {
    #[getter]
    fn is_equal(&self) -> bool {
        self.inner.is_equal()
    }

    #[getter]
    const fn page_count_a(&self) -> usize {
        self.inner.page_count_a
    }

    #[getter]
    const fn page_count_b(&self) -> usize {
        self.inner.page_count_b
    }

    #[getter]
    fn differing_pages(&self) -> Vec<usize> {
        self.inner.differing_pages()
    }

    fn summary(&self) -> String {
        let pages = self
            .inner
            .differing_pages()
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"equal\":{},\"page_count_a\":{},\"page_count_b\":{},\"differing_pages\":[{}]}}",
            self.inner.is_equal(),
            self.inner.page_count_a,
            self.inner.page_count_b,
            pages
        )
    }

    fn __bool__(&self) -> bool {
        self.inner.is_equal()
    }

    fn __repr__(&self) -> String {
        format!(
            "ComparisonReport(equal={}, differing_pages={})",
            self.inner.is_equal(),
            self.inner.differing_pages().len()
        )
    }
}

/// Result of structural PDF validation and `PDF/A` / `PDF/UA` conformance checks.
#[pyclass(name = "ValidationReport")]
#[derive(Debug, Clone)]
pub struct PyValidationReport {
    pub(crate) inner: ValidationReport,
}

#[pymethods]
impl PyValidationReport {
    #[getter]
    fn is_valid(&self) -> bool {
        self.inner.is_valid()
    }

    #[getter]
    fn violation_count(&self) -> usize {
        self.inner.conformance.violations.len()
    }

    #[getter]
    fn violations(&self) -> Vec<String> {
        self.inner
            .conformance
            .violations
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn __bool__(&self) -> bool {
        self.inner.is_valid()
    }

    fn __len__(&self) -> usize {
        self.inner.conformance.violations.len()
    }

    fn __repr__(&self) -> String {
        format!(
            "ValidationReport(valid={}, violations={})",
            self.inner.is_valid(),
            self.inner.conformance.violations.len()
        )
    }
}
