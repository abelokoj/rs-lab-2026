//! PDF-specific editing, low-level objects, grafting, annotations, interactive form widgets,
//! XFDF, and digital signature verification:
//! `PdfDocument`, `PdfObject`, `PdfGraftMap`, `Annotation`, `Widget`, and `SignatureReport`.

use std::path::PathBuf;
use std::sync::Arc;

use pyo3::exceptions::{PyKeyError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use rupdf::{Document, OpenOptions};
use rupdf_core::Rect;
use rupdf_font::FontLibrary;
use rupdf_font::cmap::NoCMaps;
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationKind, Appearances, Field, FieldKind, FieldValue, Form,
    FormEdit, WritePolicy, annotations as list_annotations, delete_annotation,
};
use rupdf_pdf::protect::{
    ExportOptions, SignatureCheck, SignatureReport, VerifyOptions, export_xfdf, verify,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::write::{save as save_pdf, write as write_pdf};
use rupdf_pdf::syntax::{
    Dict, File as PdfFile, Graft, History, Name, ObjRef, Object, PdfString, Real,
};

use crate::document::{PyDocument, make_write_options};
use crate::error::{map_interactive_err, map_protect_err, map_rupdf_err, map_syntax_err};
use crate::geometry::PyRect;

fn default_appearances() -> Appearances {
    let mut opts = LoaderOptions::default();
    opts.fonts = Arc::new(FontLibrary::new().with_system_fonts());
    opts.cmaps = Arc::new(NoCMaps);
    Appearances::new(opts)
}

fn parse_field_kind(name: &str) -> PyResult<FieldKind> {
    match name.trim().to_ascii_lowercase().as_str() {
        "text" | "tx" => Ok(FieldKind::Text),
        "checkbox" | "check" => Ok(FieldKind::CheckBox),
        "radio" | "radiobutton" | "radiogroup" => Ok(FieldKind::RadioGroup),
        "button" | "pushbutton" => Ok(FieldKind::PushButton),
        "combobox" | "combo" => Ok(FieldKind::ComboBox),
        "listbox" | "list" => Ok(FieldKind::ListBox),
        "signature" | "sig" => Ok(FieldKind::Signature),
        other => Err(PyValueError::new_err(format!(
            "unknown form field kind: {other}"
        ))),
    }
}

// =========================================================================
// PdfObject
// =========================================================================

/// A direct or indirect PDF syntax object (`null`, `bool`, `int`, `real`, `string`, `name`,
/// `array`, `dict`, `stream`, or `reference`).
#[pyclass(name = "PdfObject", eq)]
#[derive(Debug, Clone, PartialEq)]
pub struct PyPdfObject {
    pub(crate) inner: Object,
}

impl From<Object> for PyPdfObject {
    fn from(inner: Object) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyPdfObject {
    #[staticmethod]
    const fn null() -> Self {
        Self {
            inner: Object::Null,
        }
    }

    #[staticmethod]
    const fn from_bool(value: bool) -> Self {
        Self {
            inner: Object::Bool(value),
        }
    }

    #[staticmethod]
    const fn from_int(value: i64) -> Self {
        Self {
            inner: Object::Int(value),
        }
    }

    #[staticmethod]
    const fn from_real(value: f64) -> Self {
        Self {
            inner: Object::Real(Real::new(value)),
        }
    }

    #[staticmethod]
    fn from_name(name: &str) -> Self {
        Self {
            inner: Object::Name(Name::new(name)),
        }
    }

    #[staticmethod]
    fn from_string(text: &str) -> Self {
        Self {
            inner: Object::String(PdfString::from_text(text)),
        }
    }

    #[staticmethod]
    fn from_bytes(data: &[u8]) -> Self {
        Self {
            inner: Object::String(PdfString::new(data)),
        }
    }

    #[staticmethod]
    #[pyo3(signature = (number, generation = 0))]
    const fn reference(number: u32, generation: u16) -> Self {
        Self {
            inner: Object::Reference(ObjRef::new(number, generation)),
        }
    }

    #[staticmethod]
    fn array(items: Vec<PyPdfObject>) -> Self {
        let objs: Vec<Object> = items.into_iter().map(|i| i.inner).collect();
        Self { inner: objs.into() }
    }

    #[staticmethod]
    fn dict(entries: &Bound<'_, PyDict>) -> PyResult<Self> {
        let mut d = Dict::new();
        for (k, v) in entries.iter() {
            let key: String = k.extract()?;
            let val: Self = v.extract()?;
            d.set(&key, val.inner);
        }
        Ok(Self { inner: d.into() })
    }

    #[getter]
    fn kind(&self) -> &'static str {
        match &self.inner {
            Object::Null => "null",
            Object::Bool(_) => "bool",
            Object::Int(_) => "int",
            Object::Real(_) => "real",
            Object::String(_) => "string",
            Object::Name(_) => "name",
            Object::Array(_) => "array",
            Object::Dict(_) => "dict",
            Object::Stream(_) => "stream",
            Object::Reference(_) => "reference",
        }
    }

    #[getter]
    const fn is_null(&self) -> bool {
        self.inner.is_null()
    }

    fn as_bool(&self) -> Option<bool> {
        self.inner.as_bool()
    }

    fn as_int(&self) -> Option<i64> {
        self.inner.as_int()
    }

    fn as_float(&self) -> Option<f64> {
        self.inner.as_f64()
    }

    fn as_name(&self) -> Option<String> {
        self.inner.as_name().map(|n| n.to_text().into_owned())
    }

    fn as_text(&self) -> Option<String> {
        self.inner.as_string().map(PdfString::to_text)
    }

    fn as_bytes<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        self.inner
            .as_string()
            .map(|s| PyBytes::new(py, s.as_bytes()))
    }

    fn as_reference(&self) -> Option<(u32, u16)> {
        self.inner.as_reference().map(|r| (r.number, r.generation))
    }

    /// Returns dictionary keys when this object is a dict or stream.
    fn keys(&self) -> PyResult<Vec<String>> {
        let d = self
            .inner
            .as_dict()
            .ok_or_else(|| PyTypeError::new_err("PdfObject is not a dict or stream"))?;
        Ok(d.iter().map(|(k, _)| k.to_text().into_owned()).collect())
    }

    /// Gets a dictionary entry by name, or `None`.
    fn get(&self, key: &str) -> PyResult<Option<Self>> {
        let d = self
            .inner
            .as_dict()
            .ok_or_else(|| PyTypeError::new_err("PdfObject is not a dict or stream"))?;
        Ok(d.get(key).cloned().map(Self::from))
    }

    /// Converts this PDF object recursively into native Python types (`None`, `bool`, `int`,
    /// `float`, `str`, `list`, `dict`).
    fn to_python<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        pdf_object_to_py(py, &self.inner, 0)
    }

    fn __len__(&self) -> PyResult<usize> {
        match &self.inner {
            Object::Array(items) => Ok(items.len()),
            Object::Dict(d) => Ok(d.len()),
            Object::Stream(s) => Ok(s.dict.len()),
            _ => Err(PyTypeError::new_err("PdfObject has no len()")),
        }
    }

    fn __getitem__(&self, key: &Bound<'_, PyAny>) -> PyResult<Self> {
        if let Some(d) = self.inner.as_dict() {
            let k: String = key.extract()?;
            return d
                .get(&k)
                .cloned()
                .map(Self::from)
                .ok_or_else(|| PyKeyError::new_err(k));
        }
        if let Some(items) = self.inner.as_array() {
            let idx: isize = key.extract()?;
            let len = items.len() as isize;
            let pos = if idx < 0 { len + idx } else { idx };
            if pos < 0 || pos >= len {
                return Err(pyo3::exceptions::PyIndexError::new_err(
                    "PdfObject array index out of range",
                ));
            }
            return Ok(Self::from(items[pos as usize].clone()));
        }
        Err(PyTypeError::new_err("PdfObject is not subscriptable"))
    }

    fn __repr__(&self) -> String {
        format!("PdfObject(kind={:?})", self.kind())
    }
}

