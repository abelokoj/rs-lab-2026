//! WebAssembly bindings for `Link`, `PDFDocument`, `PDFObject`, `PDFGraftMap`, `PDFPage`,
//! `PDFAnnotation`, `PDFWidget`, and `HTML` `Story`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use rupdf::{
    Conformance, DisplayOptions, Document as CoreDocument, OpenOptions, Page as CorePage,
    PageParts, PdfALevel, PdfUaLevel, validate_pdf,
};
use rupdf_core::{CancelToken, Matrix, Point, Quad, Rect};
use rupdf_display::{BlendMode, Destination, DestinationView, LinkTarget, OutlineItem};
use rupdf_font::{FontLibrary, WritingMode};
use rupdf_pdf::content::{
    LayerState, LayerVisibility, Layers, Recolorer, Sanitizer, TargetColors, TextOutliner,
    rewrite_pages,
};
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances, Border, BorderEffect,
    BorderStyle, CaptionPosition, ChoiceOption, Color, DefaultAppearance, FieldEdit, FieldFlags,
    FieldKind, FieldValue, Form, FormEdit, InteractiveAppearances, LineDetails, LineEnding,
    OverlayFill, PopupState, ReviewState, RichStyle, RichText, StampContent, TextAlign,
    WritePolicy, annotations, delete_annotation, make_editable, set_popup,
};
use rupdf_pdf::protect::{
    AuditReport, BakeOptions, Collection, CollectionView, DeduplicateOptions, EmbedInvoiceOptions,
    ExportOptions, ImageClassSettings, ImageCompression, ImageRewriteOptions, ImageSubSettings,
    ImportOptions, InvoiceProfile, InvoiceStandard, KeySigner, ObjectCategory, PageBox,
    PosterOptions, RecolorOptions, RedactOptions, RedactOverlay, RedactionArea, ResubsetOptions,
    SignOptions, SignatureCheck, TrimOptions, VerifyOptions, apply_redact_annotations, attach_file,
    audit, bake, clear_signature, deduplicate, embed_invoice, export_fdf, export_xfdf, import_fdf,
    import_xfdf, list_attachments, poster, read_invoice, recolor, redact, remove_attachment,
    remove_collection, resubset_fonts, rewrite_images, set_collection, set_outline, sign_document,
    trim, verify,
};
use rupdf_pdf::resource::{Loader, LoaderOptions};
use rupdf_pdf::syntax::write::write as write_pdf_file;
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, FileSpec, Graft, Name, ObjRef, Object as CorePdfObject, PdfDate,
    PdfString, Stream,
};
use rupdf_pdf::writer::{
    OcrLayerOptions, OcrLine, OcrPage, OcrWord, PdfBuilder, add_ocr_layer_to_page,
};
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{Fit, HtmlSource, NodeId, Story as CoreStory};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use crate::document::{
    BuilderRecorder, Cookie, DisplayList, Document, Page, replay_list_to_device,
};
use crate::error::{WasmError, WasmResult, to_js_error};
use crate::graphics::{ColorSpace, Device, Font, Image, Pixmap};
use crate::history::{
    LinkTargetDto, WasmDocState, matrix_from_slice, parse_pdf_write_options, quad_to_array,
    rect_from_slice, rect_to_array,
};
use crate::stext::StructuredText;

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

fn parse_field_kind(name: &str) -> Option<FieldKind> {
    match name.trim().to_ascii_lowercase().as_str() {
        "text" | "tx" => Some(FieldKind::Text),
        "checkbox" | "check" => Some(FieldKind::CheckBox),
        "radio" | "radiobutton" | "radiogroup" => Some(FieldKind::RadioGroup),
        "button" | "pushbutton" => Some(FieldKind::PushButton),
        "combobox" | "combo" => Some(FieldKind::ComboBox),
        "listbox" | "list" => Some(FieldKind::ListBox),
        "signature" | "sig" => Some(FieldKind::Signature),
        _ => None,
    }
}

fn parse_target_colors(name: &str) -> WasmResult<TargetColors> {
    match name.trim().to_ascii_lowercase().as_str() {
        "gray" | "grey" | "grayscale" | "devicegray" => Ok(TargetColors::Gray),
        "rgb" | "srgb" | "devicergb" => Ok(TargetColors::Rgb),
        "cmyk" | "devicecmyk" => Ok(TargetColors::Cmyk),
        other => Err(WasmError::InvalidArgument(format!(
            "unknown target color model: {other}"
        ))),
    }
}

fn parse_page_box_enum(name: Option<&str>) -> WasmResult<PageBox> {
    match name.unwrap_or("crop").trim().to_ascii_lowercase().as_str() {
        "" | "crop" | "cropbox" => Ok(PageBox::Crop),
        "media" | "mediabox" => Ok(PageBox::Media),
        "bleed" | "bleedbox" => Ok(PageBox::Bleed),
        "trim" | "trimbox" => Ok(PageBox::Trim),
        "art" | "artbox" => Ok(PageBox::Art),
        other => Err(WasmError::InvalidArgument(format!(
            "unknown PDF page box: {other}"
        ))),
    }
}

fn canonical_box_key(box_name: &str) -> WasmResult<&'static str> {
    match box_name.trim().to_ascii_lowercase().as_str() {
        "media" | "mediabox" => Ok("MediaBox"),
        "crop" | "cropbox" => Ok("CropBox"),
        "bleed" | "bleedbox" => Ok("BleedBox"),
        "trim" | "trimbox" => Ok("TrimBox"),
        "art" | "artbox" => Ok("ArtBox"),
        other => Err(WasmError::InvalidArgument(format!(
            "unknown PDF page box: {other}"
        ))),
    }
}

fn rect_to_pdf_array(r: Rect) -> CorePdfObject {
    CorePdfObject::from(vec![
        CorePdfObject::from(f64::from(r.x0)),
        CorePdfObject::from(f64::from(r.y0)),
        CorePdfObject::from(f64::from(r.x1)),
        CorePdfObject::from(f64::from(r.y1)),
    ])
}

fn build_link_action_or_dest(
    file: &PdfFile,
    uri: &str,
) -> (Option<CorePdfObject>, Option<CorePdfObject>, bool) {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("#page=")
        && let Ok(page_1) = rest.split(['&', ',']).next().unwrap_or("").parse::<usize>()
    {
        let idx = page_1.saturating_sub(1);
        if let Ok(target_page) = file.page(idx)
            && let Some(pid) = target_page.id()
        {
            let dest = CorePdfObject::from(vec![
                CorePdfObject::Reference(pid),
                CorePdfObject::name("Fit"),
            ]);
            return (None, Some(dest), false);
        }
    }
    let mut act = Dict::new();
    act.set("Type", CorePdfObject::name("Action"));
    act.set("S", CorePdfObject::name("URI"));
    act.set("URI", CorePdfObject::String(PdfString::from_text(trimmed)));
    let is_ext = !trimmed.starts_with('#');
    (Some(CorePdfObject::from(act)), None, is_ext)
}

// ---------------------------------------------------------------------------
// Link
// ---------------------------------------------------------------------------

/// Interactive page hyperlink handle supporting bounds/URI inspection, destination resolution,
/// in-place mutation on PDF pages, and conversion to a [`PDFObject`].
#[wasm_bindgen]
#[derive(Clone)]
pub struct Link {
    state: Option<Arc<Mutex<WasmDocState>>>,
    page_index: usize,
    annot_ref: Option<ObjRef>,
    bounds: [f32; 4],
    uri: String,
    is_external: bool,
    target: LinkTargetDto,
}

#[wasm_bindgen]
impl Link {
    /// Returns `[x0, y0, x1, y1]` bounds in page space.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn get_bounds(&self) -> Vec<f32> {
        self.bounds.to_vec()
    }

    /// Returns the `URI` or `#page=N` fragment string of this link.
    #[wasm_bindgen(js_name = getURI)]
    #[must_use]
    pub fn get_uri(&self) -> String {
        self.uri.clone()
    }

    /// Returns `true` when this link points to an external `URI` or file rather than an internal
    /// page destination.
    #[wasm_bindgen(js_name = isExternal)]
    #[must_use]
    pub fn is_external(&self) -> bool {
        self.is_external
    }

    /// Serializes the resolved target details as JSON (`LinkTargetDto`).
    #[wasm_bindgen(js_name = resolveJson)]
    pub fn resolve_json(&self) -> Result<String, JsError> {
        serde_json::to_string(&self.target).map_err(|e| to_js_error(e.into()))
    }

    /// Resolves an internal link target to a 0-based page index, or `-1` for external links.
    #[wasm_bindgen(js_name = resolvePage)]
    #[must_use]
    pub fn resolve_page(&self) -> i32 {
        if let Some(p) = self.target.page {
            return i32::try_from(p).unwrap_or(-1);
        }
        if let Some(st) = &self.state {
            let doc = Document::from_state(Arc::clone(st));
            return doc.resolve_link_inner(&self.uri);
        }
        -1
    }

    /// Updates the link's bounding box `[x0, y0, x1, y1]` in page space (persisting to the
    /// underlying `/Link` annotation when attached to a PDF document).
    #[wasm_bindgen(js_name = setBounds)]
    pub fn set_bounds(&mut self, rect: &[f32]) -> Result<(), JsError> {
        self.set_bounds_inner(rect_from_slice(rect))
            .map_err(to_js_error)
    }

    /// Updates the link's `URI` or `#page=N` target (persisting to the underlying `/Link`
    /// annotation when attached to a PDF document).
    #[wasm_bindgen(js_name = setURI)]
    pub fn set_uri(&mut self, uri: &str) -> Result<(), JsError> {
        self.set_uri_inner(uri).map_err(to_js_error)
    }

    /// Returns the underlying `/Link` annotation dictionary as a [`PDFObject`].
    #[wasm_bindgen(js_name = toObject)]
    pub fn to_object(&self) -> Result<PDFObject, JsError> {
        self.to_object_inner().map_err(to_js_error)
    }
}

impl Link {
    pub(crate) fn from_parts(
        state: Option<Arc<Mutex<WasmDocState>>>,
        page_index: usize,
        annot_ref: Option<ObjRef>,
        bounds: [f32; 4],
        target: LinkTargetDto,
    ) -> Self {
        let uri = target.uri.clone().unwrap_or_default();
        let is_external =
            target.kind != "internal" && target.kind != "named" && !uri.starts_with('#');
        Self {
            state,
            page_index,
            annot_ref,
            bounds,
            uri,
            is_external,
            target,
        }
    }

    pub(crate) const fn annot_ref(&self) -> Option<ObjRef> {
        self.annot_ref
    }

    /// Pure-Rust bounds setter for [`Link`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if updating the attached PDF annotation fails.
    pub fn set_bounds_inner(&mut self, page_rect: Rect) -> WasmResult<()> {
        self.bounds = rect_to_array(page_rect);
        if let (Some(st), Some(id)) = (&self.state, self.annot_ref) {
            let mut guard = st.lock().expect("document lock poisoned");
            let file = guard.pdf_file()?;
            let pdf_rect = if let Ok(p) = file.page(self.page_index) {
                p.geometry(&file).to_pdf().transform_rect(page_rect)
            } else {
                page_rect
            };
            let mut edit = Edit::new(&file);
            let mut looks = default_appearances();
            {
                let mut ae = AnnotationEdit::new(&mut edit, id)?;
                ae.set_rect(pdf_rect);
                ae.finish(&mut looks)?;
            }
            looks.finish(&mut edit)?;
            guard.commit_pdf(edit.commit(), "set link bounds")?;
        }
        Ok(())
    }

    /// Pure-Rust `URI` setter for [`Link`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if updating the attached PDF annotation fails.
    pub fn set_uri_inner(&mut self, uri: &str) -> WasmResult<()> {
        self.uri = uri.to_owned();
        if let (Some(st), Some(id)) = (&self.state, self.annot_ref) {
            let mut guard = st.lock().expect("document lock poisoned");
            let file = guard.pdf_file()?;
            let (action, dest, is_ext) = build_link_action_or_dest(&file, uri);
            self.is_external = is_ext;
            let mut edit = Edit::new(&file);
            edit.update_dict(id, |dict| {
                match action {
                    Some(a) => dict.set("A", a),
                    None => {
                        dict.remove("A");
                    }
                }
                match dest {
                    Some(d) => dict.set("Dest", d),
                    None => {
                        dict.remove("Dest");
                    }
                }
            })?;
            guard.commit_pdf(edit.commit(), "set link URI")?;
        } else {
            self.is_external = !uri.trim().starts_with('#');
        }
        if !self.is_external
            && let Some(rest) = uri.trim().strip_prefix("#page=")
            && let Ok(p1) = rest.parse::<usize>()
        {
            let p0 = p1.saturating_sub(1);
            self.target = LinkTargetDto {
                kind: "internal",
                uri: Some(uri.to_owned()),
                page: Some(p0),
                view: Some("fit"),
                x: None,
                y: None,
                zoom: None,
                area: None,
            };
        } else {
            self.target = LinkTargetDto {
                kind: "uri",
                uri: Some(uri.to_owned()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            };
        }
        Ok(())
    }

    /// Pure-Rust conversion of [`Link`] to [`PDFObject`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if accessing the PDF file fails.
    pub fn to_object_inner(&self) -> WasmResult<PDFObject> {
        if let (Some(st), Some(id)) = (&self.state, self.annot_ref) {
            let file = st.lock().expect("document lock poisoned").pdf_file()?;
            let obj = file.object(id);
            return Ok(PDFObject::new(Some(Arc::clone(st)), Some(id), obj));
        }
        let mut dict = Dict::new();
        dict.set("Type", CorePdfObject::name("Annot"));
        dict.set("Subtype", CorePdfObject::name("Link"));
        dict.set("Rect", rect_to_pdf_array(rect_from_slice(&self.bounds)));
        let mut act = Dict::new();
        act.set("Type", CorePdfObject::name("Action"));
        act.set("S", CorePdfObject::name("URI"));
        act.set(
            "URI",
            CorePdfObject::String(PdfString::from_text(&self.uri)),
        );
        dict.set("A", act);
        Ok(PDFObject::new(
            self.state.clone(),
            None,
            CorePdfObject::from(dict),
        ))
    }
}

// ---------------------------------------------------------------------------
// PDFDocument
// ---------------------------------------------------------------------------

/// Editable PDF document exposing page insertion/deletion/reordering, `PDFObject` access,
/// undo/redo history, redaction, baking, content sanitization/recoloring, `XFDF`/`FDF`,
/// attachments, portfolios, digital signatures, invoices, optional-content layers, `OCR` layers,
/// cross-document grafting, and `PDF/A` / `PDF/UA` validation.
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

    /// Always returns `true` for a `PDFDocument`.
    #[wasm_bindgen(js_name = isPDF)]
    #[must_use]
    pub fn is_pdf(&self) -> bool {
        true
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

    /// Finds the 0-based page index corresponding to indirect page object `obj_num`, or `-1`.
    #[wasm_bindgen(js_name = findPage)]
    pub fn find_page(&self, obj_num: u32) -> Result<i32, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        for idx in 0..file.page_count() {
            if let Ok(page) = file.page(idx)
                && page.id().map(|id| id.number) == Some(obj_num)
            {
                return Ok(i32::try_from(idx).unwrap_or(-1));
            }
        }
        Ok(-1)
    }

