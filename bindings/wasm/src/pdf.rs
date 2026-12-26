//! WebAssembly bindings for `PDFDocument`, `PDFObject`, `PDFGraftMap`, `PDFPage`,
//! `PDFAnnotation`, `PDFWidget`, and HTML `Story`.

use std::sync::{Arc, Mutex};

use rupdf::{
    Conformance, Document as CoreDocument, OpenOptions, Page as CorePage, PdfALevel, PdfUaLevel,
    validate_pdf,
};
use rupdf_core::{CancelToken, Matrix, Rect};
use rupdf_font::FontLibrary;
use rupdf_pdf::content::{Recolorer, Sanitizer, TargetColors, TextOutliner, rewrite_pages};
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances, Border, Color,
    FieldKind, FieldValue, Form, FormEdit, WritePolicy, annotations, delete_annotation,
    make_editable,
};
use rupdf_pdf::protect::{
    BakeOptions, ExportOptions, ImportOptions, RedactOptions, RedactOverlay,
    apply_redact_annotations, bake, export_xfdf, import_xfdf,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::write::write as write_pdf_file;
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, FileSpec, Graft, Name, ObjRef, Object as CorePdfObject, PdfString,
    Stream,
};
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{Fit, HtmlSource, NodeId, Story as CoreStory};
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::document::{BuilderRecorder, Document, Page, replay_list_to_device};
use crate::error::{WasmError, WasmResult, to_js_error};
use crate::graphics::{ColorSpace, Device, Pixmap};
use crate::history::{
    WasmDocState, matrix_from_slice, parse_pdf_write_options, rect_from_slice, rect_to_array,
};
use crate::stext::StructuredText;

// ---------------------------------------------------------------------------
// PDFDocument
// ---------------------------------------------------------------------------

/// Editable PDF document exposing page insertion/deletion/reordering, `PDFObject` access,
/// undo/redo history, redaction, baking, content sanitization/recoloring, XFDF, attachments,
/// cross-document grafting, and PDF/A / PDF/UA validation.
#[wasm_bindgen]
#[derive(Clone)]
pub struct PDFDocument {
    state: Arc<Mutex<WasmDocState>>,
}