fn pdf_object_to_py<'py>(
    py: Python<'py>,
    obj: &Object,
    depth: usize,
) -> PyResult<Bound<'py, PyAny>> {
    if depth > 64 {
        return Ok(py.None().into_bound(py));
    }
    match obj {
        Object::Null => Ok(py.None().into_bound(py)),
        Object::Bool(b) => Ok(b.into_pyobject(py)?.to_owned().into_any()),
        Object::Int(i) => Ok(i.into_pyobject(py)?.into_any()),
        Object::Real(r) => Ok(r.value().into_pyobject(py)?.into_any()),
        Object::String(s) => Ok(s.to_text().into_pyobject(py)?.into_any()),
        Object::Name(n) => Ok(n.to_text().into_owned().into_pyobject(py)?.into_any()),
        Object::Reference(r) => Ok((r.number, r.generation).into_pyobject(py)?.into_any()),
        Object::Array(items) => {
            let list = PyList::empty(py);
            for item in items.iter() {
                list.append(pdf_object_to_py(py, item, depth + 1)?)?;
            }
            Ok(list.into_any())
        }
        Object::Dict(d) => {
            let dict = PyDict::new(py);
            for (k, v) in d.iter() {
                dict.set_item(k.to_text().as_ref(), pdf_object_to_py(py, v, depth + 1)?)?;
            }
            Ok(dict.into_any())
        }
        Object::Stream(s) => {
            let dict = PyDict::new(py);
            for (k, v) in s.dict.iter() {
                dict.set_item(k.to_text().as_ref(), pdf_object_to_py(py, v, depth + 1)?)?;
            }
            Ok(dict.into_any())
        }
    }
}