    /// Returns the number of indirect PDF objects.
    #[wasm_bindgen(js_name = countObjects)]
    pub fn count_objects(&self) -> Result<usize, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(file.object_ids().len())
    }

    /// Allocates a new indirect `null` object and returns its [`PDFObject`] handle.
    #[wasm_bindgen(js_name = createObject)]
    pub fn create_object(&self) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let id = edit.add(CorePdfObject::Null);
        self.commit(edit.commit(), "create object")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(id),
            CorePdfObject::Null,
        ))
    }

    /// Deletes indirect object `obj_num`.
    #[wasm_bindgen(js_name = deleteObject)]
    pub fn delete_object(&self, obj_num: u32) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        edit.delete(ObjRef::new(obj_num, 0));
        self.commit(edit.commit(), "delete object")
            .map_err(to_js_error)
    }

    /// Reads indirect object `(obj_num, generation)` as a [`PDFObject`].
    #[wasm_bindgen(js_name = getObject)]
    pub fn get_object(&self, obj_num: u32, generation: u16) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let id = ObjRef::new(obj_num, generation);
        let obj = file.object(id);
        Ok(PDFObject::new(Some(Arc::clone(&self.state)), Some(id), obj))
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

    /// Returns the document `/Info` dictionary as a [`PDFObject`] (or `null` if absent).
    #[wasm_bindgen(js_name = getInfo)]
    pub fn info_object(&self) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let info_ref = file
            .trailer()
            .get("Info")
            .and_then(CorePdfObject::as_reference);
        let info = file.get(file.trailer(), "Info");
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            info_ref,
            info,
        ))
    }

    /// Returns the PDF version string (e.g., `"1.7"`, `"2.0"`).
    #[wasm_bindgen(js_name = getVersion)]
    pub fn version(&self) -> Result<String, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(file.version().to_string())
    }

    /// Sets the catalog `/Version` entry (e.g., `"1.7"` or `"2.0"`).
    #[wasm_bindgen(js_name = setVersion)]
    pub fn set_version(&self, version: &str) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        edit.update_root(|root| root.set("Version", CorePdfObject::name(version.trim())));
        self.commit(edit.commit(), "set PDF version")
            .map_err(to_js_error)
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

    /// Constructs an unattached or ready-to-insert page dictionary [`PDFObject`] with `mediabox`,
    /// `rotate`, `resources`, and raw `contents` stream bytes.
    #[wasm_bindgen(js_name = addPage)]
    pub fn add_page(
        &self,
        mediabox: &[f32],
        rotate: i32,
        resources: Option<PDFObject>,
        contents: Option<Vec<u8>>,
    ) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let rect = if mediabox.len() >= 4 {
            rect_from_slice(mediabox)
        } else {
            Rect::new(0.0, 0.0, 595.0, 842.0)
        };
        let mut edit = Edit::new(&file);
        let mut page_dict = Dict::new();
        page_dict.set("Type", CorePdfObject::name("Page"));
        page_dict.set("MediaBox", rect_to_pdf_array(rect));
        if rotate != 0 {
            page_dict.set("Rotate", CorePdfObject::Int(i64::from(rotate)));
        }
        let res_obj = resources
            .and_then(|r| r.current_object().as_dict().cloned())
            .unwrap_or_default();
        page_dict.set("Resources", res_obj);
        if let Some(stream_bytes) = contents
            && !stream_bytes.is_empty()
        {
            let stream_ref = edit.add(Stream::new(Dict::new(), stream_bytes));
            page_dict.set("Contents", stream_ref);
        }
        let pos = edit.file().page_count();
        let page_ref = edit
            .insert_page(pos, page_dict)
            .map_err(|e| to_js_error(e.into()))?;
        let committed = edit.commit();
        let page_obj = committed.object(page_ref);
        self.commit(committed, "add page").map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(page_ref),
            page_obj,
        ))
    }

    /// Deletes 0-based page `at`.
    #[wasm_bindgen(js_name = deletePage)]
    pub fn delete_page(&self, at: usize) -> Result<(), JsError> {
        self.delete_page_inner(at).map_err(to_js_error)
    }

    /// Moves 0-based page `from_index` to `to_index`.
    #[wasm_bindgen(js_name = movePage)]
    pub fn move_page(&self, from_index: usize, to_index: usize) -> Result<(), JsError> {
        self.move_page_inner(from_index, to_index)
            .map_err(to_js_error)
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

    /// Alias for [`Self::save_to_buffer`] returning serialized `Uint8Array` bytes.
    pub fn save(&self, options: Option<String>) -> Result<Vec<u8>, JsError> {
        self.save_to_buffer(options)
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

    /// Creates a new raw byte-string [`PDFObject`].
    #[wasm_bindgen(js_name = newByteString)]
    #[must_use]
    pub fn new_byte_string(&self, bytes: &[u8]) -> PDFObject {
        PDFObject::new(
            Some(Arc::clone(&self.state)),
            None,
            CorePdfObject::String(PdfString::new(bytes)),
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

    /// Creates an indirect object reference `(obj_num, generation)` [`PDFObject`].
    #[wasm_bindgen(js_name = newIndirect)]
    #[must_use]
    pub fn new_indirect(&self, obj_num: u32, generation: u16) -> PDFObject {
        let r = ObjRef::new(obj_num, generation);
        PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(r),
            CorePdfObject::Reference(r),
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

    /// Adds a new indirect stream with decoded `data` and optional dictionary `dict`.
    #[wasm_bindgen(js_name = addStream)]
    pub fn add_stream(&self, data: &[u8], dict: &PDFObject) -> Result<PDFObject, JsError> {
        let mut d = dict.current_object().as_dict().cloned().unwrap_or_default();
        d.remove("Filter");
        d.remove("DecodeParms");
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

    /// Adds a new indirect stream preserving already-encoded `raw_data` and `dict` filters.
    #[wasm_bindgen(js_name = addRawStream)]
    pub fn add_raw_stream(&self, raw_data: &[u8], dict: &PDFObject) -> Result<PDFObject, JsError> {
        let d = dict.current_object().as_dict().cloned().unwrap_or_default();
        let stream_obj = CorePdfObject::from(Stream::new(d, raw_data.to_vec()));
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let obj_ref = edit.add(stream_obj.clone());
        self.commit(edit.commit(), "add raw stream")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(obj_ref),
            stream_obj,
        ))
    }

    /// Embeds an [`Image`] as a PDF `/Image` `XObject` resource and returns its indirect [`PDFObject`].
    #[wasm_bindgen(js_name = addImage)]
    pub fn add_image(&self, image: &Image) -> Result<PDFObject, JsError> {
        self.add_image_inner(image).map_err(to_js_error)
    }

    /// Adds a simple `Type1` font dictionary resource for `font` with optional `encoding`
    /// (`"WinAnsi"`, `"MacRoman"`, `"MacExpert"`, or `"Standard"`).
    #[wasm_bindgen(js_name = addSimpleFont)]
    pub fn add_simple_font(
        &self,
        font: &Font,
        encoding: Option<String>,
    ) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut dict = Dict::new();
        dict.set("Type", CorePdfObject::name("Font"));
        dict.set("Subtype", CorePdfObject::name("Type1"));
        dict.set("BaseFont", CorePdfObject::name(&font.name()));
        let enc_name = match encoding.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("macroman" | "mac") => Some("MacRomanEncoding"),
            Some("macexpert") => Some("MacExpertEncoding"),
            Some("standard" | "std") => None,
            _ => Some("WinAnsiEncoding"),
        };
        if let Some(enc) = enc_name {
            dict.set("Encoding", CorePdfObject::name(enc));
        }
        let mut edit = Edit::new(&file);
        let id = edit.add(dict.clone());
        self.commit(edit.commit(), "add simple font")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(id),
            CorePdfObject::from(dict),
        ))
    }

    /// Adds a `Type0` `Identity-H` font resource dictionary for `font`.
    #[wasm_bindgen(js_name = addFont)]
    pub fn add_font(&self, font: &Font) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut cid = Dict::new();
        cid.set("Type", CorePdfObject::name("Font"));
        cid.set("Subtype", CorePdfObject::name("CIDFontType2"));
        cid.set("BaseFont", CorePdfObject::name(&font.name()));
        let mut sys = Dict::new();
        sys.set(
            "Registry",
            CorePdfObject::String(PdfString::from_text("Adobe")),
        );
        sys.set(
            "Ordering",
            CorePdfObject::String(PdfString::from_text("Identity")),
        );
        sys.set("Supplement", CorePdfObject::Int(0));
        cid.set("CIDSystemInfo", sys);

        let mut edit = Edit::new(&file);
        let cid_ref = edit.add(cid);
        let mut type0 = Dict::new();
        type0.set("Type", CorePdfObject::name("Font"));
        type0.set("Subtype", CorePdfObject::name("Type0"));
        type0.set("BaseFont", CorePdfObject::name(&font.name()));
        type0.set("Encoding", CorePdfObject::name("Identity-H"));
        type0.set("DescendantFonts", vec![CorePdfObject::Reference(cid_ref)]);
        let id = edit.add(type0.clone());
        self.commit(edit.commit(), "add font")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(id),
            CorePdfObject::from(type0),
        ))
    }

    /// Adds a `CJK` `Type0` composite font resource dictionary for `font` (`ordering`: `"CNS1"`,
    /// `"GB1"`, `"Japan1"`, `"Korea1"`).
    #[wasm_bindgen(js_name = addCJKFont)]
    pub fn add_cjk_font(
        &self,
        font: &Font,
        ordering: &str,
        wmode: i32,
    ) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let enc = if wmode == 1 {
            "Identity-V"
        } else {
            "Identity-H"
        };
        let ord = if ordering.trim().is_empty() {
            "Identity"
        } else {
            ordering.trim()
        };
        let mut cid = Dict::new();
        cid.set("Type", CorePdfObject::name("Font"));
        cid.set("Subtype", CorePdfObject::name("CIDFontType0"));
        cid.set("BaseFont", CorePdfObject::name(&font.name()));
        let mut sys = Dict::new();
        sys.set(
            "Registry",
            CorePdfObject::String(PdfString::from_text("Adobe")),
        );
        sys.set("Ordering", CorePdfObject::String(PdfString::from_text(ord)));
        sys.set("Supplement", CorePdfObject::Int(0));
        cid.set("CIDSystemInfo", sys);

        let mut edit = Edit::new(&file);
        let cid_ref = edit.add(cid);
        let mut type0 = Dict::new();
        type0.set("Type", CorePdfObject::name("Font"));
        type0.set("Subtype", CorePdfObject::name("Type0"));
        type0.set("BaseFont", CorePdfObject::name(&font.name()));
        type0.set("Encoding", CorePdfObject::name(enc));
        type0.set("DescendantFonts", vec![CorePdfObject::Reference(cid_ref)]);
        let id = edit.add(type0.clone());
        self.commit(edit.commit(), "add CJK font")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(id),
            CorePdfObject::from(type0),
        ))
    }

    /// Creates a [`PDFGraftMap`] for copying pages or objects out of this PDF into another PDF.
    #[wasm_bindgen(js_name = newGraftMap)]
    pub fn new_graft_map(&self) -> Result<PDFGraftMap, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(PDFGraftMap::new(file))
    }

    /// Deep-copies `obj` (and all objects it references) from its owning PDF into this document.
    #[wasm_bindgen(js_name = graftObject)]
    pub fn graft_object(&self, obj: &PDFObject) -> Result<PDFObject, JsError> {
        let dst_file = self.pdf_file().map_err(to_js_error)?;
        let src_file = match &obj.state {
            Some(st) => st
                .lock()
                .expect("document lock poisoned")
                .pdf_file()
                .map_err(to_js_error)?,
            None => dst_file.clone(),
        };
        let mut graft = Graft::new(&src_file);
        let mut edit = Edit::new(&dst_file);
        let copied = graft.object(&mut edit, &obj.current_object());
        let obj_ref = copied.as_reference();
        self.commit(edit.commit(), "graft object")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            obj_ref,
            copied,
        ))
    }

    /// Copies `src_page` from `src` into this document before `dst_at` (`< 0` appends).
    #[wasm_bindgen(js_name = graftPage)]
    pub fn graft_page(&self, dst_at: i32, src: &Self, src_page: usize) -> Result<(), JsError> {
        let mut map = src.new_graft_map()?;
        map.graft_page(self, dst_at, src_page)
    }

    /// Merges selected 0-based `pages` from `src` into this document before `dst_at` (`< 0` appends).
    #[wasm_bindgen(js_name = mergePages)]
    pub fn merge_pages(&self, src: &Self, pages: &[u32], dst_at: i32) -> Result<(), JsError> {
        let src_file = src.pdf_file().map_err(to_js_error)?;
        let dst_file = self.pdf_file().map_err(to_js_error)?;
        let indices: Vec<usize> = if pages.is_empty() {
            (0..src_file.page_count()).collect()
        } else {
            pages.iter().map(|&p| p as usize).collect()
        };
        if indices.is_empty() {
            return Ok(());
        }
        let pos = if dst_at < 0 {
            dst_file.page_count()
        } else {
            (dst_at as usize).min(dst_file.page_count())
        };
        let mut edit = Edit::new(&dst_file);
        let mut graft = Graft::new(&src_file);
        graft
            .pages(&mut edit, &indices, pos)
            .map_err(|e| to_js_error(e.into()))?;
        self.commit(edit.commit(), "merge pages")
            .map_err(to_js_error)
    }

    /// Checks a permission character (`'p'`, `'m'`, `'c'`, `'a'`, `'f'`, `'x'`, `'s'`, `'h'`).
    #[wasm_bindgen(js_name = hasPermission)]
    #[must_use]
    pub fn has_permission(&self, permission: &str) -> bool {
        self.as_document().has_permission(permission)
    }

    /// Returns whether this PDF requires a password.
    #[wasm_bindgen(js_name = needsPassword)]
    #[must_use]
    pub fn needs_password(&self) -> bool {
        self.as_document().needs_password()
    }

    /// Authenticates this PDF with `password`.
    #[wasm_bindgen(js_name = authenticatePassword)]
    pub fn authenticate_password(&self, password: &str) -> Result<bool, JsError> {
        self.as_document().authenticate_password(password)
    }

    /// Returns whether this PDF is encrypted.
    #[wasm_bindgen(js_name = isEncrypted)]
    #[must_use]
    pub fn is_encrypted(&self) -> bool {
        self.as_document().is_encrypted()
    }

    /// Returns whether the cross-reference table had to be repaired when opening this PDF.
    #[wasm_bindgen(js_name = wasRepaired)]
    pub fn was_repaired(&self) -> Result<bool, JsError> {
        Ok(self.pdf_file().map_err(to_js_error)?.was_repaired())
    }

    /// Returns whether this PDF can be saved incrementally without full rewrite.
    #[wasm_bindgen(js_name = canBeSavedIncrementally)]
    pub fn can_be_saved_incrementally(&self) -> Result<bool, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(!file.source().is_empty() && !file.was_repaired())
    }

    /// Ensures snapshot undo/redo journaling is enabled on this PDF.
    #[wasm_bindgen(js_name = enableJournal)]
    pub fn enable_journal(&self) -> Result<(), JsError> {
        let mut guard = self.state.lock().expect("document lock poisoned");
        if guard.history.is_none() {
            let file = guard.pdf_file().map_err(to_js_error)?;
            guard.history = Some(crate::history::PdfSnapshotHistory::new(file));
        }
        Ok(())
    }

    /// Begins a named journal operation label applied to edits until [`Self::end_operation`].
    #[wasm_bindgen(js_name = beginOperation)]
    pub fn begin_operation(&self, name: &str) {
        self.state
            .lock()
            .expect("document lock poisoned")
            .pending_operation = Some(name.to_owned());
    }

    /// Ends the active named journal operation label.
    #[wasm_bindgen(js_name = endOperation)]
    pub fn end_operation(&self) {
        self.state
            .lock()
            .expect("document lock poisoned")
            .pending_operation = None;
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
            .is_some_and(crate::history::PdfSnapshotHistory::can_undo)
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
            .is_some_and(crate::history::PdfSnapshotHistory::can_redo)
    }

    /// Returns the label of the next undo step, if any.
    #[wasm_bindgen(js_name = undoName)]
    #[must_use]
    pub fn undo_name(&self) -> Option<String> {
        self.state
            .lock()
            .expect("document lock poisoned")
            .history
            .as_ref()
            .and_then(|h| h.undo_name().map(str::to_owned))
    }

    /// Returns the label of the next redo step, if any.
    #[wasm_bindgen(js_name = redoName)]
    #[must_use]
    pub fn redo_name(&self) -> Option<String> {
        self.state
            .lock()
            .expect("document lock poisoned")
            .history
            .as_ref()
            .and_then(|h| h.redo_name().map(str::to_owned))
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
            .is_some_and(crate::history::PdfSnapshotHistory::has_unsaved_changes)
    }

    /// Returns `true` if this PDF contains an `/AcroForm` dictionary with form fields.
    #[wasm_bindgen(js_name = hasAcroForm)]
    pub fn has_acro_form(&self) -> Result<bool, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(Form::new(&file).has_form())
    }

    /// Returns `true` if this PDF contains `XFA` XML form packets.
    #[wasm_bindgen(js_name = hasXFA)]
    pub fn has_xfa(&self) -> Result<bool, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(Form::new(&file).has_xfa())
    }

    /// Creates a new interactive form widget on 0-based `page_index`.
    #[wasm_bindgen(js_name = createWidget)]
    pub fn create_widget(
        &self,
        page_index: usize,
        name: &str,
        field_type: &str,
        rect: &[f32],
    ) -> Result<PDFWidget, JsError> {
        self.create_widget_inner(page_index, name, field_type, rect_from_slice(rect))
            .map_err(to_js_error)
    }

    /// Finds an interactive form widget by full field `name`, or returns `None`.
    #[wasm_bindgen(js_name = findWidget)]
    pub fn find_widget(&self, name: &str) -> Result<Option<PDFWidget>, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let form = Form::new(&file);
        let Some(field) = form.find(name) else {
            return Ok(None);
        };
        let Some(first_widget) = field.widgets().first() else {
            return Ok(None);
        };
        let wid = first_widget.id().or_else(|| field.id());
        let page = first_widget.page().unwrap_or(0);
        let idx = wid
            .and_then(|id| {
                annotations(&file, page)
                    .ok()?
                    .into_iter()
                    .position(|a| a.id() == Some(id))
            })
            .unwrap_or(0);
        Ok(Some(PDFWidget {
            annot: PDFAnnotation::new(Arc::clone(&self.state), page, idx, wid),
        }))
    }

    /// Refreshes calculated/dirty widget appearances across `/AcroForm`.
    pub fn calculate(&self) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let form = Form::new(&file);
        if !form.has_form() {
            return Ok(());
        }
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        for field in form.fields() {
            for w in field.widgets() {
                if let Some(wid) = w.id() {
                    let _ = looks.update(&mut edit, wid);
                }
            }
        }
        looks.finish(&mut edit).map_err(|e| to_js_error(e.into()))?;
        self.commit(edit.commit(), "calculate form")
            .map_err(to_js_error)
    }

    /// Bakes annotations and/or form widgets permanently into page contents (`PRO-08`).
    pub fn bake(&self, bake_annots: bool, bake_widgets: bool) -> Result<(), JsError> {
        self.bake_inner(bake_annots, bake_widgets, &CancelToken::new())
            .map_err(to_js_error)
    }

    /// Bakes annotations and/or form widgets using a cooperative cancellation [`Cookie`].
    #[wasm_bindgen(js_name = bakeWithCookie)]
    pub fn bake_with_cookie(
        &self,
        bake_annots: bool,
        bake_widgets: bool,
        cookie: &Cookie,
    ) -> Result<(), JsError> {
        self.bake_inner(bake_annots, bake_widgets, cookie.token())
            .map_err(to_js_error)
    }

    /// Permanently applies all `/Redact` annotations across the document.
    #[wasm_bindgen(js_name = applyRedactions)]
    pub fn apply_redactions(&self, black_boxes: bool) -> Result<(), JsError> {
        self.apply_redactions_inner(black_boxes)
            .map_err(to_js_error)
    }

    /// Permanently redacts flat `[x0, y0, x1, y1, ...]` page-space rectangles on `page_index`, or
    /// applies pending `/Redact` annotations when `flat_rects` is empty.
    #[wasm_bindgen(js_name = redactRects)]
    pub fn redact_rects(
        &self,
        page_index: usize,
        flat_rects: &[f32],
        overlay_text: Option<String>,
    ) -> Result<(), JsError> {
        self.redact_rects_inner(page_index, flat_rects, overlay_text.as_deref())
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

    /// Rewrites and optionally downsamples images across the PDF (`target_dpi <= 0` keeps DPI;
    /// `jpeg_quality == 0` selects lossless Flate, `1..=100` selects JPEG).
    #[wasm_bindgen(js_name = rewriteImages)]
    pub fn rewrite_images(&self, target_dpi: f32, jpeg_quality: u8) -> Result<(), JsError> {
        self.rewrite_images_inner(target_dpi, jpeg_quality)
            .map_err(to_js_error)
    }

    /// Subsets embedded fonts down to the glyphs used on pages.
    #[wasm_bindgen(js_name = subsetFonts)]
    pub fn subset_fonts(&self) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let loader = default_loader(&file);
        let (updated, _) = resubset_fonts(
            &file,
            &loader,
            &ResubsetOptions::default(),
            &CancelToken::new(),
        )
        .map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "subset fonts").map_err(to_js_error)
    }

    /// Deduplicates identical indirect objects and streams across the PDF.
    pub fn deduplicate(&self) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let (updated, _) = deduplicate(&file, &DeduplicateOptions::default(), &CancelToken::new())
            .map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "deduplicate").map_err(to_js_error)
    }

    /// Recolors all page contents and images to `target` (`"gray"`, `"rgb"`, `"cmyk"`).
    #[wasm_bindgen(js_name = recolorAll)]
    pub fn recolor_all(&self, target: &str) -> Result<(), JsError> {
        let colors = parse_target_colors(target).map_err(to_js_error)?;
        let file = self.pdf_file().map_err(to_js_error)?;
        let loader = default_loader(&file);
        let updated = recolor(
            &file,
            &loader,
            &RecolorOptions::new(colors),
            &CancelToken::new(),
        )
        .map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "recolor").map_err(to_js_error)
    }

    /// Trims pages to `box_name` (`"crop"`, `"media"`, `"bleed"`, `"trim"`, `"art"`) and strips
    /// content outside that box.
    pub fn trim(&self, box_name: Option<String>) -> Result<(), JsError> {
        let kind = parse_page_box_enum(box_name.as_deref()).map_err(to_js_error)?;
        let file = self.pdf_file().map_err(to_js_error)?;
        let loader = default_loader(&file);
        let mut opts = TrimOptions::default();
        opts.box_kind = kind;
        let (updated, _) =
            trim(&file, &loader, &opts, &CancelToken::new()).map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "trim").map_err(to_js_error)
    }

    /// Splits every page into a `cols x rows` poster grid of sub-pages.
    pub fn poster(&self, cols: u32, rows: u32) -> Result<(), JsError> {
        if cols == 0 || rows == 0 {
            return Err(to_js_error(WasmError::InvalidArgument(
                "poster cols and rows must be >= 1".into(),
            )));
        }
        let file = self.pdf_file().map_err(to_js_error)?;
        let opts = PosterOptions::new(cols, rows);
        let updated =
            poster(&file, &opts, &CancelToken::new()).map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "poster").map_err(to_js_error)
    }

    /// Computes a structural byte-budget audit report as JSON.
    #[wasm_bindgen(js_name = auditJson)]
    pub fn audit_json(&self, top_n: usize) -> Result<String, JsError> {
        self.audit_json_inner(top_n).map_err(to_js_error)
    }

    /// Exports annotations and form fields as `XFDF` XML.
    #[wasm_bindgen(js_name = exportXfdf)]
    pub fn export_xfdf(&self) -> Result<String, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        export_xfdf(&file, &ExportOptions::default()).map_err(|e| to_js_error(e.into()))
    }

    /// Imports annotations and form fields from `XFDF` XML.
    #[wasm_bindgen(js_name = importXfdf)]
    pub fn import_xfdf(&self, xml: &str) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let (updated, _) = import_xfdf(&file, xml.as_bytes(), &ImportOptions::default())
            .map_err(|e| to_js_error(e.into()))?;
        self.commit(updated, "import XFDF").map_err(to_js_error)
    }

    /// Exports annotations and form fields as binary `FDF` (`Uint8Array`).
    #[wasm_bindgen(js_name = exportFdf)]
    pub fn export_fdf(&self) -> Result<Vec<u8>, JsError> {
        self.export_fdf_inner().map_err(to_js_error)
    }

    /// Imports annotations and form fields from binary `FDF` bytes.
    #[wasm_bindgen(js_name = importFdf)]
    pub fn import_fdf(&self, data: &[u8]) -> Result<(), JsError> {
        self.import_fdf_inner(data).map_err(to_js_error)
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
        let updated = attach_file(&file, &spec, data, None);
        self.commit(updated, "attach file").map_err(to_js_error)
    }

    /// Returns the number of embedded file attachments in this PDF.
    #[wasm_bindgen(js_name = countEmbeddedFiles)]
    pub fn count_embedded_files(&self) -> Result<usize, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(list_attachments(&file).len())
    }

    /// Lists all embedded file attachments as JSON `[{name, filename, mime_type, description, size}]`.
    #[wasm_bindgen(js_name = getEmbeddedFilesJson)]
    pub fn embedded_files_json(&self) -> Result<String, JsError> {
        self.embedded_files_json_inner().map_err(to_js_error)
    }

    /// Extracts the raw bytes of embedded file `name` (`Uint8Array`).
    #[wasm_bindgen(js_name = extractEmbeddedFile)]
    pub fn extract_embedded_file(&self, name: &str) -> Result<Vec<u8>, JsError> {
        self.extract_embedded_file_inner(name).map_err(to_js_error)
    }

    /// Deletes embedded file `name` from this PDF.
    #[wasm_bindgen(js_name = deleteEmbeddedFile)]
    pub fn delete_embedded_file(&self, name: &str) -> Result<bool, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let (updated, removed) = remove_attachment(&file, name);
        if removed {
            self.commit(updated, "delete embedded file")
                .map_err(to_js_error)?;
        }
        Ok(removed)
    }

    /// Configures or removes a PDF portfolio (`/Collection`) (`view_mode`: `"details"`, `"tile"`,
    /// `"hidden"`, `"custom"`, or `"none"` to remove).
    #[wasm_bindgen(js_name = setCollection)]
    pub fn set_collection(
        &self,
        view_mode: Option<String>,
        initial_doc: Option<String>,
    ) -> Result<(), JsError> {
        self.set_collection_inner(view_mode.as_deref(), initial_doc.as_deref())
            .map_err(to_js_error)
    }

    /// Extracts an embedded `ZUGFeRD` / `Factur-X` / `XRechnung` / `Order-X` invoice as JSON, or
    /// returns `None` when no invoice is present.
    #[wasm_bindgen(js_name = extractInvoiceJson)]
    pub fn extract_invoice_json(&self) -> Result<Option<String>, JsError> {
        self.extract_invoice_json_inner().map_err(to_js_error)
    }

    /// Embeds `ZUGFeRD` / `Factur-X` / `XRechnung` / `Order-X` invoice XML into this PDF.
    #[wasm_bindgen(js_name = embedInvoice)]
    pub fn embed_invoice(
        &self,
        xml: &[u8],
        standard: Option<String>,
        profile: Option<String>,
    ) -> Result<(), JsError> {
        self.embed_invoice_inner(xml, standard.as_deref(), profile.as_deref())
            .map_err(to_js_error)
    }

    /// Overlays an invisible searchable `OCR` text layer (`Tr = 3`) onto 0-based `page_index`.
    #[wasm_bindgen(js_name = addOcrLayerJson)]
    pub fn add_ocr_layer_json(&self, page_index: usize, words_json: &str) -> Result<(), JsError> {
        self.add_ocr_layer_json_inner(page_index, words_json)
            .map_err(to_js_error)
    }

    /// Replaces the document outline (bookmarks) from JSON `[{title, page?, uri?, open?, children?}]`.
    #[wasm_bindgen(js_name = setOutlineJson)]
    pub fn set_outline_json(&self, outline_json: &str) -> Result<(), JsError> {
        self.set_outline_json_inner(outline_json)
            .map_err(to_js_error)
    }

    /// Returns the number of optional-content layers (`OCG`s) in this PDF.
    #[wasm_bindgen(js_name = countLayers)]
    pub fn count_layers(&self) -> Result<usize, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(Layers::read(&file).layers().len())
    }

    /// Lists all optional-content layers as JSON `[{index, name, visible, locked}]`.
    #[wasm_bindgen(js_name = getLayersJson)]
    pub fn layers_json(&self) -> Result<String, JsError> {
        self.layers_json_inner().map_err(to_js_error)
    }

    /// Returns `true` when optional-content layer `index` is visible.
    #[wasm_bindgen(js_name = isLayerVisible)]
    pub fn is_layer_visible(&self, index: usize) -> Result<bool, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let layers = Arc::new(Layers::read(&file));
        let Some(layer) = layers.layers().get(index) else {
            return Ok(false);
        };
        let state = LayerState::new(Arc::clone(&layers));
        Ok(state.visibility(layer.id) != Some(LayerVisibility::Hidden))
    }

    /// Shows (`visible == true`) or hides (`visible == false`) optional-content layer `index`.
    #[wasm_bindgen(js_name = setLayerVisible)]
    pub fn set_layer_visible(&self, index: usize, visible: bool) -> Result<(), JsError> {
        self.set_layer_visible_inner(index, visible)
            .map_err(to_js_error)
    }

    /// Signs this PDF using a `PKCS#12` / `PFX` bundle unlocked with `password`.
    #[wasm_bindgen(js_name = signPkcs12)]
    pub fn sign_pkcs12(
        &self,
        pkcs12: &[u8],
        password: &str,
        field_name: Option<String>,
        reason: Option<String>,
        location: Option<String>,
    ) -> Result<(), JsError> {
        self.sign_pkcs12_inner(
            pkcs12,
            password,
            field_name.as_deref(),
            reason.as_deref(),
            location.as_deref(),
        )
        .map_err(to_js_error)
    }

    /// Verifies all digital signatures in this PDF and returns JSON reports.
    #[wasm_bindgen(js_name = verifySignaturesJson)]
    pub fn verify_signatures_json(&self) -> Result<String, JsError> {
        self.verify_signatures_json_inner().map_err(to_js_error)
    }

    /// Clears signature field `field_name` (or all signed signature fields when `None`/empty).
    #[wasm_bindgen(js_name = clearSignatures)]
    pub fn clear_signatures(&self, field_name: Option<String>) -> Result<(), JsError> {
        self.clear_signatures_inner(field_name.as_deref())
            .map_err(to_js_error)
    }

    /// Validates PDF structure plus optional `PDF/A` (`"1b","2b","2u","3b","4"`) and `PDF/UA` (`"1","2"`).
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