#[wasm_bindgen]
impl PDFDocument {
    /// Creates a brand-new empty `PDFDocument`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        let doc = CoreDocument::from_pdf_file(PdfFile::empty(), &OpenOptions::default());
        Self {
            state: WasmDocState::new(doc),
        }
    }

    /// Opens an existing PDF from in-memory bytes.
    #[wasm_bindgen(js_name = openDocument)]
    pub fn open_document(bytes: &[u8]) -> Result<Self, JsError> {
        let doc = Document::open_inner(bytes, Some("document.pdf")).map_err(to_js_error)?;
        doc.as_pdf_inner().map_err(to_js_error)
    }

    /// Returns this PDF as a generic [`Document`].
    #[wasm_bindgen(js_name = asDocument)]
    #[must_use]
    pub fn as_document(&self) -> Document {
        Document::from_state(Arc::clone(&self.state))
    }

    /// Returns total page count.
    #[wasm_bindgen(js_name = countPages)]
    pub fn count_pages(&self) -> Result<usize, JsError> {
        self.as_document().count_pages()
    }

    /// Loads 0-based [`PDFPage`].
    #[wasm_bindgen(js_name = loadPage)]
    pub fn load_page(&self, index: usize) -> Result<PDFPage, JsError> {
        self.load_page_inner(index).map_err(to_js_error)
    }

    /// Returns the number of indirect PDF objects.
    #[wasm_bindgen(js_name = countObjects)]
    pub fn count_objects(&self) -> Result<usize, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(file.object_ids().len())
    }

    /// Returns the trailer dictionary as a [`PDFObject`].
    #[wasm_bindgen(js_name = getTrailer)]
    pub fn trailer(&self) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            None,
            CorePdfObject::from(file.trailer().clone()),
        ))
    }

    /// Returns the catalog (`/Root`) dictionary as a [`PDFObject`].
    #[wasm_bindgen(js_name = getRoot)]
    pub fn root(&self) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let root_ref = file
            .trailer()
            .get("Root")
            .and_then(CorePdfObject::as_reference);
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            root_ref,
            CorePdfObject::from(file.root()),
        ))
    }

    /// Inserts a blank page of dimensions `(width, height)` before `at` (`at < 0` appends).
    #[wasm_bindgen(js_name = insertPage)]
    pub fn insert_page(
        &self,
        at: i32,
        width: f32,
        height: f32,
        rotate: i32,
    ) -> Result<PDFObject, JsError> {
        self.insert_page_inner(at, width, height, rotate)
            .map_err(to_js_error)
    }

    /// Deletes 0-based page `at`.
    #[wasm_bindgen(js_name = deletePage)]
    pub fn delete_page(&self, at: usize) -> Result<(), JsError> {
        self.delete_page_inner(at).map_err(to_js_error)
    }

    /// Rearranges pages according to 0-based `order`.
    #[wasm_bindgen(js_name = rearrangePages)]
    pub fn rearrange_pages(&self, order: &[u32]) -> Result<(), JsError> {
        let indices: Vec<usize> = order.iter().map(|&i| i as usize).collect();
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        edit.rearrange_pages(&indices)
            .map_err(|e| to_js_error(e.into()))?;
        self.commit(edit.commit(), "rearrange pages")
            .map_err(to_js_error)
    }

    /// Serializes the PDF to a `Uint8Array` using comma-separated options (e.g., `"compress,garbage=4"`).
    #[wasm_bindgen(js_name = saveToBuffer)]
    pub fn save_to_buffer(&self, options: Option<String>) -> Result<Vec<u8>, JsError> {
        self.save_to_bytes_inner(options.as_deref().unwrap_or(""))
            .map_err(to_js_error)
    }

    /// Creates a new `null` [`PDFObject`].
    #[wasm_bindgen(js_name = newNull)]
    #[must_use]
    pub fn new_null(&self) -> PDFObject {
        PDFObject::new(Some(Arc::clone(&self.state)), None, CorePdfObject::Null)
    }

    /// Creates a new boolean [`PDFObject`].
    #[wasm_bindgen(js_name = newBoolean)]
    #[must_use]
    pub fn new_boolean(&self, v: bool) -> PDFObject {
        PDFObject::new(Some(Arc::clone(&self.state)), None, CorePdfObject::Bool(v))
    }

    /// Creates a new integer [`PDFObject`].
    #[wasm_bindgen(js_name = newInteger)]
    #[must_use]
    pub fn new_integer(&self, v: i32) -> PDFObject {
        PDFObject::new(
            Some(Arc::clone(&self.state)),
            None,
            CorePdfObject::Int(i64::from(v)),
        )
    }

    /// Creates a new real [`PDFObject`].
    #[wasm_bindgen(js_name = newReal)]
    #[must_use]
    pub fn new_real(&self, v: f64) -> PDFObject {
        PDFObject::new(Some(Arc::clone(&self.state)), None, CorePdfObject::from(v))
    }

    /// Creates a new string [`PDFObject`].
    #[wasm_bindgen(js_name = newString)]
    #[must_use]
    pub fn new_string(&self, v: &str) -> PDFObject {
        PDFObject::new(
            Some(Arc::clone(&self.state)),
            None,
            CorePdfObject::String(PdfString::from_text(v)),
        )
    }

    /// Creates a new name [`PDFObject`].
    #[wasm_bindgen(js_name = newName)]
    #[must_use]
    pub fn new_name(&self, v: &str) -> PDFObject {
        PDFObject::new(Some(Arc::clone(&self.state)), None, CorePdfObject::name(v))
    }

    /// Creates a new empty array [`PDFObject`].
    #[wasm_bindgen(js_name = newArray)]
    #[must_use]
    pub fn new_array(&self) -> PDFObject {
        PDFObject::new(
            Some(Arc::clone(&self.state)),
            None,
            CorePdfObject::from(Vec::<CorePdfObject>::new()),
        )
    }

    /// Creates a new empty dictionary [`PDFObject`].
    #[wasm_bindgen(js_name = newDictionary)]
    #[must_use]
    pub fn new_dictionary(&self) -> PDFObject {
        PDFObject::new(
            Some(Arc::clone(&self.state)),
            None,
            CorePdfObject::from(Dict::new()),
        )
    }

    /// Adds an indirect [`PDFObject`] to this document.
    #[wasm_bindgen(js_name = addObject)]
    pub fn add_object(&self, obj: &PDFObject) -> Result<PDFObject, JsError> {
        let inner = obj.current_object();
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let obj_ref = edit.add(inner.clone());
        self.commit(edit.commit(), "add object")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(obj_ref),
            inner,
        ))
    }

    /// Adds a new indirect stream with `data` and optional dictionary `dict`.
    #[wasm_bindgen(js_name = addStream)]
    pub fn add_stream(&self, data: &[u8], dict: &PDFObject) -> Result<PDFObject, JsError> {
        let d = dict.current_object().as_dict().cloned().unwrap_or_default();
        let stream_obj = CorePdfObject::from(Stream::new(d, data.to_vec()));
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let obj_ref = edit.add(stream_obj.clone());
        self.commit(edit.commit(), "add stream")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(obj_ref),
            stream_obj,
        ))
    }

    /// Creates a [`PDFGraftMap`] for copying pages out of this PDF into another PDF.
    #[wasm_bindgen(js_name = newGraftMap)]
    pub fn new_graft_map(&self) -> Result<PDFGraftMap, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(PDFGraftMap::new(file))
    }

    /// Returns whether an undo step is available.
    #[wasm_bindgen(js_name = canUndo)]
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.state
            .lock()
            .expect("document lock poisoned")
            .history
            .as_ref()
            .is_some_and(|h| h.can_undo())
    }

    /// Returns whether a redo step is available.
    #[wasm_bindgen(js_name = canRedo)]
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.state
            .lock()
            .expect("document lock poisoned")
            .history
            .as_ref()
            .is_some_and(|h| h.can_redo())
    }

    /// Undoes the last PDF edit.
    pub fn undo(&self) -> Result<bool, JsError> {
        self.undo_inner().map_err(to_js_error)
    }

    /// Redoes a previously undone PDF edit.
    pub fn redo(&self) -> Result<bool, JsError> {
        self.redo_inner().map_err(to_js_error)
    }

    /// Returns whether unsaved edits exist.
    #[wasm_bindgen(js_name = hasUnsavedChanges)]
    #[must_use]
    pub fn has_unsaved_changes(&self) -> bool {
        self.state
            .lock()
            .expect("document lock poisoned")
            .history
            .as_ref()
            .is_some_and(|h| h.has_unsaved_changes())
    }

    /// Bakes annotations and/or form widgets permanently into page contents.
    pub fn bake(&self, bake_annots: bool, bake_widgets: bool) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut opts = BakeOptions::default();
        opts.annotations = bake_annots;
        opts.forms = bake_widgets;
        let (updated, _) =
            bake(&file, &opts, &CancelToken::new()).map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "bake").map_err(to_js_error)
    }

    /// Permanently applies all `/Redact` annotations across the document.
    #[wasm_bindgen(js_name = applyRedactions)]
    pub fn apply_redactions(&self, black_boxes: bool) -> Result<(), JsError> {
        let pdf_doc = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .as_pdf()
            .cloned()
            .ok_or_else(|| to_js_error(WasmError::RuPdf(rupdf::Error::NotPdf)))?;
        let mut opts = RedactOptions::default();
        opts.default_overlay = if black_boxes {
            Some(RedactOverlay::black())
        } else {
            None
        };
        let (updated, _) =
            apply_redact_annotations(pdf_doc.file(), pdf_doc.loader(), &opts, &CancelToken::new())
                .map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "apply redactions")
            .map_err(to_js_error)
    }

    /// Runs a page content processor (`0`=sanitize, `1`=outlineText, `2`=gray, `3`=rgb, `4`=cmyk).
    #[wasm_bindgen(js_name = processContents)]
    pub fn process_contents(&self, mode: i32) -> Result<(), JsError> {
        let pdf_doc = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .as_pdf()
            .cloned()
            .ok_or_else(|| to_js_error(WasmError::RuPdf(rupdf::Error::NotPdf)))?;
        let file = pdf_doc.file().clone();
        let pages: Vec<usize> = (0..file.page_count()).collect();
        let mut edit = Edit::new(&file);
        let cancel = CancelToken::new();
        match mode {
            0 => {
                let mut filter = Sanitizer::new();
                rewrite_pages(&mut edit, pdf_doc.loader(), &pages, &mut filter, &cancel)
                    .map_err(|e| to_js_error(WasmError::InvalidArgument(e.to_string())))?;
            }
            1 => {
                let mut filter = TextOutliner::new();
                rewrite_pages(&mut edit, pdf_doc.loader(), &pages, &mut filter, &cancel)
                    .map_err(|e| to_js_error(WasmError::InvalidArgument(e.to_string())))?;
            }
            2..=4 => {
                let target = match mode {
                    2 => TargetColors::Gray,
                    4 => TargetColors::Cmyk,
                    _ => TargetColors::Rgb,
                };
                let mut filter = Recolorer::new(target);
                rewrite_pages(&mut edit, pdf_doc.loader(), &pages, &mut filter, &cancel)
                    .map_err(|e| to_js_error(WasmError::InvalidArgument(e.to_string())))?;
            }
            _ => {
                return Err(to_js_error(WasmError::InvalidArgument(format!(
                    "unknown processor mode {mode}"
                ))));
            }
        }
        self.commit(edit.commit(), "process contents")
            .map_err(to_js_error)
    }

    /// Exports annotations and form fields as XFDF XML.
    #[wasm_bindgen(js_name = exportXfdf)]
    pub fn export_xfdf(&self) -> Result<String, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        export_xfdf(&file, &ExportOptions::default()).map_err(|e| to_js_error(e.into()))
    }

    /// Imports annotations and form fields from XFDF XML.
    #[wasm_bindgen(js_name = importXfdf)]
    pub fn import_xfdf(&self, xml: &str) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let (updated, _) = import_xfdf(&file, xml.as_bytes(), &ImportOptions::default())
            .map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "import XFDF").map_err(to_js_error)
    }

    /// Embeds and attaches a file to the PDF.
    #[wasm_bindgen(js_name = attachFile)]
    pub fn attach_file(
        &self,
        filename: &str,
        description: Option<String>,
        mime_type: Option<String>,
        relationship: Option<String>,
        data: &[u8],
    ) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut spec = FileSpec::default();
        spec.name = filename.to_owned();
        spec.description = description;
        spec.mime_type = mime_type;
        spec.relationship = relationship.map(Name::new);
        let mut edit = Edit::new(&file);
        edit.attach_file(&spec, data);
        self.commit(edit.commit(), "attach file")
            .map_err(to_js_error)
    }

    /// Validates PDF structure plus optional PDF/A (`"1b","2b","2u","3b","4"`) and PDF/UA (`"1","2"`).
    #[wasm_bindgen(js_name = validateJson)]
    pub fn validate_json(
        &self,
        pdfa: Option<String>,
        pdfua: Option<String>,
    ) -> Result<String, JsError> {
        self.validate_json_inner(pdfa.as_deref(), pdfua.as_deref())
            .map_err(to_js_error)
    }
}