// =========================================================================
// PdfGraftMap
// =========================================================================

/// Deduplicating cross-document object and page copier (mirrors `rupdf_pdf::syntax::Graft`).
#[pyclass(name = "PdfGraftMap")]
pub struct PyPdfGraftMap {
    inner: Graft,
}

#[pymethods]
impl PyPdfGraftMap {
    /// Starts a graft map copying objects and pages from `source`.
    #[new]
    fn new(source: &PyPdfDocument) -> Self {
        Self {
            inner: Graft::new(source.history.current()),
        }
    }

    /// Copies pages `pages` (0-based indices from source) into `target` before position `at`,
    /// deduplicating shared fonts, images, and cross-page links. Returns the new indirect object
    /// numbers.
    #[pyo3(signature = (target, pages, at = None))]
    fn graft_pages(
        &mut self,
        target: &mut PyPdfDocument,
        pages: Vec<usize>,
        at: Option<usize>,
    ) -> PyResult<Vec<u32>> {
        let pos = at.unwrap_or_else(|| target.history.current().page_count());
        let mut edit = target.history.begin("graft pages");
        let ids = self
            .inner
            .pages(&mut edit, &pages, pos)
            .map_err(map_syntax_err)?;
        target.history.commit(edit).map_err(map_syntax_err)?;
        Ok(ids.into_iter().map(|id| id.number).collect())
    }

    /// Copies an arbitrary [`PyPdfObject`] and its transitive indirect references into `target`.
    fn graft_object(
        &mut self,
        target: &mut PyPdfDocument,
        obj: &PyPdfObject,
    ) -> PyResult<PyPdfObject> {
        let mut edit = target.history.begin("graft object");
        let copied = self.inner.object(&mut edit, &obj.inner);
        target.history.commit(edit).map_err(map_syntax_err)?;
        Ok(PyPdfObject::from(copied))
    }

    fn __repr__(&self) -> &'static str {
        "PdfGraftMap()"
    }
}

// =========================================================================
// Annotation
// =========================================================================

/// A PDF page annotation (sticky note, highlight, square, free text, stamp, redaction, etc.).
#[pyclass(name = "Annotation")]
#[derive(Debug, Clone)]
pub struct PyAnnotation {
    pub(crate) inner: Annotation,
}

#[pymethods]
impl PyAnnotation {
    #[getter]
    fn subtype(&self) -> String {
        self.inner.subtype().to_text().into_owned()
    }

    #[getter]
    fn rect(&self) -> PyRect {
        PyRect::from(self.inner.rect())
    }

    #[getter]
    fn contents(&self) -> String {
        self.inner.contents()
    }

    #[getter]
    fn author(&self) -> Option<String> {
        self.inner.author()
    }