#[derive(Deserialize)]
struct OutlineInputDto {
    title: String,
    #[serde(default)]
    open: Option<bool>,
    #[serde(default)]
    bold: bool,
    #[serde(default)]
    italic: bool,
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    page: Option<usize>,
    #[serde(default)]
    children: Vec<Self>,
}

impl OutlineInputDto {
    fn into_item(self) -> OutlineItem {
        let target = if let Some(u) = self.uri.filter(|s| !s.is_empty()) {
            Some(LinkTarget::Uri(u))
        } else {
            self.page.map(|page| {
                LinkTarget::Internal(Destination {
                    page,
                    view: DestinationView::Fit,
                })
            })
        };
        OutlineItem {
            title: self.title,
            target,
            open: self.open.unwrap_or(true),
            bold: self.bold,
            italic: self.italic,
            color: None,
            children: self.children.into_iter().map(Self::into_item).collect(),
        }
    }
}

#[derive(Deserialize)]
struct OcrWordInputDto {
    text: String,
    #[serde(default)]
    rect: Option<[f32; 4]>,
    #[serde(default)]
    bounds: Option<[f32; 4]>,
    #[serde(default)]
    bbox: Option<[f32; 4]>,
    #[serde(default)]
    confidence: Option<f32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OcrPageInputDto {
    Words(Vec<OcrWordInputDto>),
    Object {
        #[serde(default)]
        language: Option<String>,
        words: Vec<OcrWordInputDto>,
    },
}

fn parse_ocr_page_from_json(raw: &str, page_bounds: Rect) -> WasmResult<OcrPage> {
    let parsed: OcrPageInputDto = serde_json::from_str(raw)?;
    let (language, words) = match parsed {
        OcrPageInputDto::Words(w) => (None, w),
        OcrPageInputDto::Object { language, words } => (language, words),
    };
    let mut lines = Vec::with_capacity(words.len());
    for w in words {
        if w.text.is_empty() {
            continue;
        }
        let arr = w.rect.or(w.bounds).or(w.bbox).ok_or_else(|| {
            WasmError::InvalidArgument(
                "OCR word requires 'rect' or 'bounds' [x0, y0, x1, y1]".into(),
            )
        })?;
        let bounds = rect_from_slice(&arr);
        lines.push(OcrLine {
            words: vec![OcrWord {
                text: w.text,
                bounds,
                baseline: None,
                confidence: w.confidence,
            }],
            bounds,
            language: language.clone(),
            writing_mode: WritingMode::Horizontal,
        });
    }
    Ok(OcrPage {
        lines,
        bounds: page_bounds,
        language,
    })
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

    /// Pure-Rust image embedding helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if encoding or committing the image `XObject` fails.
    pub fn add_image_inner(&self, image: &Image) -> WasmResult<PDFObject> {
        let file = self.pdf_file()?;
        let before: HashSet<u32> = file.object_ids().into_iter().map(|id| id.number).collect();
        let mut builder = PdfBuilder::from_file(&file);
        builder.add_image(&image.core_image())?;
        let updated = builder.commit()?;
        let added_ref = updated
            .object_ids()
            .into_iter()
            .find(|id| {
                !before.contains(&id.number)
                    && updated
                        .object(*id)
                        .as_dict()
                        .and_then(|d| d.get("Subtype"))
                        .and_then(CorePdfObject::as_name)
                        .is_some_and(|n| n == "Image")
            })
            .ok_or_else(|| {
                WasmError::InvalidArgument("failed to locate embedded Image XObject".into())
            })?;
        let obj = updated.object(added_ref);
        self.commit(updated, "add image")?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            Some(added_ref),
            obj,
        ))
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

    /// Pure-Rust page move helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if `from_index` or `to_index` is out of range.
    pub fn move_page_inner(&self, from_index: usize, to_index: usize) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let count = file.page_count();
        if from_index >= count || to_index >= count {
            return Err(WasmError::InvalidArgument(format!(
                "page index out of range (count={count})"
            )));
        }
        if from_index == to_index {
            return Ok(());
        }
        let mut order: Vec<usize> = (0..count).collect();
        let moved = order.remove(from_index);
        order.insert(to_index, moved);
        let mut edit = Edit::new(&file);
        edit.rearrange_pages(&order)?;
        self.commit(edit.commit(), "move page")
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

    /// Pure-Rust widget creation helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on invalid field type or duplicate field name.
    pub fn create_widget_inner(
        &self,
        page_index: usize,
        name: &str,
        field_type: &str,
        page_rect: Rect,
    ) -> WasmResult<PDFWidget> {
        let kind = parse_field_kind(field_type).ok_or_else(|| {
            WasmError::InvalidArgument(format!("unknown widget field type: {field_type}"))
        })?;
        let file = self.pdf_file()?;
        let pdf_rect = file
            .page(page_index)?
            .geometry(&file)
            .to_pdf()
            .transform_rect(page_rect);
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        let id =
            FormEdit::new(&mut edit).create_field(page_index, name, kind, pdf_rect, &mut looks)?;
        looks.finish(&mut edit)?;
        let updated = edit.commit();
        let list = annotations(&updated, page_index)?;
        let annot_idx = list
            .iter()
            .position(|a| a.id() == Some(id))
            .unwrap_or_else(|| list.len().saturating_sub(1));
        self.commit(updated, "create widget")?;
        Ok(PDFWidget {
            annot: PDFAnnotation::new(Arc::clone(&self.state), page_index, annot_idx, Some(id)),
        })
    }