impl Default for PDFDocument {
    fn default() -> Self {
        Self::new()
    }
}

impl PDFDocument {
    pub(crate) fn from_state(state: Arc<Mutex<WasmDocState>>) -> Self {
        Self { state }
    }

    fn pdf_file(&self) -> WasmResult<PdfFile> {
        self.state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
    }

    fn commit(&self, file: PdfFile, op_name: &str) -> WasmResult<()> {
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(file, op_name)
    }

    /// Pure-Rust page insertion helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on syntax failure.
    pub fn insert_page_inner(
        &self,
        at: i32,
        width: f32,
        height: f32,
        rotate: i32,
    ) -> WasmResult<PDFObject> {
        let file = self.pdf_file()?;
        let pos = if at < 0 {
            file.page_count()
        } else {
            (at as usize).min(file.page_count())
        };
        let mut edit = Edit::new(&file);
        let mut dict = Dict::new();
        dict.set(
            "MediaBox",
            vec![
                CorePdfObject::from(0.0_f64),
                CorePdfObject::from(0.0_f64),
                CorePdfObject::from(f64::from(width)),
                CorePdfObject::from(f64::from(height)),
            ],
        );
        dict.set("Resources", Dict::new());
        if rotate != 0 {
            dict.set("Rotate", CorePdfObject::Int(i64::from(rotate)));
        }
        let obj_ref = edit.insert_page(pos, dict)?;
        let updated = edit.commit();
        let page_obj = updated.object(obj_ref);
        self.commit(updated, "insert page")?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(obj_ref),
            page_obj,
        ))
    }

    /// Pure-Rust page deletion helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if out of range.
    pub fn delete_page_inner(&self, at: usize) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let mut edit = Edit::new(&file);
        edit.delete_page(at)?;
        self.commit(edit.commit(), "delete page")
    }

    /// Pure-Rust page loader.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if out of range.
    pub fn load_page_inner(&self, index: usize) -> WasmResult<PDFPage> {
        let snapshot = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        let page = snapshot.page(index)?;
        Ok(PDFPage::new(page, Arc::clone(&self.state)))
    }

    /// Pure-Rust serialization helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on write error.
    pub fn save_to_bytes_inner(&self, options: &str) -> WasmResult<Vec<u8>> {
        let opts = parse_pdf_write_options(options);
        let file = self.pdf_file()?;
        let bytes = write_pdf_file(&file, &opts)?;
        if let Some(history) = &mut self.state.lock().expect("document lock poisoned").history {
            history.mark_saved();
        }
        Ok(bytes)
    }

    /// Pure-Rust undo helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if syncing fails.
    pub fn undo_inner(&self) -> WasmResult<bool> {
        let mut guard = self.state.lock().expect("document lock poisoned");
        let changed = guard.history.as_mut().and_then(|h| h.undo()).is_some();
        if changed {
            guard.sync_from_history()?;
        }
        Ok(changed)
    }

    /// Pure-Rust redo helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if syncing fails.
    pub fn redo_inner(&self) -> WasmResult<bool> {
        let mut guard = self.state.lock().expect("document lock poisoned");
        let changed = guard.history.as_mut().and_then(|h| h.redo()).is_some();
        if changed {
            guard.sync_from_history()?;
        }
        Ok(changed)
    }

    /// Pure-Rust PDF/A and PDF/UA validation JSON helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on validation or serialization failure.
    pub fn validate_json_inner(
        &self,
        pdfa: Option<&str>,
        pdfua: Option<&str>,
    ) -> WasmResult<String> {
        #[derive(Serialize)]
        struct ViolationDto {
            standard: &'static str,
            clause: &'static str,
            message: String,
        }
        #[derive(Serialize)]
        struct ReportDto {
            conformant: bool,
            violations: Vec<ViolationDto>,
        }
        let pdf_a = match pdfa.map(str::to_ascii_lowercase).as_deref() {
            Some("1b") => Some(PdfALevel::A1b),
            Some("2b") => Some(PdfALevel::A2b),
            Some("2u") => Some(PdfALevel::A2u),
            Some("3b") => Some(PdfALevel::A3b),
            Some("4") => Some(PdfALevel::A4),
            _ => None,
        };
        let pdf_ua = match pdfua.map(str::to_ascii_lowercase).as_deref() {
            Some("1") => Some(PdfUaLevel::Ua1),
            Some("2") => Some(PdfUaLevel::Ua2),
            _ => None,
        };
        let doc = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        let report = validate_pdf(&doc, Conformance { pdf_a, pdf_ua })?;
        Ok(serde_json::to_string(&ReportDto {
            conformant: report.is_conformant(),
            violations: report
                .violations
                .into_iter()
                .map(|v| ViolationDto {
                    standard: v.standard,
                    clause: v.clause,
                    message: v.message,
                })
                .collect(),
        })?)
    }
}