    #[getter]
    fn opacity(&self) -> f32 {
        self.inner.opacity()
    }

    #[getter]
    fn page(&self) -> usize {
        self.inner.page()
    }

    #[getter]
    fn xref(&self) -> Option<u32> {
        self.inner.id().map(|id| id.number)
    }

    fn __repr__(&self) -> String {
        format!(
            "Annotation(subtype={:?}, page={}, xref={:?})",
            self.subtype(),
            self.page(),
            self.xref()
        )
    }
}

// =========================================================================
// Widget
// =========================================================================

/// An interactive PDF AcroForm field / widget (text, checkbox, radio, combo, list, button, sig).
#[pyclass(name = "Widget")]
#[derive(Debug, Clone)]
pub struct PyWidget {
    pub(crate) field: Field,
    pub(crate) widget_index: usize,
}

#[pymethods]
impl PyWidget {
    #[getter]
    fn name(&self) -> &str {
        self.field.full_name()
    }

    #[getter]
    fn field_name(&self) -> &str {
        self.field.full_name()
    }

    #[getter]
    fn kind(&self) -> &'static str {
        self.field.kind().map_or("unknown", FieldKind::js_name)
    }

    #[getter]
    fn value(&self) -> String {
        self.field.value().to_plain_string()
    }

    #[getter]
    fn field_value(&self) -> String {
        self.field.value().to_plain_string()
    }

    #[getter]
    fn rect(&self) -> PyRect {
        self.field
            .widgets()
            .get(self.widget_index)
            .map_or_else(|| PyRect::from(Rect::default()), |w| PyRect::from(w.rect()))
    }

    #[getter]
    fn is_read_only(&self) -> bool {
        self.field.is_read_only()
    }

    #[getter]
    fn is_checked(&self) -> bool {
        self.field.is_checked()
    }

    #[getter]
    fn xref(&self) -> Option<u32> {
        self.field.id().map(|id| id.number)
    }

    fn __repr__(&self) -> String {
        format!(
            "Widget(name={:?}, kind={:?}, value={:?})",
            self.name(),
            self.kind(),
            self.value()
        )
    }
}

// =========================================================================
// SignatureReport
// =========================================================================

/// Verification result for one PDF digital signature.
#[pyclass(name = "SignatureReport")]
#[derive(Debug, Clone)]
pub struct PySignatureReport {
    pub(crate) inner: SignatureReport,
}

#[pymethods]
impl PySignatureReport {
    #[getter]
    fn field_name(&self) -> &str {
        &self.inner.field_name
    }

    #[getter]
    fn signer_name(&self) -> Option<&str> {
        self.inner.signer_name.as_deref()
    }

    #[getter]
    const fn digest_matches(&self) -> bool {
        self.inner.digest_matches
    }

    #[getter]
    fn is_valid(&self) -> bool {
        self.inner.digest_matches && self.inner.signature_check == SignatureCheck::Valid
    }

    fn __bool__(&self) -> bool {
        self.is_valid()
    }

    fn __repr__(&self) -> String {
        format!(
            "SignatureReport(field={:?}, valid={})",
            self.inner.field_name,
            self.is_valid()
        )
    }
}

// =========================================================================
// PdfDocument
// =========================================================================

/// Mutable PDF document with snapshot undo/redo history, page editing, object inspection,
/// annotations, interactive forms, XFDF export, and digital signature verification.
#[pyclass(name = "PdfDocument")]
pub struct PyPdfDocument {
    pub(crate) history: History,
}

impl PyPdfDocument {
    pub(crate) fn from_doc(doc: &Document) -> PyResult<Self> {
        if doc.needs_password() {
            return Err(map_rupdf_err(rupdf::Error::PasswordRequired));
        }
        let file = doc
            .pdf_file()
            .ok_or_else(|| map_rupdf_err(rupdf::Error::NotPdf))?
            .clone();
        Ok(Self {
            history: History::new(file),
        })
    }
}

