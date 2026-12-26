//! PDF-specific editing, low-level objects, grafting, annotations, interactive form widgets,
//! XFDF/FDF, optional-content layers, attachments, Factur-X / ZUGFeRD invoices, outlines,
//! invisible OCR layers, protection transforms, and digital signatures:
//! `PdfDocument`, `PdfPage`, `PdfObject`, `PdfGraftMap`, `Annotation`, `Widget`, and
//! `SignatureReport`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pyo3::exceptions::{PyIndexError, PyKeyError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use rupdf::{Document, OpenOptions};
use rupdf_core::{CancelToken, Point, Quad, Rect};
use rupdf_display::{Destination, DestinationView, LinkTarget, OutlineItem};
use rupdf_font::{FontLibrary, WritingMode};
use rupdf_pdf::content::{LayerState, LayerVisibility, Layers, TargetColors};
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances, Border, BorderEffect,
    BorderStyle, Color, Field, FieldKind, FieldValue, Form, FormEdit, InteractiveAppearances,
    PopupState, WritePolicy, annotations as list_annotations, delete_annotation, make_editable,
};
use rupdf_pdf::protect::{
    BakeOptions, Collection, CollectionView, DeduplicateOptions, EmbedInvoiceOptions,
    ExportOptions, ImageClassSettings, ImageCompression, ImageRewriteOptions, ImageSubSettings,
    ImportOptions, InvoiceProfile, InvoiceStandard, KeySigner, ObjectCategory, PageBox,
    PosterOptions, RecolorOptions, RedactOptions, RedactOverlay, RedactionArea, ResubsetOptions,
    SignOptions, SignatureCheck, SignatureReport, TrimOptions, VerifyOptions,
    apply_redact_annotations, attach_file, audit, bake, clear_signature, deduplicate,
    embed_invoice, export_fdf, export_xfdf, import_fdf, import_xfdf, list_attachments, poster,
    read_invoice, recolor, redact, remove_attachment, remove_collection, resubset_fonts,
    rewrite_images, set_collection, set_outline, sign_document, trim, verify,
};
use rupdf_pdf::resource::{Loader, LoaderOptions};
use rupdf_pdf::syntax::write::{save as save_pdf, write as write_pdf};
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, FileSpec, Graft, Name, ObjRef, Object, PdfString, Real,
    SyntaxError,
};
use rupdf_pdf::writer::{OcrLayerOptions, OcrLine, OcrPage, OcrWord, add_ocr_layer_to_page};

use crate::document::{PyDocument, make_write_options};
use crate::error::{
    map_interactive_err, map_protect_err, map_rupdf_err, map_syntax_err, map_write_pdf_err,
};
use crate::geometry::{PyPoint, PyQuad, PyRect};

/// Snapshot-based undo/redo history supporting both [`Edit`] commits and whole-file transforms.
#[derive(Debug, Clone)]
pub(crate) struct SnapshotHistory {
    steps: Vec<(String, PdfFile)>,
    position: usize,
}

impl SnapshotHistory {
    pub(crate) fn new(file: PdfFile) -> Self {
        Self {
            steps: vec![(String::new(), file)],
            position: 0,
        }
    }

    pub(crate) fn current(&self) -> &PdfFile {
        &self.steps[self.position].1
    }

    pub(crate) fn begin(&self) -> Edit {
        Edit::new(self.current())
    }

    pub(crate) fn push(&mut self, name: impl Into<String>, file: PdfFile) {
        self.steps.truncate(self.position + 1);
        self.steps.push((name.into(), file));
        self.position += 1;
    }

    pub(crate) const fn can_undo(&self) -> bool {
        self.position > 0
    }

    pub(crate) fn can_redo(&self) -> bool {
        self.position + 1 < self.steps.len()
    }

    pub(crate) fn undo(&mut self) -> Option<&PdfFile> {
        self.position = self.position.checked_sub(1)?;
        Some(self.current())
    }

    pub(crate) fn redo(&mut self) -> Option<&PdfFile> {
        if self.position + 1 >= self.steps.len() {
            return None;
        }
        self.position += 1;
        Some(self.current())
    }
}

fn default_loader_options() -> LoaderOptions {
    let mut opts = LoaderOptions::default();
    opts.fonts = Arc::new(FontLibrary::bundled().with_system_fonts());
    opts
}

fn default_appearances() -> Appearances {
    Appearances::new(default_loader_options())
}