// ---------------------------------------------------------------------------
// PDFObject
// ---------------------------------------------------------------------------

/// Low-level PDF object (null, bool, int, real, string, name, array, dict, stream, reference).
#[wasm_bindgen]
#[derive(Clone)]
pub struct PDFObject {
    state: Option<Arc<Mutex<WasmDocState>>>,
    obj_ref: Option<ObjRef>,
    object: Arc<Mutex<CorePdfObject>>,
}

#[wasm_bindgen]
impl PDFObject {
    /// Returns kind code (`0`=null .. `9`=ref).
    #[wasm_bindgen(js_name = getKind)]
    pub fn kind(&self) -> Result<i32, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(match obj {
            CorePdfObject::Null => 0,
            CorePdfObject::Bool(_) => 1,
            CorePdfObject::Int(_) => 2,
            CorePdfObject::Real(_) => 3,
            CorePdfObject::String(_) => 4,
            CorePdfObject::Name(_) => 5,
            CorePdfObject::Array(_) => 6,
            CorePdfObject::Dict(_) => 7,
            CorePdfObject::Stream(_) => 8,
            CorePdfObject::Reference(_) => 9,
        })
    }

    /// Returns numeric value as `f64`, or `0.0`.
    #[wasm_bindgen(js_name = asNumber)]
    pub fn as_number(&self) -> Result<f64, JsError> {
        Ok(self
            .resolved()
            .map_err(to_js_error)?
            .as_f64()
            .unwrap_or(0.0))
    }

    /// Returns string / name / formatted text value.
    #[wasm_bindgen(js_name = asString)]
    pub fn as_string(&self) -> Result<String, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(match obj {
            CorePdfObject::Null => "null".to_owned(),
            CorePdfObject::Bool(b) => b.to_string(),
            CorePdfObject::Int(i) => i.to_string(),
            CorePdfObject::Real(r) => r.value().to_string(),
            CorePdfObject::String(s) => s.to_text(),
            CorePdfObject::Name(n) => n.to_text().into_owned(),
            CorePdfObject::Reference(r) => r.to_string(),
            other => format!("{other:?}"),
        })
    }

    /// Returns array length or dictionary entry count.
    pub fn size(&self) -> Result<usize, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(match obj {
            CorePdfObject::Array(items) => items.len(),
            CorePdfObject::Dict(dict) => dict.len(),
            CorePdfObject::Stream(stream) => stream.dict.len(),
            _ => 0,
        })
    }

    /// Looks up dictionary entry `key`.
    pub fn get(&self, key: &str) -> Result<Self, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        let val = obj
            .as_dict()
            .and_then(|d| d.get(key))
            .cloned()
            .unwrap_or(CorePdfObject::Null);
        let obj_ref = val.as_reference();
        Ok(Self::new(self.state.clone(), obj_ref, val))
    }

    /// Looks up array element at `index`.
    #[wasm_bindgen(js_name = getIndex)]
    pub fn get_index(&self, index: usize) -> Result<Self, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        let val = obj
            .as_array()
            .and_then(|arr| arr.get(index))
            .cloned()
            .unwrap_or(CorePdfObject::Null);
        let obj_ref = val.as_reference();
        Ok(Self::new(self.state.clone(), obj_ref, val))
    }

    /// Sets dictionary entry `key` to `value`.
    pub fn put(&self, key: &str, value: &Self) -> Result<(), JsError> {
        let val_to_store = match value.obj_ref {
            Some(r) => CorePdfObject::Reference(r),
            None => value.current_object(),
        };
        let updated = {
            let mut guard = self.object.lock().expect("pdf object lock poisoned");
            match &mut *guard {
                CorePdfObject::Dict(dict) => Arc::make_mut(dict).set(key, val_to_store),
                CorePdfObject::Stream(stream) => Arc::make_mut(stream).dict.set(key, val_to_store),
                _ => {
                    return Err(to_js_error(WasmError::InvalidArgument(
                        "PDFObject is not a dictionary or stream".into(),
                    )));
                }
            }
            guard.clone()
        };
        self.persist(updated, "update PDF dictionary")
            .map_err(to_js_error)
    }

    /// Pushes `value` onto an array `PDFObject`.
    pub fn push(&self, value: &Self) -> Result<(), JsError> {
        let val_to_store = match value.obj_ref {
            Some(r) => CorePdfObject::Reference(r),
            None => value.current_object(),
        };
        let updated = {
            let mut guard = self.object.lock().expect("pdf object lock poisoned");
            match &mut *guard {
                CorePdfObject::Array(items) => Arc::make_mut(items).push(val_to_store),
                _ => {
                    return Err(to_js_error(WasmError::InvalidArgument(
                        "PDFObject is not an array".into(),
                    )));
                }
            }
            guard.clone()
        };
        self.persist(updated, "push PDF array item")
            .map_err(to_js_error)
    }

    /// Reads decoded (`raw == false`) or raw (`raw == true`) stream bytes.
    #[wasm_bindgen(js_name = readStream)]
    pub fn read_stream(&self, raw: bool) -> Result<Vec<u8>, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        let stream = obj
            .as_stream()
            .ok_or_else(|| to_js_error(WasmError::InvalidArgument("not a stream".into())))?;
        if let Some(ref st) = self.state {
            let file = st
                .lock()
                .expect("document lock poisoned")
                .pdf_file()
                .map_err(to_js_error)?;
            Ok(if raw {
                file.stream_raw(stream)
            } else {
                file.stream_bytes(stream).data
            })
        } else {
            Ok(PdfFile::empty().stream_bytes(stream).data)
        }
    }
}

impl PDFObject {
    pub(crate) fn new(
        state: Option<Arc<Mutex<WasmDocState>>>,
        obj_ref: Option<ObjRef>,
        object: CorePdfObject,
    ) -> Self {
        Self {
            state,
            obj_ref,
            object: Arc::new(Mutex::new(object)),
        }
    }

    pub(crate) fn current_object(&self) -> CorePdfObject {
        self.object
            .lock()
            .expect("pdf object lock poisoned")
            .clone()
    }

    fn resolved(&self) -> WasmResult<CorePdfObject> {
        if let (Some(st), Some(id)) = (&self.state, self.obj_ref) {
            let file = st.lock().expect("document lock poisoned").pdf_file()?;
            return Ok(file.object(id));
        }
        let cur = self.current_object();
        if let (Some(st), CorePdfObject::Reference(id)) = (&self.state, &cur) {
            let file = st.lock().expect("document lock poisoned").pdf_file()?;
            return Ok(file.object(*id));
        }
        Ok(cur)
    }