#[pymethods]
impl PyPdfDocument {
    /// Creates a new empty PDF or opens one from a [`PyDocument`], filesystem `path`, or `data`
    /// bytes.
    #[new]
    #[pyo3(signature = (doc = None, *, path = None, data = None, password = None))]
    fn new(
        py: Python<'_>,
        doc: Option<&PyDocument>,
        path: Option<PathBuf>,
        data: Option<&[u8]>,
        password: Option<String>,
    ) -> PyResult<Self> {
        if let Some(d) = doc {
            return Self::from_doc(d.require_open()?);
        }
        if let Some(raw) = data {
            let mut opts = OpenOptions::default();
            opts.password = password;
            let shared: Arc<[u8]> = Arc::from(raw);
            let opened = py
                .allow_threads(move || Document::from_bytes(shared, Some("pdf"), &opts))
                .map_err(map_rupdf_err)?;
            return Self::from_doc(&opened);
        }
        if let Some(p) = path {
            let mut opts = OpenOptions::default();
            opts.password = password;
            let opened = py
                .allow_threads(move || Document::open_with(p, &opts))
                .map_err(map_rupdf_err)?;
            return Self::from_doc(&opened);
        }
        Ok(Self {
            history: History::new(PdfFile::empty()),
        })
    }

    /// Creates a [`PyPdfDocument`] from an unlocked PDF [`PyDocument`].
    #[staticmethod]
    fn from_document(doc: &PyDocument) -> PyResult<Self> {
        Self::from_doc(doc.require_open()?)
    }

    /// Snapshots the current state as a unified [`PyDocument`] for rendering, text, and search.
    fn to_document(&self) -> PyDocument {
        PyDocument {
            inner: Some(Document::from_pdf_file(
                self.history.current().clone(),
                &OpenOptions::default(),
            )),
        }
    }

    #[getter]
    fn version(&self) -> String {
        self.history.current().version().to_string()
    }

    #[getter]
    fn page_count(&self) -> usize {
        self.history.current().page_count()
    }

    #[getter]
    fn permissions(&self) -> i32 {
        self.history.current().permissions().to_entry()
    }

    #[getter]
    fn can_undo(&self) -> bool {
        self.history.undo_name().is_some()
    }

    #[getter]
    fn can_redo(&self) -> bool {
        self.history.redo_name().is_some()
    }

    /// Returns the PDF trailer dictionary as a [`PyPdfObject`].
    #[getter]
    fn trailer(&self) -> PyPdfObject {
        PyPdfObject::from(Object::from(self.history.current().trailer().clone()))
    }

    /// Returns the PDF document catalog (`/Root`) dictionary as a [`PyPdfObject`].
    #[getter]
    fn catalog(&self) -> PyPdfObject {
        PyPdfObject::from(Object::from(self.history.current().root()))
    }

    /// Lists all active indirect object numbers in rising order.
    fn object_ids(&self) -> Vec<u32> {
        self.history
            .current()
            .object_ids()
            .into_iter()
            .map(|id| id.number)
            .collect()
    }

    /// Reads indirect object `number` (generation `0`) as a [`PyPdfObject`].
    fn get_object(&self, number: u32) -> PyPdfObject {
        PyPdfObject::from(self.history.current().object(ObjRef::new(number, 0)))
    }

    /// Resolves indirect references in `obj` against this PDF.
    fn resolve(&self, obj: &PyPdfObject) -> PyPdfObject {
        PyPdfObject::from(self.history.current().resolve(&obj.inner))
    }