    /// Pure-Rust baking helper wiring [`InteractiveAppearances`] (`PRO-08`).
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if baking fails or is cancelled.
    pub fn bake_inner(
        &self,
        bake_annots: bool,
        bake_widgets: bool,
        cancel: &CancelToken,
    ) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let mut opts = BakeOptions::default();
        opts.annotations = bake_annots;
        opts.forms = bake_widgets;
        opts.appearance_builder = Some(Arc::new(InteractiveAppearances::new(
            default_loader_options(),
        )));
        let (updated, _) = bake(&file, &opts, cancel)?;
        self.commit(updated, "bake")
    }

    /// Pure-Rust redaction-annotation applier.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on redaction failure.
    pub fn apply_redactions_inner(&self, black_boxes: bool) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let loader = default_loader(&file);
        let mut opts = RedactOptions::default();
        opts.default_overlay = if black_boxes {
            Some(RedactOverlay::black())
        } else {
            None
        };
        let (updated, _) = apply_redact_annotations(&file, &loader, &opts, &CancelToken::new())?;
        self.commit(updated, "apply redactions")
    }

    /// Pure-Rust region redaction helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on redaction failure.
    pub fn redact_rects_inner(
        &self,
        page_index: usize,
        flat_rects: &[f32],
        overlay_text: Option<&str>,
    ) -> WasmResult<()> {
        if flat_rects.is_empty() {
            return self.apply_redactions_inner(true);
        }
        let file = self.pdf_file()?;
        let loader = default_loader(&file);
        let label = overlay_text.filter(|s| !s.is_empty());
        let mut overlay = RedactOverlay::black();
        if let Some(txt) = label {
            overlay.text = Some(txt.to_owned());
        }
        let areas: Vec<RedactionArea> = flat_rects
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[x0, y0, x1, y1]| {
                let area = RedactionArea::rect(page_index, Rect::new(x0, y0, x1, y1));
                if label.is_some() {
                    area.with_overlay(overlay.clone())
                } else {
                    area
                }
            })
            .collect();
        let (updated, _) = redact(
            &file,
            &loader,
            &areas,
            &RedactOptions::default(),
            &CancelToken::new(),
        )?;
        self.commit(updated, "redact")
    }

    /// Pure-Rust image rewriter.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on rewrite failure.
    pub fn rewrite_images_inner(&self, target_dpi: f32, jpeg_quality: u8) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let loader = default_loader(&file);
        let mut sub = ImageSubSettings::default();
        if target_dpi.is_finite() && target_dpi > 0.0 {
            sub.target_dpi = Some(target_dpi);
            sub.threshold_dpi = Some(target_dpi * 1.5);
        }
        sub.compression = if jpeg_quality == 0 {
            ImageCompression::Flate(6)
        } else {
            ImageCompression::Jpeg(jpeg_quality.clamp(1, 100))
        };
        let mut opts = ImageRewriteOptions::default();
        opts.color = ImageClassSettings::uniform(sub.clone());
        opts.gray = ImageClassSettings::uniform(sub);
        let (updated, _) = rewrite_images(&file, &loader, &opts, &CancelToken::new())?;
        self.commit(updated, "rewrite images")
    }

    /// Pure-Rust structural audit JSON helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on audit or serialization failure.
    pub fn audit_json_inner(&self, top_n: usize) -> WasmResult<String> {
        #[derive(Serialize)]
        struct CategoryDto {
            category: &'static str,
            object_count: usize,
            total_bytes: u64,
        }
        #[derive(Serialize)]
        struct AuditDto {
            file_bytes: u64,
            total_objects: usize,
            reachable_objects: usize,
            unused_objects: usize,
            unused_bytes: u64,
            categories: Vec<CategoryDto>,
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
        let file = self.pdf_file()?;
        let rep: AuditReport = audit(&file, top_n, &CancelToken::new())?;
        Ok(serde_json::to_string(&AuditDto {
            file_bytes: rep.file_bytes as u64,
            total_objects: rep.total_objects,
            reachable_objects: rep.reachable_objects,
            unused_objects: rep.unused_objects,
            unused_bytes: rep.unused_bytes as u64,
            categories: rep
                .categories
                .into_iter()
                .map(|c| CategoryDto {
                    category: category_name(c.category),
                    object_count: c.object_count,
                    total_bytes: c.total_bytes as u64,
                })
                .collect(),
        })?)
    }

    /// Pure-Rust `FDF` exporter (`WRT-15`).
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on export failure.
    pub fn export_fdf_inner(&self) -> WasmResult<Vec<u8>> {
        let file = self.pdf_file()?;
        Ok(export_fdf(&file, &ExportOptions::default())?)
    }

    /// Pure-Rust `FDF` importer (`WRT-15`).
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on import failure.
    pub fn import_fdf_inner(&self, data: &[u8]) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let (updated, _) = import_fdf(&file, data, &ImportOptions::default())?;
        self.commit(updated, "import FDF")
    }

    /// Pure-Rust embedded-files JSON serializer.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on serialization failure.
    pub fn embedded_files_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct EmbeddedFileDto {
            name: String,
            filename: String,
            mime_type: Option<String>,
            description: Option<String>,
            size: usize,
        }
        let file = self.pdf_file()?;
        let items: Vec<EmbeddedFileDto> = list_attachments(&file)
            .into_iter()
            .map(|(key, spec)| {
                let size = spec.data(&file).map_or(0, |d| d.data.len());
                EmbeddedFileDto {
                    name: key,
                    filename: spec.name,
                    mime_type: spec.mime_type,
                    description: spec.description,
                    size,
                }
            })
            .collect();
        Ok(serde_json::to_string(&items)?)
    }

    /// Pure-Rust embedded file extractor.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if `name` is not found or has no stream data.
    pub fn extract_embedded_file_inner(&self, name: &str) -> WasmResult<Vec<u8>> {
        let file = self.pdf_file()?;
        let list = list_attachments(&file);
        let (_, spec) = list
            .iter()
            .find(|(key, s)| key == name || s.name == name)
            .ok_or_else(|| {
                WasmError::InvalidArgument(format!("embedded file not found: {name}"))
            })?;
        let decoded = spec.data(&file).ok_or_else(|| {
            WasmError::InvalidArgument(format!("embedded file has no stream data: {name}"))
        })?;
        Ok(decoded.data)
    }

    /// Pure-Rust PDF portfolio (`/Collection`) setter.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unknown `view_mode`.
    pub fn set_collection_inner(
        &self,
        view_mode: Option<&str>,
        initial_doc: Option<&str>,
    ) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let mode = view_mode.unwrap_or("details").trim().to_ascii_lowercase();
        if matches!(mode.as_str(), "none" | "remove" | "off") {
            let updated = remove_collection(&file);
            return self.commit(updated, "remove collection");
        }
        let view = match mode.as_str() {
            "" | "d" | "details" => CollectionView::Details,
            "t" | "tile" => CollectionView::Tile,
            "h" | "hidden" => CollectionView::Hidden,
            "c" | "custom" => CollectionView::Custom,
            other => {
                return Err(WasmError::InvalidArgument(format!(
                    "unknown collection view mode: {other}"
                )));
            }
        };
        let mut col = Collection::default();
        col.view = view;
        col.initial_document = initial_doc.filter(|s| !s.is_empty()).map(str::to_owned);
        let updated = set_collection(&file, &col);
        self.commit(updated, "set collection")
    }

    /// Pure-Rust `ZUGFeRD` / `Factur-X` invoice extractor.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on malformed invoice attachment or serialization failure.
    pub fn extract_invoice_json_inner(&self) -> WasmResult<Option<String>> {
        #[derive(Serialize)]
        struct InvoiceDto {
            standard: &'static str,
            profile: String,
            filename: String,
            invoice_number: Option<String>,
            issue_date: Option<String>,
            seller_name: Option<String>,
            buyer_name: Option<String>,
            currency: Option<String>,
            grand_total: Option<String>,
            due_payable: Option<String>,
            checksum_matches: Option<bool>,
            xml: String,
        }
        let file = self.pdf_file()?;
        let Some(info) = read_invoice(&file)? else {
            return Ok(None);
        };
        let standard = match info.standard {
            InvoiceStandard::Zugferd1 => "zugferd1",
            InvoiceStandard::Zugferd2 => "zugferd2",
            InvoiceStandard::FacturX => "factur-x",
            InvoiceStandard::XRechnung => "xrechnung",
            InvoiceStandard::OrderX => "order-x",
            _ => "factur-x",
        };
        Ok(Some(serde_json::to_string(&InvoiceDto {
            standard,
            profile: info.profile.conformance_level().to_owned(),
            filename: info.filename,
            invoice_number: info.invoice_number,
            issue_date: info.issue_date,
            seller_name: info.seller_name,
            buyer_name: info.buyer_name,
            currency: info.currency,
            grand_total: info.grand_total,
            due_payable: info.due_payable,
            checksum_matches: info.checksum_matches,
            xml: String::from_utf8_lossy(&info.xml).into_owned(),
        })?))
    }

    /// Pure-Rust `ZUGFeRD` / `Factur-X` invoice embedder.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unknown standard or embedding failure.
    pub fn embed_invoice_inner(
        &self,
        xml: &[u8],
        standard: Option<&str>,
        profile: Option<&str>,
    ) -> WasmResult<()> {
        let std_val = match standard
            .unwrap_or("factur-x")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "factur-x" | "facturx" => InvoiceStandard::FacturX,
            "zugferd2" | "zugferd" | "zugferd-2" => InvoiceStandard::Zugferd2,
            "zugferd1" | "zugferd-1" => InvoiceStandard::Zugferd1,
            "xrechnung" => InvoiceStandard::XRechnung,
            "order-x" | "orderx" => InvoiceStandard::OrderX,
            other => {
                return Err(WasmError::InvalidArgument(format!(
                    "unknown invoice standard: {other}"
                )));
            }
        };
        let prof_val = match profile.filter(|s| !s.is_empty()) {
            Some(text) => InvoiceProfile::from_guideline(text),
            None => InvoiceProfile::En16931,
        };
        let file = self.pdf_file()?;
        let opts = EmbedInvoiceOptions::new(std_val, prof_val, xml.to_vec());
        let updated = embed_invoice(&file, &opts)?;
        self.commit(updated, "embed invoice")
    }

    /// Pure-Rust invisible `OCR` layer builder.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on invalid JSON or out-of-range `page_index`.
    pub fn add_ocr_layer_json_inner(&self, page_index: usize, words_json: &str) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let page = file.page(page_index)?;
        let bounds = page.geometry(&file).bounds();
        let ocr_page = parse_ocr_page_from_json(words_json, bounds)?;
        let mut edit = Edit::new(&file);
        add_ocr_layer_to_page(&mut edit, page_index, &ocr_page, &OcrLayerOptions::new())?;
        self.commit(edit.commit(), "add OCR layer")
    }

    /// Pure-Rust outline writer from JSON.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on invalid JSON or target page out of range.
    pub fn set_outline_json_inner(&self, outline_json: &str) -> WasmResult<()> {
        let parsed: Vec<OutlineInputDto> = serde_json::from_str(outline_json)?;
        let items: Vec<OutlineItem> = parsed.into_iter().map(OutlineInputDto::into_item).collect();
        let file = self.pdf_file()?;
        let updated = set_outline(&file, &items)?;
        self.commit(updated, "set outline")
    }

    /// Pure-Rust optional-content layer listing as JSON.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on serialization failure.
    pub fn layers_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct LayerDto {
            index: usize,
            name: String,
            visible: bool,
            locked: bool,
        }
        let file = self.pdf_file()?;
        let layers = Arc::new(Layers::read(&file));
        let state = LayerState::new(Arc::clone(&layers));
        let list: Vec<LayerDto> = layers
            .layers()
            .iter()
            .enumerate()
            .map(|(index, layer)| LayerDto {
                index,
                name: layer.name.clone(),
                visible: state.visibility(layer.id) != Some(LayerVisibility::Hidden),
                locked: state
                    .configuration()
                    .is_some_and(|cfg| cfg.locked.contains(&layer.id)),
            })
            .collect();
        Ok(serde_json::to_string(&list)?)
    }

    /// Pure-Rust optional-content layer visibility mutator.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if `index` is out of range.
    pub fn set_layer_visible_inner(&self, index: usize, visible: bool) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let layers = Arc::new(Layers::read(&file));
        let target_id = layers.layers().get(index).map(|l| l.id).ok_or_else(|| {
            WasmError::InvalidArgument(format!("layer index {index} out of range"))
        })?;

        let mut state = LayerState::new(Arc::clone(&layers));
        state.set_visibility(
            target_id,
            if visible {
                LayerVisibility::Shown
            } else {
                LayerVisibility::Hidden
            },
        );

        let mut on_refs: Vec<CorePdfObject> = Vec::new();
        let mut off_refs: Vec<CorePdfObject> = Vec::new();
        for layer in layers.layers() {
            if state.visibility(layer.id) == Some(LayerVisibility::Hidden) {
                off_refs.push(CorePdfObject::Reference(layer.id));
            } else {
                on_refs.push(CorePdfObject::Reference(layer.id));
            }
        }

        let mut edit = Edit::new(&file);
        let root = file.root();
        let ocp_entry = root.get("OCProperties").cloned();
        let mut ocp_dict = file
            .get(&root, "OCProperties")
            .as_dict()
            .cloned()
            .unwrap_or_default();
        let d_ref = ocp_dict.get("D").and_then(CorePdfObject::as_reference);
        let mut d_dict = file
            .get(&ocp_dict, "D")
            .as_dict()
            .cloned()
            .unwrap_or_default();
        d_dict.set("BaseState", CorePdfObject::name("ON"));
        d_dict.set("ON", on_refs);
        d_dict.set("OFF", off_refs);

        if let Some(d_id) = d_ref {
            edit.set(d_id, d_dict);
        } else {
            ocp_dict.set("D", d_dict);
            if let Some(ocp_id) = ocp_entry.as_ref().and_then(CorePdfObject::as_reference) {
                edit.set(ocp_id, ocp_dict);
            } else {
                edit.update_root(|r| r.set("OCProperties", ocp_dict));
            }
        }
        self.commit(edit.commit(), "set layer visibility")
    }

    /// Pure-Rust `PKCS#12` signing helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on invalid `PKCS#12` bundle, wrong password, or signing failure.
    pub fn sign_pkcs12_inner(
        &self,
        pkcs12: &[u8],
        password: &str,
        field_name: Option<&str>,
        reason: Option<&str>,
        location: Option<&str>,
    ) -> WasmResult<()> {
        let file = self.pdf_file()?;
        let signer = KeySigner::from_pkcs12(pkcs12, password)?;
        let mut opts = SignOptions::default();
        opts.field_name = field_name.filter(|s| !s.is_empty()).map(str::to_owned);
        opts.reason = reason.filter(|s| !s.is_empty()).map(str::to_owned);
        opts.location = location.filter(|s| !s.is_empty()).map(str::to_owned);
        let signed = sign_document(&file, &signer, &opts)?;
        self.commit(signed, "sign document")
    }

    /// Pure-Rust signature verification JSON helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on verification or serialization failure.
    pub fn verify_signatures_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct SigReportDto {
            field_name: String,
            subfilter: String,
            signer_name: Option<String>,
            reason: Option<String>,
            location: Option<String>,
            digest_matches: bool,
            signature_valid: bool,
            is_valid: bool,
            has_later_changes: bool,
        }
        let file = self.pdf_file()?;
        let reports = verify(&file, &VerifyOptions::default())?;
        let dtos: Vec<SigReportDto> = reports
            .into_iter()
            .map(|rep| {
                let sig_valid = rep.signature_check == SignatureCheck::Valid;
                SigReportDto {
                    field_name: rep.field_name,
                    subfilter: rep.subfilter,
                    signer_name: rep.signer_name,
                    reason: rep.reason,
                    location: rep.location,
                    digest_matches: rep.digest_matches,
                    signature_valid: sig_valid,
                    is_valid: rep.digest_matches && sig_valid,
                    has_later_changes: rep.later_changes.has_changes,
                }
            })
            .collect();
        Ok(serde_json::to_string(&dtos)?)
    }

    /// Pure-Rust signature clearing helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if clearing the named signature field fails.
    pub fn clear_signatures_inner(&self, field_name: Option<&str>) -> WasmResult<()> {
        let mut working = self.pdf_file()?;
        if let Some(name) = field_name.filter(|s| !s.is_empty()) {
            working = clear_signature(&working, name)?;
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
        self.commit(working, "clear signatures")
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

    /// Pure-Rust `PDF/A` and `PDF/UA` validation JSON helper.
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

/// Low-level PDF object (`null`, `bool`, `int`, `real`, `string`, `name`, `array`, `dict`,
/// `stream`, or indirect reference).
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

    /// Returns `true` if this handle refers to an indirect PDF object `(num, gen)`.
    #[wasm_bindgen(js_name = isIndirect)]
    #[must_use]
    pub fn is_indirect(&self) -> bool {
        self.effective_ref().is_some()
    }

    /// Returns the indirect object number, or `0` for direct objects.
    #[wasm_bindgen(js_name = asIndirect)]
    #[must_use]
    pub fn as_indirect(&self) -> u32 {
        self.effective_ref().map_or(0, |r| r.number)
    }

    /// Returns the indirect generation number, or `0` for direct objects.
    #[wasm_bindgen(js_name = asGeneration)]
    #[must_use]
    pub fn as_generation(&self) -> u16 {
        self.effective_ref().map_or(0, |r| r.generation)
    }

    /// Returns boolean value (`false` for non-booleans).
    #[wasm_bindgen(js_name = asBoolean)]
    pub fn as_boolean(&self) -> Result<bool, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(obj.as_bool().unwrap_or(false))
    }

    /// Returns integer value truncated to `f64` (safe across `JavaScript` 53-bit integers), or `0`.
    #[wasm_bindgen(js_name = asInteger)]
    pub fn as_integer(&self) -> Result<f64, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(match obj {
            CorePdfObject::Int(i) => i as f64,
            CorePdfObject::Real(r) => r.value().trunc(),
            _ => 0.0,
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
            other => format_pdf_syntax(&other, false),
        })
    }

    /// Returns raw byte contents of a string or name `PDFObject` (`Uint8Array`).
    #[wasm_bindgen(js_name = asByteString)]
    pub fn as_byte_string(&self) -> Result<Vec<u8>, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(match obj {
            CorePdfObject::String(s) => s.as_bytes().to_vec(),
            CorePdfObject::Name(n) => n.as_bytes().to_vec(),
            _ => Vec::new(),
        })
    }

    /// Resolves any indirect reference and returns a direct `PDFObject` snapshot.
    pub fn resolve(&self) -> Result<Self, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(Self::new(self.state.clone(), None, obj))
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

    /// Returns whether dictionary/stream contains `key`.
    #[wasm_bindgen(js_name = hasKey)]
    pub fn has_key(&self, key: &str) -> Result<bool, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(match obj {
            CorePdfObject::Dict(dict) => dict.contains_key(key),
            CorePdfObject::Stream(stream) => stream.dict.contains_key(key),
            _ => false,
        })
    }

    /// Returns all dictionary/stream keys in insertion order as a JSON string array.
    #[wasm_bindgen(js_name = getKeysJson)]
    pub fn keys_json(&self) -> Result<String, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        let keys: Vec<String> = match obj {
            CorePdfObject::Dict(dict) => {
                dict.iter().map(|(k, _)| k.to_text().into_owned()).collect()
            }
            CorePdfObject::Stream(stream) => stream
                .dict
                .iter()
                .map(|(k, _)| k.to_text().into_owned())
                .collect(),
            _ => Vec::new(),
        };
        serde_json::to_string(&keys).map_err(|e| to_js_error(e.into()))
    }

    /// Looks up dictionary entry `key` (or stream dictionary entry `key`).
    pub fn get(&self, key: &str) -> Result<Self, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        let val = match &obj {
            CorePdfObject::Dict(d) => d.get(key).cloned(),
            CorePdfObject::Stream(s) => s.dict.get(key).cloned(),
            _ => None,
        }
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
        let val_to_store = match value.effective_ref() {
            Some(r) => CorePdfObject::Reference(r),
            None => value.current_object(),
        };
        let mut current = self.resolved().map_err(to_js_error)?;
        match &mut current {
            CorePdfObject::Dict(dict) => Arc::make_mut(dict).set(key, val_to_store),
            CorePdfObject::Stream(stream) => Arc::make_mut(stream).dict.set(key, val_to_store),
            _ => {
                return Err(to_js_error(WasmError::InvalidArgument(
                    "PDFObject is not a dictionary or stream".into(),
                )));
            }
        }
        *self.object.lock().expect("pdf object lock poisoned") = current.clone();
        self.persist(current, "update PDF dictionary")
            .map_err(to_js_error)
    }

    /// Sets array element at `index` to `value` (extending with `null` if `index == len`).
    #[wasm_bindgen(js_name = putIndex)]
    pub fn put_index(&self, index: usize, value: &Self) -> Result<(), JsError> {
        let val_to_store = match value.effective_ref() {
            Some(r) => CorePdfObject::Reference(r),
            None => value.current_object(),
        };
        let mut current = self.resolved().map_err(to_js_error)?;
        let CorePdfObject::Array(items) = &mut current else {
            return Err(to_js_error(WasmError::InvalidArgument(
                "PDFObject is not an array".into(),
            )));
        };
        let vec = Arc::make_mut(items);
        if index < vec.len() {
            vec[index] = val_to_store;
        } else if index == vec.len() {
            vec.push(val_to_store);
        } else {
            return Err(to_js_error(WasmError::InvalidArgument(format!(
                "array index {index} out of bounds (len={})",
                vec.len()
            ))));
        }
        *self.object.lock().expect("pdf object lock poisoned") = current.clone();
        self.persist(current, "update PDF array item")
            .map_err(to_js_error)
    }

    /// Pushes `value` onto an array `PDFObject`.
    pub fn push(&self, value: &Self) -> Result<(), JsError> {
        let val_to_store = match value.effective_ref() {
            Some(r) => CorePdfObject::Reference(r),
            None => value.current_object(),
        };
        let mut current = self.resolved().map_err(to_js_error)?;
        match &mut current {
            CorePdfObject::Array(items) => Arc::make_mut(items).push(val_to_store),
            _ => {
                return Err(to_js_error(WasmError::InvalidArgument(
                    "PDFObject is not an array".into(),
                )));
            }
        }
        *self.object.lock().expect("pdf object lock poisoned") = current.clone();
        self.persist(current, "push PDF array item")
            .map_err(to_js_error)
    }

    /// Inserts `value` at `index` in an array `PDFObject`.
    #[wasm_bindgen(js_name = insertIndex)]
    pub fn insert_index(&self, index: usize, value: &Self) -> Result<(), JsError> {
        let val_to_store = match value.effective_ref() {
            Some(r) => CorePdfObject::Reference(r),
            None => value.current_object(),
        };
        let mut current = self.resolved().map_err(to_js_error)?;
        let CorePdfObject::Array(items) = &mut current else {
            return Err(to_js_error(WasmError::InvalidArgument(
                "PDFObject is not an array".into(),
            )));
        };
        let vec = Arc::make_mut(items);
        let pos = index.min(vec.len());
        vec.insert(pos, val_to_store);
        *self.object.lock().expect("pdf object lock poisoned") = current.clone();
        self.persist(current, "insert PDF array item")
            .map_err(to_js_error)
    }

    /// Deletes dictionary entry `key`.
    #[wasm_bindgen(js_name = deleteKey)]
    pub fn delete_key(&self, key: &str) -> Result<(), JsError> {
        let mut current = self.resolved().map_err(to_js_error)?;
        match &mut current {
            CorePdfObject::Dict(dict) => {
                Arc::make_mut(dict).remove(key);
            }
            CorePdfObject::Stream(stream) => {
                Arc::make_mut(stream).dict.remove(key);
            }
            _ => {
                return Err(to_js_error(WasmError::InvalidArgument(
                    "PDFObject is not a dictionary or stream".into(),
                )));
            }
        }
        *self.object.lock().expect("pdf object lock poisoned") = current.clone();
        self.persist(current, "delete PDF dictionary key")
            .map_err(to_js_error)
    }

    /// Deletes array element at `index`.
    #[wasm_bindgen(js_name = deleteIndex)]
    pub fn delete_index(&self, index: usize) -> Result<(), JsError> {
        let mut current = self.resolved().map_err(to_js_error)?;
        let CorePdfObject::Array(items) = &mut current else {
            return Err(to_js_error(WasmError::InvalidArgument(
                "PDFObject is not an array".into(),
            )));
        };
        let vec = Arc::make_mut(items);
        if index >= vec.len() {
            return Err(to_js_error(WasmError::InvalidArgument(format!(
                "array index {index} out of bounds"
            ))));
        }
        vec.remove(index);
        *self.object.lock().expect("pdf object lock poisoned") = current.clone();
        self.persist(current, "delete PDF array item")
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

    /// Replaces stream payload bytes (`raw == false` clears `/Filter` and stores decoded bytes;
    /// `raw == true` preserves dictionary `/Filter` entries).
    #[wasm_bindgen(js_name = writeStream)]
    pub fn write_stream(&self, data: &[u8], raw: bool) -> Result<(), JsError> {
        let current = self.resolved().map_err(to_js_error)?;
        let mut dict = match current {
            CorePdfObject::Stream(s) => s.dict.clone(),
            CorePdfObject::Dict(d) => (*d).clone(),
            _ => {
                return Err(to_js_error(WasmError::InvalidArgument(
                    "PDFObject must be a stream or dictionary to writeStream".into(),
                )));
            }
        };
        if !raw {
            dict.remove("Filter");
            dict.remove("DecodeParms");
        }
        dict.set("Length", CorePdfObject::Int(data.len() as i64));
        let updated = CorePdfObject::from(Stream::new(dict, data.to_vec()));
        *self.object.lock().expect("pdf object lock poisoned") = updated.clone();
        self.persist(updated, "write PDF stream")
            .map_err(to_js_error)
    }

    /// Formats this PDF object into standard PDF syntax (`tight == true` omits extra spacing).
    pub fn print(&self, tight: bool) -> Result<String, JsError> {
        let obj = self.resolved().map_err(to_js_error)?;
        Ok(format_pdf_syntax(&obj, tight))
    }
}