    fn persist(&self, updated: CorePdfObject, op_name: &str) -> WasmResult<()> {
        if let (Some(st), Some(id)) = (&self.state, self.obj_ref) {
            let mut guard = st.lock().expect("document lock poisoned");
            let file = guard.pdf_file()?;
            let mut edit = Edit::new(&file);
            edit.set(id, updated);
            guard.commit_pdf(edit.commit(), op_name)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// PDFGraftMap
// ---------------------------------------------------------------------------

/// Cross-document object deduplication map for grafting pages between PDFs.
#[wasm_bindgen]
pub struct PDFGraftMap {
    graft: Graft,
}

#[wasm_bindgen]
impl PDFGraftMap {
    /// Copies 0-based `src_page` from the source document into `dst` before `dst_at` (`< 0` appends).
    #[wasm_bindgen(js_name = graftPage)]
    pub fn graft_page(
        &mut self,
        dst: &PDFDocument,
        dst_at: i32,
        src_page: usize,
    ) -> Result<(), JsError> {
        let dst_file = dst.pdf_file().map_err(to_js_error)?;
        let pos = if dst_at < 0 {
            dst_file.page_count()
        } else {
            (dst_at as usize).min(dst_file.page_count())
        };
        let mut edit = Edit::new(&dst_file);
        self.graft
            .pages(&mut edit, &[src_page], pos)
            .map_err(|e| to_js_error(e.into()))?;
        dst.commit(edit.commit(), "graft page").map_err(to_js_error)
    }
}

impl PDFGraftMap {
    pub(crate) fn new(source: PdfFile) -> Self {
        Self {
            graft: Graft::new(&source),
        }
    }
}

// ---------------------------------------------------------------------------
// PDFPage, PDFAnnotation, PDFWidget
// ---------------------------------------------------------------------------

/// PDF-specific page exposing annotation & widget creation, listing, and deletion.
#[wasm_bindgen]
#[derive(Clone)]
pub struct PDFPage {
    page: CorePage,
    state: Arc<Mutex<WasmDocState>>,
}

#[wasm_bindgen]
impl PDFPage {
    /// Returns this page as a generic [`Page`].
    #[wasm_bindgen(js_name = asPage)]
    #[must_use]
    pub fn as_page(&self) -> Page {
        Page::new(self.page.clone(), Arc::clone(&self.state))
    }

    /// Returns `[x0, y0, x1, y1]` bounds in points.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn bounds(&self) -> Vec<f32> {
        rect_to_array(self.page.bounds()).to_vec()
    }

    /// Renders this page into a [`Pixmap`].
    #[wasm_bindgen(js_name = toPixmap)]
    pub fn to_pixmap(
        &self,
        matrix: &[f32],
        color_space: &ColorSpace,
        alpha: bool,
        show_extras: bool,
    ) -> Result<Pixmap, JsError> {
        self.as_page()
            .to_pixmap(matrix, color_space, alpha, show_extras)
    }

    /// Extracts [`StructuredText`] from this page.
    #[wasm_bindgen(js_name = toStructuredText)]
    pub fn to_structured_text(&self, options: Option<String>) -> Result<StructuredText, JsError> {
        self.as_page().to_structured_text(options)
    }

    /// Returns the number of annotations on this page.
    #[wasm_bindgen(js_name = countAnnotations)]
    pub fn count_annotations(&self) -> Result<usize, JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        Ok(annotations(&file, self.page.index())
            .map_err(|e| to_js_error(e.into()))?
            .len())
    }

    /// Returns the `index`-th annotation on this page.
    #[wasm_bindgen(js_name = getAnnotation)]
    pub fn get_annotation(&self, index: usize) -> Result<PDFAnnotation, JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let list = annotations(&file, self.page.index()).map_err(|e| to_js_error(e.into()))?;
        let annot = list.get(index).ok_or_else(|| {
            to_js_error(WasmError::InvalidArgument(format!(
                "annotation index {index} out of range"
            )))
        })?;
        Ok(PDFAnnotation::new(
            Arc::clone(&self.state),
            annot.page(),
            annot.index(),
            annot.id(),
        ))
    }

    /// Creates a new annotation of PDF 2.0 `subtype` (e.g., `"Text"`, `"Highlight"`, `"Redact"`,
    /// `"Widget"`) within `rect = [x0, y0, x1, y1]`.
    #[wasm_bindgen(js_name = createAnnotation)]
    pub fn create_annotation(&self, subtype: &str, rect: &[f32]) -> Result<PDFAnnotation, JsError> {
        self.create_annotation_inner(subtype, rect_from_slice(rect))
            .map_err(to_js_error)
    }

    /// Deletes an annotation from this page.
    #[wasm_bindgen(js_name = deleteAnnotation)]
    pub fn delete_annotation(&self, annot: &PDFAnnotation) -> Result<(), JsError> {
        annot.delete_inner().map_err(to_js_error)
    }
}

impl PDFPage {
    pub(crate) fn new(page: CorePage, state: Arc<Mutex<WasmDocState>>) -> Self {
        Self { page, state }
    }

    /// Pure-Rust annotation creation helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unknown subtype or edit failure.
    pub fn create_annotation_inner(&self, subtype: &str, rect: Rect) -> WasmResult<PDFAnnotation> {
        let kind = AnnotationKind::from_name(subtype).ok_or_else(|| {
            WasmError::InvalidArgument(format!("unknown annotation subtype: {subtype}"))
        })?;
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()?;
        let mut edit = Edit::new(&file);
        let mut looks = Appearances::new(LoaderOptions::default());
        let id = if kind == AnnotationKind::Widget {
            FormEdit::new(&mut edit).create_field(
                self.page.index(),
                "Field",
                FieldKind::Text,
                rect,
                &mut looks,
            )?
        } else {
            AnnotationEdit::create(&mut edit, self.page.index(), kind, rect)?.finish(&mut looks)?
        };
        looks.finish(&mut edit)?;
        let updated = edit.commit();
        let list = annotations(&updated, self.page.index())?;
        let annot_index = list
            .iter()
            .position(|a| a.id() == Some(id))
            .unwrap_or_else(|| list.len().saturating_sub(1));
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(updated, "create annotation")?;
        Ok(PDFAnnotation::new(
            Arc::clone(&self.state),
            self.page.index(),
            annot_index,
            Some(id),
        ))
    }
}

/// Interactive PDF annotation handle.
#[wasm_bindgen]
#[derive(Clone)]
pub struct PDFAnnotation {
    state: Arc<Mutex<WasmDocState>>,
    page_index: usize,
    annot_index: usize,
    obj_ref: Option<ObjRef>,
}