    /// Inserts a blank page of `width x height` points at 0-based position `at` (default end).
    #[pyo3(signature = (at = None, width = 595.0, height = 842.0))]
    fn insert_blank_page(&mut self, at: Option<usize>, width: f32, height: f32) -> PyResult<()> {
        if !(width.is_finite() && width > 0.0 && height.is_finite() && height > 0.0) {
            return Err(PyValueError::new_err("invalid page dimensions"));
        }
        let pos = at.unwrap_or_else(|| self.history.current().page_count());
        let mut edit = self.history.begin("insert blank page");
        let mut dict = Dict::new();
        dict.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::from(f64::from(width)),
                Object::from(f64::from(height)),
            ],
        );
        edit.insert_page(pos, dict).map_err(map_syntax_err)?;
        self.history.commit(edit).map_err(map_syntax_err)?;
        Ok(())
    }

    /// Deletes 0-based page `at`.
    fn delete_page(&mut self, at: usize) -> PyResult<()> {
        let mut edit = self.history.begin("delete page");
        edit.delete_page(at).map_err(map_syntax_err)?;
        self.history.commit(edit).map_err(map_syntax_err)?;
        Ok(())
    }

    /// Copies `pages` from `source` into `self` before position `at`.
    #[pyo3(signature = (source, pages, at = None))]
    fn graft_pages(
        &mut self,
        source: &Self,
        pages: Vec<usize>,
        at: Option<usize>,
    ) -> PyResult<Vec<u32>> {
        let mut map = PyPdfGraftMap::new(source);
        map.graft_pages(self, pages, at)
    }

    /// Undoes the last editing operation. Returns `True` if a step was undone.
    fn undo(&mut self) -> bool {
        self.history.undo().is_some()
    }

    /// Redoes the next editing operation. Returns `True` if a step was redone.
    fn redo(&mut self) -> bool {
        self.history.redo().is_some()
    }

    /// Lists all annotations on 0-based `page_index`.
    fn annotations(&self, page_index: usize) -> PyResult<Vec<PyAnnotation>> {
        list_annotations(self.history.current(), page_index)
            .map(|items| {
                items
                    .into_iter()
                    .map(|inner| PyAnnotation { inner })
                    .collect()
            })
            .map_err(map_interactive_err)
    }

    /// Creates a new annotation of `kind` (`"Text"`, `"Highlight"`, `"Square"`, `"FreeText"`,
    /// `"Stamp"`, `"Redact"`, etc.) on `page_index`.
    #[pyo3(signature = (page_index, kind, rect, contents = None, author = None))]
    fn create_annotation(
        &mut self,
        page_index: usize,
        kind: &str,
        rect: PyRect,
        contents: Option<&str>,
        author: Option<&str>,
    ) -> PyResult<PyAnnotation> {
        let annot_kind = AnnotationKind::from_name(kind)
            .ok_or_else(|| PyValueError::new_err(format!("unknown annotation kind: {kind}")))?;
        let mut edit = self.history.begin(format!("create {kind} annotation"));
        let mut looks = default_appearances();
        let mut builder = AnnotationEdit::create(&mut edit, page_index, annot_kind, rect.inner)
            .map_err(map_interactive_err)?;
        if let Some(c) = contents {
            builder.set_contents(c);
        }
        if let Some(a) = author {
            builder.set_author(a);
        }
        let id = builder.finish(&mut looks).map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        self.history.commit(edit).map_err(map_syntax_err)?;
        let inner = Annotation::find(self.history.current(), id).map_err(map_interactive_err)?;
        Ok(PyAnnotation { inner })
    }

    /// Updates the contents text of `annotation`.
    fn set_annotation_contents(
        &mut self,
        annotation: &mut PyAnnotation,
        contents: &str,
    ) -> PyResult<()> {
        let id = annotation
            .inner
            .id()
            .ok_or_else(|| PyValueError::new_err("annotation has no indirect object ID"))?;
        let mut edit = self.history.begin("edit annotation contents");
        let mut looks = default_appearances();
        let mut change = AnnotationEdit::new(&mut edit, id).map_err(map_interactive_err)?;
        change.set_contents(contents);
        change.finish(&mut looks).map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        self.history.commit(edit).map_err(map_syntax_err)?;
        annotation.inner =
            Annotation::find(self.history.current(), id).map_err(map_interactive_err)?;
        Ok(())
    }

    /// Deletes `annotation` from its page.
    fn delete_annotation(&mut self, annotation: &PyAnnotation) -> PyResult<()> {
        let id = annotation
            .inner
            .id()
            .ok_or_else(|| PyValueError::new_err("annotation has no indirect object ID"))?;
        let mut edit = self.history.begin("delete annotation");
        delete_annotation(&mut edit, annotation.inner.page(), id).map_err(map_interactive_err)?;
        self.history.commit(edit).map_err(map_syntax_err)?;
        Ok(())
    }

    /// Lists all interactive form fields / widgets in this PDF.
    fn widgets(&self) -> Vec<PyWidget> {
        Form::new(self.history.current())
            .fields()
            .into_iter()
            .map(|field| PyWidget {
                field,
                widget_index: 0,
            })
            .collect()
    }

    /// Finds an interactive form field by fully qualified dot-separated `name`, or `None`.
    fn find_widget(&self, name: &str) -> Option<PyWidget> {
        Form::new(self.history.current())
            .find(name)
            .map(|field| PyWidget {
                field,
                widget_index: 0,
            })
    }

    /// Creates a new interactive form field on `page_index`.
    fn create_widget(
        &mut self,
        page_index: usize,
        name: &str,
        kind: &str,
        rect: PyRect,
    ) -> PyResult<PyWidget> {
        let fkind = parse_field_kind(kind)?;
        let mut edit = self.history.begin(format!("create field {name}"));
        let mut looks = default_appearances();
        let id = FormEdit::new(&mut edit)
            .create_field(page_index, name, fkind, rect.inner, &mut looks)
            .map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        self.history.commit(edit).map_err(map_syntax_err)?;
        let field = Form::new(self.history.current())
            .find_by_id(id)
            .ok_or_else(|| PyValueError::new_err("created form field missing"))?;
        Ok(PyWidget {
            field,
            widget_index: 0,
        })
    }

    /// Sets the value of interactive form `widget`.
    fn set_widget_value(&mut self, widget: &mut PyWidget, value: &str) -> PyResult<()> {
        let id = widget
            .field
            .id()
            .ok_or_else(|| PyValueError::new_err("form field has no indirect object ID"))?;
        let fval = match widget.field.kind() {
            Some(FieldKind::CheckBox | FieldKind::RadioGroup) => {
                FieldValue::Button(value.to_owned())
            }
            _ => FieldValue::Text(value.to_owned()),
        };
        let mut edit = self.history.begin("set field value");
        let mut looks = default_appearances();
        FormEdit::new(&mut edit)
            .set_value(id, &fval, WritePolicy::EnforceReadOnly, &mut looks)
            .map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        self.history.commit(edit).map_err(map_syntax_err)?;
        if let Some(updated) = Form::new(self.history.current()).find_by_id(id) {
            widget.field = updated;
        }
        Ok(())
    }

    /// Exports annotations and form fields as XFDF XML.
    fn export_xfdf(&self) -> PyResult<String> {
        export_xfdf(self.history.current(), &ExportOptions::default()).map_err(map_protect_err)
    }

    /// Verifies all digital signatures in this PDF (releases the GIL).
    fn verify_signatures(&self, py: Python<'_>) -> PyResult<Vec<PySignatureReport>> {
        let file = self.history.current().clone();
        let reports = py
            .allow_threads(move || verify(&file, &VerifyOptions::default()))
            .map_err(map_protect_err)?;
        Ok(reports
            .into_iter()
            .map(|inner| PySignatureReport { inner })
            .collect())
    }

    /// Saves this PDF to `path` (releases the GIL).
    #[pyo3(signature = (path, incremental = false, garbage = 0, compress = true))]
    fn save(
        &self,
        py: Python<'_>,
        path: PathBuf,
        incremental: bool,
        garbage: u8,
        compress: bool,
    ) -> PyResult<()> {
        let file = self.history.current().clone();
        let opts = make_write_options(incremental, garbage, compress);
        py.allow_threads(move || save_pdf(&file, path, &opts))
            .map_err(map_syntax_err)
    }

    /// Serializes this PDF into `bytes` (releases the GIL).
    #[pyo3(signature = (incremental = false, garbage = 0, compress = true))]
    fn tobytes<'py>(
        &self,
        py: Python<'py>,
        incremental: bool,
        garbage: u8,
        compress: bool,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let file = self.history.current().clone();
        let opts = make_write_options(incremental, garbage, compress);
        let bytes = py
            .allow_threads(move || write_pdf(&file, &opts))
            .map_err(map_syntax_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    fn __len__(&self) -> usize {
        self.page_count()
    }

    fn __repr__(&self) -> String {
        format!(
            "PdfDocument(version={:?}, pages={})",
            self.version(),
            self.page_count()
        )
    }
}