fn format_pdf_syntax(obj: &CorePdfObject, tight: bool) -> String {
    let sep = if tight { "" } else { " " };
    match obj {
        CorePdfObject::Null => "null".to_owned(),
        CorePdfObject::Bool(b) => b.to_string(),
        CorePdfObject::Int(i) => i.to_string(),
        CorePdfObject::Real(r) => r.value().to_string(),
        CorePdfObject::Name(n) => format!("/{}", n.to_text()),
        CorePdfObject::String(s) => {
            let text = s.to_text();
            let escaped = text
                .replace('\\', "\\\\")
                .replace('(', "\\(")
                .replace(')', "\\)");
            format!("({escaped})")
        }
        CorePdfObject::Reference(r) => format!("{} {} R", r.number, r.generation),
        CorePdfObject::Array(items) => {
            let inner: Vec<String> = items
                .iter()
                .map(|it| format_pdf_syntax(it, tight))
                .collect();
            format!("[{}]", inner.join(" "))
        }
        CorePdfObject::Dict(dict) => {
            let mut parts = Vec::with_capacity(dict.len());
            for (k, v) in dict.iter() {
                parts.push(format!(
                    "/{}{}{}",
                    k.to_text(),
                    sep,
                    format_pdf_syntax(v, tight)
                ));
            }
            format!("<<{sep}{}{sep}>>", parts.join(" "))
        }
        CorePdfObject::Stream(stream) => {
            let dict_str = format_pdf_syntax(&CorePdfObject::from(stream.dict.clone()), tight);
            format!("{dict_str} stream ... endstream")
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

    pub(crate) fn effective_ref(&self) -> Option<ObjRef> {
        self.obj_ref
            .or_else(|| self.current_object().as_reference())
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
        if let (Some(st), Some(id)) = (&self.state, self.effective_ref()) {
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

/// Cross-document object deduplication map for grafting pages and objects between PDFs.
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

    /// Deep-copies `obj` from the source document into `dst`, deduplicating already-grafted objects.
    #[wasm_bindgen(js_name = graftObject)]
    pub fn graft_object(
        &mut self,
        dst: &PDFDocument,
        obj: &PDFObject,
    ) -> Result<PDFObject, JsError> {
        let dst_file = dst.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&dst_file);
        let copied = self.graft.object(&mut edit, &obj.current_object());
        let obj_ref = copied.as_reference();
        dst.commit(edit.commit(), "graft object")
            .map_err(to_js_error)?;
        Ok(PDFObject::new(
            Some(Arc::clone(&dst.state)),
            obj_ref,
            copied,
        ))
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
// PDFPage
// ---------------------------------------------------------------------------

/// PDF-specific page exposing page boxes, rotation, links, annotation & widget creation/mutation,
/// redaction, `OCR` layers, and low-level `PDFObject` access.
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

    /// Returns `[x0, y0, x1, y1]` for `box_name` (`"MediaBox"`, `"CropBox"`, `"BleedBox"`,
    /// `"TrimBox"`, `"ArtBox"`).
    #[wasm_bindgen(js_name = getPageBox)]
    pub fn get_page_box(&self, box_name: &str) -> Result<Vec<f32>, JsError> {
        let key = canonical_box_key(box_name).map_err(to_js_error)?;
        let file = self.pdf_file().map_err(to_js_error)?;
        let p = file
            .page(self.page.index())
            .map_err(|e| to_js_error(e.into()))?;
        let rect = match key {
            "MediaBox" => p.media_box(&file),
            "CropBox" => p.crop_box(&file),
            other => {
                if let Some(arr) = p
                    .attribute(other)
                    .map(|o| file.resolve(o))
                    .and_then(|o| o.as_array().map(<[_]>::to_vec))
                    && arr.len() >= 4
                {
                    let f = |i: usize| file.resolve(&arr[i]).as_f64().unwrap_or(0.0) as f32;
                    Rect::new(f(0), f(1), f(2), f(3))
                } else {
                    p.crop_box(&file)
                }
            }
        };
        Ok(rect_to_array(rect).to_vec())
    }

    /// Sets `box_name` (`"MediaBox"`, `"CropBox"`, `"BleedBox"`, `"TrimBox"`, `"ArtBox"`) on this
    /// page to `rect = [x0, y0, x1, y1]`.
    #[wasm_bindgen(js_name = setPageBox)]
    pub fn set_page_box(&mut self, box_name: &str, rect: &[f32]) -> Result<(), JsError> {
        let key = canonical_box_key(box_name).map_err(to_js_error)?;
        let r = rect_from_slice(rect);
        let file = self.pdf_file().map_err(to_js_error)?;
        let page_id = file
            .page(self.page.index())
            .map_err(|e| to_js_error(e.into()))?
            .id()
            .ok_or_else(|| {
                to_js_error(WasmError::InvalidArgument(
                    "page has no indirect object".into(),
                ))
            })?;
        let mut edit = Edit::new(&file);
        edit.update_dict(page_id, |d| d.set(key, rect_to_pdf_array(r)))
            .map_err(|e| to_js_error(e.into()))?;
        self.commit_and_reload(edit.commit(), "set page box")
            .map_err(to_js_error)
    }

    /// Returns clockwise page rotation in degrees (`0`, `90`, `180`, or `270`).
    #[wasm_bindgen(js_name = getRotation)]
    pub fn get_rotation(&self) -> Result<i32, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let p = file
            .page(self.page.index())
            .map_err(|e| to_js_error(e.into()))?;
        Ok(p.geometry(&file).rotation())
    }

    /// Sets clockwise page rotation in multiples of 90 degrees.
    #[wasm_bindgen(js_name = setRotation)]
    pub fn set_rotation(&mut self, degrees: i32) -> Result<(), JsError> {
        let norm = degrees.rem_euclid(360) / 90 * 90;
        let file = self.pdf_file().map_err(to_js_error)?;
        let page_id = file
            .page(self.page.index())
            .map_err(|e| to_js_error(e.into()))?
            .id()
            .ok_or_else(|| {
                to_js_error(WasmError::InvalidArgument(
                    "page has no indirect object".into(),
                ))
            })?;
        let mut edit = Edit::new(&file);
        edit.update_dict(page_id, |d| {
            d.set("Rotate", CorePdfObject::Int(i64::from(norm)))
        })
        .map_err(|e| to_js_error(e.into()))?;
        self.commit_and_reload(edit.commit(), "set page rotation")
            .map_err(to_js_error)
    }

    /// Returns the `[a, b, c, d, e, f]` transform from PDF user space to page space.
    #[wasm_bindgen(js_name = getTransform)]
    #[must_use]
    pub fn get_transform(&self) -> Vec<f32> {
        self.as_page().transform()
    }

    /// Returns the underlying page dictionary as a [`PDFObject`].
    #[wasm_bindgen(js_name = getObject)]
    pub fn get_object(&self) -> Result<PDFObject, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let p = file
            .page(self.page.index())
            .map_err(|e| to_js_error(e.into()))?;
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            p.id(),
            CorePdfObject::from(p.dict().clone()),
        ))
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

    /// Records this page into a [`DisplayList`].
    #[wasm_bindgen(js_name = toDisplayList)]
    pub fn to_display_list(&self, show_extras: bool) -> Result<DisplayList, JsError> {
        self.as_page().to_display_list(show_extras)
    }

    /// Extracts [`StructuredText`] from this page.
    #[wasm_bindgen(js_name = toStructuredText)]
    pub fn to_structured_text(&self, options: Option<String>) -> Result<StructuredText, JsError> {
        self.as_page().to_structured_text(options)
    }

    /// Runs this page into `device` with transform `[a, b, c, d, e, f]`.
    pub fn run(&self, device: &Device, matrix: &[f32], show_extras: bool) -> Result<(), JsError> {
        self.as_page().run(device, matrix, show_extras)
    }

    /// Returns the number of annotations on this page.
    #[wasm_bindgen(js_name = countAnnotations)]
    pub fn count_annotations(&self) -> Result<usize, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        Ok(annotations(&file, self.page.index())
            .map_err(|e| to_js_error(e.into()))?
            .len())
    }

    /// Returns the `index`-th annotation on this page.
    #[wasm_bindgen(js_name = getAnnotation)]
    pub fn get_annotation(&self, index: usize) -> Result<PDFAnnotation, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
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

    /// Creates a new interactive form widget on this page.
    #[wasm_bindgen(js_name = createWidget)]
    pub fn create_widget(
        &self,
        name: &str,
        field_type: &str,
        rect: &[f32],
    ) -> Result<PDFWidget, JsError> {
        PDFDocument::from_state(Arc::clone(&self.state)).create_widget(
            self.page.index(),
            name,
            field_type,
            rect,
        )
    }

    /// Returns the number of hyperlinks on this page.
    #[wasm_bindgen(js_name = countLinks)]
    pub fn count_links(&self) -> Result<usize, JsError> {
        Ok(self.build_links().map_err(to_js_error)?.len())
    }

    /// Returns the `index`-th [`Link`] on this page.
    #[wasm_bindgen(js_name = getLink)]
    pub fn get_link(&self, index: usize) -> Result<Link, JsError> {
        let mut links = self.build_links().map_err(to_js_error)?;
        if index >= links.len() {
            return Err(to_js_error(WasmError::InvalidArgument(format!(
                "link index {index} out of range"
            ))));
        }
        Ok(links.swap_remove(index))
    }

    /// Creates a new `/Link` annotation with page-space `bounds = [x0, y0, x1, y1]` and `uri`.
    #[wasm_bindgen(js_name = createLink)]
    pub fn create_link(&self, bounds: &[f32], uri: &str) -> Result<Link, JsError> {
        self.create_link_inner(rect_from_slice(bounds), uri)
            .map_err(to_js_error)
    }

    /// Deletes a `/Link` annotation from this page.
    #[wasm_bindgen(js_name = deleteLink)]
    pub fn delete_link(&self, link: &Link) -> Result<(), JsError> {
        let Some(id) = link.annot_ref() else {
            return Err(to_js_error(WasmError::InvalidArgument(
                "Link is not backed by an editable PDF annotation".into(),
            )));
        };
        let file = self.pdf_file().map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        delete_annotation(&mut edit, self.page.index(), id).map_err(|e| to_js_error(e.into()))?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "delete link")
            .map_err(to_js_error)
    }

    /// Permanently applies `/Redact` annotations on this page.
    #[wasm_bindgen(js_name = applyRedactions)]
    pub fn apply_redactions(&mut self, black_boxes: bool) -> Result<(), JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let to_page = file
            .page(self.page.index())
            .map_err(|e| to_js_error(e.into()))?
            .geometry(&file)
            .to_page();
        let list = annotations(&file, self.page.index()).map_err(|e| to_js_error(e.into()))?;
        let mut areas = Vec::new();
        let mut ids = Vec::new();
        for a in list {
            if a.kind() == Some(AnnotationKind::Redact) {
                let page_rect = to_page.transform_rect(a.rect());
                let mut area = RedactionArea::rect(self.page.index(), page_rect);
                if black_boxes {
                    let mut ov = RedactOverlay::black();
                    ov.text = a.overlay_text();
                    area = area.with_overlay(ov);
                }
                areas.push(area);
                if let Some(id) = a.id() {
                    ids.push(id);
                }
            }
        }
        if areas.is_empty() {
            return Ok(());
        }
        let loader = default_loader(&file);
        let (mut updated, _) = redact(
            &file,
            &loader,
            &areas,
            &RedactOptions::default(),
            &CancelToken::new(),
        )
        .map_err(|e| to_js_error(e.into()))?;
        if !ids.is_empty() {
            let mut edit = Edit::new(&updated);
            for id in ids {
                let _ = delete_annotation(&mut edit, self.page.index(), id);
            }
            updated = edit.commit();
        }
        self.commit_and_reload(updated, "apply page redactions")
            .map_err(to_js_error)
    }

    /// Permanently redacts flat `[x0, y0, x1, y1, ...]` page-space rectangles on this page.
    #[wasm_bindgen(js_name = redactRects)]
    pub fn redact_rects(
        &mut self,
        flat_rects: &[f32],
        overlay_text: Option<String>,
    ) -> Result<(), JsError> {
        PDFDocument::from_state(Arc::clone(&self.state))
            .redact_rects_inner(self.page.index(), flat_rects, overlay_text.as_deref())
            .map_err(to_js_error)?;
        self.reload_core_page().map_err(to_js_error)
    }

    /// Overlays an invisible searchable `OCR` text layer onto this page.
    #[wasm_bindgen(js_name = addOcrLayerJson)]
    pub fn add_ocr_layer_json(&mut self, words_json: &str) -> Result<(), JsError> {
        PDFDocument::from_state(Arc::clone(&self.state))
            .add_ocr_layer_json_inner(self.page.index(), words_json)
            .map_err(to_js_error)?;
        self.reload_core_page().map_err(to_js_error)
    }

    /// Regenerates appearances for annotations and widgets on this page.
    pub fn update(&mut self) -> Result<bool, JsError> {
        let file = self.pdf_file().map_err(to_js_error)?;
        let list = annotations(&file, self.page.index()).map_err(|e| to_js_error(e.into()))?;
        if list.is_empty() {
            return Ok(false);
        }
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        let mut updated_any = false;
        for a in list {
            if let Some(id) = a.id() {
                looks
                    .update(&mut edit, id)
                    .map_err(|e| to_js_error(e.into()))?;
                updated_any = true;
            }
        }
        if updated_any {
            looks.finish(&mut edit).map_err(|e| to_js_error(e.into()))?;
            self.commit_and_reload(edit.commit(), "update page annotations")
                .map_err(to_js_error)?;
        }
        Ok(updated_any)
    }
}

impl PDFPage {
    pub(crate) fn new(page: CorePage, state: Arc<Mutex<WasmDocState>>) -> Self {
        Self { page, state }
    }

    fn pdf_file(&self) -> WasmResult<PdfFile> {
        self.state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
    }

    fn reload_core_page(&mut self) -> WasmResult<()> {
        let idx = self.page.index();
        let doc = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        self.page = doc.page(idx)?;
        Ok(())
    }

    fn commit_and_reload(&mut self, updated: PdfFile, op_name: &str) -> WasmResult<()> {
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(updated, op_name)?;
        self.reload_core_page()
    }