#[wasm_bindgen]
impl PDFAnnotation {
    /// Returns annotation metadata as JSON (`subtype`, `rect`, `contents`, `flags`, `opacity`,
    /// `color`, `interior_color`, `is_widget`, `field_name`, `field_type`, `field_value`, `is_signed`).
    #[wasm_bindgen(js_name = infoJson)]
    pub fn info_json(&self) -> Result<String, JsError> {
        self.info_json_inner().map_err(to_js_error)
    }

    /// Returns whether this annotation is a form field widget.
    #[wasm_bindgen(js_name = isWidget)]
    pub fn is_widget(&self) -> Result<bool, JsError> {
        let (_, annot) = self.load_annot().map_err(to_js_error)?;
        Ok(annot.kind() == Some(AnnotationKind::Widget))
    }

    /// Converts this annotation into a [`PDFWidget`] if it is a widget.
    #[wasm_bindgen(js_name = asWidget)]
    pub fn as_widget(&self) -> Result<PDFWidget, JsError> {
        if !self.is_widget()? {
            return Err(to_js_error(WasmError::InvalidArgument(
                "annotation is not a Widget".into(),
            )));
        }
        Ok(PDFWidget {
            annot: self.clone(),
        })
    }

    /// Sets the plain text contents of this annotation.
    #[wasm_bindgen(js_name = setContents)]
    pub fn set_contents(&mut self, contents: &str) -> Result<(), JsError> {
        self.update_inner(Some(contents), None, None, None, None, None)
            .map_err(to_js_error)
    }

    /// Updates the bounding rectangle `[x0, y0, x1, y1]`.
    #[wasm_bindgen(js_name = setRect)]
    pub fn set_rect(&mut self, rect: &[f32]) -> Result<(), JsError> {
        self.update_inner(None, Some(rect_from_slice(rect)), None, None, None, None)
            .map_err(to_js_error)
    }

    /// Sets annotation flag bits.
    #[wasm_bindgen(js_name = setFlags)]
    pub fn set_flags(&mut self, flags: u32) -> Result<(), JsError> {
        self.update_inner(None, None, Some(flags), None, None, None)
            .map_err(to_js_error)
    }

    /// Sets opacity (`0.0..=1.0`).
    #[wasm_bindgen(js_name = setOpacity)]
    pub fn set_opacity(&mut self, opacity: f32) -> Result<(), JsError> {
        self.update_inner(None, None, None, Some(opacity), None, None)
            .map_err(to_js_error)
    }

    /// Sets stroke/main color components (0, 1, 3, or 4 floats).
    #[wasm_bindgen(js_name = setColor)]
    pub fn set_color(&mut self, color: &[f32]) -> Result<(), JsError> {
        self.update_inner(None, None, None, None, Some(color), None)
            .map_err(to_js_error)
    }

    /// Sets border width in points.
    #[wasm_bindgen(js_name = setBorderWidth)]
    pub fn set_border_width(&mut self, width: f32) -> Result<(), JsError> {
        self.update_inner(None, None, None, None, None, Some(width))
            .map_err(to_js_error)
    }
}

impl PDFAnnotation {
    pub(crate) fn new(
        state: Arc<Mutex<WasmDocState>>,
        page_index: usize,
        annot_index: usize,
        obj_ref: Option<ObjRef>,
    ) -> Self {
        Self {
            state,
            page_index,
            annot_index,
            obj_ref,
        }
    }

    fn load_annot(&self) -> WasmResult<(PdfFile, Annotation)> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()?;
        let annot = if let Some(id) = self.obj_ref {
            Annotation::find(&file, id)?
        } else {
            annotations(&file, self.page_index)?
                .into_iter()
                .find(|a| a.index() == self.annot_index)
                .ok_or(rupdf_pdf::interactive::InteractiveError::NotAnAnnotation)?
        };
        Ok((file, annot))
    }

    fn ensure_id(&mut self, edit: &mut Edit) -> WasmResult<ObjRef> {
        if let Some(id) = self.obj_ref {
            return Ok(id);
        }
        let id = make_editable(edit, self.page_index, self.annot_index)?;
        self.obj_ref = Some(id);
        Ok(id)
    }

    /// Pure-Rust annotation info serializer.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if loading or serialization fails.
    pub fn info_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct AnnotDto {
            subtype: String,
            rect: [f32; 4],
            contents: String,
            flags: u32,
            opacity: f32,
            color: Vec<f32>,
            interior_color: Vec<f32>,
            is_widget: bool,
            field_name: Option<String>,
            field_type: Option<String>,
            field_value: Option<String>,
            is_signed: bool,
        }
        let (file, annot) = self.load_annot()?;
        let is_widget = annot.kind() == Some(AnnotationKind::Widget);
        let (field_name, field_type, field_value, is_signed) = if is_widget {
            let form = Form::new(&file);
            let found = annot
                .id()
                .and_then(|id| form.fields().into_iter().find(|f| f.id() == Some(id)));
            if let Some(f) = found {
                (
                    Some(f.full_name().to_owned()),
                    f.kind().map(|k| k.js_name().to_owned()),
                    Some(f.value().to_plain_string()),
                    f.is_signed(),
                )
            } else {
                (None, None, None, false)
            }
        } else {
            (None, None, None, false)
        };
        Ok(serde_json::to_string(&AnnotDto {
            subtype: annot.subtype().to_text().into_owned(),
            rect: rect_to_array(annot.rect()),
            contents: annot.contents(),
            flags: annot.flags().bits(),
            opacity: annot.opacity(),
            color: annot
                .color()
                .map(|c| c.components().to_vec())
                .unwrap_or_default(),
            interior_color: annot
                .interior_color()
                .map(|c| c.components().to_vec())
                .unwrap_or_default(),
            is_widget,
            field_name,
            field_type,
            field_value,
            is_signed,
        })?)
    }

    /// Pure-Rust annotation mutation helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if applying edits fails.
    pub fn update_inner(
        &mut self,
        contents: Option<&str>,
        rect: Option<Rect>,
        flags: Option<u32>,
        opacity: Option<f32>,
        color: Option<&[f32]>,
        border_width: Option<f32>,
    ) -> WasmResult<()> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()?;
        let mut edit = Edit::new(&file);
        let id = self.ensure_id(&mut edit)?;
        let mut looks = Appearances::new(LoaderOptions::default());
        {
            let mut ae = AnnotationEdit::new(&mut edit, id)?;
            if let Some(text) = contents {
                ae.set_contents(text);
            }
            if let Some(r) = rect {
                ae.set_rect(r);
            }
            if let Some(bits) = flags {
                ae.set_flags(AnnotationFlags::from_bits(bits));
            }
            if let Some(op) = opacity {
                ae.set_opacity(op);
            }
            if let Some(comps) = color {
                ae.set_color(Color::from_components(comps));
            }
            if let Some(w) = border_width {
                ae.set_border(&Border::solid(w));
            }
            ae.finish(&mut looks)?;
        }
        looks.finish(&mut edit)?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "update annotation")
    }

    pub(crate) fn delete_inner(&self) -> WasmResult<()> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()?;
        let mut edit = Edit::new(&file);
        let id = match self.obj_ref {
            Some(id) => id,
            None => make_editable(&mut edit, self.page_index, self.annot_index)?,
        };
        delete_annotation(&mut edit, self.page_index, id)?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "delete annotation")
    }
}