fn default_loader(file: &PdfFile) -> Loader {
    Loader::new(file.clone(), default_loader_options())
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

fn parse_color_vec(values: &[f32]) -> PyResult<Option<Color>> {
    match values.len() {
        0 => Ok(None),
        1 | 3 | 4 => Color::from_components(values)
            .map(Some)
            .ok_or_else(|| PyValueError::new_err("invalid color component count")),
        n => Err(PyValueError::new_err(format!(
            "color requires 0, 1, 3, or 4 float components in [0, 1], got {n}"
        ))),
    }
}

fn parse_border_style(name: &str) -> PyResult<BorderStyle> {
    match name.trim().to_ascii_uppercase().as_str() {
        "S" | "SOLID" => Ok(BorderStyle::Solid),
        "D" | "DASHED" => Ok(BorderStyle::Dashed),
        "B" | "BEVELED" => Ok(BorderStyle::Beveled),
        "I" | "INSET" => Ok(BorderStyle::Inset),
        "U" | "UNDERLINE" => Ok(BorderStyle::Underline),
        other => Err(PyValueError::new_err(format!(
            "unknown annotation border style: {other}"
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
    fn array(items: Vec<Self>) -> Self {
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
                return Err(PyIndexError::new_err("PdfObject array index out of range"));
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
        let file = source.current_file();
        Self {
            inner: Graft::new(&file),
        }
    }

    /// Copies pages `pages` (0-based indices from source) into `target` before position `at`,
    /// deduplicating shared fonts, images, and cross-page links. Returns the new indirect object
    /// numbers.
    #[pyo3(signature = (target, pages, at = None))]
    fn graft_pages(
        &mut self,
        target: &PyPdfDocument,
        pages: Vec<usize>,
        at: Option<usize>,
    ) -> PyResult<Vec<u32>> {
        let mut guard = target.history.lock().expect("history lock poisoned");
        let pos = at.unwrap_or_else(|| guard.current().page_count());
        let mut edit = guard.begin();
        let ids = self
            .inner
            .pages(&mut edit, &pages, pos)
            .map_err(map_syntax_err)?;
        guard.push("graft pages", edit.commit());
        Ok(ids.into_iter().map(|id| id.number).collect())
    }

    /// Copies an arbitrary [`PyPdfObject`] and its transitive indirect references into `target`.
    fn graft_object(&mut self, target: &PyPdfDocument, obj: &PyPdfObject) -> PyResult<PyPdfObject> {
        let mut guard = target.history.lock().expect("history lock poisoned");
        let mut edit = guard.begin();
        let copied = self.inner.object(&mut edit, &obj.inner);
        guard.push("graft object", edit.commit());
        Ok(PyPdfObject::from(copied))
    }

    fn __repr__(&self) -> &'static str {
        "PdfGraftMap()"
    }
}

// =========================================================================
// Annotation (full read-write)
// =========================================================================

/// A PDF page annotation (sticky note, highlight, square, free text, stamp, redaction, etc.)
/// supporting direct read-write mutations backed by its owning [`PyPdfDocument`].
#[pyclass(name = "Annotation")]
#[derive(Debug, Clone)]
pub struct PyAnnotation {
    pub(crate) inner: Annotation,
    pub(crate) history: Option<Arc<Mutex<SnapshotHistory>>>,
}

impl PyAnnotation {
    fn mutate<F>(&mut self, op_name: &str, f: F) -> PyResult<()>
    where
        F: FnOnce(&mut AnnotationEdit<'_>) -> PyResult<()>,
    {
        let hist_arc =
            self.history.as_ref().cloned().ok_or_else(|| {
                PyValueError::new_err("annotation is detached from a PdfDocument")
            })?;
        let mut guard = hist_arc.lock().expect("history lock poisoned");
        let mut edit = guard.begin();
        let id = match self.inner.id() {
            Some(existing) => existing,
            None => make_editable(&mut edit, self.inner.page(), self.inner.index())
                .map_err(map_interactive_err)?,
        };
        let mut looks = default_appearances();
        let mut change = AnnotationEdit::new(&mut edit, id).map_err(map_interactive_err)?;
        f(&mut change)?;
        change.finish(&mut looks).map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        guard.push(op_name, edit.commit());
        self.inner = Annotation::find(guard.current(), id).map_err(map_interactive_err)?;
        Ok(())
    }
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

    /// PyMuPDF-compatible alias for [`Self::author`] (`/T`).
    #[getter]
    fn title(&self) -> Option<String> {
        self.inner.author()
    }

    #[getter]
    fn opacity(&self) -> f32 {
        self.inner.opacity()
    }

    #[getter]
    fn flags(&self) -> u32 {
        self.inner.flags().bits()
    }

    #[getter]
    fn is_open(&self) -> bool {
        self.inner.is_open()
    }

    #[getter]
    fn colors<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        let stroke = self
            .inner
            .color()
            .filter(|c| !c.is_transparent())
            .map(|c| c.components().to_vec());
        let fill = self
            .inner
            .interior_color()
            .filter(|c| !c.is_transparent())
            .map(|c| c.components().to_vec());
        d.set_item("stroke", stroke)?;
        d.set_item("fill", fill)?;
        Ok(d)
    }

    #[getter]
    fn border<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let b = self.inner.border();
        let d = PyDict::new(py);
        d.set_item("width", b.width)?;
        d.set_item("style", b.style.name())?;
        d.set_item("dashes", b.dash)?;
        let clouds = match b.effect {
            BorderEffect::None => 0.0_f32,
            BorderEffect::Cloudy(i) => i,
        };
        d.set_item("clouds", clouds)?;
        Ok(d)
    }

    #[getter]
    fn vertices(&self) -> Vec<PyPoint> {
        self.inner
            .vertices()
            .into_iter()
            .map(PyPoint::from)
            .collect()
    }

    #[getter]
    fn quad_points(&self) -> Vec<PyQuad> {
        self.inner.quads().into_iter().map(PyQuad::from).collect()
    }

    #[getter]
    fn line(&self) -> Option<(PyPoint, PyPoint)> {
        self.inner
            .line()
            .map(|(a, b)| (PyPoint::from(a), PyPoint::from(b)))
    }

    #[getter]
    fn page(&self) -> usize {
        self.inner.page()
    }

    #[getter]
    fn xref(&self) -> Option<u32> {
        self.inner.id().map(|id| id.number)
    }

    /// Moves and resizes this annotation to `rect`.
    fn set_rect(&mut self, rect: PyRect) -> PyResult<()> {
        self.mutate("set annotation rect", |ed| {
            ed.set_rect(rect.inner);
            Ok(())
        })
    }

    /// Updates the plain-text contents (`/Contents`) of this annotation.
    fn set_contents(&mut self, contents: &str) -> PyResult<()> {
        self.mutate("set annotation contents", |ed| {
            ed.set_contents(contents);
            Ok(())
        })
    }

    /// Updates the title / author (`/T`) of this annotation.
    fn set_title(&mut self, title: &str) -> PyResult<()> {
        self.set_author(title)
    }

    /// Updates the author (`/T`) of this annotation.
    fn set_author(&mut self, author: &str) -> PyResult<()> {
        self.mutate("set annotation author", |ed| {
            ed.set_author(author);
            Ok(())
        })
    }

    /// Updates stroke (`/C`) and/or interior fill (`/IC`) colors (`[g]`, `[r, g, b]`, or
    /// `[c, m, y, k]` in `0.0..=1.0`; empty sequence clears the color).
    /// Accepts either a dict `{"stroke": [...], "fill": [...]}`, a stroke sequence `[r, g, b]`,
    /// or `stroke=...` / `fill=...` keyword arguments.
    #[pyo3(signature = (colors = None, *, stroke = None, fill = None))]
    fn set_colors(
        &mut self,
        colors: Option<&Bound<'_, PyAny>>,
        stroke: Option<Vec<f32>>,
        fill: Option<Vec<f32>>,
    ) -> PyResult<()> {
        let mut stroke_arg = stroke;
        let mut fill_arg = fill;
        if let Some(c) = colors {
            if let Ok(dict) = c.downcast::<PyDict>() {
                if stroke_arg.is_none()
                    && let Some(s) = dict.get_item("stroke")?
                {
                    stroke_arg = if s.is_none() {
                        Some(Vec::new())
                    } else {
                        Some(s.extract::<Vec<f32>>()?)
                    };
                }
                if fill_arg.is_none()
                    && let Some(f) = dict.get_item("fill")?
                {
                    fill_arg = if f.is_none() {
                        Some(Vec::new())
                    } else {
                        Some(f.extract::<Vec<f32>>()?)
                    };
                }
            } else {
                stroke_arg = Some(c.extract::<Vec<f32>>()?);
            }
        }
        let parsed_stroke = stroke_arg.as_deref().map(parse_color_vec).transpose()?;
        let parsed_fill = fill_arg.as_deref().map(parse_color_vec).transpose()?;
        self.mutate("set annotation colors", |ed| {
            if let Some(sc) = parsed_stroke {
                ed.set_color(sc);
            }
            if let Some(fc) = parsed_fill {
                ed.set_interior_color(fc);
            }
            Ok(())
        })
    }

    /// Updates the opacity (`0.0..=1.0`) of this annotation.
    fn set_opacity(&mut self, opacity: f32) -> PyResult<()> {
        self.mutate("set annotation opacity", |ed| {
            ed.set_opacity(opacity);
            Ok(())
        })
    }

    /// Updates the border (`width`, `style`, `dashes`, `clouds`) of this annotation.
    /// Accepts either a dict `{"width": 2.0, "style": "D", "dashes": [3.0], "clouds": 0.0}`,
    /// a float `width`, or keyword arguments.
    #[pyo3(signature = (border = None, *, width = None, style = None, dashes = None, clouds = None))]
    fn set_border(
        &mut self,
        border: Option<&Bound<'_, PyAny>>,
        width: Option<f32>,
        style: Option<&str>,
        dashes: Option<Vec<f32>>,
        clouds: Option<f32>,
    ) -> PyResult<()> {
        let mut cur = self.inner.border();
        if let Some(b_obj) = border {
            if let Ok(dict) = b_obj.downcast::<PyDict>() {
                if let Some(w) = dict.get_item("width")?
                    && !w.is_none()
                {
                    cur.width = w.extract::<f32>()?.max(0.0);
                }
                if let Some(st) = dict.get_item("style")?
                    && !st.is_none()
                {
                    cur.style = parse_border_style(&st.extract::<String>()?)?;
                }
                if let Some(da) = dict.get_item("dashes")?
                    && !da.is_none()
                {
                    cur.dash = da.extract::<Vec<f32>>()?;
                    if !cur.dash.is_empty() && style.is_none() {
                        cur.style = BorderStyle::Dashed;
                    }
                }
                if let Some(cl) = dict.get_item("clouds")?
                    && !cl.is_none()
                {
                    let cval = cl.extract::<f32>()?;
                    cur.effect = if cval > 0.0 {
                        BorderEffect::Cloudy(cval)
                    } else {
                        BorderEffect::None
                    };
                }
            } else {
                cur.width = b_obj.extract::<f32>()?.max(0.0);
            }
        }
        if let Some(w) = width {
            cur.width = w.max(0.0);
        }
        if let Some(da) = dashes {
            cur.dash = da;
            if !cur.dash.is_empty() && style.is_none() {
                cur.style = BorderStyle::Dashed;
            }
        }
        if let Some(st) = style {
            cur.style = parse_border_style(st)?;
        }
        if let Some(cl) = clouds {
            cur.effect = if cl > 0.0 {
                BorderEffect::Cloudy(cl)
            } else {
                BorderEffect::None
            };
        }
        let updated_border = Border { ..cur };
        self.mutate("set annotation border", |ed| {
            ed.set_border(&updated_border);
            Ok(())
        })
    }

    /// Updates the raw PDF annotation flags (`/F`) bitmask.
    fn set_flags(&mut self, flags: u32) -> PyResult<()> {
        self.mutate("set annotation flags", |ed| {
            ed.set_flags(AnnotationFlags::from_bits(flags));
            Ok(())
        })
    }

    /// Sets polygon or polyline vertices (`/Vertices`).
    fn set_vertices(&mut self, points: Vec<PyPoint>) -> PyResult<()> {
        let pts: Vec<Point> = points.into_iter().map(|p| p.inner).collect();
        self.mutate("set annotation vertices", |ed| {
            ed.set_vertices(&pts);
            Ok(())
        })
    }

    /// Sets text-markup, link, or redaction quadrilaterals (`/QuadPoints`).
    fn set_quad_points(&mut self, quads: Vec<PyQuad>) -> PyResult<()> {
        let qs: Vec<Quad> = quads.into_iter().map(|q| q.inner).collect();
        self.mutate("set annotation quad points", |ed| {
            ed.set_quads(&qs);
            Ok(())
        })
    }

    /// Sets the start and end points (`/L`) of a line annotation.
    fn set_line(&mut self, start: PyPoint, end: PyPoint) -> PyResult<()> {
        self.mutate("set annotation line", |ed| {
            ed.set_line(start.inner, end.inner);
            Ok(())
        })
    }

    /// Sets whether a sticky note or popup window is initially open (`/Open`).
    fn set_open(&mut self, is_open: bool) -> PyResult<()> {
        let state = if is_open {
            PopupState::Open
        } else {
            PopupState::Closed
        };
        self.mutate("set annotation open", |ed| {
            ed.set_open(state);
            Ok(())
        })
    }

    /// Rebuilds the normal appearance stream (`/AP /N`) of this annotation and refreshes state.
    fn update(&mut self) -> PyResult<()> {
        let hist_arc =
            self.history.as_ref().cloned().ok_or_else(|| {
                PyValueError::new_err("annotation is detached from a PdfDocument")
            })?;
        let mut guard = hist_arc.lock().expect("history lock poisoned");
        let mut edit = guard.begin();
        let id = match self.inner.id() {
            Some(existing) => existing,
            None => make_editable(&mut edit, self.inner.page(), self.inner.index())
                .map_err(map_interactive_err)?,
        };
        let mut looks = default_appearances();
        looks.update(&mut edit, id).map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        guard.push("update annotation", edit.commit());
        self.inner = Annotation::find(guard.current(), id).map_err(map_interactive_err)?;
        Ok(())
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
// PdfPage (mutable page view over PdfDocument)
// =========================================================================

/// Mutable handle to one page of a [`PyPdfDocument`] supporting annotation CRUD, widgets,
/// redaction, and invisible OCR layer insertion.
#[pyclass(name = "PdfPage")]
#[derive(Clone)]
pub struct PyPdfPage {
    pub(crate) history: Arc<Mutex<SnapshotHistory>>,
    pub(crate) page_index: usize,
}

#[pymethods]
impl PyPdfPage {
    #[getter]
    const fn index(&self) -> usize {
        self.page_index
    }

    #[getter]
    const fn number(&self) -> usize {
        self.page_index
    }

    #[getter]
    fn rect(&self) -> PyResult<PyRect> {
        let guard = self.history.lock().expect("history lock poisoned");
        let file = guard.current();
        let page = file.page(self.page_index).map_err(map_syntax_err)?;
        let size = page.geometry(file).size();
        Ok(PyRect::from(Rect::new(0.0, 0.0, size.0, size.1)))
    }

    #[getter]
    fn bounds(&self) -> PyResult<PyRect> {
        self.rect()
    }

    /// Lists all annotations on this page.
    fn annotations(&self) -> PyResult<Vec<PyAnnotation>> {
        let guard = self.history.lock().expect("history lock poisoned");
        list_annotations(guard.current(), self.page_index)
            .map(|items| {
                items
                    .into_iter()
                    .map(|inner| PyAnnotation {
                        inner,
                        history: Some(Arc::clone(&self.history)),
                    })
                    .collect()
            })
            .map_err(map_interactive_err)
    }

    /// Alias for [`Self::annotations`].
    fn annots(&self) -> PyResult<Vec<PyAnnotation>> {
        self.annotations()
    }

    /// Creates a new annotation on this page.
    #[pyo3(signature = (kind, rect, contents = None, author = None))]
    fn add_annot(
        &self,
        kind: &str,
        rect: PyRect,
        contents: Option<&str>,
        author: Option<&str>,
    ) -> PyResult<PyAnnotation> {
        create_annot_on_history(&self.history, self.page_index, kind, rect, contents, author)
    }

    /// Deletes `annotation` from this page.
    fn delete_annot(&self, annotation: &PyAnnotation) -> PyResult<()> {
        delete_annot_on_history(&self.history, annotation)
    }

    /// Lists form widgets located on this page.
    fn widgets(&self) -> Vec<PyWidget> {
        let guard = self.history.lock().expect("history lock poisoned");
        let mut out = Vec::new();
        for field in Form::new(guard.current()).fields() {
            for (widx, w) in field.widgets().iter().enumerate() {
                if w.page() == Some(self.page_index) {
                    out.push(PyWidget {
                        field: field.clone(),
                        widget_index: widx,
                    });
                }
            }
        }
        out
    }

    /// Permanently redacts `rects` (or pending `/Redact` annotations when `rects` is `None`) on
    /// this page.
    #[pyo3(signature = (rects = None, *, overlay_text = None))]
    fn redact(
        &self,
        py: Python<'_>,
        rects: Option<&Bound<'_, PyAny>>,
        overlay_text: Option<&str>,
    ) -> PyResult<()> {
        let pdf = PyPdfDocument {
            history: Arc::clone(&self.history),
        };
        if let Some(r_any) = rects {
            let idx_obj = self.page_index.into_pyobject(py)?.into_any();
            pdf.redact(py, Some(&idx_obj), Some(r_any), overlay_text)
        } else {
            pdf.redact(py, None, None, overlay_text)
        }
    }

    /// Adds an invisible searchable OCR text layer (`Tr = 3`) onto this page.
    #[pyo3(signature = (words, *, language = None))]
    fn add_ocr_layer(&self, words: &Bound<'_, PyAny>, language: Option<&str>) -> PyResult<()> {
        let pdf = PyPdfDocument {
            history: Arc::clone(&self.history),
        };
        pdf.add_ocr_layer(self.page_index, words, language)
    }

    fn __repr__(&self) -> String {
        format!("PdfPage(index={})", self.page_index)
    }
}

// =========================================================================
// Shared Annotation & Layer Helpers
// =========================================================================

fn create_annot_on_history(
    history: &Arc<Mutex<SnapshotHistory>>,
    page_index: usize,
    kind: &str,
    rect: PyRect,
    contents: Option<&str>,
    author: Option<&str>,
) -> PyResult<PyAnnotation> {
    let annot_kind = AnnotationKind::from_name(kind)
        .ok_or_else(|| PyValueError::new_err(format!("unknown annotation kind: {kind}")))?;
    let mut guard = history.lock().expect("history lock poisoned");
    let mut edit = guard.begin();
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
    guard.push(format!("create {kind} annotation"), edit.commit());
    let inner = Annotation::find(guard.current(), id).map_err(map_interactive_err)?;
    Ok(PyAnnotation {
        inner,
        history: Some(Arc::clone(history)),
    })
}

fn delete_annot_on_history(
    history: &Arc<Mutex<SnapshotHistory>>,
    annotation: &PyAnnotation,
) -> PyResult<()> {
    let mut guard = history.lock().expect("history lock poisoned");
    let mut edit = guard.begin();
    let id = match annotation.inner.id() {
        Some(existing) => existing,
        None => make_editable(&mut edit, annotation.inner.page(), annotation.inner.index())
            .map_err(map_interactive_err)?,
    };
    delete_annotation(&mut edit, annotation.inner.page(), id).map_err(map_interactive_err)?;
    guard.push("delete annotation", edit.commit());
    Ok(())
}

fn apply_layer_visibility(file: &PdfFile, index: usize, visible: bool) -> PyResult<PdfFile> {
    let layers = Arc::new(Layers::read(file));
    let target_id = layers
        .layers()
        .get(index)
        .map(|l| l.id)
        .ok_or_else(|| PyIndexError::new_err(format!("layer index {index} out of range")))?;

    let mut state = LayerState::new(Arc::clone(&layers));
    state.set_visibility(
        target_id,
        if visible {
            LayerVisibility::Shown
        } else {
            LayerVisibility::Hidden
        },
    );

    let mut on_refs: Vec<Object> = Vec::new();
    let mut off_refs: Vec<Object> = Vec::new();
    for layer in layers.layers() {
        if state.visibility(layer.id) == Some(LayerVisibility::Hidden) {
            off_refs.push(Object::Reference(layer.id));
        } else {
            on_refs.push(Object::Reference(layer.id));
        }
    }

    let mut edit = Edit::new(file);
    let root = file.root();
    let ocp_entry = root.get("OCProperties").cloned();
    let mut ocp_dict = file
        .get(&root, "OCProperties")
        .as_dict()
        .cloned()
        .unwrap_or_default();
    let d_ref = ocp_dict.get("D").and_then(Object::as_reference);
    let mut d_dict = file
        .get(&ocp_dict, "D")
        .as_dict()
        .cloned()
        .unwrap_or_default();
    d_dict.set("BaseState", Object::name("ON"));
    d_dict.set("ON", on_refs);
    d_dict.set("OFF", off_refs);

    if let Some(d_id) = d_ref {
        edit.set(d_id, d_dict);
    } else {
        ocp_dict.set("D", d_dict);
        if let Some(ocp_id) = ocp_entry.as_ref().and_then(Object::as_reference) {
            edit.set(ocp_id, ocp_dict);
        } else {
            edit.update_root(|r| r.set("OCProperties", ocp_dict));
        }
    }
    Ok(edit.commit())
}

const fn category_name(cat: ObjectCategory) -> &'static str {
    match cat {
        ObjectCategory::Pages => "pages",
        ObjectCategory::ContentStreams => "content_streams",
        ObjectCategory::Images => "images",
        ObjectCategory::Forms => "forms",
        ObjectCategory::Fonts => "fonts",
        ObjectCategory::ColorSpaces => "color_spaces",
        ObjectCategory::ShadingsAndPatterns => "shadings_and_patterns",
        ObjectCategory::ExtGStates => "ext_gstates",
        ObjectCategory::Annotations => "annotations",
        ObjectCategory::FormFields => "form_fields",
        ObjectCategory::Signatures => "signatures",
        ObjectCategory::Structure => "structure",
        ObjectCategory::Metadata => "metadata",
        ObjectCategory::Navigation => "navigation",
        ObjectCategory::EmbeddedFiles => "embedded_files",
        _ => "other",
    }
}

const fn invoice_standard_name(std: InvoiceStandard) -> &'static str {
    match std {
        InvoiceStandard::Zugferd1 => "zugferd1",
        InvoiceStandard::Zugferd2 => "zugferd2",
        InvoiceStandard::FacturX => "factur-x",
        InvoiceStandard::XRechnung => "xrechnung",
        InvoiceStandard::OrderX => "order-x",
        _ => "factur-x",
    }
}

fn parse_invoice_standard(name: &str) -> PyResult<InvoiceStandard> {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "factur-x" | "facturx" => Ok(InvoiceStandard::FacturX),
        "zugferd2" | "zugferd" | "zugferd-2" => Ok(InvoiceStandard::Zugferd2),
        "zugferd1" | "zugferd-1" => Ok(InvoiceStandard::Zugferd1),
        "xrechnung" => Ok(InvoiceStandard::XRechnung),
        "order-x" | "orderx" => Ok(InvoiceStandard::OrderX),
        other => Err(PyValueError::new_err(format!(
            "unknown invoice standard: {other}"
        ))),
    }
}

fn extract_rect_any(obj: &Bound<'_, PyAny>) -> PyResult<Rect> {
    if let Ok(r) = obj.extract::<PyRect>() {
        return Ok(r.inner);
    }
    let (x0, y0, x1, y1): (f32, f32, f32, f32) = obj.extract()?;
    Ok(Rect::new(x0, y0, x1, y1))
}

fn parse_py_outline_items(items: &Bound<'_, PyAny>) -> PyResult<Vec<OutlineItem>> {
    let seq: Vec<Bound<'_, PyAny>> = items.extract()?;
    if seq.is_empty() {
        return Ok(Vec::new());
    }
    if seq[0].downcast::<PyDict>().is_ok() {
        let mut out = Vec::with_capacity(seq.len());
        for entry in &seq {
            let d = entry
                .downcast::<PyDict>()
                .map_err(|_| PyTypeError::new_err("outline items must all be dicts or tuples"))?;
            let title = d
                .get_item("title")?
                .and_then(|v| (!v.is_none()).then(|| v.extract::<String>()))
                .transpose()?
                .unwrap_or_default();
            let open = d
                .get_item("open")?
                .and_then(|v| (!v.is_none()).then(|| v.extract::<bool>()))
                .transpose()?
                .unwrap_or(true);
            let bold = d
                .get_item("bold")?
                .and_then(|v| (!v.is_none()).then(|| v.extract::<bool>()))
                .transpose()?
                .unwrap_or(false);
            let italic = d
                .get_item("italic")?
                .and_then(|v| (!v.is_none()).then(|| v.extract::<bool>()))
                .transpose()?
                .unwrap_or(false);
            let uri = d
                .get_item("uri")?
                .and_then(|v| (!v.is_none()).then(|| v.extract::<String>()))
                .transpose()?
                .filter(|s| !s.is_empty());
            let page = d
                .get_item("page")?
                .and_then(|v| (!v.is_none()).then(|| v.extract::<usize>()))
                .transpose()?;
            let target = if let Some(u) = uri {
                Some(LinkTarget::Uri(u))
            } else {
                page.map(|p| {
                    LinkTarget::Internal(Destination {
                        page: p,
                        view: DestinationView::Fit,
                    })
                })
            };
            let children = match d.get_item("children")? {
                Some(c) if !c.is_none() => parse_py_outline_items(&c)?,
                _ => Vec::new(),
            };
            out.push(OutlineItem {
                title,
                target,
                open,
                bold,
                italic,
                color: None,
                children,
            });
        }
        return Ok(out);
    }

    // Also support flat `[level, title, page]` TOC sequences (1-based level, 0-based page).
    let mut stack: Vec<(usize, OutlineItem)> = Vec::new();
    for entry in &seq {
        let (level_raw, title, page): (usize, String, usize) = entry.extract()?;
        let level = level_raw.max(1);
        let node = OutlineItem {
            title,
            target: Some(LinkTarget::Internal(Destination {
                page,
                view: DestinationView::Fit,
            })),
            open: true,
            bold: false,
            italic: false,
            color: None,
            children: Vec::new(),
        };
        while stack.last().is_some_and(|(lvl, _)| *lvl >= level) {
            if let Some((_, finished)) = stack.pop() {
                if let Some((_, parent)) = stack.last_mut() {
                    parent.children.push(finished);
                } else {
                    stack.push((1, finished));
                    break;
                }
            }
        }
        stack.push((level, node));
    }
    while stack.len() > 1 {
        if let Some((lvl, finished)) = stack.pop() {
            if let Some((plvl, parent)) = stack.last_mut()
                && *plvl < lvl
            {
                parent.children.push(finished);
            } else {
                let mut roots: Vec<OutlineItem> = stack.into_iter().map(|(_, item)| item).collect();
                roots.push(finished);
                return Ok(roots);
            }
        }
    }
    Ok(stack.into_iter().map(|(_, item)| item).collect())
}

// =========================================================================
// PdfDocument
// =========================================================================

/// Mutable PDF document with snapshot undo/redo history, page editing, object inspection,
/// full read-write annotations, interactive forms, XFDF/FDF round-trip, optional-content layers,
/// embedded attachments & portfolios, Factur-X / ZUGFeRD invoices, outlines, OCR layers,
/// whole-document transforms (`bake`, `redact`, `rewrite_images`, `subset_fonts`, `deduplicate`,
/// `recolor`, `trim`, `poster`, `audit`), and PKCS#12 signing & verification.
#[pyclass(name = "PdfDocument")]
#[derive(Clone)]
pub struct PyPdfDocument {
    pub(crate) history: Arc<Mutex<SnapshotHistory>>,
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
            history: Arc::new(Mutex::new(SnapshotHistory::new(file))),
        })
    }

    pub(crate) fn current_file(&self) -> PdfFile {
        self.history
            .lock()
            .expect("history lock poisoned")
            .current()
            .clone()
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
            history: Arc::new(Mutex::new(SnapshotHistory::new(PdfFile::empty()))),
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
                self.current_file(),
                &OpenOptions::default(),
            )),
        }
    }

    /// Loads mutable page `page_index` as a [`PyPdfPage`].
    fn load_page(&self, page_index: usize) -> PyResult<PyPdfPage> {
        let count = self.page_count();
        if page_index >= count {
            return Err(PyIndexError::new_err(format!(
                "page index {page_index} out of range (page_count={count})"
            )));
        }
        Ok(PyPdfPage {
            history: Arc::clone(&self.history),
            page_index,
        })
    }

    fn __getitem__(&self, index: isize) -> PyResult<PyPdfPage> {
        let count = self.page_count() as isize;
        let resolved = if index < 0 { count + index } else { index };
        if resolved < 0 || resolved >= count {
            return Err(PyIndexError::new_err(format!(
                "page index {index} out of range (page_count={count})"
            )));
        }
        Ok(PyPdfPage {
            history: Arc::clone(&self.history),
            page_index: resolved as usize,
        })
    }

    #[getter]
    fn version(&self) -> String {
        self.current_file().version().to_string()
    }

    #[getter]
    fn page_count(&self) -> usize {
        self.current_file().page_count()
    }

    #[getter]
    fn permissions(&self) -> i32 {
        self.current_file().permissions().to_entry()
    }

    #[getter]
    fn can_undo(&self) -> bool {
        self.history
            .lock()
            .expect("history lock poisoned")
            .can_undo()
    }

    #[getter]
    fn can_redo(&self) -> bool {
        self.history
            .lock()
            .expect("history lock poisoned")
            .can_redo()
    }

    /// Returns the PDF trailer dictionary as a [`PyPdfObject`].
    #[getter]
    fn trailer(&self) -> PyPdfObject {
        PyPdfObject::from(Object::from(self.current_file().trailer().clone()))
    }

    /// Returns the PDF document catalog (`/Root`) dictionary as a [`PyPdfObject`].
    #[getter]
    fn catalog(&self) -> PyPdfObject {
        PyPdfObject::from(Object::from(self.current_file().root()))
    }

    /// Lists all active indirect object numbers in rising order.
    fn object_ids(&self) -> Vec<u32> {
        self.current_file()
            .object_ids()
            .into_iter()
            .map(|id| id.number)
            .collect()
    }

    /// Reads indirect object `number` (generation `0`) as a [`PyPdfObject`].
    fn get_object(&self, number: u32) -> PyPdfObject {
        PyPdfObject::from(self.current_file().object(ObjRef::new(number, 0)))
    }

    /// Resolves indirect references in `obj` against this PDF.
    fn resolve(&self, obj: &PyPdfObject) -> PyPdfObject {
        PyPdfObject::from(self.current_file().resolve(&obj.inner))
    }

    /// Inserts a blank page of `width x height` points at 0-based position `at` (default end).
    #[pyo3(signature = (at = None, width = 595.0, height = 842.0))]
    fn insert_blank_page(&self, at: Option<usize>, width: f32, height: f32) -> PyResult<()> {
        if !(width.is_finite() && width > 0.0 && height.is_finite() && height > 0.0) {
            return Err(PyValueError::new_err("invalid page dimensions"));
        }
        let mut guard = self.history.lock().expect("history lock poisoned");
        let pos = at.unwrap_or_else(|| guard.current().page_count());
        let mut edit = guard.begin();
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
        dict.set("Resources", Dict::new());
        edit.insert_page(pos, dict).map_err(map_syntax_err)?;
        guard.push("insert blank page", edit.commit());
        Ok(())
    }

    /// Deletes 0-based page `at`.
    fn delete_page(&self, at: usize) -> PyResult<()> {
        let mut guard = self.history.lock().expect("history lock poisoned");
        let mut edit = guard.begin();
        edit.delete_page(at).map_err(map_syntax_err)?;
        guard.push("delete page", edit.commit());
        Ok(())
    }

    /// Moves 0-based page `from_index` to `to_index`.
    fn move_page(&self, from_index: usize, to_index: usize) -> PyResult<()> {
        let mut guard = self.history.lock().expect("history lock poisoned");
        let count = guard.current().page_count();
        if from_index >= count || to_index >= count {
            return Err(map_syntax_err(SyntaxError::PageOutOfRange {
                index: from_index.max(to_index),
                count,
            }));
        }
        if from_index == to_index {
            return Ok(());
        }
        let mut order: Vec<usize> = (0..count).collect();
        let moved = order.remove(from_index);
        order.insert(to_index, moved);
        let mut edit = guard.begin();
        edit.rearrange_pages(&order).map_err(map_syntax_err)?;
        guard.push("move page", edit.commit());
        Ok(())
    }

    /// Merges all pages from `source` (`PdfDocument` or `Document`) into `self` at `at` (default
    /// end), deduplicating shared resources.
    #[pyo3(signature = (source, *, at = None))]
    fn merge_pdf(&self, source: &Bound<'_, PyAny>, at: Option<usize>) -> PyResult<()> {
        let src_file = if let Ok(src_pdf) = source.extract::<PyRef<'_, Self>>() {
            src_pdf.current_file()
        } else if let Ok(src_doc) = source.extract::<PyRef<'_, PyDocument>>() {
            src_doc
                .require_open()?
                .pdf_file()
                .ok_or_else(|| map_rupdf_err(rupdf::Error::NotPdf))?
                .clone()
        } else {
            return Err(PyTypeError::new_err(
                "merge_pdf expects a PdfDocument or PDF Document",
            ));
        };
        let src_count = src_file.page_count();
        if src_count == 0 {
            return Ok(());
        }
        let pages: Vec<usize> = (0..src_count).collect();
        let mut guard = self.history.lock().expect("history lock poisoned");
        let pos = at.unwrap_or_else(|| guard.current().page_count());
        let mut edit = guard.begin();
        let mut graft = Graft::new(&src_file);
        graft
            .pages(&mut edit, &pages, pos)
            .map_err(map_syntax_err)?;
        guard.push("merge pdf", edit.commit());
        Ok(())
    }

    /// Copies `pages` from `source` into `self` before position `at`.
    #[pyo3(signature = (source, pages, at = None))]
    fn graft_pages(
        &self,
        source: &Self,
        pages: Vec<usize>,
        at: Option<usize>,
    ) -> PyResult<Vec<u32>> {
        let mut map = PyPdfGraftMap::new(source);
        map.graft_pages(self, pages, at)
    }

    /// Undoes the last editing operation. Returns `True` if a step was undone.
    fn undo(&self) -> bool {
        self.history
            .lock()
            .expect("history lock poisoned")
            .undo()
            .is_some()
    }

    /// Redoes the next editing operation. Returns `True` if a step was redone.
    fn redo(&self) -> bool {
        self.history
            .lock()
            .expect("history lock poisoned")
            .redo()
            .is_some()
    }

    /// Lists all annotations on 0-based `page_index`.
    fn annotations(&self, page_index: usize) -> PyResult<Vec<PyAnnotation>> {
        let guard = self.history.lock().expect("history lock poisoned");
        list_annotations(guard.current(), page_index)
            .map(|items| {
                items
                    .into_iter()
                    .map(|inner| PyAnnotation {
                        inner,
                        history: Some(Arc::clone(&self.history)),
                    })
                    .collect()
            })
            .map_err(map_interactive_err)
    }

    /// Creates a new annotation of `kind` (`"Text"`, `"Highlight"`, `"Square"`, `"FreeText"`,
    /// `"Stamp"`, `"Redact"`, etc.) on `page_index`.
    #[pyo3(signature = (page_index, kind, rect, contents = None, author = None))]
    fn create_annotation(
        &self,
        page_index: usize,
        kind: &str,
        rect: PyRect,
        contents: Option<&str>,
        author: Option<&str>,
    ) -> PyResult<PyAnnotation> {
        create_annot_on_history(&self.history, page_index, kind, rect, contents, author)
    }

    /// Alias for [`Self::create_annotation`].
    #[pyo3(signature = (page_index, kind, rect, contents = None, author = None))]
    fn add_annot(
        &self,
        page_index: usize,
        kind: &str,
        rect: PyRect,
        contents: Option<&str>,
        author: Option<&str>,
    ) -> PyResult<PyAnnotation> {
        create_annot_on_history(&self.history, page_index, kind, rect, contents, author)
    }

    /// Updates the contents text of `annotation`.
    fn set_annotation_contents(
        &self,
        annotation: &mut PyAnnotation,
        contents: &str,
    ) -> PyResult<()> {
        if annotation.history.is_none() {
            annotation.history = Some(Arc::clone(&self.history));
        }
        annotation.set_contents(contents)
    }

    /// Deletes `annotation` from its page.
    fn delete_annotation(&self, annotation: &PyAnnotation) -> PyResult<()> {
        delete_annot_on_history(&self.history, annotation)
    }

    /// Alias for [`Self::delete_annotation`].
    fn delete_annot(&self, annotation: &PyAnnotation) -> PyResult<()> {
        delete_annot_on_history(&self.history, annotation)
    }

    /// Lists all interactive form fields / widgets in this PDF.
    fn widgets(&self) -> Vec<PyWidget> {
        Form::new(&self.current_file())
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
        Form::new(&self.current_file())
            .find(name)
            .map(|field| PyWidget {
                field,
                widget_index: 0,
            })
    }

    /// Creates a new interactive form field on `page_index`.
    fn create_widget(
        &self,
        page_index: usize,
        name: &str,
        kind: &str,
        rect: PyRect,
    ) -> PyResult<PyWidget> {
        let fkind = parse_field_kind(kind)?;
        let mut guard = self.history.lock().expect("history lock poisoned");
        let mut edit = guard.begin();
        let mut looks = default_appearances();
        let id = FormEdit::new(&mut edit)
            .create_field(page_index, name, fkind, rect.inner, &mut looks)
            .map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        guard.push(format!("create field {name}"), edit.commit());
        let field = Form::new(guard.current())
            .find_by_id(id)
            .ok_or_else(|| PyValueError::new_err("created form field missing"))?;
        Ok(PyWidget {
            field,
            widget_index: 0,
        })
    }

    /// Sets the value of interactive form `widget`.
    fn set_widget_value(&self, widget: &mut PyWidget, value: &str) -> PyResult<()> {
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
        let mut guard = self.history.lock().expect("history lock poisoned");
        let mut edit = guard.begin();
        let mut looks = default_appearances();
        FormEdit::new(&mut edit)
            .set_value(id, &fval, WritePolicy::EnforceReadOnly, &mut looks)
            .map_err(map_interactive_err)?;
        looks.finish(&mut edit).map_err(map_interactive_err)?;
        guard.push("set field value", edit.commit());
        if let Some(updated) = Form::new(guard.current()).find_by_id(id) {
            widget.field = updated;
        }
        Ok(())
    }

    // =========================================================================
    // XFDF & FDF Interchange (`WRT-15`)
    // =========================================================================

    /// Exports annotations and form fields as XFDF XML.
    fn export_xfdf(&self) -> PyResult<String> {
        export_xfdf(&self.current_file(), &ExportOptions::default()).map_err(map_protect_err)
    }

    /// Imports XFDF XML (`str` or `bytes`) into this PDF.
    fn import_xfdf(&self, xfdf: &Bound<'_, PyAny>) -> PyResult<()> {
        let bytes: Vec<u8> = if let Ok(s) = xfdf.extract::<String>() {
            s.into_bytes()
        } else {
            xfdf.extract::<Vec<u8>>()?
        };
        let mut guard = self.history.lock().expect("history lock poisoned");
        let (updated, _) = import_xfdf(guard.current(), &bytes, &ImportOptions::default())
            .map_err(map_protect_err)?;
        guard.push("import xfdf", updated);
        Ok(())
    }

    /// Exports annotations and form fields as binary FDF `bytes`.
    fn export_fdf<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let fdf =
            export_fdf(&self.current_file(), &ExportOptions::default()).map_err(map_protect_err)?;
        Ok(PyBytes::new(py, &fdf))
    }

    /// Imports binary FDF `bytes` into this PDF.
    fn import_fdf(&self, fdf: &[u8]) -> PyResult<()> {
        let mut guard = self.history.lock().expect("history lock poisoned");
        let (updated, _) =
            import_fdf(guard.current(), fdf, &ImportOptions::default()).map_err(map_protect_err)?;
        guard.push("import fdf", updated);
        Ok(())
    }

    // =========================================================================
    // Digital Signatures: Sign PKCS#12, Verify, Clear
    // =========================================================================

    /// Signs this PDF using a PKCS#12 / PFX bundle (`pkcs12` bytes) and `password` (releases the
    /// GIL).
    #[pyo3(signature = (pkcs12, password, *, field_name = None, reason = None, location = None, contact = None))]
    #[allow(clippy::too_many_arguments)]
    fn sign_pkcs12(
        &self,
        py: Python<'_>,
        pkcs12: &[u8],
        password: &str,
        field_name: Option<String>,
        reason: Option<String>,
        location: Option<String>,
        contact: Option<String>,
    ) -> PyResult<()> {
        let p12 = pkcs12.to_vec();
        let pw = password.to_owned();
        let file = self.current_file();
        let signed = py
            .allow_threads(
                move || -> Result<PdfFile, rupdf_pdf::protect::ProtectError> {
                    let signer = KeySigner::from_pkcs12(&p12, &pw)?;
                    let mut opts = SignOptions::default();
                    opts.field_name = field_name.filter(|s| !s.is_empty());
                    opts.reason = reason.filter(|s| !s.is_empty());
                    opts.location = location.filter(|s| !s.is_empty());
                    opts.contact = contact.filter(|s| !s.is_empty());
                    sign_document(&file, &signer, &opts)
                },
            )
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("sign document", signed);
        Ok(())
    }

    /// Verifies all digital signatures in this PDF (releases the GIL).
    fn verify_signatures(&self, py: Python<'_>) -> PyResult<Vec<PySignatureReport>> {
        let file = self.current_file();
        let reports = py
            .allow_threads(move || verify(&file, &VerifyOptions::default()))
            .map_err(map_protect_err)?;
        Ok(reports
            .into_iter()
            .map(|inner| PySignatureReport { inner })
            .collect())
    }

    /// Clears signature field `field_name`, or clears all signed signature fields when
    /// `field_name` is `None`.
    #[pyo3(signature = (field_name = None))]
    fn clear_signatures(&self, field_name: Option<&str>) -> PyResult<()> {
        let mut guard = self.history.lock().expect("history lock poisoned");
        let mut working = guard.current().clone();
        if let Some(name) = field_name.filter(|s| !s.is_empty()) {
            working = clear_signature(&working, name).map_err(map_protect_err)?;
        } else {
            let names: Vec<String> = Form::new(&working)
                .fields()
                .into_iter()
                .filter(|f| f.kind() == Some(FieldKind::Signature))
                .map(|f| f.full_name().to_owned())
                .collect();
            for name in names {
                if let Ok(cleared) = clear_signature(&working, &name) {
                    working = cleared;
                }
            }
        }
        guard.push("clear signatures", working);
        Ok(())
    }

    // =========================================================================
    // Whole-Document Protection & Optimization Transforms (`PRO-08`)
    // =========================================================================

    /// Flattens annotations and/or interactive form fields permanently into page content streams
    /// (releases the GIL).
    #[pyo3(signature = (annotations = true, forms = true))]
    fn bake(&self, py: Python<'_>, annotations: bool, forms: bool) -> PyResult<()> {
        let file = self.current_file();
        let (baked, _) = py
            .allow_threads(move || {
                let mut opts = BakeOptions::default();
                opts.annotations = annotations;
                opts.forms = forms;
                opts.appearance_builder = Some(Arc::new(InteractiveAppearances::new(
                    default_loader_options(),
                )));
                bake(&file, &opts, &CancelToken::new())
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("bake", baked);
        Ok(())
    }

    /// Permanently redacts content from this PDF (releases the GIL).
    ///
    /// Supported calling conventions:
    /// - `pdf.redact()` -> applies all `/Redact` annotations across all pages.
    /// - `pdf.redact(page_index, [rect1, rect2], overlay_text="...")` -> redacts page-space
    ///   rectangles on `page_index`.
    /// - `pdf.redact([(page_index, rect1), ...], overlay_text="...")` -> redacts `(page, rect)`
    ///   tuples across pages.
    #[pyo3(signature = (target = None, rects = None, *, overlay_text = None))]
    fn redact(
        &self,
        py: Python<'_>,
        target: Option<&Bound<'_, PyAny>>,
        rects: Option<&Bound<'_, PyAny>>,
        overlay_text: Option<&str>,
    ) -> PyResult<()> {
        let mut pairs: Vec<(usize, Rect)> = Vec::new();
        if let Some(t) = target {
            if let Ok(page_idx) = t.extract::<usize>() {
                let r_any = rects.ok_or_else(|| {
                    PyValueError::new_err("rects is required when page_index is provided")
                })?;
                if let Ok(single) = extract_rect_any(r_any) {
                    pairs.push((page_idx, single));
                } else {
                    let seq: Vec<Bound<'_, PyAny>> = r_any.extract()?;
                    for item in &seq {
                        pairs.push((page_idx, extract_rect_any(item)?));
                    }
                }
            } else {
                let seq: Vec<(usize, Bound<'_, PyAny>)> = t.extract()?;
                for (p, r_any) in &seq {
                    pairs.push((*p, extract_rect_any(r_any)?));
                }
            }
        }

        let label = overlay_text.filter(|s| !s.is_empty()).map(str::to_owned);
        let file = self.current_file();
        let (redacted, _) = py
            .allow_threads(move || {
                let loader = default_loader(&file);
                let opts = RedactOptions::default();
                let cancel = CancelToken::new();
                if pairs.is_empty() {
                    apply_redact_annotations(&file, &loader, &opts, &cancel)
                } else {
                    let mut overlay = RedactOverlay::black();
                    if let Some(ref txt) = label {
                        overlay.text = Some(txt.clone());
                    }
                    let areas: Vec<RedactionArea> = pairs
                        .into_iter()
                        .map(|(page, r)| {
                            let area = RedactionArea::rect(page, r);
                            if label.is_some() {
                                area.with_overlay(overlay.clone())
                            } else {
                                area
                            }
                        })
                        .collect();
                    redact(&file, &loader, &areas, &opts, &cancel)
                }
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("redact", redacted);
        Ok(())
    }

    /// Rewrites and optionally downsamples images across this PDF (releases the GIL).
    #[pyo3(signature = (target_dpi = 150.0, jpeg_quality = 80))]
    fn rewrite_images(
        &self,
        py: Python<'_>,
        target_dpi: Option<f32>,
        jpeg_quality: Option<u8>,
    ) -> PyResult<()> {
        let file = self.current_file();
        let (updated, _) = py
            .allow_threads(move || {
                let mut sub = ImageSubSettings::default();
                if let Some(dpi) = target_dpi.filter(|d| d.is_finite() && *d > 0.0) {
                    sub.target_dpi = Some(dpi);
                    sub.threshold_dpi = Some(dpi * 1.5);
                }
                sub.compression = match jpeg_quality {
                    None | Some(0) => ImageCompression::Flate(6),
                    Some(q) => ImageCompression::Jpeg(q.clamp(1, 100)),
                };
                let mut opts = ImageRewriteOptions::default();
                opts.color = ImageClassSettings::uniform(sub.clone());
                opts.gray = ImageClassSettings::uniform(sub);
                let loader = default_loader(&file);
                rewrite_images(&file, &loader, &opts, &CancelToken::new())
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("rewrite images", updated);
        Ok(())
    }

    /// Subsets embedded fonts down to the glyphs actually used on pages (releases the GIL).
    fn subset_fonts(&self, py: Python<'_>) -> PyResult<()> {
        let file = self.current_file();
        let (updated, _) = py
            .allow_threads(move || {
                let loader = default_loader(&file);
                resubset_fonts(
                    &file,
                    &loader,
                    &ResubsetOptions::default(),
                    &CancelToken::new(),
                )
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("subset fonts", updated);
        Ok(())
    }

    /// Deduplicates identical indirect objects and streams across this PDF (releases the GIL).
    fn deduplicate(&self, py: Python<'_>) -> PyResult<()> {
        let file = self.current_file();
        let (updated, _) = py
            .allow_threads(move || {
                deduplicate(&file, &DeduplicateOptions::default(), &CancelToken::new())
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("deduplicate", updated);
        Ok(())
    }

    /// Converts all page colors and images to `target` (`"gray"`, `"rgb"`, `"cmyk"`, releases the
    /// GIL).
    #[pyo3(signature = (target = "gray"))]
    fn recolor(&self, py: Python<'_>, target: &str) -> PyResult<()> {
        let target_colors = match target.trim().to_ascii_lowercase().as_str() {
            "gray" | "grey" | "grayscale" | "devicegray" => TargetColors::Gray,
            "rgb" | "srgb" | "devicergb" => TargetColors::Rgb,
            "cmyk" | "devicecmyk" => TargetColors::Cmyk,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown target color model: {other}"
                )));
            }
        };
        let file = self.current_file();
        let updated = py
            .allow_threads(move || {
                let loader = default_loader(&file);
                recolor(
                    &file,
                    &loader,
                    &RecolorOptions::new(target_colors),
                    &CancelToken::new(),
                )
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("recolor", updated);
        Ok(())
    }

    /// Trims pages to `box_name` (`"crop"`, `"media"`, `"bleed"`, `"trim"`, `"art"`) or an
    /// explicit page-space `custom_box` (releases the GIL).
    #[pyo3(signature = (box_name = "crop", *, custom_box = None))]
    fn trim(&self, py: Python<'_>, box_name: &str, custom_box: Option<PyRect>) -> PyResult<()> {
        let box_kind = match box_name.trim().to_ascii_lowercase().as_str() {
            "" | "crop" | "cropbox" => PageBox::Crop,
            "media" | "mediabox" => PageBox::Media,
            "bleed" | "bleedbox" => PageBox::Bleed,
            "trim" | "trimbox" => PageBox::Trim,
            "art" | "artbox" => PageBox::Art,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown PDF page box: {other}"
                )));
            }
        };
        let custom = custom_box.map(|r| r.inner);
        let file = self.current_file();
        let (updated, _) = py
            .allow_threads(move || {
                let mut opts = TrimOptions::default();
                opts.box_kind = box_kind;
                opts.custom_box = custom;
                let loader = default_loader(&file);
                trim(&file, &loader, &opts, &CancelToken::new())
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("trim", updated);
        Ok(())
    }

    /// Splits every page into a `cols x rows` poster grid of sub-pages (releases the GIL).
    #[pyo3(signature = (cols = 2, rows = 2))]
    fn poster(&self, py: Python<'_>, cols: usize, rows: usize) -> PyResult<()> {
        if cols == 0 || rows == 0 {
            return Err(PyValueError::new_err("poster cols and rows must be >= 1"));
        }
        let cols_u32 = u32::try_from(cols)
            .map_err(|_| PyValueError::new_err("poster cols exceeds u32::MAX"))?;
        let rows_u32 = u32::try_from(rows)
            .map_err(|_| PyValueError::new_err("poster rows exceeds u32::MAX"))?;
        let file = self.current_file();
        let updated = py
            .allow_threads(move || {
                let opts = PosterOptions::new(cols_u32, rows_u32);
                poster(&file, &opts, &CancelToken::new())
            })
            .map_err(map_protect_err)?;
        self.history
            .lock()
            .expect("history lock poisoned")
            .push("poster", updated);
        Ok(())
    }

    /// Computes a structural byte-budget audit report for this PDF (releases the GIL).
    #[pyo3(signature = (top_n = 10))]
    fn audit<'py>(&self, py: Python<'py>, top_n: usize) -> PyResult<Bound<'py, PyDict>> {
        let file = self.current_file();
        let rep = py
            .allow_threads(move || audit(&file, top_n, &CancelToken::new()))
            .map_err(map_protect_err)?;
        let out = PyDict::new(py);
        out.set_item("file_bytes", rep.file_bytes)?;
        out.set_item("total_objects", rep.total_objects)?;
        out.set_item("reachable_objects", rep.reachable_objects)?;
        out.set_item("unused_objects", rep.unused_objects)?;
        out.set_item("unused_bytes", rep.unused_bytes)?;
        out.set_item("xref_and_overhead_bytes", rep.xref_and_overhead_bytes)?;
        let cats = PyList::empty(py);
        for c in &rep.categories {
            let cd = PyDict::new(py);
            cd.set_item("category", category_name(c.category))?;
            cd.set_item("object_count", c.object_count)?;
            cd.set_item("dict_bytes", c.dict_bytes)?;
            cd.set_item("stream_stored_bytes", c.stream_stored_bytes)?;
            cd.set_item("stream_decoded_bytes", c.stream_decoded_bytes)?;
            cd.set_item("total_bytes", c.total_bytes)?;
            cd.set_item("share", c.share)?;
            cats.append(cd)?;
        }
        out.set_item("categories", cats)?;
        Ok(out)
    }

    // =========================================================================
    // Optional-Content Layers (`OCGs`)
    // =========================================================================

    /// Lists all optional-content layers (`OCGs`) as dicts `{"index", "name", "visible", "xref"}`.
    fn layers<'py>(&self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let file = self.current_file();
        let layers = Arc::new(Layers::read(&file));
        let state = LayerState::new(Arc::clone(&layers));
        let mut out = Vec::with_capacity(layers.layers().len());
        for (idx, layer) in layers.layers().iter().enumerate() {
            let d = PyDict::new(py);
            d.set_item("index", idx)?;
            d.set_item("name", &layer.name)?;
            let vis = state.visibility(layer.id) != Some(LayerVisibility::Hidden);
            d.set_item("visible", vis)?;
            d.set_item("xref", layer.id.number)?;
            out.push(d);
        }
        Ok(out)
    }

    /// Shows or hides optional-content `layer` (0-based integer index or layer name `str`).
    fn set_layer_visible(&self, layer: &Bound<'_, PyAny>, visible: bool) -> PyResult<()> {
        let mut guard = self.history.lock().expect("history lock poisoned");
        let idx = if let Ok(i) = layer.extract::<usize>() {
            i
        } else if let Ok(name) = layer.extract::<String>() {
            let layers = Layers::read(guard.current());
            layers
                .layers()
                .iter()
                .position(|l| l.name == name)
                .ok_or_else(|| PyKeyError::new_err(format!("layer not found: {name}")))?
        } else {
            return Err(PyTypeError::new_err(
                "layer must be a 0-based int index or str layer name",
            ));
        };
        let updated = apply_layer_visibility(guard.current(), idx, visible)?;
        guard.push("set layer visibility", updated);
        Ok(())
    }

    // =========================================================================
    // Embedded Files & Portfolios
    // =========================================================================

    /// Returns the filenames of all embedded file attachments in `/Names /EmbeddedFiles`.
    fn embedded_files(&self) -> Vec<String> {
        list_attachments(&self.current_file())
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// Extracts the raw bytes of embedded attachment `name`.
    fn extract_embedded_file<'py>(
        &self,
        py: Python<'py>,
        name: &str,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let file = self.current_file();
        let list = list_attachments(&file);
        let (_, spec) = list
            .iter()
            .find(|(k, s)| k == name || s.name == name)
            .ok_or_else(|| PyKeyError::new_err(format!("embedded file not found: {name}")))?;
        let decoded = spec.data(&file).ok_or_else(|| {
            PyValueError::new_err(format!("embedded file has no stream data: {name}"))
        })?;
        Ok(PyBytes::new(py, &decoded.data))
    }

    /// Attaches `data` under `name` in `/Names /EmbeddedFiles`.
    #[pyo3(signature = (name, data, *, mime_type = None, description = None))]
    fn add_embedded_file(
        &self,
        name: &str,
        data: &[u8],
        mime_type: Option<&str>,
        description: Option<&str>,
    ) -> PyResult<()> {
        if name.is_empty() {
            return Err(PyValueError::new_err(
                "embedded file name must not be empty",
            ));
        }
        let mut spec = FileSpec::default();
        spec.name = name.to_owned();
        spec.mime_type = mime_type.filter(|s| !s.is_empty()).map(str::to_owned);
        spec.description = description.filter(|s| !s.is_empty()).map(str::to_owned);
        let mut guard = self.history.lock().expect("history lock poisoned");
        let updated = attach_file(guard.current(), &spec, data, None);
        guard.push(format!("attach {name}"), updated);
        Ok(())
    }

    /// Removes embedded attachment `name` and returns `True` if it existed.
    fn delete_embedded_file(&self, name: &str) -> bool {
        let mut guard = self.history.lock().expect("history lock poisoned");
        let (updated, removed) = remove_attachment(guard.current(), name);
        if removed {
            guard.push(format!("delete attachment {name}"), updated);
        }
        removed
    }

    /// Configures or removes (`view="none"`) a PDF portfolio (`/Collection`).
    #[pyo3(signature = (view = "details", initial_document = None))]
    fn set_collection(&self, view: &str, initial_document: Option<&str>) -> PyResult<()> {
        let mut guard = self.history.lock().expect("history lock poisoned");
        let mode = view.trim().to_ascii_lowercase();
        if matches!(mode.as_str(), "none" | "remove" | "off") {
            let updated = remove_collection(guard.current());
            guard.push("remove collection", updated);
            return Ok(());
        }
        let col_view = match mode.as_str() {
            "" | "d" | "details" => CollectionView::Details,
            "t" | "tile" => CollectionView::Tile,
            "h" | "hidden" => CollectionView::Hidden,
            "c" | "custom" => CollectionView::Custom,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown collection view: {other}"
                )));
            }
        };
        let mut col = Collection::default();
        col.view = col_view;
        col.initial_document = initial_document
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let updated = set_collection(guard.current(), &col);
        guard.push("set collection", updated);
        Ok(())
    }

    // =========================================================================
    // ZUGFeRD / Factur-X Invoices, Outlines & Invisible OCR Layers
    // =========================================================================

    /// Reads an embedded Factur-X / `ZUGFeRD` / `XRechnung` / Order-X invoice as a dict, or
    /// `None` when no invoice is embedded.
    fn extract_invoice<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        let Some(info) = read_invoice(&self.current_file()).map_err(map_protect_err)? else {
            return Ok(None);
        };
        let d = PyDict::new(py);
        d.set_item("standard", invoice_standard_name(info.standard))?;
        d.set_item("profile", info.profile.conformance_level())?;
        d.set_item("filename", &info.filename)?;
        d.set_item("xml", PyBytes::new(py, &info.xml))?;
        d.set_item("invoice_number", info.invoice_number)?;
        d.set_item("issue_date", info.issue_date)?;
        d.set_item("seller_name", info.seller_name)?;
        d.set_item("buyer_name", info.buyer_name)?;
        d.set_item("currency", info.currency)?;
        d.set_item("grand_total", info.grand_total)?;
        d.set_item("due_payable", info.due_payable)?;
        d.set_item("checksum_matches", info.checksum_matches)?;
        Ok(Some(d))
    }

    /// Embeds Factur-X / `ZUGFeRD` / `XRechnung` / Order-X XML (`bytes` or `str`) into this PDF.
    #[pyo3(signature = (xml, standard = "factur-x", profile = "EN 16931"))]
    fn embed_invoice(&self, xml: &Bound<'_, PyAny>, standard: &str, profile: &str) -> PyResult<()> {
        let xml_bytes: Vec<u8> = if let Ok(s) = xml.extract::<String>() {
            s.into_bytes()
        } else {
            xml.extract::<Vec<u8>>()?
        };
        let std_val = parse_invoice_standard(standard)?;
        let prof_val = if profile.trim().is_empty() {
            InvoiceProfile::En16931
        } else {
            InvoiceProfile::from_guideline(profile)
        };
        let opts = EmbedInvoiceOptions::new(std_val, prof_val, xml_bytes);
        let mut guard = self.history.lock().expect("history lock poisoned");
        let updated = embed_invoice(guard.current(), &opts).map_err(map_protect_err)?;
        guard.push("embed invoice", updated);
        Ok(())
    }

    /// Replaces the document outline (bookmarks) from a list of dicts
    /// (`[{"title": "Ch 1", "page": 0, "open": True, "children": [...]}]`) or flat
    /// `[level, title, page]` tuples.
    fn set_outline(&self, items: &Bound<'_, PyAny>) -> PyResult<()> {
        let parsed = parse_py_outline_items(items)?;
        let mut guard = self.history.lock().expect("history lock poisoned");
        let updated = set_outline(guard.current(), &parsed).map_err(map_protect_err)?;
        guard.push("set outline", updated);
        Ok(())
    }

    /// Overlays an invisible searchable OCR text layer (`Tr = 3`) onto `page_index` from a list of
    /// word dicts (`[{"text": "Hello", "rect": Rect(...), "confidence": 0.99}]`) or `(text, rect)`
    /// tuples.
    #[pyo3(signature = (page_index, words, *, language = None))]
    fn add_ocr_layer(
        &self,
        page_index: usize,
        words: &Bound<'_, PyAny>,
        language: Option<&str>,
    ) -> PyResult<()> {
        let seq: Vec<Bound<'_, PyAny>> = words.extract()?;
        let lang = language.filter(|s| !s.is_empty()).map(str::to_owned);
        let mut lines = Vec::with_capacity(seq.len());
        for entry in &seq {
            let (text, bounds, confidence) = if let Ok(d) = entry.downcast::<PyDict>() {
                let txt = d
                    .get_item("text")?
                    .map(|v| v.extract::<String>())
                    .transpose()?
                    .unwrap_or_default();
                let r_obj = d
                    .get_item("rect")?
                    .or(d.get_item("bounds")?)
                    .or(d.get_item("bbox")?)
                    .ok_or_else(|| {
                        PyValueError::new_err("OCR word dict requires 'rect' or 'bounds'")
                    })?;
                let rect = extract_rect_any(&r_obj)?;
                let conf = d
                    .get_item("confidence")?
                    .and_then(|v| (!v.is_none()).then(|| v.extract::<f32>()))
                    .transpose()?;
                (txt, rect, conf)
            } else {
                let (txt, r_obj): (String, Bound<'_, PyAny>) = entry.extract()?;
                (txt, extract_rect_any(&r_obj)?, None)
            };
            if text.is_empty() {
                continue;
            }
            lines.push(OcrLine {
                words: vec![OcrWord {
                    text,
                    bounds,
                    baseline: None,
                    confidence,
                }],
                bounds,
                language: lang.clone(),
                writing_mode: WritingMode::Horizontal,
            });
        }

        let mut guard = self.history.lock().expect("history lock poisoned");
        let file = guard.current();
        let page = file.page(page_index).map_err(map_syntax_err)?;
        let bounds = page.geometry(file).bounds();
        let ocr_page = OcrPage {
            lines,
            bounds,
            language: lang,
        };
        let mut edit = guard.begin();
        add_ocr_layer_to_page(&mut edit, page_index, &ocr_page, &OcrLayerOptions::new())
            .map_err(map_write_pdf_err)?;
        guard.push("add ocr layer", edit.commit());
        Ok(())
    }

    // =========================================================================
    // Save & Serialization
    // =========================================================================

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
        let file = self.current_file();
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
        let file = self.current_file();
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