    pub(crate) fn build_links(&self) -> WasmResult<Vec<Link>> {
        let file = self.pdf_file()?;
        let to_page = file.page(self.page.index())?.geometry(&file).to_page();
        let link_annots: Vec<(Option<ObjRef>, Rect)> = annotations(&file, self.page.index())?
            .into_iter()
            .filter(|a| a.kind() == Some(AnnotationKind::Link))
            .map(|a| (a.id(), to_page.transform_rect(a.rect())))
            .collect();

        let core_links = self.page.links()?;
        let mut out = Vec::with_capacity(core_links.len());
        for (i, cl) in core_links.iter().enumerate() {
            let bounds_rect = cl
                .areas
                .iter()
                .fold(Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
            let bounds = if bounds_rect.is_valid() {
                rect_to_array(bounds_rect)
            } else {
                [0.0; 4]
            };
            let matched_ref = link_annots
                .get(i)
                .and_then(|(id, r)| {
                    ((r.x0 - bounds[0]).abs() < 2.0 && (r.y0 - bounds[1]).abs() < 2.0)
                        .then_some(*id)
                        .flatten()
                })
                .or_else(|| {
                    link_annots.iter().find_map(|(id, r)| {
                        ((r.x0 - bounds[0]).abs() < 2.0 && (r.y0 - bounds[1]).abs() < 2.0)
                            .then_some(*id)
                            .flatten()
                    })
                });
            out.push(Link::from_parts(
                Some(Arc::clone(&self.state)),
                self.page.index(),
                matched_ref,
                bounds,
                LinkTargetDto::from_target(&cl.target),
            ));
        }
        Ok(out)
    }

    /// Pure-Rust link creation helper (`page_rect` is in page space: origin top-left, y down).
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if creating the `/Link` annotation fails.
    pub fn create_link_inner(&self, page_rect: Rect, uri: &str) -> WasmResult<Link> {
        let file = self.pdf_file()?;
        let pdf_rect = file
            .page(self.page.index())?
            .geometry(&file)
            .to_pdf()
            .transform_rect(page_rect);
        let (action, dest, is_ext) = build_link_action_or_dest(&file, uri);
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        let mut builder =
            AnnotationEdit::create(&mut edit, self.page.index(), AnnotationKind::Link, pdf_rect)?;
        builder.set_border(&Border::solid(0.0));
        if let Some(a) = action {
            builder.set_entry("A", Some(a));
        }
        if let Some(d) = dest {
            builder.set_entry("Dest", Some(d));
        }
        let id = builder.finish(&mut looks)?;
        looks.finish(&mut edit)?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "create link")?;
        let target = if !is_ext
            && let Some(rest) = uri.trim().strip_prefix("#page=")
            && let Ok(p1) = rest.parse::<usize>()
        {
            LinkTargetDto {
                kind: "internal",
                uri: Some(uri.to_owned()),
                page: Some(p1.saturating_sub(1)),
                view: Some("fit"),
                x: None,
                y: None,
                zoom: None,
                area: None,
            }
        } else {
            LinkTargetDto {
                kind: "uri",
                uri: Some(uri.to_owned()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            }
        };
        Ok(Link::from_parts(
            Some(Arc::clone(&self.state)),
            self.page.index(),
            Some(id),
            rect_to_array(page_rect),
            target,
        ))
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
        let file = self.pdf_file()?;
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        let id = if kind == AnnotationKind::Widget {
            let unique_name = format!("Field_{}", edit.file().object_ids().len() + 1);
            FormEdit::new(&mut edit).create_field(
                self.page.index(),
                &unique_name,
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

// ---------------------------------------------------------------------------
// PDFAnnotation
// ---------------------------------------------------------------------------

/// Interactive PDF 2.0 annotation handle supporting all 28 annotation subtypes, rich styling,
/// geometry, popups, attachments, links, stamps, appearance regeneration, and rendering.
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
    /// Returns compact annotation metadata as JSON (`subtype`, `rect`, `contents`, `flags`,
    /// `opacity`, `color`, `interior_color`, `is_widget`, `field_name`, `field_type`,
    /// `field_value`, `is_signed`).
    #[wasm_bindgen(js_name = infoJson)]
    pub fn info_json(&self) -> Result<String, JsError> {
        self.info_json_inner().map_err(to_js_error)
    }

    /// Returns full PDF 2.0 annotation properties as JSON (all flags, dates, borders, line
    /// details, callout, vertices, quads, ink strokes, popup, default appearance, filespec,
    /// overlay, appearance state, and link details).
    #[wasm_bindgen(js_name = detailJson)]
    pub fn detail_json(&self) -> Result<String, JsError> {
        self.detail_json_inner().map_err(to_js_error)
    }

    /// Returns the underlying annotation dictionary as a [`PDFObject`].
    #[wasm_bindgen(js_name = getObject)]
    pub fn get_object(&mut self) -> Result<PDFObject, JsError> {
        let (file, annot) = self.load_annot().map_err(to_js_error)?;
        if let Some(id) = annot.id() {
            let obj = file.object(id);
            return Ok(PDFObject::new(Some(Arc::clone(&self.state)), Some(id), obj));
        }
        Ok(PDFObject::new(
            Some(Arc::clone(&self.state)),
            None,
            CorePdfObject::from(annot.dict().clone()),
        ))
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

    /// Sets `XHTML` rich text contents (`/RC` and plain `/Contents`) on this annotation.
    #[wasm_bindgen(js_name = setRichContents)]
    pub fn set_rich_contents(&mut self, xhtml: &str) -> Result<(), JsError> {
        self.mutate_with("set rich contents", |ae, _| {
            let rich = RichText::parse(xhtml, &RichStyle::default());
            ae.set_rich_text(&rich);
            Ok(())
        })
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

    /// Sets blend mode name (e.g., `"Normal"`, `"Multiply"`, `"Screen"`), or clears when `None`.
    #[wasm_bindgen(js_name = setBlendMode)]
    pub fn set_blend_mode(&mut self, mode: Option<String>) -> Result<(), JsError> {
        let parsed = match mode.as_deref().filter(|s| !s.is_empty()) {
            Some(name) => Some(BlendMode::from_name(name).ok_or_else(|| {
                to_js_error(WasmError::InvalidArgument(format!(
                    "unknown blend mode: {name}"
                )))
            })?),
            None => None,
        };
        self.mutate_with("set blend mode", |ae, _| {
            ae.set_blend_mode(parsed);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets stroke/main color components (0, 1, 3, or 4 floats).
    #[wasm_bindgen(js_name = setColor)]
    pub fn set_color(&mut self, color: &[f32]) -> Result<(), JsError> {
        self.update_inner(None, None, None, None, Some(color), None)
            .map_err(to_js_error)
    }

    /// Clears the stroke/main color (`/C`).
    #[wasm_bindgen(js_name = clearColor)]
    pub fn clear_color(&mut self) -> Result<(), JsError> {
        self.mutate_with("clear color", |ae, _| {
            ae.set_color(None);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets interior fill color (`/IC`) components (0, 1, 3, or 4 floats).
    #[wasm_bindgen(js_name = setInteriorColor)]
    pub fn set_interior_color(&mut self, color: &[f32]) -> Result<(), JsError> {
        let parsed = if color.is_empty() {
            None
        } else {
            Color::from_components(color)
        };
        self.mutate_with("set interior color", |ae, _| {
            ae.set_interior_color(parsed);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Clears interior fill color (`/IC`).
    #[wasm_bindgen(js_name = clearInteriorColor)]
    pub fn clear_interior_color(&mut self) -> Result<(), JsError> {
        self.mutate_with("clear interior color", |ae, _| {
            ae.set_interior_color(None);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets border width in points.
    #[wasm_bindgen(js_name = setBorderWidth)]
    pub fn set_border_width(&mut self, width: f32) -> Result<(), JsError> {
        self.update_inner(None, None, None, None, None, Some(width))
            .map_err(to_js_error)
    }

    /// Sets full border properties (`width`, `style`: `"Solid"`/`"S"`, `"Dashed"`/`"D"`,
    /// `"Beveled"`/`"B"`, `"Inset"`/`"I"`, `"Underline"`/`"U"`, `dashes`, and `cloudy_intensity`).
    #[wasm_bindgen(js_name = setBorderFull)]
    pub fn set_border_full(
        &mut self,
        width: f32,
        style: &str,
        dashes: &[f32],
        cloudy_intensity: f32,
    ) -> Result<(), JsError> {
        let bs = match style.trim().to_ascii_lowercase().as_str() {
            "d" | "dashed" => BorderStyle::Dashed,
            "b" | "beveled" => BorderStyle::Beveled,
            "i" | "inset" => BorderStyle::Inset,
            "u" | "underline" => BorderStyle::Underline,
            _ => BorderStyle::Solid,
        };
        let effect = if cloudy_intensity > 0.0 {
            BorderEffect::Cloudy(cloudy_intensity)
        } else {
            BorderEffect::None
        };
        let border = Border {
            width: width.max(0.0),
            style: bs,
            dash: dashes.to_vec(),
            effect,
        };
        self.mutate_with("set border", |ae, _| {
            ae.set_border(&border);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets author / title (`/T`).
    #[wasm_bindgen(js_name = setAuthor)]
    pub fn set_author(&mut self, author: &str) -> Result<(), JsError> {
        self.mutate_with("set author", |ae, _| {
            ae.set_author(author);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets subject (`/Subj`).
    #[wasm_bindgen(js_name = setSubject)]
    pub fn set_subject(&mut self, subject: &str) -> Result<(), JsError> {
        self.mutate_with("set subject", |ae, _| {
            ae.set_subject(subject);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets unique page-scoped annotation name (`/NM`).
    #[wasm_bindgen(js_name = setName)]
    pub fn set_name(&mut self, name: &str) -> Result<(), JsError> {
        self.mutate_with("set annotation name", |ae, _| {
            ae.set_name(name);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets annotation intent (`/IT`), such as `"FreeTextCallout"` or `"LineArrow"`.
    #[wasm_bindgen(js_name = setIntent)]
    pub fn set_intent(&mut self, intent: Option<String>) -> Result<(), JsError> {
        self.mutate_with("set intent", |ae, _| {
            ae.set_intent(intent.as_deref().filter(|s| !s.is_empty()));
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets `BCP 47` language tag (`/Lang`), such as `"en-US"`.
    #[wasm_bindgen(js_name = setLanguage)]
    pub fn set_language(&mut self, lang: &str) -> Result<(), JsError> {
        self.mutate_with("set language", |ae, _| {
            ae.set_language(lang);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets modification date (`/M`) from a PDF date string (`D:YYYYMMDDHHmmSS...`).
    #[wasm_bindgen(js_name = setModificationDate)]
    pub fn set_modification_date(&mut self, date_str: &str) -> Result<(), JsError> {
        self.mutate_with("set modification date", |ae, _| {
            if let Some(parsed) = PdfDate::parse(date_str) {
                ae.set_modified(&parsed);
            } else {
                ae.set_entry(
                    "M",
                    (!date_str.is_empty())
                        .then(|| CorePdfObject::String(PdfString::from_text(date_str))),
                );
            }
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets creation date (`/CreationDate`) from a PDF date string (`D:YYYYMMDDHHmmSS...`).
    #[wasm_bindgen(js_name = setCreationDate)]
    pub fn set_creation_date(&mut self, date_str: &str) -> Result<(), JsError> {
        self.mutate_with("set creation date", |ae, _| {
            if let Some(parsed) = PdfDate::parse(date_str) {
                ae.set_created(&parsed);
            } else {
                ae.set_entry(
                    "CreationDate",
                    (!date_str.is_empty())
                        .then(|| CorePdfObject::String(PdfString::from_text(date_str))),
                );
            }
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets line start and end points `(x0, y0)` to `(x1, y1)`.
    #[wasm_bindgen(js_name = setLine)]
    pub fn set_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) -> Result<(), JsError> {
        self.mutate_with("set line", |ae, _| {
            ae.set_line(Point::new(x0, y0), Point::new(x1, y1));
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets line ending styles (`"None"`, `"Square"`, `"Circle"`, `"Diamond"`, `"OpenArrow"`,
    /// `"ClosedArrow"`, `"Butt"`, `"ROpenArrow"`, `"RClosedArrow"`, `"Slash"`).
    #[wasm_bindgen(js_name = setLineEndings)]
    pub fn set_line_endings(&mut self, start: &str, end: &str) -> Result<(), JsError> {
        let s = LineEnding::from_name(start).unwrap_or(LineEnding::None);
        let e = LineEnding::from_name(end).unwrap_or(LineEnding::None);
        self.mutate_with("set line endings", |ae, _| {
            ae.set_line_endings(s, e);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets line leader and caption geometry.
    #[wasm_bindgen(js_name = setLineDetails)]
    #[expect(
        clippy::too_many_arguments,
        reason = "matches WASM PDFAnnotation.setLineDetails JS bridge"
    )]
    pub fn set_line_details(
        &mut self,
        leader: f32,
        leader_extension: f32,
        leader_offset: f32,
        caption_pos: Option<String>,
        caption_dx: f32,
        caption_dy: f32,
    ) -> Result<(), JsError> {
        let caption = match caption_pos
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("top") => Some(CaptionPosition::Top),
            Some("inline") => Some(CaptionPosition::Inline),
            _ => None,
        };
        let details = LineDetails {
            leader,
            leader_extension,
            leader_offset,
            caption,
            caption_offset: (caption_dx, caption_dy),
        };
        self.mutate_with("set line details", |ae, _| {
            ae.set_line_details(&details);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets free-text callout points (`[x0, y0, x1, y1]` or `[x0, y0, x1, y1, x2, y2]`).
    #[wasm_bindgen(js_name = setCallout)]
    pub fn set_callout(&mut self, flat_points: &[f32]) -> Result<(), JsError> {
        let pts: Vec<Point> = flat_points
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[x, y]| Point::new(x, y))
            .collect();
        self.mutate_with("set callout", |ae, _| {
            ae.set_callout(&pts);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets polygon or polyline vertices from flat `[x0, y0, x1, y1, ...]`.
    #[wasm_bindgen(js_name = setVertices)]
    pub fn set_vertices(&mut self, flat_points: &[f32]) -> Result<(), JsError> {
        let pts: Vec<Point> = flat_points
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[x, y]| Point::new(x, y))
            .collect();
        self.mutate_with("set vertices", |ae, _| {
            ae.set_vertices(&pts);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets text-markup/link/redaction `QuadPoints` from flat 8-float quads `[ulx, uly, ..., lry]`.
    #[wasm_bindgen(js_name = setQuadPoints)]
    pub fn set_quad_points(&mut self, flat_quads: &[f32]) -> Result<(), JsError> {
        let quads: Vec<Quad> = flat_quads
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&q| Quad {
                ul: Point::new(q[0], q[1]),
                ur: Point::new(q[2], q[3]),
                ll: Point::new(q[4], q[5]),
                lr: Point::new(q[6], q[7]),
            })
            .collect();
        self.mutate_with("set quad points", |ae, _| {
            ae.set_quads(&quads);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets ink strokes from JSON `[[[x, y], ...], ...]`.
    #[wasm_bindgen(js_name = setInkListJson)]
    pub fn set_ink_list_json(&mut self, strokes_json: &str) -> Result<(), JsError> {
        let raw: Vec<Vec<[f32; 2]>> =
            serde_json::from_str(strokes_json).map_err(|e| to_js_error(e.into()))?;
        let strokes: Vec<Vec<Point>> = raw
            .into_iter()
            .map(|stroke| stroke.into_iter().map(|[x, y]| Point::new(x, y)).collect())
            .collect();
        self.mutate_with("set ink list", |ae, _| {
            ae.set_ink(&strokes);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets icon or standard stamp name (`/Name`).
    #[wasm_bindgen(js_name = setIcon)]
    pub fn set_icon(&mut self, icon: &str) -> Result<(), JsError> {
        self.mutate_with("set icon", |ae, _| {
            ae.set_icon(icon);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets whether a note or popup annotation starts open (`/Open`).
    #[wasm_bindgen(js_name = setOpen)]
    pub fn set_open(&mut self, is_open: bool) -> Result<(), JsError> {
        let state = if is_open {
            PopupState::Open
        } else {
            PopupState::Closed
        };
        self.mutate_with("set open", |ae, _| {
            ae.set_open(state);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Attaches or updates a `/Popup` window annotation on this annotation and returns it.
    #[wasm_bindgen(js_name = setPopup)]
    pub fn set_popup(&mut self, rect: &[f32], is_open: bool) -> Result<Self, JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let id = self.ensure_id(&mut edit).map_err(to_js_error)?;
        let popup_id = set_popup(
            &mut edit,
            id,
            rect_from_slice(rect),
            if is_open {
                PopupState::Open
            } else {
                PopupState::Closed
            },
        )
        .map_err(|e| to_js_error(e.into()))?;
        let updated = edit.commit();
        let list = annotations(&updated, self.page_index).map_err(|e| to_js_error(e.into()))?;
        let idx = list
            .iter()
            .position(|a| a.id() == Some(popup_id))
            .unwrap_or(0);
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(updated, "set popup")
            .map_err(to_js_error)?;
        Ok(Self::new(
            Arc::clone(&self.state),
            self.page_index,
            idx,
            Some(popup_id),
        ))
    }

    /// Returns the attached `/Popup` annotation if present.
    #[wasm_bindgen(js_name = getPopup)]
    pub fn get_popup(&self) -> Result<Option<Self>, JsError> {
        let (file, annot) = self.load_annot().map_err(to_js_error)?;
        let Some(popup_id) = annot.popup() else {
            return Ok(None);
        };
        let popup = Annotation::find(&file, popup_id).map_err(|e| to_js_error(e.into()))?;
        Ok(Some(Self::new(
            Arc::clone(&self.state),
            popup.page(),
            popup.index(),
            popup.id(),
        )))
    }

    /// Sets text alignment quadding (`0`=Left, `1`=Center, `2`=Right).
    #[wasm_bindgen(js_name = setQuadding)]
    pub fn set_quadding(&mut self, quadding: i32) -> Result<(), JsError> {
        let align = match quadding {
            1 => TextAlign::Center,
            2 => TextAlign::Right,
            _ => TextAlign::Left,
        };
        self.mutate_with("set quadding", |ae, _| {
            ae.set_align(align);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets default appearance (`/DA`) font, size, and color components.
    #[wasm_bindgen(js_name = setDefaultAppearance)]
    pub fn set_default_appearance(
        &mut self,
        font: &str,
        size: f32,
        color: &[f32],
    ) -> Result<(), JsError> {
        let da = DefaultAppearance {
            font: if font.is_empty() {
                "Helv".to_owned()
            } else {
                font.to_owned()
            },
            size: size.max(0.0),
            color: Color::from_components(color).unwrap_or(Color::BLACK),
        };
        self.mutate_with("set default appearance", |ae, _| {
            ae.set_default_appearance(&da);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets default `CSS` style string (`/DS`) for free-text annotations.
    #[wasm_bindgen(js_name = setDefaultStyle)]
    pub fn set_default_style(&mut self, css: &str) -> Result<(), JsError> {
        self.mutate_with("set default style", |ae, _| {
            ae.set_entry(
                "DS",
                (!css.is_empty()).then(|| CorePdfObject::String(PdfString::from_text(css))),
            );
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets an external `/URI` action on a `/Link` annotation.
    #[wasm_bindgen(js_name = setLinkURI)]
    pub fn set_link_uri(&mut self, uri: &str) -> Result<(), JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let (action, dest, _) = build_link_action_or_dest(&file, uri);
        self.mutate_with("set link URI", |ae, _| {
            ae.set_entry("A", action);
            ae.set_entry("Dest", dest);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets an internal page destination (`/Dest`) on a `/Link` annotation.
    #[wasm_bindgen(js_name = setLinkPage)]
    pub fn set_link_page(&mut self, page: usize, x: f32, y: f32, zoom: f32) -> Result<(), JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let target_id = file
            .page(page)
            .map_err(|e| to_js_error(e.into()))?
            .id()
            .ok_or_else(|| {
                to_js_error(WasmError::InvalidArgument(
                    "destination page has no indirect object".into(),
                ))
            })?;
        let dest = CorePdfObject::from(vec![
            CorePdfObject::Reference(target_id),
            CorePdfObject::name("XYZ"),
            CorePdfObject::from(f64::from(x)),
            CorePdfObject::from(f64::from(y)),
            CorePdfObject::from(f64::from(zoom)),
        ]);
        self.mutate_with("set link destination", |ae, _| {
            ae.set_entry("A", None);
            ae.set_entry("Dest", Some(dest));
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Returns a [`Link`] view if this annotation is a `/Link` annotation.
    #[wasm_bindgen(js_name = getLink)]
    pub fn get_link(&self) -> Result<Option<Link>, JsError> {
        let (file, annot) = self.load_annot().map_err(to_js_error)?;
        if annot.kind() != Some(AnnotationKind::Link) {
            return Ok(None);
        }
        let page_rect = if let Ok(p) = file.page(self.page_index) {
            p.geometry(&file).to_page().transform_rect(annot.rect())
        } else {
            annot.rect()
        };
        let action = file.get(annot.dict(), "A");
        let uri = action
            .as_dict()
            .and_then(|a| file.get(a, "URI").as_string().map(|s| s.to_text()));
        let target = if let Some(u) = uri {
            LinkTargetDto {
                kind: "uri",
                uri: Some(u),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            }
        } else {
            LinkTargetDto {
                kind: "internal",
                uri: Some(format!("#page={}", self.page_index + 1)),
                page: Some(self.page_index),
                view: Some("fit"),
                x: None,
                y: None,
                zoom: None,
                area: None,
            }
        };
        Ok(Some(Link::from_parts(
            Some(Arc::clone(&self.state)),
            self.page_index,
            annot.id(),
            rect_to_array(page_rect),
            target,
        )))
    }

    /// Embeds a file attachment (`/FS`) on a `/FileAttachment` annotation.
    #[wasm_bindgen(js_name = setFilespec)]
    pub fn set_filespec(
        &mut self,
        filename: &str,
        data: &[u8],
        mime_type: Option<String>,
        description: Option<String>,
    ) -> Result<(), JsError> {
        let mut spec = FileSpec::default();
        spec.name = filename.to_owned();
        spec.mime_type = mime_type;
        spec.description = description;
        self.mutate_with("set filespec", |ae, _| {
            ae.set_attachment(&spec, data);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Extracts the raw bytes of an attached file (`/FS`) from this annotation.
    #[wasm_bindgen(js_name = extractFilespec)]
    pub fn extract_filespec(&self) -> Result<Vec<u8>, JsError> {
        let (file, annot) = self.load_annot().map_err(to_js_error)?;
        let spec = annot.attachment().ok_or_else(|| {
            to_js_error(WasmError::InvalidArgument(
                "annotation has no attached FileSpec".into(),
            ))
        })?;
        let data = spec.data(&file).ok_or_else(|| {
            to_js_error(WasmError::InvalidArgument(
                "attached FileSpec has no embedded stream".into(),
            ))
        })?;
        Ok(data.data)
    }

    /// Sets `/OverlayText` and `/Repeat` on a `/Redact` annotation.
    #[wasm_bindgen(js_name = setOverlay)]
    pub fn set_overlay(&mut self, text: Option<String>, repeat: bool) -> Result<(), JsError> {
        let fill = if repeat {
            OverlayFill::Repeated
        } else {
            OverlayFill::Once
        };
        self.mutate_with("set redaction overlay", |ae, _| {
            ae.set_overlay(text.as_deref().filter(|s| !s.is_empty()), fill);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Embeds an encoded raster image (`PNG`, `JPEG`, `PNM`, `WebP`, etc.) as the visual appearance
    /// of a `/Stamp` or `/Watermark` annotation.
    #[wasm_bindgen(js_name = setStampImage)]
    pub fn set_stamp_image(&mut self, image_bytes: &[u8]) -> Result<(), JsError> {
        let stamp = StampContent::Image(image_bytes.to_vec());
        self.mutate_with("set stamp image", |ae, looks| {
            ae.set_stamp(&stamp, looks)?;
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets counterclockwise rotation in degrees (`/Rotate`) on free-text or stamp annotations.
    #[wasm_bindgen(js_name = setRotation)]
    pub fn set_rotation(&mut self, degrees: f32) -> Result<(), JsError> {
        self.mutate_with("set annotation rotation", |ae, _| {
            ae.set_rotation(degrees);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets or clears the current appearance state name (`/AS`), such as `"Yes"` or `"Off"`.
    #[wasm_bindgen(js_name = setAppearanceState)]
    pub fn set_appearance_state(&mut self, state_name: Option<String>) -> Result<(), JsError> {
        self.mutate_with("set appearance state", |ae, _| {
            ae.set_entry(
                "AS",
                state_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(CorePdfObject::name),
            );
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Reads an appearance stream `PDFObject` from `/AP` (`kind`: `"N"`, `"R"`, or `"D"`).
    #[wasm_bindgen(js_name = getAppearance)]
    pub fn get_appearance(
        &self,
        kind: &str,
        state_name: Option<String>,
    ) -> Result<PDFObject, JsError> {
        let (file, annot) = self.load_annot().map_err(to_js_error)?;
        let ap = file.get(annot.dict(), "AP");
        let k = if kind.trim().is_empty() {
            "N"
        } else {
            kind.trim()
        };
        let entry = ap
            .as_dict()
            .and_then(|d| d.get(k).cloned())
            .unwrap_or(CorePdfObject::Null);
        let resolved_entry = file.resolve(&entry);
        if let Some(st) = state_name.as_deref().filter(|s| !s.is_empty())
            && let Some(sub) = resolved_entry.as_dict()
        {
            let val = sub.get(st).cloned().unwrap_or(CorePdfObject::Null);
            let r = val.as_reference();
            return Ok(PDFObject::new(Some(Arc::clone(&self.state)), r, val));
        }
        let r = entry.as_reference();
        Ok(PDFObject::new(Some(Arc::clone(&self.state)), r, entry))
    }

    /// Assigns an indirect form `XObject` [`PDFObject`] as the normal appearance (`/AP /N`).
    #[wasm_bindgen(js_name = setAppearance)]
    pub fn set_appearance(&mut self, form_xobject: &PDFObject) -> Result<(), JsError> {
        let form_ref = form_xobject.effective_ref().ok_or_else(|| {
            to_js_error(WasmError::InvalidArgument(
                "appearance form XObject must be an indirect PDFObject".into(),
            ))
        })?;
        self.mutate_with("set appearance", |ae, _| {
            ae.set_appearance(form_ref);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Removes `/AP` and `/AS` from this annotation.
    #[wasm_bindgen(js_name = clearAppearance)]
    pub fn clear_appearance(&mut self) -> Result<(), JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let id = self.ensure_id(&mut edit).map_err(to_js_error)?;
        edit.update_dict(id, |d| {
            d.remove("AP");
            d.remove("AS");
        })
        .map_err(|e| to_js_error(e.into()))?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "clear appearance")
            .map_err(to_js_error)
    }

    /// Transforms this annotation's rectangle (and all attached line/callout/vertex/quad/ink points)
    /// by affine matrix `[a, b, c, d, e, f]`.
    pub fn transform(&mut self, matrix: &[f32]) -> Result<(), JsError> {
        let m = matrix_from_slice(matrix);
        let (_, annot) = self.load_annot().map_err(to_js_error)?;
        let new_rect = m.transform_rect(annot.rect());
        self.update_inner(None, Some(new_rect), None, None, None, None)
            .map_err(to_js_error)
    }

    /// Reads the `JavaScript` trigger script stored under `/AA /<event_key> /JS`, if present.
    #[wasm_bindgen(js_name = getEventScript)]
    pub fn get_event_script(&self, event_key: &str) -> Result<Option<String>, JsError> {
        let (file, annot) = self.load_annot().map_err(to_js_error)?;
        let aa = file.get(annot.dict(), "AA");
        let Some(aa_dict) = aa.as_dict() else {
            return Ok(None);
        };
        let act = file.get(aa_dict, event_key);
        let Some(act_dict) = act.as_dict() else {
            return Ok(None);
        };
        let js_obj = file.get(act_dict, "JS");
        if let Some(s) = js_obj.as_string() {
            return Ok(Some(s.to_text()));
        }
        if let Some(stream) = js_obj.as_stream() {
            let bytes = file.stream_bytes(stream).data;
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        Ok(None)
    }

    /// Sets or removes a `JavaScript` trigger action under `/AA /<event_key>`.
    #[wasm_bindgen(js_name = setEventScript)]
    pub fn set_event_script(
        &mut self,
        event_key: &str,
        script: Option<String>,
    ) -> Result<(), JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let id = self.ensure_id(&mut edit).map_err(to_js_error)?;
        let existing_aa = file
            .object(id)
            .as_dict()
            .map(|d| file.get(d, "AA"))
            .and_then(|o| o.as_dict().cloned())
            .unwrap_or_default();
        let mut aa = existing_aa;
        match script.as_deref().filter(|s| !s.is_empty()) {
            Some(code) => {
                let mut act = Dict::new();
                act.set("Type", CorePdfObject::name("Action"));
                act.set("S", CorePdfObject::name("JavaScript"));
                act.set("JS", CorePdfObject::String(PdfString::from_text(code)));
                aa.set(event_key, act);
            }
            None => {
                aa.remove(event_key);
            }
        }
        edit.update_dict(id, |d| {
            if aa.is_empty() {
                d.remove("AA");
            } else {
                d.set("AA", aa);
            }
        })
        .map_err(|e| to_js_error(e.into()))?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "set event script")
            .map_err(to_js_error)
    }

    /// Permanently applies this single `/Redact` annotation to its page and deletes the annotation.
    #[wasm_bindgen(js_name = applyRedaction)]
    pub fn apply_redaction(&mut self, black_boxes: bool) -> Result<(), JsError> {
        let (file, annot) = self.load_annot().map_err(to_js_error)?;
        let to_page = file
            .page(self.page_index)
            .map_err(|e| to_js_error(e.into()))?
            .geometry(&file)
            .to_page();
        let page_rect = to_page.transform_rect(annot.rect());
        let mut area = RedactionArea::rect(self.page_index, page_rect);
        if black_boxes {
            let mut ov = RedactOverlay::black();
            ov.text = annot.overlay_text();
            area = area.with_overlay(ov);
        }
        let loader = default_loader(&file);
        let (mut updated, _) = redact(
            &file,
            &loader,
            &[area],
            &RedactOptions::default(),
            &CancelToken::new(),
        )
        .map_err(|e| to_js_error(e.into()))?;
        if let Some(id) = annot.id() {
            let mut edit = Edit::new(&updated);
            let _ = delete_annotation(&mut edit, self.page_index, id);
            updated = edit.commit();
        }
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(updated, "apply redaction")
            .map_err(to_js_error)
    }

    /// Regenerates this annotation's normal appearance stream (`/AP /N`) and commits any font
    /// resources.
    pub fn update(&mut self) -> Result<bool, JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let id = self.ensure_id(&mut edit).map_err(to_js_error)?;
        let mut looks = default_appearances();
        looks
            .update(&mut edit, id)
            .map_err(|e| to_js_error(e.into()))?;
        looks.finish(&mut edit).map_err(|e| to_js_error(e.into()))?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "update annotation appearance")
            .map_err(to_js_error)?;
        Ok(true)
    }

    /// Records this annotation's appearance into a standalone [`DisplayList`].
    #[wasm_bindgen(js_name = toDisplayList)]
    pub fn to_display_list(&self) -> Result<DisplayList, JsError> {
        self.to_display_list_inner().map_err(to_js_error)
    }

    /// Renders this annotation's appearance into a standalone [`Pixmap`].
    #[wasm_bindgen(js_name = toPixmap)]
    pub fn to_pixmap(
        &self,
        matrix: &[f32],
        color_space: &ColorSpace,
        alpha: bool,
    ) -> Result<Pixmap, JsError> {
        let list = self.to_display_list()?;
        list.to_pixmap(matrix, color_space, alpha)
    }

    /// Replays this annotation's appearance into `device` with affine `matrix`.
    pub fn run(&self, device: &Device, matrix: &[f32]) -> Result<(), JsError> {
        let list = self.to_display_list_inner().map_err(to_js_error)?;
        replay_list_to_device(&list.arc(), device, matrix_from_slice(matrix)).map_err(to_js_error)
    }

    /// Creates a reply note annotation attached to this annotation and returns it.
    #[wasm_bindgen(js_name = addReply)]
    pub fn add_reply(&mut self, contents: &str, author: Option<String>) -> Result<Self, JsError> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let target_id = self.ensure_id(&mut edit).map_err(to_js_error)?;
        let mut looks = default_appearances();
        let mut reply = AnnotationEdit::reply(&mut edit, target_id, contents)
            .map_err(|e| to_js_error(e.into()))?;
        if let Some(auth) = author.as_deref().filter(|s| !s.is_empty()) {
            reply.set_author(auth);
        }
        let reply_id = reply
            .finish(&mut looks)
            .map_err(|e| to_js_error(e.into()))?;
        looks.finish(&mut edit).map_err(|e| to_js_error(e.into()))?;
        let updated = edit.commit();
        let list = annotations(&updated, self.page_index).map_err(|e| to_js_error(e.into()))?;
        let idx = list
            .iter()
            .position(|a| a.id() == Some(reply_id))
            .unwrap_or(0);
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(updated, "add reply")
            .map_err(to_js_error)?;
        Ok(Self::new(
            Arc::clone(&self.state),
            self.page_index,
            idx,
            Some(reply_id),
        ))
    }

    /// Lists 0-based page annotation indices of direct replies to this annotation as JSON `[idx, ...]`.
    #[wasm_bindgen(js_name = getReplyIndicesJson)]
    pub fn reply_indices_json(&self) -> Result<String, JsError> {
        let (_, annot) = self.load_annot().map_err(to_js_error)?;
        let replies = annot.replies().map_err(|e| to_js_error(e.into()))?;
        let indices: Vec<usize> = replies.into_iter().map(|r| r.index()).collect();
        serde_json::to_string(&indices).map_err(|e| to_js_error(e.into()))
    }

    /// Adds a review state (`"Accepted"`, `"Rejected"`, `"Cancelled"`, `"Completed"`, `"None"`,
    /// `"Marked"`, `"Unmarked"`) by `author`.
    #[wasm_bindgen(js_name = addReview)]
    pub fn add_review(&mut self, author: &str, state_name: &str) -> Result<(), JsError> {
        let state = ReviewState::from_name(state_name).ok_or_else(|| {
            to_js_error(WasmError::InvalidArgument(format!(
                "unknown review state: {state_name}"
            )))
        })?;
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()
            .map_err(to_js_error)?;
        let mut edit = Edit::new(&file);
        let target_id = self.ensure_id(&mut edit).map_err(to_js_error)?;
        let mut looks = default_appearances();
        let review = AnnotationEdit::review(&mut edit, target_id, author, state)
            .map_err(|e| to_js_error(e.into()))?;
        review
            .finish(&mut looks)
            .map_err(|e| to_js_error(e.into()))?;
        looks.finish(&mut edit).map_err(|e| to_js_error(e.into()))?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "add review")
            .map_err(to_js_error)
    }

    /// Lists latest reviewer states in `model` (`"Review"` or `"Marked"`) as JSON
    /// `[{author, state, modified}]`.
    #[wasm_bindgen(js_name = getReviewsJson)]
    pub fn reviews_json(&self, model: &str) -> Result<String, JsError> {
        #[derive(Serialize)]
        struct ReviewDto {
            author: String,
            state: &'static str,
            modified: Option<String>,
        }
        let (_, annot) = self.load_annot().map_err(to_js_error)?;
        let m = if model.trim().is_empty() {
            "Review"
        } else {
            model.trim()
        };
        let reviews = annot.reviews(m).map_err(|e| to_js_error(e.into()))?;
        let dtos: Vec<ReviewDto> = reviews
            .into_iter()
            .map(|r| ReviewDto {
                author: r.author,
                state: r.state.name(),
                modified: r.modified.map(|d| d.to_string()),
            })
            .collect();
        serde_json::to_string(&dtos).map_err(|e| to_js_error(e.into()))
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

    fn mutate_with(
        &mut self,
        op_name: &str,
        f: impl FnOnce(&mut AnnotationEdit<'_>, &mut Appearances) -> WasmResult<()>,
    ) -> WasmResult<()> {
        let file = self
            .state
            .lock()
            .expect("document lock poisoned")
            .pdf_file()?;
        let mut edit = Edit::new(&file);
        let id = self.ensure_id(&mut edit)?;
        let mut looks = default_appearances();
        {
            let mut ae = AnnotationEdit::new(&mut edit, id)?;
            f(&mut ae, &mut looks)?;
            ae.finish(&mut looks)?;
        }
        looks.finish(&mut edit)?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), op_name)
    }

    /// Pure-Rust annotation display-list builder.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if rendering the page annotations fails.
    pub fn to_display_list_inner(&self) -> WasmResult<DisplayList> {
        let (file, annot) = self.load_annot()?;
        let mut only_edit = Edit::new(&file);
        let target_id = match annot.id() {
            Some(id) => id,
            None => make_editable(&mut only_edit, self.page_index, self.annot_index)?,
        };
        if let Ok(p) = only_edit.file().page(self.page_index)
            && let Some(pid) = p.id()
        {
            let _ = only_edit.update_dict(pid, |d| {
                d.set("Annots", vec![CorePdfObject::Reference(target_id)]);
            });
        }
        let isolated_file = only_edit.commit();
        let temp_doc = CoreDocument::from_pdf_file(isolated_file, &OpenOptions::default());
        let page = temp_doc.page(self.page_index)?;
        let mut opts = DisplayOptions::default();
        opts.parts = PageParts::Annotations;
        Ok(DisplayList::from_arc(page.display_list_with(&opts)?))
    }

    /// Pure-Rust compact annotation info serializer.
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
            let found = annot.id().and_then(|id| {
                form.find_by_widget(id)
                    .map(|(f, _)| f)
                    .or_else(|| form.find_by_id(id))
            });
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

    /// Pure-Rust full PDF 2.0 annotation detail serializer.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if loading or serialization fails.
    pub fn detail_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct FullAnnotDto {
            page_index: usize,
            annot_index: usize,
            subtype: String,
            rect: [f32; 4],
            inner_rect: [f32; 4],
            contents: String,
            rich_contents: Option<String>,
            author: Option<String>,
            subject: Option<String>,
            name: Option<String>,
            intent: Option<String>,
            language: Option<String>,
            created: Option<String>,
            modified: Option<String>,
            flags: u32,
            opacity: f32,
            blend_mode: Option<String>,
            color: Vec<f32>,
            interior_color: Vec<f32>,
            border_width: f32,
            border_style: &'static str,
            border_dash: Vec<f32>,
            border_effect: &'static str,
            border_intensity: f32,
            line: Option<[f32; 4]>,
            line_endings: [&'static str; 2],
            leader: f32,
            leader_extension: f32,
            leader_offset: f32,
            has_caption: bool,
            caption_position: &'static str,
            caption_offset: [f32; 2],
            callout: Vec<[f32; 2]>,
            vertices: Vec<[f32; 2]>,
            quads: Vec<[f32; 8]>,
            ink_list: Vec<Vec<[f32; 2]>>,
            icon: Option<String>,
            is_open: bool,
            has_popup: bool,
            quadding: i32,
            da_font: String,
            da_size: f32,
            da_color: Vec<f32>,
            default_style: Option<String>,
            rotation: f32,
            overlay_text: Option<String>,
            overlay_repeat: bool,
            has_appearance: bool,
            appearance_state: Option<String>,
            has_filespec: bool,
            filespec_name: Option<String>,
            filespec_mime: Option<String>,
            filespec_description: Option<String>,
        }
        let (file, annot) = self.load_annot()?;
        let border = annot.border();
        let (border_effect, border_intensity) = match border.effect {
            BorderEffect::None => ("None", 0.0),
            BorderEffect::Cloudy(i) => ("Cloudy", i),
        };
        let (le_start, le_end) = annot.line_endings();
        let ld = annot.line_details();
        let (has_caption, caption_position) = match ld.caption {
            Some(CaptionPosition::Top) => (true, "Top"),
            Some(CaptionPosition::Inline) => (true, "Inline"),
            None => (false, "Inline"),
        };
        let quadding = match annot.align() {
            TextAlign::Left | TextAlign::Justify => 0,
            TextAlign::Center => 1,
            TextAlign::Right => 2,
        };
        let da = annot.default_appearance();
        let ds = file
            .get(annot.dict(), "DS")
            .as_string()
            .map(PdfString::to_text);
        let fspec = annot.attachment();
        Ok(serde_json::to_string(&FullAnnotDto {
            page_index: annot.page(),
            annot_index: annot.index(),
            subtype: annot.subtype().to_text().into_owned(),
            rect: rect_to_array(annot.rect()),
            inner_rect: rect_to_array(annot.inner_rect()),
            contents: annot.contents(),
            rich_contents: annot.rich_contents(),
            author: annot.author(),
            subject: annot.subject(),
            name: annot.name(),
            intent: annot.intent(),
            language: annot.language(),
            created: annot.created().map(|d| d.to_string()),
            modified: annot.modified().map(|d| d.to_string()),
            flags: annot.flags().bits(),
            opacity: annot.opacity(),
            blend_mode: annot.blend_mode().map(|m| m.name().to_owned()),
            color: annot
                .color()
                .map(|c| c.components().to_vec())
                .unwrap_or_default(),
            interior_color: annot
                .interior_color()
                .map(|c| c.components().to_vec())
                .unwrap_or_default(),
            border_width: border.width,
            border_style: border.style.name(),
            border_dash: border.dash,
            border_effect,
            border_intensity,
            line: annot.line().map(|(a, b)| [a.x, a.y, b.x, b.y]),
            line_endings: [le_start.name(), le_end.name()],
            leader: ld.leader,
            leader_extension: ld.leader_extension,
            leader_offset: ld.leader_offset,
            has_caption,
            caption_position,
            caption_offset: [ld.caption_offset.0, ld.caption_offset.1],
            callout: annot.callout().into_iter().map(|p| [p.x, p.y]).collect(),
            vertices: annot.vertices().into_iter().map(|p| [p.x, p.y]).collect(),
            quads: annot.quads().into_iter().map(quad_to_array).collect(),
            ink_list: annot
                .ink()
                .into_iter()
                .map(|s| s.into_iter().map(|p| [p.x, p.y]).collect())
                .collect(),
            icon: annot.icon(),
            is_open: annot.is_open(),
            has_popup: annot.popup().is_some(),
            quadding,
            da_font: da.font,
            da_size: da.size,
            da_color: da.color.components().to_vec(),
            default_style: ds,
            rotation: annot.rotation(),
            overlay_text: annot.overlay_text(),
            overlay_repeat: annot.repeats_overlay(),
            has_appearance: annot.has_appearance(),
            appearance_state: annot.appearance_state(),
            has_filespec: fspec.is_some(),
            filespec_name: fspec.as_ref().map(|f| f.name.clone()),
            filespec_mime: fspec.as_ref().and_then(|f| f.mime_type.clone()),
            filespec_description: fspec.as_ref().and_then(|f| f.description.clone()),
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
        self.mutate_with("update annotation", |ae, _| {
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
            Ok(())
        })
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

// ---------------------------------------------------------------------------
// PDFWidget
// ---------------------------------------------------------------------------

/// Interactive `AcroForm` field widget supporting text, choice, button, and digital signature
/// operations.
#[wasm_bindgen]
#[derive(Clone)]
pub struct PDFWidget {
    annot: PDFAnnotation,
}

#[wasm_bindgen]
impl PDFWidget {
    /// Returns compact widget/annotation properties as JSON.
    #[wasm_bindgen(js_name = infoJson)]
    pub fn info_json(&self) -> Result<String, JsError> {
        self.annot.info_json()
    }

    /// Returns detailed `AcroForm` field properties as JSON (`field_name`, `label`, `field_type`,
    /// `field_flags`, `value`, `choices`, `default_value`, `max_len`, `is_read_only`,
    /// `is_required`, `is_comb`, `is_multiline`, `is_password`, `is_checked`, `is_signed`,
    /// `options`).
    #[wasm_bindgen(js_name = widgetDetailJson)]
    pub fn widget_detail_json(&self) -> Result<String, JsError> {
        self.widget_detail_json_inner().map_err(to_js_error)
    }

    /// Returns this widget as a [`PDFAnnotation`].
    #[wasm_bindgen(js_name = asAnnotation)]
    #[must_use]
    pub fn as_annotation(&self) -> PDFAnnotation {
        self.annot.clone()
    }

    /// Returns the underlying widget/field dictionary as a [`PDFObject`].
    #[wasm_bindgen(js_name = getObject)]
    pub fn get_object(&mut self) -> Result<PDFObject, JsError> {
        self.annot.get_object()
    }

    /// Sets the text/choice/button value of this form field and regenerates its appearance.
    #[wasm_bindgen(js_name = setValue)]
    pub fn set_value(&mut self, value: &str) -> Result<(), JsError> {
        self.set_value_inner(value).map_err(to_js_error)
    }

    /// Sets the text value of a text or editable combo field.
    #[wasm_bindgen(js_name = setTextValue)]
    pub fn set_text_value(&mut self, value: &str) -> Result<(), JsError> {
        self.set_value_inner(value).map_err(to_js_error)
    }

    /// Sets single or multiple selected choice values from a JSON string array `["A", "B"]` (or
    /// plain string).
    #[wasm_bindgen(js_name = setChoiceValueJson)]
    pub fn set_choice_value_json(&mut self, values_json: &str) -> Result<(), JsError> {
        self.set_choice_value_inner(values_json)
            .map_err(to_js_error)
    }

    /// Toggles a checkbox or radio button widget.
    pub fn toggle(&mut self) -> Result<bool, JsError> {
        self.toggle_inner().map_err(to_js_error)
    }

    /// Sets raw `AcroForm` field flag bits (`/Ff`).
    #[wasm_bindgen(js_name = setFieldFlags)]
    pub fn set_field_flags(&mut self, flags: u32) -> Result<(), JsError> {
        self.mutate_field("set field flags", |fe, _| {
            fe.set_flags(FieldFlags::from_bits(flags));
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets or clears the `READ_ONLY` field flag.
    #[wasm_bindgen(js_name = setReadOnly)]
    pub fn set_read_only(&mut self, read_only: bool) -> Result<(), JsError> {
        let current = self.load_field().map_err(to_js_error)?.1.flags();
        let next = if read_only {
            current.with(FieldFlags::READ_ONLY)
        } else {
            current.without(FieldFlags::READ_ONLY)
        };
        self.set_field_flags(next.bits())
    }

    /// Sets the user-facing alternate field label / tooltip (`/TU`).
    #[wasm_bindgen(js_name = setLabel)]
    pub fn set_label(&mut self, label: &str) -> Result<(), JsError> {
        self.mutate_field("set field label", |fe, _| {
            fe.set_alternate_name(label);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets maximum character length (`/MaxLen`) on a text field (`<= 0` clears `/MaxLen`).
    #[wasm_bindgen(js_name = setMaxLen)]
    pub fn set_max_len(&mut self, max_len: i32) -> Result<(), JsError> {
        let limit = (max_len > 0).then_some(max_len as usize);
        self.mutate_field("set field maxLen", |fe, _| {
            fe.set_max_len(limit);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Sets combo/list-box options from JSON `[{"value":"US","label":"United States"}, ...]` or
    /// `["Alpha", "Beta"]`.
    #[wasm_bindgen(js_name = setOptionsJson)]
    pub fn set_options_json(&mut self, options_json: &str) -> Result<(), JsError> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OptIn {
            Plain(String),
            Pair {
                #[serde(alias = "export")]
                value: String,
                label: String,
            },
        }
        let parsed: Vec<OptIn> =
            serde_json::from_str(options_json).map_err(|e| to_js_error(e.into()))?;
        let opts: Vec<ChoiceOption> = parsed
            .into_iter()
            .map(|o| match o {
                OptIn::Plain(s) => ChoiceOption::new(s),
                OptIn::Pair { value, label } => ChoiceOption::with_export(value, label),
            })
            .collect();
        self.mutate_field("set field options", |fe, _| {
            fe.set_options(&opts);
            Ok(())
        })
        .map_err(to_js_error)
    }

    /// Signs this signature widget using a `PKCS#12` / `PFX` bundle unlocked with `password`.
    #[wasm_bindgen(js_name = signPkcs12)]
    pub fn sign_pkcs12(
        &self,
        pkcs12: &[u8],
        password: &str,
        reason: Option<String>,
        location: Option<String>,
    ) -> Result<(), JsError> {
        let (_, field) = self.load_field().map_err(to_js_error)?;
        let pdf = PDFDocument::from_state(Arc::clone(&self.annot.state));
        pdf.sign_pkcs12_inner(
            pkcs12,
            password,
            Some(field.full_name()),
            reason.as_deref(),
            location.as_deref(),
        )
        .map_err(to_js_error)
    }

    /// Clears the digital signature stored on this signature field.
    #[wasm_bindgen(js_name = clearSignature)]
    pub fn clear_signature(&self) -> Result<(), JsError> {
        let (_, field) = self.load_field().map_err(to_js_error)?;
        let pdf = PDFDocument::from_state(Arc::clone(&self.annot.state));
        pdf.clear_signatures_inner(Some(field.full_name()))
            .map_err(to_js_error)
    }

    /// Verifies the digital signature on this widget and returns JSON
    /// `{is_signed, is_valid, digest_matches, signature_valid, certificate_trusted, has_later_changes, signer_name, reason, location}`.
    #[wasm_bindgen(js_name = verifyJson)]
    pub fn verify_json(&self) -> Result<String, JsError> {
        self.verify_json_inner().map_err(to_js_error)
    }

    /// Computes text-widget line & character layout boxes as JSON `{rect, lines:[{rect, text, chars:[{c, rect}]}]}`.
    #[wasm_bindgen(js_name = layoutTextWidgetJson)]
    pub fn layout_text_widget_json(&self) -> Result<String, JsError> {
        self.layout_text_widget_json_inner().map_err(to_js_error)
    }

    /// Regenerates this widget's visual appearance stream.
    pub fn update(&mut self) -> Result<bool, JsError> {
        self.annot.update()
    }
}

impl PDFWidget {
    fn load_field(&self) -> WasmResult<(PdfFile, rupdf_pdf::interactive::Field)> {
        let (file, annot) = self.annot.load_annot()?;
        let form = Form::new(&file);
        let id = annot
            .id()
            .ok_or(rupdf_pdf::interactive::InteractiveError::NotAField)?;
        let field = form
            .find_by_widget(id)
            .map(|(f, _)| f)
            .or_else(|| form.find_by_id(id))
            .ok_or(rupdf_pdf::interactive::InteractiveError::NotAField)?;
        Ok((file, field))
    }

    fn mutate_field(
        &mut self,
        op_name: &str,
        f: impl FnOnce(&mut FieldEdit<'_>, &mut Appearances) -> WasmResult<()>,
    ) -> WasmResult<()> {
        let (file, field) = self.load_field()?;
        let field_id = field
            .id()
            .ok_or(rupdf_pdf::interactive::InteractiveError::NotAField)?;
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        {
            let mut fe = FieldEdit::new(&mut edit, field_id)?;
            f(&mut fe, &mut looks)?;
            fe.finish(&mut looks)?;
        }
        looks.finish(&mut edit)?;
        self.annot
            .state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), op_name)
    }

    /// Pure-Rust detailed widget info serializer.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if the annotation is not a valid form field.
    pub fn widget_detail_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct OptDto {
            value: String,
            label: String,
        }
        #[derive(Serialize)]
        struct WidgetDetailDto {
            field_name: String,
            partial_name: String,
            label: Option<String>,
            field_type: Option<&'static str>,
            field_flags: u32,
            value: String,
            choices: Vec<String>,
            default_value: String,
            max_len: Option<usize>,
            is_read_only: bool,
            is_required: bool,
            is_comb: bool,
            is_multiline: bool,
            is_password: bool,
            is_checked: bool,
            is_signed: bool,
            options: Vec<OptDto>,
        }
        let (_, field) = self.load_field()?;
        let choices = match field.value() {
            FieldValue::Choices(list) => list,
            FieldValue::Text(s) | FieldValue::Button(s) if !s.is_empty() => vec![s],
            _ => Vec::new(),
        };
        Ok(serde_json::to_string(&WidgetDetailDto {
            field_name: field.full_name().to_owned(),
            partial_name: field.partial_name().to_owned(),
            label: field.alternate_name(),
            field_type: field.kind().map(FieldKind::js_name),
            field_flags: field.flags().bits(),
            value: field.value().to_plain_string(),
            choices,
            default_value: field.default_value().to_plain_string(),
            max_len: field.max_len(),
            is_read_only: field.is_read_only(),
            is_required: field.is_required(),
            is_comb: field.is_comb(),
            is_multiline: field.is_multiline(),
            is_password: field.is_password(),
            is_checked: field.is_checked(),
            is_signed: field.is_signed(),
            options: field
                .options()
                .into_iter()
                .map(|o| OptDto {
                    value: o.export,
                    label: o.label,
                })
                .collect(),
        })?)
    }

    /// Pure-Rust widget value setter.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if read-only or invalid value.
    pub fn set_value_inner(&mut self, value: &str) -> WasmResult<()> {
        let (file, field) = self.load_field()?;
        let field_id = field
            .id()
            .ok_or(rupdf_pdf::interactive::InteractiveError::NotAField)?;
        let fv = match field.kind() {
            Some(FieldKind::CheckBox | FieldKind::RadioGroup) => {
                FieldValue::Button(value.to_owned())
            }
            _ => FieldValue::Text(value.to_owned()),
        };
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        FormEdit::new(&mut edit).set_value(
            field_id,
            &fv,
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

    /// Pure-Rust choice value setter accepting a JSON array of strings or a single string.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if read-only or option is invalid.
    pub fn set_choice_value_inner(&mut self, values_json: &str) -> WasmResult<()> {
        let (file, field) = self.load_field()?;
        let field_id = field
            .id()
            .ok_or(rupdf_pdf::interactive::InteractiveError::NotAField)?;
        let fv = if let Ok(list) = serde_json::from_str::<Vec<String>>(values_json) {
            if list.len() == 1 && field.kind() == Some(FieldKind::ComboBox) {
                FieldValue::Text(list.into_iter().next().unwrap_or_default())
            } else {
                FieldValue::Choices(list)
            }
        } else {
            FieldValue::Text(values_json.to_owned())
        };
        let mut edit = Edit::new(&file);
        let mut looks = default_appearances();
        FormEdit::new(&mut edit).set_value(
            field_id,
            &fv,
            WritePolicy::EnforceReadOnly,
            &mut looks,
        )?;
        looks.finish(&mut edit)?;
        self.annot
            .state
            .lock()
            .expect("document lock poisoned")
            .commit_pdf(edit.commit(), "set choice value")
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
        let mut looks = default_appearances();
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

    /// Pure-Rust per-field digital signature verification helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if signature verification fails.
    pub fn verify_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct WidgetVerifyDto {
            is_signed: bool,
            is_valid: bool,
            digest_matches: bool,
            signature_valid: bool,
            certificate_trusted: bool,
            has_later_changes: bool,
            signer_name: Option<String>,
            reason: Option<String>,
            location: Option<String>,
        }
        let (file, field) = self.load_field()?;
        if !field.is_signed() {
            return Ok(serde_json::to_string(&WidgetVerifyDto {
                is_signed: false,
                is_valid: false,
                digest_matches: false,
                signature_valid: false,
                certificate_trusted: false,
                has_later_changes: false,
                signer_name: None,
                reason: None,
                location: None,
            })?);
        }
        let reports = verify(&file, &VerifyOptions::default())?;
        let found = reports
            .into_iter()
            .find(|r| r.field_name == field.full_name());
        if let Some(rep) = found {
            let sig_valid = rep.signature_check == SignatureCheck::Valid;
            let cert_ok = rep.chain.as_ref().is_some_and(|c| c.problems.is_empty());
            Ok(serde_json::to_string(&WidgetVerifyDto {
                is_signed: true,
                is_valid: rep.digest_matches && sig_valid,
                digest_matches: rep.digest_matches,
                signature_valid: sig_valid,
                certificate_trusted: cert_ok,
                has_later_changes: rep.later_changes.has_changes,
                signer_name: rep.signer_name,
                reason: rep.reason,
                location: rep.location,
            })?)
        } else {
            Ok(serde_json::to_string(&WidgetVerifyDto {
                is_signed: false,
                is_valid: false,
                digest_matches: false,
                signature_valid: false,
                certificate_trusted: false,
                has_later_changes: false,
                signer_name: None,
                reason: None,
                location: None,
            })?)
        }
    }

    /// Pure-Rust text widget layout JSON helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if the annotation is not a form field.
    pub fn layout_text_widget_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct CharBoxDto {
            ch: String,
            index: usize,
            rect: [f32; 4],
        }
        #[derive(Serialize)]
        struct LineBoxDto {
            index: usize,
            text: String,
            rect: [f32; 4],
            chars: Vec<CharBoxDto>,
        }
        #[derive(Serialize)]
        struct LayoutDto {
            rect: [f32; 4],
            lines: Vec<LineBoxDto>,
        }
        let (file, field) = self.load_field()?;
        let (_, annot) = self.annot.load_annot()?;
        let page_rect = if let Ok(p) = file.page(self.annot.page_index) {
            p.geometry(&file).to_page().transform_rect(annot.rect())
        } else {
            annot.rect()
        };
        let border_w = annot.border().width.max(1.0);
        let inner = page_rect.inset(border_w + 1.0, border_w + 1.0);
        let box_rect = if inner.is_empty() { page_rect } else { inner };
        let value = field.value().to_plain_string();
        let da_size = annot.default_appearance().size;
        let font_size = if da_size > 0.0 {
            da_size
        } else {
            (box_rect.height() * 0.7).clamp(6.0, 14.0)
        };
        let line_h = (font_size * 1.2).max(1.0);
        let raw_lines: Vec<&str> = if value.is_empty() {
            Vec::new()
        } else if field.is_multiline() {
            value.split('\n').collect()
        } else {
            vec![value.as_str()]
        };
        let mut lines = Vec::with_capacity(raw_lines.len());
        let mut char_offset = 0usize;
        for (line_idx, line_str) in raw_lines.into_iter().enumerate() {
            let y0 = (box_rect.y0 + (line_idx as f32) * line_h).min(box_rect.y1);
            let y1 = (y0 + line_h).min(box_rect.y1);
            let count = line_str.chars().count().max(1);
            let adv = if field.is_comb() {
                box_rect.width() / (field.max_len().unwrap_or(count).max(1) as f32)
            } else {
                (font_size * 0.55).min(box_rect.width() / (count as f32))
            };
            let mut chars = Vec::new();
            let mut x = box_rect.x0;
            for ch in line_str.chars() {
                let nx = (x + adv).min(box_rect.x1);
                chars.push(CharBoxDto {
                    ch: ch.to_string(),
                    index: char_offset,
                    rect: [x, y0, nx, y1],
                });
                x = nx;
                char_offset += ch.len_utf8();
            }
            char_offset += 1;
            lines.push(LineBoxDto {
                index: line_idx,
                text: line_str.to_owned(),
                rect: [box_rect.x0, y0, x.max(box_rect.x0), y1],
                chars,
            });
        }
        Ok(serde_json::to_string(&LayoutDto {
            rect: rect_to_array(box_rect),
            lines,
        })?)
    }
}

// ---------------------------------------------------------------------------
// Story (HTML + CSS layout)
// ---------------------------------------------------------------------------

/// Reflowable `HTML` + `CSS` layout story for flowing rich markup across pages.
#[wasm_bindgen]
pub struct Story {
    inner: CoreStory,
}

#[wasm_bindgen]
impl Story {
    /// Creates an `HTML` `Story` with optional `user_css` and base font size `em` (points).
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

    /// Returns `true` when every slice of the story has been placed and advanced.
    #[wasm_bindgen(js_name = isFinished)]
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Restarts layout from the beginning of the story.
    pub fn reset(&mut self) {
        self.inner.restart();
    }

    /// Appends an `HTML` element with optional text and inline style to `<body>`.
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

    /// Pure-Rust `DOM` mutation helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Dom`] on `DOM` edit error.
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
        let detail = annot.detail_json_inner().expect("detail");
        assert!(detail.contains("\"subtype\":\"Text\""));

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
    fn link_fdf_bake_invoice_attachments_ocr_and_audit_work_on_host() {
        let pdf = PDFDocument::new();
        pdf.insert_page_inner(0, 612.0, 792.0, 0).expect("page 0");
        pdf.insert_page_inner(1, 612.0, 792.0, 0).expect("page 1");

        let page0 = pdf.load_page_inner(0).expect("load 0");
        let mut link = page0
            .create_link_inner(Rect::new(50.0, 50.0, 200.0, 80.0), "https://rupdf.dev")
            .expect("create link");
        assert!(link.is_external());
        assert_eq!(link.get_uri(), "https://rupdf.dev");
        link.set_uri_inner("#page=2").expect("update internal uri");
        assert!(!link.is_external());
        assert_eq!(link.resolve_page(), 1);

        let mut widget = pdf
            .create_widget_inner(
                0,
                "customer.name",
                "text",
                Rect::new(50.0, 100.0, 250.0, 130.0),
            )
            .expect("widget");
        widget.set_value_inner("Ada Lovelace").expect("set value");
        let layout_json = widget.layout_text_widget_json_inner().expect("layout");
        assert!(layout_json.contains("Ada Lovelace"));

        let fdf_bytes = pdf.export_fdf_inner().expect("export fdf");
        assert!(fdf_bytes.starts_with(b"%FDF-"));
        widget.set_value_inner("Changed").expect("change");
        pdf.import_fdf_inner(&fdf_bytes).expect("import fdf");
        assert!(
            widget
                .widget_detail_json_inner()
                .expect("detail")
                .contains("Ada Lovelace")
        );

        pdf.add_ocr_layer_json_inner(
            0,
            r#"[{"text":"SearchableWasm","rect":[60,200,180,220],"confidence":0.98}]"#,
        )
        .expect("ocr layer");
        let hits = pdf
            .as_document()
            .search_all_json_inner("SearchableWasm", true, false)
            .expect("search ocr");
        assert!(hits.contains("\"page\":0"));

        pdf.set_outline_json_inner(r#"[{"title":"Intro","page":0,"open":true}]"#)
            .expect("outline");
        pdf.set_collection_inner(Some("details"), None)
            .expect("collection");

        // Bake with InteractiveAppearances (PRO-08)
        pdf.bake_inner(true, true, &CancelToken::new())
            .expect("bake");
        let audit_rep = pdf.audit_json_inner(5).expect("audit");
        assert!(audit_rep.contains("\"total_objects\":"));

        pdf.move_page_inner(0, 1).expect("move page");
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