/// Interactive `AcroForm` field widget.
#[wasm_bindgen]
#[derive(Clone)]
pub struct PDFWidget {
    annot: PDFAnnotation,
}

#[wasm_bindgen]
impl PDFWidget {
    /// Returns full widget/annotation properties as JSON.
    #[wasm_bindgen(js_name = infoJson)]
    pub fn info_json(&self) -> Result<String, JsError> {
        self.annot.info_json()
    }

    /// Sets the text/choice value of this form field and regenerates its appearance.
    #[wasm_bindgen(js_name = setValue)]
    pub fn set_value(&mut self, value: &str) -> Result<(), JsError> {
        self.set_value_inner(value).map_err(to_js_error)
    }

    /// Toggles a checkbox or radio button widget.
    pub fn toggle(&mut self) -> Result<bool, JsError> {
        self.toggle_inner().map_err(to_js_error)
    }
}

impl PDFWidget {
    /// Pure-Rust widget value setter.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if read-only or invalid value.
    pub fn set_value_inner(&mut self, value: &str) -> WasmResult<()> {
        let file = self
            .annot
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()?;
        let mut edit = Edit::new(&file);
        let id = self.annot.ensure_id(&mut edit)?;
        let mut looks = Appearances::new(LoaderOptions::default());
        FormEdit::new(&mut edit).set_value(
            id,
            &FieldValue::Text(value.to_owned()),
            WritePolicy::EnforceReadOnly,
            &mut looks,
        )?;
        looks.finish(&mut edit)?;
        self.annot
            .state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "set widget value")
    }

    /// Pure-Rust checkbox/radio toggle.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if read-only or not a button field.
    pub fn toggle_inner(&mut self) -> WasmResult<bool> {
        let file = self
            .annot
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()?;
        let mut edit = Edit::new(&file);
        let id = self.annot.ensure_id(&mut edit)?;
        let mut looks = Appearances::new(LoaderOptions::default());
        let state =
            FormEdit::new(&mut edit).toggle_button(id, WritePolicy::EnforceReadOnly, &mut looks)?;
        looks.finish(&mut edit)?;
        self.annot
            .state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "toggle widget")?;
        Ok(!state.is_empty())
    }
}

// ---------------------------------------------------------------------------
// Story (HTML + CSS layout)
// ---------------------------------------------------------------------------

/// Reflowable HTML + CSS layout story for flowing rich markup across pages.
#[wasm_bindgen]
pub struct Story {
    inner: CoreStory,
}

#[wasm_bindgen]
impl Story {
    /// Creates an HTML `Story` with optional `user_css` and base font size `em` (points).
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(html: &str, user_css: Option<String>, em: f32) -> Self {
        let mut opts = ReflowOpenOptions::default();
        opts.fonts = Arc::new(FontLibrary::bundled().with_system_fonts());
        if em.is_finite() && em > 0.0 {
            opts.layout.font_size = em;
        }
        if let Some(css) = user_css {
            opts.layout.user_css = css;
        }
        Self {
            inner: CoreStory::new(HtmlSource::new(html.to_owned(), ""), &opts),
        }
    }

    /// Places the next slice into `[x0, y0, x1, y1]` and returns `[more(0/1), fx0, fy0, fx1, fy1, scale]`.
    pub fn place(&mut self, where_rect: &[f32]) -> Result<Vec<f32>, JsError> {
        self.place_inner(rect_from_slice(where_rect))
            .map_err(to_js_error)
    }

    /// Fits and places the story (`fit_mode`: `0`=Scale, `1`=Width, `2`=Height).
    #[wasm_bindgen(js_name = placeFitted)]
    pub fn place_fitted(
        &mut self,
        where_rect: &[f32],
        fit_mode: i32,
        least: f32,
        most: f32,
    ) -> Result<Vec<f32>, JsError> {
        let fit = match fit_mode {
            1 => Fit::Width { least, most },
            2 => Fit::Height { most },
            _ => Fit::Scale { least, most },
        };
        let p = self
            .inner
            .place_fitted(rect_from_slice(where_rect), fit)
            .map_err(|e| to_js_error(e.into()))?;
        Ok(vec![
            if p.more { 1.0 } else { 0.0 },
            p.filled.x0,
            p.filled.y0,
            p.filled.x1,
            p.filled.y1,
            p.scale,
        ])
    }

    /// Draws the placed slice into `device` with affine transform `[a, b, c, d, e, f]`.
    pub fn draw(&self, device: &Device, matrix: &[f32]) -> Result<(), JsError> {
        let mut builder = rupdf_display::DisplayList::builder(Rect::INFINITE);
        {
            let mut rec = BuilderRecorder(&mut builder);
            self.inner
                .draw(&mut rec, Matrix::IDENTITY)
                .map_err(|e| to_js_error(e.into()))?;
        }
        let list = builder.finish();
        replay_list_to_device(&list, device, matrix_from_slice(matrix)).map_err(to_js_error)
    }

    /// Advances past the placed slice; returns `true` when finished.
    pub fn advance(&mut self) -> bool {
        self.inner.advance();
        self.inner.is_finished()
    }

    /// Restarts layout from the beginning of the story.
    pub fn reset(&mut self) {
        self.inner.restart();
    }

    /// Appends an HTML element with optional text and inline style to `<body>`.
    #[wasm_bindgen(js_name = appendBodyElement)]
    pub fn append_body_element(
        &mut self,
        tag: &str,
        text: Option<String>,
        style_prop: Option<String>,
        style_val: Option<String>,
    ) -> Result<(), JsError> {
        self.append_body_inner(
            tag,
            text.as_deref(),
            style_prop.as_deref(),
            style_val.as_deref(),
        )
        .map_err(to_js_error)
    }
}

impl Story {
    /// Pure-Rust story placement helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Story`] on layout error.
    pub fn place_inner(&mut self, rect: Rect) -> WasmResult<Vec<f32>> {
        let p = self.inner.place(rect)?;
        Ok(vec![
            if p.more { 1.0 } else { 0.0 },
            p.filled.x0,
            p.filled.y0,
            p.filled.x1,
            p.filled.y1,
            p.scale,
        ])
    }

    /// Pure-Rust DOM mutation helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Dom`] on DOM edit error.
    pub fn append_body_inner(
        &mut self,
        tag: &str,
        text: Option<&str>,
        style_prop: Option<&str>,
        style_val: Option<&str>,
    ) -> WasmResult<()> {
        let dom = self.inner.dom_mut();
        let body: NodeId = dom.body();
        let elem = dom.create_element(tag);
        if let Some(content) = text {
            dom.append_text(elem, content)?;
        }
        if let (Some(prop), Some(val)) = (style_prop, style_val) {
            dom.set_style(elem, prop, val)?;
        }
        dom.append(body, elem)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_document_pages_annotations_undo_and_save_work_on_host() {
        let pdf = PDFDocument::new();
        pdf.insert_page_inner(0, 612.0, 792.0, 0).expect("insert");
        assert_eq!(pdf.as_document().count_pages_inner().expect("count"), 1);

        let page = pdf.load_page_inner(0).expect("page");
        let mut annot = page
            .create_annotation_inner("Text", Rect::new(72.0, 72.0, 120.0, 120.0))
            .expect("annot");
        annot
            .update_inner(Some("WASM note"), None, None, None, None, None)
            .expect("update");
        let info = annot.info_json_inner().expect("info");
        assert!(info.contains("WASM note"));

        let saved = pdf.save_to_bytes_inner("compress").expect("save");
        assert!(saved.starts_with(b"%PDF-"));

        let validation = pdf.validate_json_inner(None, None).expect("validate");
        assert!(
            validation.contains("\"conformant\":true"),
            "unexpected validation report: {validation}"
        );

        assert!(pdf.undo_inner().expect("undo"));
        assert!(pdf.can_redo());
        assert!(pdf.redo_inner().expect("redo"));
    }

    #[test]
    fn svg_dpi_and_pdf_edit_validation_match_python_suite() {
        use rupdf::{RenderConfig, validate_pdf_detailed};
        use rupdf_pdf::syntax::History;
        use rupdf_pdf::syntax::write::{StreamMode, WriteMode, WriteOptions};

        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100">
  <rect x="0" y="0" width="200" height="100" fill="#ffffff"/>
  <rect x="20" y="20" width="160" height="60" fill="#2563eb"/>
</svg>"##;
        let svg_doc = CoreDocument::from_bytes(
            Arc::from(&svg[..]),
            Some("sample.svg"),
            &OpenOptions::default(),
        )
        .expect("open svg");
        let svg_page = svg_doc.page(0).expect("page 0");
        let pm_72 = svg_page
            .render(&RenderConfig::for_dpi(72.0))
            .expect("render 72");
        assert_eq!((pm_72.width(), pm_72.height()), (150, 75));
        let pm_96 = svg_page
            .render(&RenderConfig::for_dpi(96.0))
            .expect("render 96");
        assert_eq!((pm_96.width(), pm_96.height()), (200, 100));

        // Reproduce the exact Python editing + annotation + widget + undo/redo + compress + validate flow.
        let mut history = History::new(PdfFile::empty());
        {
            let mut edit = history.begin("insert blank page");
            let mut dict = Dict::new();
            dict.set(
                "MediaBox",
                vec![
                    CorePdfObject::Int(0),
                    CorePdfObject::Int(0),
                    CorePdfObject::from(595.0_f64),
                    CorePdfObject::from(842.0_f64),
                ],
            );
            dict.set("Resources", Dict::new());
            edit.insert_page(0, dict).expect("insert blank page");
            history.commit(edit).expect("commit page");
        }
        let mut opts = LoaderOptions::default();
        opts.fonts = Arc::new(FontLibrary::bundled().with_system_fonts());
        let annot_id = {
            let mut edit = history.begin("create Text annotation");
            let mut looks = Appearances::new(opts.clone());
            let mut builder = AnnotationEdit::create(
                &mut edit,
                0,
                AnnotationKind::Text,
                Rect::new(50.0, 700.0, 90.0, 740.0),
            )
            .expect("create annot");
            builder.set_contents("Initial comment");
            builder.set_author("QA");
            let id = builder.finish(&mut looks).expect("finish annot");
            looks.finish(&mut edit).expect("finish looks");
            history.commit(edit).expect("commit annot");
            id
        };
        {
            let mut edit = history.begin("edit annotation contents");
            let mut looks = Appearances::new(opts.clone());
            let mut change = AnnotationEdit::new(&mut edit, annot_id).expect("edit annot");
            change.set_contents("Updated comment");
            change.finish(&mut looks).expect("finish annot edit");
            looks.finish(&mut edit).expect("finish looks");
            history.commit(edit).expect("commit annot edit");
        }
        let field_id = {
            let mut edit = history.begin("create field customer.email");
            let mut looks = Appearances::new(opts.clone());
            let id = FormEdit::new(&mut edit)
                .create_field(
                    0,
                    "customer.email",
                    FieldKind::Text,
                    Rect::new(50.0, 620.0, 250.0, 650.0),
                    &mut looks,
                )
                .expect("create widget");
            looks.finish(&mut edit).expect("finish widget looks");
            history.commit(edit).expect("commit widget");
            id
        };
        {
            let mut edit = history.begin("set field value");
            let mut looks = Appearances::new(opts);
            FormEdit::new(&mut edit)
                .set_value(
                    field_id,
                    &FieldValue::Text("user@example.com".to_owned()),
                    WritePolicy::EnforceReadOnly,
                    &mut looks,
                )
                .expect("set widget value");
            looks.finish(&mut edit).expect("finish value looks");
            history.commit(edit).expect("commit value");
        }
        assert!(history.undo().is_some());
        assert!(history.redo().is_some());

        let write_opts = WriteOptions {
            mode: WriteMode::Rewrite,
            streams: StreamMode::Compress,
            ..WriteOptions::default()
        };
        let raw_pdf = write_pdf_file(history.current(), &write_opts).expect("write pdf");
        let reopened = CoreDocument::from_bytes(
            Arc::from(raw_pdf),
            Some("edited.pdf"),
            &OpenOptions::default(),
        )
        .expect("reopen pdf");
        let report =
            validate_pdf_detailed(&reopened, Conformance::default()).expect("validate pdf");
        assert!(
            report.is_valid(),
            "expected valid PDF, got violations: {:?}",
            report.conformance.violations
        );
    }

    #[test]
    fn story_dom_and_layout_work_on_host() {
        let mut story = Story::new("<html><body><p>Hello</p></body></html>", None, 12.0);
        story
            .append_body_inner("p", Some("World"), Some("color"), Some("#112233"))
            .expect("append");
        let placed = story
            .place_inner(Rect::new(0.0, 0.0, 400.0, 600.0))
            .expect("place");
        assert_eq!(placed.len(), 6);
    }
}
