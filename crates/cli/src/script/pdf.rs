//! Document and PDF object manipulation JS host classes:
//! `Document`, `Page`, `PDFDocument`, `PDFObject`, `PDFPage`, and `PDFGraftMap`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use rupdf::{
    Conformance, Document, OpenOptions, OutputFormat, PdfALevel, PdfUaLevel, RenderConfig, Sink,
    WriterOptions, create_writer, validate_pdf_detailed,
};
use rupdf_codec::image::encode::Jpeg2000Quality;
use rupdf_color::{ColorSpace, ColorSpaceKind, DefaultColorSpaces};
use rupdf_core::{CancelToken, Matrix, Rect};
use rupdf_display::{Layout, MetadataKey, OutlineItem, PageOptions, PageParts};
use rupdf_js::{Class, Runtime, Scope, ScriptError, Value};
use rupdf_ocr::{
    LanguageSpec, OcrEngineKind, OcrOptions, OcrOutputFormat, OcrWriteOptions, TemplateOcrEngine,
    ocr_document, write_ocr_output,
};
use rupdf_pdf::content::{LayerState, LayerVisibility, Layers, TargetColors, page_usage};
use rupdf_pdf::interactive::{
    AnnotationEdit, AnnotationKind, Appearances, FieldKind, Form, FormEdit, RefusingFormHost,
    ScriptConfig as FormScriptConfig, ScriptEngine, ScriptMode, annotations as list_annotations,
    delete_annotation, make_editable,
};
use rupdf_pdf::protect::{
    BakeOptions, Collection, CollectionView, DeduplicateOptions, EmbedInvoiceOptions,
    ExchangeScope, ExportOptions, HorizontalOrder, ImageClassSettings, ImageCompression,
    ImageRewriteOptions, ImageSubSettings, ImportOptions, InvoiceProfile, InvoiceStandard, PageBox,
    PosterOptions, RecolorOptions, RedactOptions, ResubsetOptions, SignOptions, SignatureLevel,
    TrimOptions, VerifyOptions, VerticalOrder, apply_redact_annotations, attach_file, audit, bake,
    clear_signature, deduplicate, embed_invoice, export_fdf, export_xfdf, import_fdf, import_xfdf,
    list_attachments, poster, read_collection, read_invoice, read_metadata, recolor, redact,
    remove_attachment, remove_collection, resubset_fonts, rewrite_images, set_collection,
    set_metadata, set_outline, sign_document, trim, verify,
};
use rupdf_pdf::resource::{Loader, LoaderOptions};
use rupdf_pdf::syntax::write::{
    Garbage, StreamMode, WriteMode, WriteOptions, write as write_pdf_file,
};
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, FileSpec, Graft, Name, ObjRef, Object as PdfObject,
    OpenOptions as PdfOpenOptions, PdfString, PdfVersion, Permissions, Stream,
};
use rupdf_render::{AlphaChannel, Background, Samples};
use rupdf_stext::{SearchHit, SearchOptions, Searcher, StextOptions, TextPage};

use crate::commands::draw::{CliOcrEngineRequest, build_ocr_engine};
use crate::pdf_fmt::{FormatStyle, format_object, object_to_json};
use crate::script::archive_ext::JsOutlineIterator;
use crate::script::draw::{
    JsDisplayList, JsFont, JsImage, JsPixmap, parse_stext_options, replay_list_to_js_device,
};
use crate::script::geometry::{JsBuffer, JsDefaultColorSpaces};
use crate::script::pdf_annot::{
    JsPdfAnnotation, JsPdfPkcs7Signer, JsPdfWidget, signature_report_to_js,
};
use crate::script::state::{
    SharedScriptState, arg, js_value_to_pdf_object, json_to_js_value, matrix_to_js_array,
    quad_to_js_array, rect_to_js_array, set_fn, val_to_bool, val_to_bytes, val_to_colorspace,
    val_to_f32, val_to_i32, val_to_matrix, val_to_rect, val_to_string, val_to_usize,
};
use crate::script::stext::{JsStructuredText, links_to_js, outline_items_to_js};

#[derive(Debug, Clone)]
enum JournalOpKind {
    Named(String),
    Implicit,
}

#[derive(Debug, Clone)]
pub(crate) struct DocJournal {
    steps: Vec<(String, PdfFile)>,
    position: usize,
    active_op: Option<JournalOpKind>,
}

impl DocJournal {
    fn new(initial: PdfFile) -> Self {
        Self {
            steps: vec![(String::new(), initial)],
            position: 0,
            active_op: None,
        }
    }

    fn can_undo(&self) -> bool {
        self.position > 0
    }

    fn can_redo(&self) -> bool {
        self.position + 1 < self.steps.len()
    }

    fn undo_name(&self) -> Option<&str> {
        (self.position > 0).then(|| self.steps[self.position].0.as_str())
    }

    fn redo_name(&self) -> Option<&str> {
        self.steps.get(self.position + 1).map(|(n, _)| n.as_str())
    }
}

/// Shared mutable PDF document state backing `PDFDocument`, `PDFObject`, `PDFPage`,
/// `PDFAnnotation`, `PDFWidget`, and `PDFGraftMap`.
#[derive(Debug)]
pub(crate) struct PdfDocState {
    pub(crate) edit: Edit,
    pub(crate) journal: Option<DocJournal>,
    pub(crate) unsaved_changes: bool,
    pub(crate) signed_verbatim: bool,
    pub(crate) layer_state: Option<LayerState>,
    pub(crate) editing_widgets: HashSet<ObjRef>,
    pub(crate) page_default_cs: HashMap<usize, DefaultColorSpaces>,
    pub(crate) file_state: SharedScriptState,
}

impl PdfDocState {
    pub(crate) fn new(file: PdfFile, file_state: SharedScriptState) -> SharedPdfDoc {
        Rc::new(RefCell::new(Self {
            edit: Edit::new(&file),
            journal: None,
            unsaved_changes: false,
            signed_verbatim: false,
            layer_state: None,
            editing_widgets: HashSet::new(),
            page_default_cs: HashMap::new(),
            file_state,
        }))
    }

    pub(crate) fn snapshot_doc(&self) -> Document {
        let file = self.edit.file().clone();
        let mut opts = OpenOptions::default();
        opts.limits = self.file_state.borrow().limits;
        Document::from_pdf_file(file, &opts)
    }

    pub(crate) fn replace_file(&mut self, file: PdfFile) {
        self.edit = Edit::new(&file);
        self.unsaved_changes = true;
        self.signed_verbatim = false;
    }

    pub(crate) fn replace_signed_file(&mut self, file: PdfFile) {
        self.edit = Edit::new(&file);
        self.unsaved_changes = true;
        self.signed_verbatim = true;
    }

    pub(crate) fn ensure_layers(&mut self) -> &mut LayerState {
        let file = self.edit.file().clone();
        self.layer_state
            .get_or_insert_with(|| LayerState::new(Arc::new(Layers::read(&file))))
    }

    pub(crate) fn sync_layers_to_catalog(&mut self) {
        let Some(ls) = self.layer_state.clone() else {
            return;
        };
        let mut on_refs = Vec::new();
        let mut off_refs = Vec::new();
        for layer in ls.layers().layers() {
            match ls.visibility(layer.id) {
                Some(LayerVisibility::Hidden) => off_refs.push(PdfObject::Reference(layer.id)),
                _ => on_refs.push(PdfObject::Reference(layer.id)),
            }
        }
        let snap = self.edit.file().clone();
        let root = snap.root();
        let mut ocprops = snap
            .get(&root, "OCProperties")
            .as_dict()
            .cloned()
            .unwrap_or_default();
        let mut d_dict = snap
            .get(&ocprops, "D")
            .as_dict()
            .cloned()
            .unwrap_or_default();
        d_dict.set("ON", on_refs);
        d_dict.set("OFF", off_refs);
        ocprops.set("D", d_dict);
        self.edit.update_root(|catalog| {
            catalog.set("OCProperties", ocprops);
        });
        self.unsaved_changes = true;
    }
}

/// Reference-counted handle to [`PdfDocState`].
pub(crate) type SharedPdfDoc = Rc<RefCell<PdfDocState>>;

/// Multi-format document exposed as `Document`.
#[derive(Debug, Clone)]
pub(crate) struct JsDocument {
    doc: Rc<RefCell<Document>>,
    state: SharedScriptState,
}

impl JsDocument {
    pub(crate) fn outline_items(&self) -> Vec<OutlineItem> {
        self.doc.borrow().outline()
    }

    pub(crate) fn run_search(
        &self,
        needles: &[&str],
        opts: &SearchOptions,
    ) -> Result<(Vec<SearchHit>, usize), ScriptError> {
        let doc = self.doc.borrow();
        let pc = doc.page_count();
        let hits = doc
            .search_all(needles.iter().copied(), opts)
            .map_err(|err| ScriptError::error(err.to_string()))?;
        Ok((hits, pc))
    }

    pub(crate) fn extract_page_text(&self, index: usize) -> Option<TextPage> {
        self.doc
            .borrow()
            .page(index)
            .ok()?
            .text(&StextOptions::default())
            .ok()
    }
}

/// Multi-format page exposed as `Page`.
#[derive(Debug, Clone)]
pub(crate) struct JsPage {
    doc: Rc<RefCell<Document>>,
    index: usize,
    state: SharedScriptState,
}

impl JsPage {
    pub(crate) fn extract_text_page(&self) -> Result<(TextPage, usize), ScriptError> {
        let page = self
            .doc
            .borrow()
            .page(self.index)
            .map_err(|err| ScriptError::error(err.to_string()))?;
        let tp = page
            .text(&StextOptions::default())
            .map_err(|err| ScriptError::error(err.to_string()))?;
        Ok((tp, self.index))
    }
}

/// Editable PDF document exposed as `PDFDocument`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfDocument(pub(crate) SharedPdfDoc);

/// Live or direct PDF object exposed as `PDFObject`.
#[derive(Debug, Clone)]
pub(crate) enum PdfObjectBacking {
    Indirect { doc: SharedPdfDoc, id: ObjRef },
    Trailer { doc: SharedPdfDoc },
    Direct(Rc<RefCell<PdfObject>>),
}

/// PDF object exposed as `PDFObject`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfObject(pub(crate) PdfObjectBacking);

impl JsPdfObject {
    pub(crate) fn direct(obj: PdfObject) -> Self {
        Self(PdfObjectBacking::Direct(Rc::new(RefCell::new(obj))))
    }

    pub(crate) fn indirect(doc: SharedPdfDoc, id: ObjRef) -> Self {
        Self(PdfObjectBacking::Indirect { doc, id })
    }

    pub(crate) fn trailer(doc: SharedPdfDoc) -> Self {
        Self(PdfObjectBacking::Trailer { doc })
    }

    /// Value used when inserting this object as an entry inside a dict or array.
    pub(crate) fn as_entry_value(&self) -> PdfObject {
        match &self.0 {
            PdfObjectBacking::Indirect { id, .. } => PdfObject::Reference(*id),
            PdfObjectBacking::Trailer { doc } => {
                PdfObject::from(doc.borrow().edit.file().trailer().clone())
            }
            PdfObjectBacking::Direct(cell) => cell.borrow().clone(),
        }
    }

    /// Resolves to the underlying PDF value (dereferencing indirect references).
    pub(crate) fn resolved(&self) -> PdfObject {
        match &self.0 {
            PdfObjectBacking::Indirect { doc, id } => doc.borrow().edit.file().object(*id),
            PdfObjectBacking::Trailer { doc } => {
                PdfObject::from(doc.borrow().edit.file().trailer().clone())
            }
            PdfObjectBacking::Direct(cell) => cell.borrow().clone(),
        }
    }

    pub(crate) fn doc_ref(&self) -> Option<SharedPdfDoc> {
        match &self.0 {
            PdfObjectBacking::Indirect { doc, .. } | PdfObjectBacking::Trailer { doc } => {
                Some(Rc::clone(doc))
            }
            PdfObjectBacking::Direct(_) => None,
        }
    }
}

/// Editable PDF page exposed as `PDFPage`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfPage {
    pub(crate) doc: SharedPdfDoc,
    pub(crate) index: usize,
}

impl JsPdfPage {
    pub(crate) fn extract_text_page(&self) -> Result<(TextPage, usize), ScriptError> {
        let doc = self.doc.borrow().snapshot_doc();
        let page = doc
            .page(self.index)
            .map_err(|err| ScriptError::error(err.to_string()))?;
        let tp = page
            .text(&StextOptions::default())
            .map_err(|err| ScriptError::error(err.to_string()))?;
        Ok((tp, self.index))
    }
}

/// Cross-document object/page grafter exposed as `PDFGraftMap`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfGraftMap {
    dst: SharedPdfDoc,
    grafts: Rc<RefCell<Option<Graft>>>,
}

/// Registers all document and PDF classes on `runtime`.
pub(crate) fn register(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    register_document(runtime, Rc::clone(&state))?;
    register_page(runtime)?;
    register_pdf_document(runtime, Rc::clone(&state))?;
    register_pdf_object(runtime)?;
    register_pdf_page(runtime)?;
    register_pdf_graft_map(runtime)?;
    crate::script::pdf_annot::register(runtime, state)?;
    Ok(())
}

fn open_document_from_args(
    scope: &mut Scope<'_>,
    args: &[Value],
    state: &SharedScriptState,
) -> Result<Document, ScriptError> {
    let first = arg(args, 0);
    let hint = arg(args, 1);
    let hint_str = if hint.is_nullish() {
        None
    } else {
        Some(val_to_string(scope, hint)?)
    };
    let mut open_opts = OpenOptions::default();
    open_opts.limits = state.borrow().limits;

    if let Value::Object(obj) = first
        && let Some(buf) = scope.host_value::<JsBuffer>(obj)
    {
        return Document::from_bytes(Arc::from(buf.bytes()), hint_str.as_deref(), &open_opts)
            .map_err(|err| ScriptError::error(err.to_string()));
    }
    let path = val_to_string(scope, first)?;
    let bytes = state.borrow().read_file(&path)?;
    Document::from_bytes(
        Arc::from(bytes),
        hint_str.as_deref().or(Some(path.as_str())),
        &open_opts,
    )
    .map_err(|err| ScriptError::error(err.to_string()))
}

fn open_pdf_from_args(
    scope: &mut Scope<'_>,
    args: &[Value],
    state: &SharedScriptState,
) -> Result<SharedPdfDoc, ScriptError> {
    if args.is_empty() || args[0].is_nullish() {
        return Ok(PdfDocState::new(PdfFile::empty(), Rc::clone(state)));
    }
    if let Value::String(s) = &args[0]
        && s.is_empty()
    {
        return Ok(PdfDocState::new(PdfFile::empty(), Rc::clone(state)));
    }
    let doc = open_document_from_args(scope, args, state)?;
    let file = doc
        .pdf_file()
        .cloned()
        .ok_or_else(|| ScriptError::error("document is not a PDF (or requires a password)"))?;
    Ok(PdfDocState::new(file, Rc::clone(state)))
}

fn metadata_key_from_name(name: &str) -> Option<MetadataKey> {
    match name.trim().to_ascii_lowercase().as_str() {
        "format" => Some(MetadataKey::Format),
        "encryption" => Some(MetadataKey::Encryption),
        "info:title" | "title" => Some(MetadataKey::Title),
        "info:author" | "author" => Some(MetadataKey::Author),
        "info:subject" | "subject" => Some(MetadataKey::Subject),
        "info:keywords" | "keywords" => Some(MetadataKey::Keywords),
        "info:creator" | "creator" => Some(MetadataKey::Creator),
        "info:producer" | "producer" => Some(MetadataKey::Producer),
        "info:creationdate" | "creationdate" => Some(MetadataKey::CreationDate),
        "info:moddate" | "moddate" => Some(MetadataKey::ModificationDate),
        _ => None,
    }
}

fn check_pdf_permission(perms: Permissions, key: &str) -> bool {
    match key.trim().to_ascii_lowercase().as_str() {
        "print" => perms.allows(Permissions::PRINT),
        "copy" => perms.allows(Permissions::COPY),
        "edit" | "modify" => perms.allows(Permissions::MODIFY),
        "annotate" | "notes" => perms.allows(Permissions::ANNOTATE),
        "form" | "fill-forms" => perms.allows(Permissions::FILL_FORMS),
        "accessibility" => perms.allows(Permissions::ACCESSIBILITY),
        "assemble" => perms.allows(Permissions::ASSEMBLE),
        "print-hq" | "print-high-quality" => perms.allows(Permissions::PRINT_HIGH_QUALITY),
        _ => false,
    }
}

fn register_document(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    let ctor_state = Rc::clone(&state);
    let open_state = Rc::clone(&state);

    let class = Class::<JsDocument>::new("Document")
        .constructor(2, move |scope, args| {
            let doc = open_document_from_args(scope, args, &ctor_state)?;
            Ok(JsDocument {
                doc: Rc::new(RefCell::new(doc)),
                state: Rc::clone(&ctor_state),
            })
        })
        .method("countPages", 0, |this, _, _| {
            let count = this
                .doc
                .borrow()
                .try_page_count(&CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Number(count as f64))
        })
        .method("countChapters", 0, |_, _, _| Ok(Value::Number(1.0)))
        .method("countChapterPages", 1, |this, _, _| {
            let count = this
                .doc
                .borrow()
                .try_page_count(&CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Number(count as f64))
        })
        .method("loadChapterPage", 2, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 1), 0)?;
            let count = this
                .doc
                .borrow()
                .try_page_count(&CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            if idx >= count {
                return Err(ScriptError::range_error(format!(
                    "page index {idx} out of range (0..{count})"
                )));
            }
            Ok(Value::Object(scope.create(JsPage {
                doc: Rc::clone(&this.doc),
                index: idx,
                state: Rc::clone(&this.state),
            })?))
        })
        .method("locationFromPageNumber", 1, |_, scope, args| {
            let page = val_to_usize(scope, arg(args, 0), 0)?;
            let obj = scope.object()?;
            scope.set(&obj, "chapter", &Value::Number(0.0))?;
            scope.set(&obj, "page", &Value::Number(page as f64))?;
            Ok(Value::Object(obj))
        })
        .method("pageNumberFromLocation", 1, |_, scope, args| {
            if let Value::Object(obj) = arg(args, 0) {
                let p = scope.get(obj, "page")?;
                return Ok(Value::Number(val_to_usize(scope, &p, 0)? as f64));
            }
            Ok(Value::Number(val_to_usize(scope, arg(args, 0), 0)? as f64))
        })
        .method("loadPage", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let count = this
                .doc
                .borrow()
                .try_page_count(&CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            if idx >= count {
                return Err(ScriptError::range_error(format!(
                    "page index {idx} out of range (0..{count})"
                )));
            }
            Ok(Value::Object(scope.create(JsPage {
                doc: Rc::clone(&this.doc),
                index: idx,
                state: Rc::clone(&this.state),
            })?))
        })
        .method("needsPassword", 0, |this, _, _| {
            Ok(Value::Bool(this.doc.borrow().needs_password()))
        })
        .method("authenticatePassword", 1, |this, scope, args| {
            let pw = val_to_string(scope, arg(args, 0))?;
            let ok = this
                .doc
                .borrow_mut()
                .authenticate(&pw)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Bool(ok))
        })
        .method("isUnencryptedPDF", 0, |this, _, _| {
            let doc = this.doc.borrow();
            let unenc = doc
                .pdf_file()
                .is_some_and(|f| !doc.needs_password() && f.access().is_none());
            Ok(Value::Bool(unenc))
        })
        .method("hasPermission", 1, |this, scope, args| {
            let perms = this.doc.borrow().permissions();
            let key = val_to_string(scope, arg(args, 0))?;
            Ok(Value::Bool(check_pdf_permission(perms, &key)))
        })
        .method("getFormat", 0, |this, _, _| {
            Ok(Value::String(format!("{:?}", this.doc.borrow().format())))
        })
        .method("getMetaData", 1, |this, scope, args| {
            let key_name = val_to_string(scope, arg(args, 0))?;
            let Some(key) = metadata_key_from_name(&key_name) else {
                return Ok(Value::Null);
            };
            Ok(this
                .doc
                .borrow()
                .metadata(key)
                .map_or(Value::Null, Value::String))
        })
        .method("loadOutline", 0, |this, scope, _| {
            let items = this.doc.borrow().outline();
            outline_items_to_js(scope, &items)
        })
        .method("outlineIterator", 0, |this, scope, _| {
            let items = this.doc.borrow().outline();
            Ok(Value::Object(
                scope.create(JsOutlineIterator::from_items(items, None))?,
            ))
        })
        .method("isReflowable", 0, |this, _, _| {
            Ok(Value::Bool(this.doc.borrow().is_reflowable()))
        })
        .method("layout", 3, |this, scope, args| {
            let width = val_to_f32(scope, arg(args, 0), 420.0)?;
            let height = val_to_f32(scope, arg(args, 1), 595.0)?;
            let em = val_to_f32(scope, arg(args, 2), 12.0)?;
            let layout = Layout {
                width,
                height,
                font_size: em,
                ..Layout::default()
            };
            let relaid = this.doc.borrow().with_layout(&layout);
            if let Some(new_doc) = relaid {
                *this.doc.borrow_mut() = new_doc;
            }
            Ok(Value::Undefined)
        })
        .method("isPDF", 0, |this, _, _| {
            Ok(Value::Bool(this.doc.borrow().pdf_file().is_some()))
        })
        .method("validate", 1, |this, scope, args| {
            let target = parse_js_conformance(scope, arg(args, 0))?;
            let doc = this.doc.borrow();
            validate_doc_to_js(scope, &doc, target)
        })
        .method("asPDF", 0, |this, scope, _| {
            let Some(file) = this.doc.borrow().pdf_file().cloned() else {
                return Ok(Value::Null);
            };
            let pdf = PdfDocState::new(file, Rc::clone(&this.state));
            Ok(Value::Object(scope.create(JsPdfDocument(pdf))?))
        })
        .method("pageLabel", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            Ok(this
                .doc
                .borrow()
                .page_label(idx)
                .map_or(Value::Null, Value::String))
        })
        .method("resolveLink", 1, |this, scope, args| {
            let uri = val_to_string(scope, arg(args, 0))?;
            let name = uri.strip_prefix('#').unwrap_or(&uri);
            if let Some(page_num) = name
                .strip_prefix("page=")
                .and_then(|s| s.parse::<usize>().ok())
            {
                return Ok(Value::Number(page_num.saturating_sub(1) as f64));
            }
            Ok(this
                .doc
                .borrow()
                .named_destination(name)
                .map_or(Value::Number(-1.0), |d| Value::Number(d.page as f64)))
        })
        .method("hasLinks", 0, |this, _, _| {
            let doc = this.doc.borrow();
            for p in 0..doc.page_count() {
                if doc
                    .page(p)
                    .ok()
                    .and_then(|pg| pg.links().ok())
                    .is_some_and(|l| !l.is_empty())
                {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        })
        .method("search", 1, |this, scope, args| {
            let needle = val_to_string(scope, arg(args, 0))?;
            let hits = this
                .doc
                .borrow()
                .search_all([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut out = Vec::with_capacity(hits.len());
            for hit in hits {
                let obj = scope.object()?;
                scope.set(&obj, "page", &Value::Number(hit.page as f64))?;
                scope.set(
                    &obj,
                    "quads",
                    &Value::Array(hit.quads.into_iter().map(quad_to_js_array).collect()),
                )?;
                out.push(Value::Object(obj));
            }
            Ok(Value::Array(out))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object Document({:?}, {} pages)]",
                this.doc.borrow().format(),
                this.doc.borrow().page_count()
            )))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "Document")? else {
            return Ok(());
        };
        set_fn(scope, &ctor, "openDocument", 2, move |scope, args| {
            let doc = open_document_from_args(scope, args, &open_state)?;
            if let Some(file) = doc.pdf_file().cloned() {
                let pdf = PdfDocState::new(file, Rc::clone(&open_state));
                return Ok(Value::Object(scope.create(JsPdfDocument(pdf))?));
            }
            Ok(Value::Object(scope.create(JsDocument {
                doc: Rc::new(RefCell::new(doc)),
                state: Rc::clone(&open_state),
            })?))
        })?;
        Ok(())
    })
}

fn page_to_pixmap(
    page: &rupdf::Page,
    state: &SharedScriptState,
    scope: &mut Scope<'_>,
    args: &[Value],
) -> Result<Value, ScriptError> {
    let ctm = val_to_matrix(scope, arg(args, 0))?;
    let cs = val_to_colorspace(scope, arg(args, 1))?;
    let alpha = val_to_bool(arg(args, 2), false);
    let (gaa, taa, icc_enabled) = {
        let st = state.borrow();
        (st.graphics_aa, st.text_aa, st.icc_enabled)
    };
    let effective_cs = if !icc_enabled && cs.kind() == ColorSpaceKind::Icc {
        match cs.components() {
            1 => ColorSpace::device_gray(),
            4 => ColorSpace::device_cmyk(),
            _ => ColorSpace::device_rgb(),
        }
    } else {
        cs
    };
    let mut cfg = RenderConfig::default();
    cfg.transform = Some(ctm);
    cfg.space = effective_cs;
    cfg.anti_aliasing = gaa;
    cfg.text_anti_aliasing = taa;
    cfg.alpha = if alpha {
        AlphaChannel::Premultiplied
    } else {
        AlphaChannel::None
    };
    cfg.background = if alpha {
        Background::Transparent
    } else {
        Background::Paper
    };
    let pm = page
        .render(&cfg)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    Ok(Value::Object(scope.create(JsPixmap::new(pm))?))
}

fn page_to_svg_string(page: &rupdf::Page) -> Result<String, ScriptError> {
    let list = page
        .display_list()
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let (sink, buf) = Sink::memory();
    let mut writer = create_writer(OutputFormat::Svg, WriterOptions::default(), sink)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    writer
        .add_page(&list)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    writer
        .finish()
        .map_err(|err| ScriptError::error(err.to_string()))?;
    Ok(String::from_utf8_lossy(&buf.take()).into_owned())
}

fn register_page(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPage>::new("Page")
        .constructor(0, |_, _| {
            Err(ScriptError::type_error(
                "Page cannot be constructed directly; use Document.prototype.loadPage()",
            ))
        })
        .method("getBounds", 0, |this, _, _| {
            let bounds = this
                .doc
                .borrow()
                .page_bounds(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(rect_to_js_array(bounds))
        })
        .method("bound", 0, |this, _, _| {
            let bounds = this
                .doc
                .borrow()
                .page_bounds(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(rect_to_js_array(bounds))
        })
        .method("getNumber", 0, |this, _, _| {
            Ok(Value::Number(this.index as f64))
        })
        .method("getLabel", 0, |this, _, _| {
            Ok(this.doc.borrow().page_label(this.index).map_or_else(
                || Value::String((this.index + 1).to_string()),
                Value::String,
            ))
        })
        .method("getTransform", 0, |_, _, _| {
            Ok(matrix_to_js_array(Matrix::IDENTITY))
        })
        .method("toPixmap", 3, |this, scope, args| {
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            page_to_pixmap(&page, &this.state, scope, args)
        })
        .method("toDisplayList", 0, |this, scope, _| {
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let list = page
                .display_list()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsDisplayList::from_arc(list))?))
        })
        .method("toStructuredText", 1, |this, scope, args| {
            let opts = parse_stext_options(scope, arg(args, 0))?;
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let tp = page
                .text(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsStructuredText::new(tp))?))
        })
        .method("toText", 0, |this, _, _| {
            let (tp, _) = this.extract_text_page()?;
            let mut out = Vec::new();
            tp.write_to(
                &mut out,
                rupdf_stext::OutputFormat::Text,
                this.index,
                &rupdf_stext::OutputOptions::default(),
            )
            .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::String(String::from_utf8_lossy(&out).into_owned()))
        })
        .method("toSVG", 0, |this, _, _| {
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::String(page_to_svg_string(&page)?))
        })
        .method("search", 1, |this, scope, args| {
            let needle = val_to_string(scope, arg(args, 0))?;
            let (tp, idx) = this.extract_text_page()?;
            let searcher = Searcher::new([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let hits = searcher.search_page(&tp, idx);
            Ok(Value::Array(
                hits.into_iter()
                    .map(|h| Value::Array(h.quads.into_iter().map(quad_to_js_array).collect()))
                    .collect(),
            ))
        })
        .method("getLinks", 0, |this, scope, _| {
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let links = page
                .links()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            links_to_js(scope, &links)
        })
        .method("hasLinks", 0, |this, _, _| {
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let links = page
                .links()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Bool(!links.is_empty()))
        })
        .method("run", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let list = page
                .display_list()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("runPageContents", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut opts = PageOptions::default();
            opts.parts = PageParts::Contents;
            let list = page
                .display_list_with(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("runPageAnnots", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut opts = PageOptions::default();
            opts.parts = PageParts::Annotations;
            let list = page
                .display_list_with(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("runPageWidgets", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut opts = PageOptions::default();
            opts.parts = PageParts::Annotations;
            let list = page
                .display_list_with(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!("[object Page({})]", this.index)))
        });

    runtime.register(&class)
}

fn parse_exchange_scope(scope: &mut Scope<'_>, v: &Value) -> Result<ExchangeScope, ScriptError> {
    if v.is_nullish() {
        return Ok(ExchangeScope::All);
    }
    if let Value::Object(obj) = v {
        let s = scope.get(obj, "scope")?;
        return parse_exchange_scope(scope, &s);
    }
    match val_to_string(scope, v)?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "fields" | "fields-only" | "fieldsonly" => Ok(ExchangeScope::FieldsOnly),
        "annots" | "annotations" | "annots-only" | "annotationsonly" => {
            Ok(ExchangeScope::AnnotationsOnly)
        }
        _ => Ok(ExchangeScope::All),
    }
}

fn resolve_layer_ref(
    scope: &mut Scope<'_>,
    doc: &SharedPdfDoc,
    v: &Value,
) -> Result<ObjRef, ScriptError> {
    if let Value::Object(obj) = v {
        if let Some(pdf_obj) = scope.host_value::<JsPdfObject>(obj)
            && let PdfObjectBacking::Indirect { id, .. } = &pdf_obj.0
        {
            return Ok(*id);
        }
        let num_prop = scope.get(obj, "id")?;
        if let Some(n) = num_prop.as_number() {
            return Ok(ObjRef::new(n.trunc() as u32, 0));
        }
    }
    if let Some(idx_f) = v.as_number() {
        let idx = idx_f.trunc() as usize;
        let mut guard = doc.borrow_mut();
        let ls = guard.ensure_layers();
        if let Some(layer) = ls.layers().layers().get(idx) {
            return Ok(layer.id);
        }
        return Ok(ObjRef::new(idx as u32, 0));
    }
    let name = val_to_string(scope, v)?;
    let mut guard = doc.borrow_mut();
    let ls = guard.ensure_layers();
    ls.layers()
        .layers()
        .iter()
        .find(|l| l.name == name)
        .map(|l| l.id)
        .ok_or_else(|| ScriptError::error(format!("unknown layer {name:?}")))
}

fn register_pdf_document(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let ctor_state = Rc::clone(&state);
    let open_state = Rc::clone(&state);
    let inst_open_state = Rc::clone(&state);

    let class = Class::<JsPdfDocument>::new("PDFDocument")
        .constructor(1, move |scope, args| {
            let pdf = open_pdf_from_args(scope, args, &ctor_state)?;
            Ok(JsPdfDocument(pdf))
        })
        .method("openDocument", 2, move |_, scope, args| {
            let pdf = open_pdf_from_args(scope, args, &inst_open_state)?;
            Ok(Value::Object(scope.create(JsPdfDocument(pdf))?))
        })
        .method("isPDF", 0, |_, _, _| Ok(Value::Bool(true)))
        .method("asPDF", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(this.clone())?))
        })
        .method("getVersion", 0, |this, _, _| {
            let v = this.0.borrow().edit.file().version();
            Ok(Value::Number(
                f64::from(v.major) * 10.0 + f64::from(v.minor),
            ))
        })
        .method("setVersion", 1, |this, scope, args| {
            let raw = val_to_i32(scope, arg(args, 0), 17)?;
            let (maj, min) = if raw >= 10 {
                ((raw / 10) as u8, (raw % 10) as u8)
            } else {
                (1, 7)
            };
            let ver_str = format!("{maj}.{min}");
            let mut guard = this.0.borrow_mut();
            guard.edit.update_root(|root| {
                root.set("Version", PdfObject::name(&ver_str));
            });
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("countPages", 0, |this, _, _| {
            Ok(Value::Number(
                this.0.borrow().edit.file().page_count() as f64
            ))
        })
        .method("loadPage", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let count = this.0.borrow().edit.file().page_count();
            if idx >= count {
                return Err(ScriptError::range_error(format!(
                    "page index {idx} out of range (0..{count})"
                )));
            }
            Ok(Value::Object(scope.create(JsPdfPage {
                doc: Rc::clone(&this.0),
                index: idx,
            })?))
        })
        .method("needsPassword", 0, |_, _, _| Ok(Value::Bool(false)))
        .method("authenticatePassword", 1, |_, _, _| Ok(Value::Bool(true)))
        .method("hasPermission", 1, |this, scope, args| {
            let key = val_to_string(scope, arg(args, 0))?;
            let perms = this.0.borrow().snapshot_doc().permissions();
            Ok(Value::Bool(check_pdf_permission(perms, &key)))
        })
        .method("isEncrypted", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().edit.file().access().is_some()))
        })
        .method("wasRepaired", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().edit.file().was_repaired()))
        })
        .method("hasUnsavedChanges", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().unsaved_changes))
        })
        .method("canBeSavedIncrementally", 0, |this, _, _| {
            let file = this.0.borrow().edit.file().clone();
            let can_inc = !file.source().is_empty() && !file.was_repaired();
            Ok(Value::Bool(can_inc))
        })
        .method("getMetaData", 1, |this, scope, args| {
            let key_name = val_to_string(scope, arg(args, 0))?;
            let Some(key) = metadata_key_from_name(&key_name) else {
                return Ok(Value::Null);
            };
            let doc = this.0.borrow().snapshot_doc();
            Ok(doc.metadata(key).map_or(Value::Null, Value::String))
        })
        .method("setMetaData", 2, |this, scope, args| {
            let key_name = val_to_string(scope, arg(args, 0))?;
            let value_arg = arg(args, 1);
            let value_opt = if value_arg.is_nullish() {
                None
            } else {
                Some(val_to_string(scope, value_arg)?)
            };
            let file = this.0.borrow().edit.file().clone();
            let mut meta = read_metadata(&file);
            match key_name.trim().to_ascii_lowercase().as_str() {
                "info:title" | "title" => meta.title = value_opt,
                "info:author" | "author" => meta.author = value_opt,
                "info:subject" | "subject" => meta.subject = value_opt,
                "info:keywords" | "keywords" => meta.keywords = value_opt,
                "info:creator" | "creator" => meta.creator = value_opt,
                "info:producer" | "producer" => meta.producer = value_opt,
                _ => {}
            }
            let updated = set_metadata(&file, &meta);
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Undefined)
        })
        .method("loadOutline", 0, |this, scope, _| {
            let doc = this.0.borrow().snapshot_doc();
            outline_items_to_js(scope, &doc.outline())
        })
        .method("outlineIterator", 0, |this, scope, _| {
            let items = this.0.borrow().snapshot_doc().outline();
            Ok(Value::Object(scope.create(
                JsOutlineIterator::from_items(items, Some(Rc::clone(&this.0))),
            )?))
        })
        .method("setOutline", 1, |this, scope, args| {
            let Value::Array(arr) = arg(args, 0) else {
                let file = this.0.borrow().edit.file().clone();
                let updated =
                    set_outline(&file, &[]).map_err(|err| ScriptError::error(err.to_string()))?;
                this.0.borrow_mut().replace_file(updated);
                return Ok(Value::Undefined);
            };
            let iter = JsOutlineIterator::from_items(Vec::new(), Some(Rc::clone(&this.0)));
            let iter_obj = scope.create(iter)?;
            let global = scope.global();
            if let Value::Object(ctor) = scope.get(&global, "OutlineIterator")?
                && let Value::Object(proto) = scope.get(&ctor, "prototype")?
                && let Value::Object(ins_fn) = scope.get(&proto, "insert")?
                && let Value::Object(next_fn) = scope.get(&proto, "next")?
            {
                for item in arr {
                    scope.call(
                        &ins_fn,
                        &Value::Object(iter_obj.clone()),
                        std::slice::from_ref(item),
                    )?;
                    scope.call(&next_fn, &Value::Object(iter_obj.clone()), &[])?;
                }
            }
            Ok(Value::Undefined)
        })
        .method("pageLabel", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let doc = this.0.borrow().snapshot_doc();
            Ok(doc.page_label(idx).map_or(Value::Null, Value::String))
        })
        .method("resolveLink", 1, |this, scope, args| {
            let uri = val_to_string(scope, arg(args, 0))?;
            let name = uri.strip_prefix('#').unwrap_or(&uri);
            if let Some(page_num) = name
                .strip_prefix("page=")
                .and_then(|s| s.parse::<usize>().ok())
            {
                return Ok(Value::Number(page_num.saturating_sub(1) as f64));
            }
            let doc = this.0.borrow().snapshot_doc();
            Ok(doc
                .named_destination(name)
                .map_or(Value::Number(-1.0), |d| Value::Number(d.page as f64)))
        })
        .method("search", 1, |this, scope, args| {
            let needle = val_to_string(scope, arg(args, 0))?;
            let doc = this.0.borrow().snapshot_doc();
            let hits = doc
                .search_all([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut out = Vec::with_capacity(hits.len());
            for hit in hits {
                let obj = scope.object()?;
                scope.set(&obj, "page", &Value::Number(hit.page as f64))?;
                scope.set(
                    &obj,
                    "quads",
                    &Value::Array(hit.quads.into_iter().map(quad_to_js_array).collect()),
                )?;
                out.push(Value::Object(obj));
            }
            Ok(Value::Array(out))
        })
        .method("getTrailer", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsPdfObject::trailer(Rc::clone(&this.0)))?,
            ))
        })
        .method("getRoot", 0, |this, scope, _| {
            let root_ref = this
                .0
                .borrow()
                .edit
                .file()
                .trailer()
                .get("Root")
                .and_then(PdfObject::as_reference);
            if let Some(id) = root_ref {
                Ok(Value::Object(
                    scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
                ))
            } else {
                let root = this.0.borrow().edit.file().root();
                Ok(Value::Object(
                    scope.create(JsPdfObject::direct(PdfObject::from(root)))?,
                ))
            }
        })
        .method("getCatalog", 0, |this, scope, _| {
            let root_ref = this
                .0
                .borrow()
                .edit
                .file()
                .trailer()
                .get("Root")
                .and_then(PdfObject::as_reference);
            if let Some(id) = root_ref {
                Ok(Value::Object(
                    scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
                ))
            } else {
                let root = this.0.borrow().edit.file().root();
                Ok(Value::Object(
                    scope.create(JsPdfObject::direct(PdfObject::from(root)))?,
                ))
            }
        })
        .method("countObjects", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                this.0.borrow().edit.file().next_number(),
            )))
        })
        .method("createObject", 0, |this, scope, _| {
            let mut guard = this.0.borrow_mut();
            let id = guard.edit.allocate();
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("addObject", 1, |this, scope, args| {
            let pdf_val = js_value_to_pdf_object(scope, arg(args, 0), 0)?;
            let mut guard = this.0.borrow_mut();
            let id = guard.edit.add(pdf_val);
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("deleteObject", 1, |this, scope, args| {
            let id = if let Value::Object(obj) = arg(args, 0)
                && let Some(pdf_obj) = scope.host_value::<JsPdfObject>(obj)
            {
                match &pdf_obj.0 {
                    PdfObjectBacking::Indirect { id, .. } => *id,
                    _ => return Ok(Value::Undefined),
                }
            } else {
                let num = val_to_usize(scope, arg(args, 0), 0)? as u32;
                ObjRef::new(num, 0)
            };
            let mut guard = this.0.borrow_mut();
            guard.edit.delete(id);
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("addStream", 2, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            let dict = match arg(args, 1) {
                Value::Undefined | Value::Null => Dict::new(),
                other => match js_value_to_pdf_object(scope, other, 0)? {
                    PdfObject::Dict(d) => (*d).clone(),
                    _ => Dict::new(),
                },
            };
            let stream = Stream::new(dict, bytes);
            let mut guard = this.0.borrow_mut();
            let id = guard.edit.add(stream);
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("addRawStream", 2, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            let dict = match arg(args, 1) {
                Value::Undefined | Value::Null => Dict::new(),
                other => match js_value_to_pdf_object(scope, other, 0)? {
                    PdfObject::Dict(d) => (*d).clone(),
                    _ => Dict::new(),
                },
            };
            let stream = Stream::new(dict, bytes);
            let mut guard = this.0.borrow_mut();
            let id = guard.edit.add(stream);
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("newNull", 0, |_, scope, _| {
            Ok(Value::Object(
                scope.create(JsPdfObject::direct(PdfObject::Null))?,
            ))
        })
        .method("newBoolean", 1, |_, scope, args| {
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::Bool(val_to_bool(arg(args, 0), false)),
            ))?))
        })
        .method("newInteger", 1, |_, scope, args| {
            let n = val_to_i32(scope, arg(args, 0), 0)?;
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::Int(i64::from(n)),
            ))?))
        })
        .method("newReal", 1, |_, scope, args| {
            let n = val_to_f32(scope, arg(args, 0), 0.0)?;
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::from(f64::from(n)),
            ))?))
        })
        .method("newName", 1, |_, scope, args| {
            let s = val_to_string(scope, arg(args, 0))?;
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::Name(Name::new(s)),
            ))?))
        })
        .method("newString", 1, |_, scope, args| {
            let s = val_to_string(scope, arg(args, 0))?;
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::String(PdfString::from_text(&s)),
            ))?))
        })
        .method("newByteString", 1, |_, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::String(PdfString::new(bytes)),
            ))?))
        })
        .method("newArray", 0, |_, scope, _| {
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::from(Vec::<PdfObject>::new()),
            ))?))
        })
        .method("newDictionary", 0, |_, scope, _| {
            Ok(Value::Object(scope.create(JsPdfObject::direct(
                PdfObject::from(Dict::new()),
            ))?))
        })
        .method("newIndirect", 2, |this, scope, args| {
            let num = val_to_usize(scope, arg(args, 0), 0)? as u32;
            let gen_num = val_to_usize(scope, arg(args, 1), 0)? as u16;
            Ok(Value::Object(scope.create(JsPdfObject::indirect(
                Rc::clone(&this.0),
                ObjRef::new(num, gen_num),
            ))?))
        })
        .method("findPage", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let page = this
                .0
                .borrow()
                .edit
                .file()
                .page(idx)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            if let Some(id) = page.id() {
                Ok(Value::Object(
                    scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
                ))
            } else {
                Ok(Value::Object(scope.create(JsPdfObject::direct(
                    PdfObject::from(page.dict().clone()),
                ))?))
            }
        })
        .method("addPage", 4, |this, scope, args| {
            let mediabox = val_to_rect(scope, arg(args, 0))?;
            let rotate = val_to_i32(scope, arg(args, 1), 0)?;
            let resources = js_value_to_pdf_object(scope, arg(args, 2), 0)?;
            let contents = match arg(args, 3) {
                Value::Undefined | Value::Null => None,
                Value::String(s) => {
                    let stream_id = this
                        .0
                        .borrow_mut()
                        .edit
                        .add(Stream::new(Dict::new(), s.as_bytes().to_vec()));
                    Some(PdfObject::Reference(stream_id))
                }
                Value::Object(obj) if scope.host_value::<JsBuffer>(obj).is_some() => {
                    let bytes = val_to_bytes(scope, arg(args, 3))?;
                    let stream_id = this
                        .0
                        .borrow_mut()
                        .edit
                        .add(Stream::new(Dict::new(), bytes));
                    Some(PdfObject::Reference(stream_id))
                }
                other => Some(js_value_to_pdf_object(scope, other, 0)?),
            };
            let mut page_dict = Dict::new();
            page_dict.set("Type", PdfObject::name("Page"));
            page_dict.set(
                "MediaBox",
                vec![
                    PdfObject::from(f64::from(mediabox.x0)),
                    PdfObject::from(f64::from(mediabox.y0)),
                    PdfObject::from(f64::from(mediabox.x1)),
                    PdfObject::from(f64::from(mediabox.y1)),
                ],
            );
            if rotate != 0 {
                page_dict.set("Rotate", i64::from(rotate));
            }
            if !resources.is_null() {
                page_dict.set("Resources", resources);
            }
            if let Some(c) = contents {
                page_dict.set("Contents", c);
            }
            let mut guard = this.0.borrow_mut();
            let page_id = guard.edit.add(page_dict);
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(scope.create(JsPdfObject::indirect(
                Rc::clone(&this.0),
                page_id,
            ))?))
        })
        .method("insertPage", 2, |this, scope, args| {
            let at_raw = val_to_i32(scope, arg(args, 0), -1)?;
            let count = this.0.borrow().edit.file().page_count();
            let at = if at_raw < 0 || (at_raw as usize) > count {
                count
            } else {
                at_raw as usize
            };
            let page_val = arg(args, 1);
            let mut page_dict = match page_val {
                Value::Object(obj) => {
                    if let Some(pdf_obj) = scope.host_value::<JsPdfObject>(obj) {
                        match pdf_obj.resolved() {
                            PdfObject::Dict(d) => (*d).clone(),
                            _ => Dict::new(),
                        }
                    } else {
                        match js_value_to_pdf_object(scope, page_val, 0)? {
                            PdfObject::Dict(d) => (*d).clone(),
                            _ => Dict::new(),
                        }
                    }
                }
                _ => Dict::new(),
            };
            if !page_dict.contains_key("MediaBox") {
                page_dict.set(
                    "MediaBox",
                    vec![
                        PdfObject::Int(0),
                        PdfObject::Int(0),
                        PdfObject::Int(612),
                        PdfObject::Int(792),
                    ],
                );
            }
            let mut guard = this.0.borrow_mut();
            guard
                .edit
                .insert_page(at, page_dict)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("deletePage", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let mut guard = this.0.borrow_mut();
            guard
                .edit
                .delete_page(idx)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("movePage", 2, |this, scope, args| {
            let from = val_to_usize(scope, arg(args, 0), 0)?;
            let to_raw = val_to_i32(scope, arg(args, 1), -1)?;
            let mut guard = this.0.borrow_mut();
            let count = guard.edit.file().page_count();
            if from >= count {
                return Err(ScriptError::range_error(
                    "movePage source index out of range",
                ));
            }
            let mut order: Vec<usize> = (0..count).collect();
            let moved = order.remove(from);
            let to = if to_raw < 0 || (to_raw as usize) > order.len() {
                order.len()
            } else {
                to_raw as usize
            };
            order.insert(to, moved);
            guard
                .edit
                .rearrange_pages(&order)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("rearrangePages", 1, |this, scope, args| {
            let Value::Array(items) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "rearrangePages requires an array of 0-based page indices",
                ));
            };
            let mut order = Vec::with_capacity(items.len());
            for item in items {
                order.push(val_to_usize(scope, item, 0)?);
            }
            let mut guard = this.0.borrow_mut();
            guard
                .edit
                .rearrange_pages(&order)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("addSimpleFont", 2, |this, scope, args| {
            let name = match arg(args, 0) {
                Value::Object(obj) => {
                    if let Some(f) = scope.host_value::<JsFont>(obj) {
                        f.font().name().to_owned()
                    } else {
                        val_to_string(scope, arg(args, 0))?
                    }
                }
                other => val_to_string(scope, other)?,
            };
            let base = if name.is_empty() {
                "Helvetica".to_owned()
            } else {
                name
            };
            let mut dict = Dict::new();
            dict.set("Type", PdfObject::name("Font"));
            dict.set("Subtype", PdfObject::name("Type1"));
            dict.set("BaseFont", PdfObject::name(&base));
            dict.set("Encoding", PdfObject::name("WinAnsiEncoding"));
            let mut guard = this.0.borrow_mut();
            let id = guard.edit.add(dict);
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("addFont", 1, |this, scope, args| {
            let name = match arg(args, 0) {
                Value::Object(obj) => {
                    if let Some(f) = scope.host_value::<JsFont>(obj) {
                        f.font().name().to_owned()
                    } else {
                        val_to_string(scope, arg(args, 0))?
                    }
                }
                other => val_to_string(scope, other)?,
            };
            let base = if name.is_empty() {
                "Helvetica".to_owned()
            } else {
                name
            };
            let mut dict = Dict::new();
            dict.set("Type", PdfObject::name("Font"));
            dict.set("Subtype", PdfObject::name("Type1"));
            dict.set("BaseFont", PdfObject::name(&base));
            dict.set("Encoding", PdfObject::name("WinAnsiEncoding"));
            let mut guard = this.0.borrow_mut();
            let id = guard.edit.add(dict);
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("addCJKFont", 3, |this, scope, args| {
            let name = match arg(args, 0) {
                Value::Object(obj) => {
                    if let Some(f) = scope.host_value::<JsFont>(obj) {
                        f.font().name().to_owned()
                    } else {
                        val_to_string(scope, arg(args, 0))?
                    }
                }
                other => val_to_string(scope, other)?,
            };
            let ordering_arg = val_to_string(scope, arg(args, 1))?;
            let wmode_vert = val_to_string(scope, arg(args, 2))?.eq_ignore_ascii_case("v")
                || val_to_bool(arg(args, 2), false);
            let (base_font, ordering, supplement) =
                match ordering_arg.trim().to_ascii_lowercase().as_str() {
                    "ja" | "jp" | "japan1" => ("HeiseiKakuGo-W5", "Japan1", 6_i64),
                    "ko" | "kr" | "korea1" => ("HYSMyeongJo-Medium", "Korea1", 2_i64),
                    "zh-hant" | "tw" | "cns1" => ("MHei-Medium", "CNS1", 7_i64),
                    _ => ("STSong-Light", "GB1", 5_i64),
                };
            let effective_base = if name.is_empty() {
                base_font.to_owned()
            } else {
                name
            };
            let encoding = if wmode_vert {
                "UniUTF8-UTF16-V"
            } else {
                "Identity-H"
            };

            let mut cid_info = Dict::new();
            cid_info.set("Registry", PdfString::from_text("Adobe"));
            cid_info.set("Ordering", PdfString::from_text(ordering));
            cid_info.set("Supplement", supplement);

            let mut cid_font = Dict::new();
            cid_font.set("Type", PdfObject::name("Font"));
            cid_font.set("Subtype", PdfObject::name("CIDFontType0"));
            cid_font.set("BaseFont", PdfObject::name(&effective_base));
            cid_font.set("CIDSystemInfo", cid_info);
            cid_font.set("DW", 1000_i64);

            let mut guard = this.0.borrow_mut();
            let cid_id = guard.edit.add(cid_font);

            let mut type0 = Dict::new();
            type0.set("Type", PdfObject::name("Font"));
            type0.set("Subtype", PdfObject::name("Type0"));
            type0.set("BaseFont", PdfObject::name(&effective_base));
            type0.set("Encoding", PdfObject::name(encoding));
            type0.set("DescendantFonts", vec![PdfObject::Reference(cid_id)]);
            let id = guard.edit.add(type0);
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("addImage", 1, |this, scope, args| {
            let Value::Object(obj) = arg(args, 0) else {
                return Err(ScriptError::type_error("addImage requires an Image"));
            };
            let img = scope
                .host_value::<JsImage>(obj)
                .ok_or_else(|| ScriptError::type_error("addImage requires an Image"))?;
            let pm = img.to_pixmap()?;
            let mut dict = Dict::new();
            dict.set("Type", PdfObject::name("XObject"));
            dict.set("Subtype", PdfObject::name("Image"));
            dict.set("Width", i64::from(pm.width()));
            dict.set("Height", i64::from(pm.height()));
            dict.set("BitsPerComponent", 8_i64);
            let cs_name = match pm.color_space().components() {
                1 => "DeviceGray",
                4 => "DeviceCMYK",
                _ => "DeviceRGB",
            };
            dict.set("ColorSpace", PdfObject::name(cs_name));
            let opaque = if pm.has_alpha() {
                pm.to_opaque()
                    .map_err(|err| ScriptError::error(err.to_string()))?
            } else {
                pm
            };
            let raw = match opaque.samples() {
                Samples::Eight(v) => v.clone(),
                Samples::Sixteen(v) => v.iter().map(|&w| (w >> 8) as u8).collect(),
            };
            let mut guard = this.0.borrow_mut();
            let id = guard.edit.add(Stream::new(dict, raw));
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("newGraftMap", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsPdfGraftMap {
                dst: Rc::clone(&this.0),
                grafts: Rc::new(RefCell::new(None)),
            })?))
        })
        .method("graftObject", 1, |this, scope, args| {
            let Value::Object(obj) = arg(args, 0) else {
                return Err(ScriptError::type_error("graftObject requires a PDFObject"));
            };
            let pdf_obj = scope
                .host_value::<JsPdfObject>(obj)
                .ok_or_else(|| ScriptError::type_error("graftObject requires a PDFObject"))?;
            let Some(src_doc) = pdf_obj.doc_ref() else {
                return Ok(Value::Object(scope.create((*pdf_obj).clone())?));
            };
            let src_file = src_doc.borrow().edit.file().clone();
            let mut graft = Graft::new(&src_file);
            let entry = pdf_obj.as_entry_value();
            let mut guard = this.0.borrow_mut();
            let copied = graft.object(&mut guard.edit, &entry);
            guard.unsaved_changes = true;
            drop(guard);
            match copied {
                PdfObject::Reference(id) => Ok(Value::Object(
                    scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
                )),
                other => Ok(Value::Object(scope.create(JsPdfObject::direct(other))?)),
            }
        })
        .method("graftPage", 3, |this, scope, args| {
            let to = val_to_i32(scope, arg(args, 0), -1)?;
            let Value::Object(src_obj) = arg(args, 1) else {
                return Err(ScriptError::type_error(
                    "graftPage(to, srcDoc, from) requires a PDFDocument",
                ));
            };
            let src_doc = scope
                .host_value::<JsPdfDocument>(src_obj)
                .ok_or_else(|| ScriptError::type_error("second argument must be a PDFDocument"))?;
            let from = val_to_usize(scope, arg(args, 2), 0)?;
            let src_file = src_doc.0.borrow().edit.file().clone();
            let mut graft = Graft::new(&src_file);
            let mut guard = this.0.borrow_mut();
            let count = guard.edit.file().page_count();
            let at = if to < 0 || (to as usize) > count {
                count
            } else {
                to as usize
            };
            graft
                .pages(&mut guard.edit, &[from], at)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("mergePages", 3, |this, scope, args| {
            let Value::Object(src_obj) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "mergePages(srcDoc, pages?, at?) requires a PDFDocument",
                ));
            };
            let src_doc = scope
                .host_value::<JsPdfDocument>(src_obj)
                .ok_or_else(|| ScriptError::type_error("first argument must be a PDFDocument"))?;
            let src_file = src_doc.0.borrow().edit.file().clone();
            let src_count = src_file.page_count();
            let indices: Vec<usize> = match arg(args, 1) {
                Value::Undefined | Value::Null => (0..src_count).collect(),
                Value::Array(items) => {
                    let mut list = Vec::with_capacity(items.len());
                    for item in items {
                        list.push(val_to_usize(scope, item, 0)?);
                    }
                    list
                }
                other => {
                    let spec = val_to_string(scope, other)?;
                    if spec.is_empty() {
                        (0..src_count).collect()
                    } else {
                        crate::pages::parse_page_ranges(&[spec], src_count)
                            .map_err(|err| ScriptError::error(err.to_string()))?
                    }
                }
            };
            let to = val_to_i32(scope, arg(args, 2), -1)?;
            let mut graft = Graft::new(&src_file);
            let mut guard = this.0.borrow_mut();
            let count = guard.edit.file().page_count();
            let at = if to < 0 || (to as usize) > count {
                count
            } else {
                to as usize
            };
            graft
                .pages(&mut guard.edit, &indices, at)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        // Journal / Undo / Redo
        .method("enableJournal", 0, |this, _, _| {
            let mut guard = this.0.borrow_mut();
            if guard.journal.is_none() {
                let snap = guard.edit.file().clone();
                guard.journal = Some(DocJournal::new(snap));
            }
            Ok(Value::Undefined)
        })
        .method("disableJournal", 0, |this, _, _| {
            this.0.borrow_mut().journal = None;
            Ok(Value::Undefined)
        })
        .method("canUndo", 0, |this, _, _| {
            let can = this
                .0
                .borrow()
                .journal
                .as_ref()
                .is_some_and(DocJournal::can_undo);
            Ok(Value::Bool(can))
        })
        .method("canRedo", 0, |this, _, _| {
            let can = this
                .0
                .borrow()
                .journal
                .as_ref()
                .is_some_and(DocJournal::can_redo);
            Ok(Value::Bool(can))
        })
        .method("undoName", 0, |this, _, _| {
            Ok(this
                .0
                .borrow()
                .journal
                .as_ref()
                .and_then(DocJournal::undo_name)
                .map_or(Value::Null, |s| Value::String(s.to_owned())))
        })
        .method("redoName", 0, |this, _, _| {
            Ok(this
                .0
                .borrow()
                .journal
                .as_ref()
                .and_then(DocJournal::redo_name)
                .map_or(Value::Null, |s| Value::String(s.to_owned())))
        })
        .method("beginOperation", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let mut guard = this.0.borrow_mut();
            if guard.journal.is_none() {
                let snap = guard.edit.file().clone();
                guard.journal = Some(DocJournal::new(snap));
            }
            if let Some(j) = &mut guard.journal {
                j.active_op = Some(JournalOpKind::Named(name));
            }
            Ok(Value::Undefined)
        })
        .method("beginImplicitOperation", 0, |this, _, _| {
            let mut guard = this.0.borrow_mut();
            if let Some(j) = &mut guard.journal {
                j.active_op = Some(JournalOpKind::Implicit);
            }
            Ok(Value::Undefined)
        })
        .method("endOperation", 0, |this, _, _| {
            let mut guard = this.0.borrow_mut();
            let snap = guard.edit.file().clone();
            if let Some(j) = &mut guard.journal {
                match j.active_op.take() {
                    Some(JournalOpKind::Named(name)) => {
                        j.steps.truncate(j.position + 1);
                        j.steps.push((name, snap));
                        j.position += 1;
                    }
                    Some(JournalOpKind::Implicit) => {
                        j.steps[j.position].1 = snap;
                    }
                    None => {}
                }
            }
            Ok(Value::Undefined)
        })
        .method("undo", 0, |this, _, _| {
            let mut guard = this.0.borrow_mut();
            let prev = guard.journal.as_mut().and_then(|j| {
                if j.position == 0 {
                    None
                } else {
                    j.position -= 1;
                    Some(j.steps[j.position].1.clone())
                }
            });
            if let Some(file) = prev {
                guard.edit = Edit::new(&file);
                guard.unsaved_changes = true;
                Ok(Value::Bool(true))
            } else {
                Ok(Value::Bool(false))
            }
        })
        .method("redo", 0, |this, _, _| {
            let mut guard = this.0.borrow_mut();
            let next = guard.journal.as_mut().and_then(|j| {
                if j.position + 1 >= j.steps.len() {
                    None
                } else {
                    j.position += 1;
                    Some(j.steps[j.position].1.clone())
                }
            });
            if let Some(file) = next {
                guard.edit = Edit::new(&file);
                guard.unsaved_changes = true;
                Ok(Value::Bool(true))
            } else {
                Ok(Value::Bool(false))
            }
        })
        // Forms & XFA & Calculate
        .method("hasAcroForm", 0, |this, _, _| {
            let file = this.0.borrow().edit.file().clone();
            Ok(Value::Bool(Form::new(&file).has_form()))
        })
        .method("hasXFA", 0, |this, _, _| {
            let file = this.0.borrow().edit.file().clone();
            Ok(Value::Bool(Form::new(&file).has_xfa()))
        })
        .method("getWidgets", 0, |this, scope, _| {
            let file = this.0.borrow().edit.file().clone();
            let form = Form::new(&file);
            let mut out = Vec::new();
            for field in form.fields() {
                for widget in field.widgets() {
                    if let Some(id) = widget.id() {
                        out.push(Value::Object(scope.create(JsPdfWidget {
                            doc: Rc::clone(&this.0),
                            id,
                        })?));
                    }
                }
            }
            Ok(Value::Array(out))
        })
        .method("calculate", 0, |this, _, _| {
            let (file, limits) = {
                let guard = this.0.borrow();
                (guard.edit.file().clone(), guard.file_state.borrow().limits)
            };
            let form = Form::new(&file);
            if !form.has_form() {
                return Ok(Value::Undefined);
            }
            let cfg = FormScriptConfig {
                mode: ScriptMode::Enabled,
                limits,
                ..FormScriptConfig::default()
            };
            let appearances = Appearances::new(LoaderOptions::default());
            let mut engine = ScriptEngine::new(&file, appearances, cfg, RefusingFormHost)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let _ = engine
                .evaluate("calculate", "this.calculateNow();")
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let updated = engine
                .commit()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Undefined)
        })
        // Whole-document Protect / Rewrite / Optimize transforms
        .method("bake", 2, |this, _, args| {
            let mut opts = BakeOptions::default();
            opts.annotations = val_to_bool(arg(args, 0), true);
            opts.forms = val_to_bool(arg(args, 1), true);
            let file = this.0.borrow().edit.file().clone();
            let (baked, _) = bake(&file, &opts, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(baked);
            Ok(Value::Undefined)
        })
        .method("redact", 1, |this, scope, args| {
            let file = this.0.borrow().edit.file().clone();
            let loader = Loader::new(file.clone(), LoaderOptions::default());
            let mut opts = RedactOptions::default();
            if let Value::Object(obj) = arg(args, 0) {
                let strip_meta = scope.get(obj, "stripMetadata")?;
                if !strip_meta.is_nullish() {
                    opts.scrub_metadata = val_to_bool(&strip_meta, true);
                }
                let needle_val = scope.get(obj, "text")?;
                if !needle_val.is_nullish() {
                    let needle = val_to_string(scope, &needle_val)?;
                    if !needle.is_empty() {
                        let doc = this.0.borrow().snapshot_doc();
                        let hits = doc
                            .search_all([needle.as_str()], &SearchOptions::default())
                            .map_err(|err| ScriptError::error(err.to_string()))?;
                        let areas: Vec<_> = hits
                            .into_iter()
                            .map(|h| rupdf_pdf::protect::RedactionArea::quads(h.page, h.quads))
                            .collect();
                        let (out, rep) = redact(&file, &loader, &areas, &opts, &CancelToken::new())
                            .map_err(|err| ScriptError::error(err.to_string()))?;
                        this.0.borrow_mut().replace_file(out);
                        return Ok(Value::Number(redaction_report_total(&rep) as f64));
                    }
                }
            }
            let (out, rep) = apply_redact_annotations(&file, &loader, &opts, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(out);
            Ok(Value::Number(redaction_report_total(&rep) as f64))
        })
        .method("rewriteImages", 1, |this, scope, args| {
            let mut opts = ImageRewriteOptions::default();
            if let Value::Object(obj) = arg(args, 0) {
                let mut sub = ImageSubSettings::default();
                let dpi_val = scope.get(obj, "dpi")?;
                let thresh_val = scope.get(obj, "thresholdDpi")?;
                if !dpi_val.is_nullish() {
                    let target = val_to_f32(scope, &dpi_val, 150.0)?.max(1.0);
                    let thresh = if thresh_val.is_nullish() {
                        target * 1.25
                    } else {
                        val_to_f32(scope, &thresh_val, target)?.max(target)
                    };
                    sub.target_dpi = Some(target);
                    sub.threshold_dpi = Some(thresh);
                }
                let qual_val = scope.get(obj, "quality")?;
                let fmt_val = scope.get(obj, "compression")?;
                let fmt_s = val_to_string(scope, &fmt_val)?.to_ascii_lowercase();
                let q = val_to_usize(scope, &qual_val, 80)?.clamp(1, 100) as u8;
                match fmt_s.as_str() {
                    "jpeg" | "jpg" => sub.compression = ImageCompression::Jpeg(q),
                    "flate" => sub.compression = ImageCompression::Flate(6),
                    "jp2" | "jpx" => {
                        sub.compression = ImageCompression::Jpeg2000(Jpeg2000Quality::Lossy(q));
                    }
                    _ if !qual_val.is_nullish() => sub.compression = ImageCompression::Jpeg(q),
                    _ => {}
                }
                opts.color = ImageClassSettings::uniform(sub.clone());
                opts.gray = ImageClassSettings::uniform(sub);
            } else if let Some(dpi) = arg(args, 0).as_number()
                && dpi > 0.0
            {
                let mut sub = ImageSubSettings::default();
                let target = dpi as f32;
                sub.target_dpi = Some(target);
                sub.threshold_dpi = Some(target * 1.25);
                opts.color = ImageClassSettings::uniform(sub.clone());
                opts.gray = ImageClassSettings::uniform(sub);
            }
            let file = this.0.borrow().edit.file().clone();
            let loader = Loader::new(file.clone(), LoaderOptions::default());
            let (out, rep) = rewrite_images(&file, &loader, &opts, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(out);
            let res = scope.object()?;
            scope.set(
                &res,
                "imagesInspected",
                &Value::Number(rep.images_inspected as f64),
            )?;
            scope.set(
                &res,
                "imagesRewritten",
                &Value::Number(rep.images_rewritten as f64),
            )?;
            scope.set(&res, "bytesBefore", &Value::Number(rep.bytes_before as f64))?;
            scope.set(&res, "bytesAfter", &Value::Number(rep.bytes_after as f64))?;
            Ok(Value::Object(res))
        })
        .method("subsetFonts", 0, |this, scope, _| {
            let file = this.0.borrow().edit.file().clone();
            let loader = Loader::new(file.clone(), LoaderOptions::default());
            let (out, rep) = resubset_fonts(
                &file,
                &loader,
                &ResubsetOptions::default(),
                &CancelToken::new(),
            )
            .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(out);
            let res = scope.object()?;
            scope.set(
                &res,
                "fontsInspected",
                &Value::Number(rep.fonts_inspected as f64),
            )?;
            scope.set(
                &res,
                "fontsSubsetted",
                &Value::Number(rep.fonts_resubsetted as f64),
            )?;
            scope.set(&res, "bytesBefore", &Value::Number(rep.bytes_before as f64))?;
            scope.set(&res, "bytesAfter", &Value::Number(rep.bytes_after as f64))?;
            Ok(Value::Object(res))
        })
        .method("deduplicate", 0, |this, scope, _| {
            let file = this.0.borrow().edit.file().clone();
            let (out, rep) =
                deduplicate(&file, &DeduplicateOptions::default(), &CancelToken::new())
                    .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(out);
            let res = scope.object()?;
            scope.set(
                &res,
                "mergedObjects",
                &Value::Number(rep.merged_objects as f64),
            )?;
            scope.set(
                &res,
                "mergedStreams",
                &Value::Number(rep.merged_streams as f64),
            )?;
            scope.set(
                &res,
                "savedStreamBytes",
                &Value::Number(rep.saved_stream_bytes as f64),
            )?;
            Ok(Value::Object(res))
        })
        .method("recolor", 1, |this, scope, args| {
            let cs = val_to_colorspace(scope, arg(args, 0))?;
            let target = match cs.kind() {
                ColorSpaceKind::Gray => TargetColors::Gray,
                ColorSpaceKind::Cmyk => TargetColors::Cmyk,
                _ => TargetColors::Rgb,
            };
            let opts = RecolorOptions::new(target);
            let file = this.0.borrow().edit.file().clone();
            let loader = Loader::new(file.clone(), LoaderOptions::default());
            let out = recolor(&file, &loader, &opts, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(out);
            Ok(Value::Undefined)
        })
        .method("trim", 1, |this, scope, args| {
            let box_name = val_to_string(scope, arg(args, 0))?.to_ascii_lowercase();
            let mut opts = TrimOptions::default();
            opts.box_kind = match box_name.as_str() {
                "mediabox" | "media" => PageBox::Media,
                "bleedbox" | "bleed" => PageBox::Bleed,
                "trimbox" | "trim" => PageBox::Trim,
                "artbox" | "art" => PageBox::Art,
                _ => PageBox::Crop,
            };
            let file = this.0.borrow().edit.file().clone();
            let loader = Loader::new(file.clone(), LoaderOptions::default());
            let (trimmed, _) = trim(&file, &loader, &opts, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(trimmed);
            Ok(Value::Undefined)
        })
        .method("poster", 3, |this, scope, args| {
            let (x_div, y_div, overlap, rtl, btt) = if let Value::Object(obj) = arg(args, 0) {
                let x_val = scope.get(obj, "x")?;
                let y_val = scope.get(obj, "y")?;
                let ov_val = scope.get(obj, "overlap")?;
                let x = val_to_usize(scope, &x_val, 1)?.max(1) as u32;
                let y = val_to_usize(scope, &y_val, 1)?.max(1) as u32;
                let ov = val_to_f32(scope, &ov_val, 0.0)?.max(0.0);
                let r = val_to_bool(&scope.get(obj, "rtl")?, false);
                let b = val_to_bool(&scope.get(obj, "bottomToTop")?, false);
                (x, y, ov, r, b)
            } else {
                let x = val_to_usize(scope, arg(args, 0), 1)?.max(1) as u32;
                let y = val_to_usize(scope, arg(args, 1), 1)?.max(1) as u32;
                let ov = val_to_f32(scope, arg(args, 2), 0.0)?.max(0.0);
                (x, y, ov, false, false)
            };
            let mut opts = PosterOptions::new(x_div, y_div);
            opts.overlap = overlap;
            if rtl {
                opts.horizontal = HorizontalOrder::RightToLeft;
            }
            if btt {
                opts.vertical = VerticalOrder::BottomToTop;
            }
            let file = this.0.borrow().edit.file().clone();
            let out = poster(&file, &opts, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(out);
            Ok(Value::Undefined)
        })
        .method("audit", 0, |this, scope, _| {
            let file = this.0.borrow().edit.file().clone();
            let report = audit(&file, 10, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let obj = scope.object()?;
            scope.set(&obj, "fileBytes", &Value::Number(report.file_bytes as f64))?;
            scope.set(
                &obj,
                "totalObjects",
                &Value::Number(report.total_objects as f64),
            )?;
            scope.set(
                &obj,
                "reachableObjects",
                &Value::Number(report.reachable_objects as f64),
            )?;
            scope.set(
                &obj,
                "unusedObjects",
                &Value::Number(report.unused_objects as f64),
            )?;
            scope.set(
                &obj,
                "unusedBytes",
                &Value::Number(report.unused_bytes as f64),
            )?;
            Ok(Value::Object(obj))
        })
        // XFDF & FDF interchange
        .method("exportXFDF", 1, |this, scope, args| {
            let mut opts = ExportOptions::default();
            opts.scope = parse_exchange_scope(scope, arg(args, 0))?;
            let file = this.0.borrow().edit.file().clone();
            let xml =
                export_xfdf(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::String(xml))
        })
        .method("importXFDF", 2, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            let mut opts = ImportOptions::default();
            opts.scope = parse_exchange_scope(scope, arg(args, 1))?;
            let file = this.0.borrow().edit.file().clone();
            let (updated, rep) = import_xfdf(&file, &bytes, &opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Number(
                (rep.fields_updated + rep.annotations_imported) as f64,
            ))
        })
        .method("exportFDF", 1, |this, scope, args| {
            let mut opts = ExportOptions::default();
            opts.scope = parse_exchange_scope(scope, arg(args, 0))?;
            let file = this.0.borrow().edit.file().clone();
            let fdf =
                export_fdf(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(fdf.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(fdf))?))
        })
        .method("importFDF", 2, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            let mut opts = ImportOptions::default();
            opts.scope = parse_exchange_scope(scope, arg(args, 1))?;
            let file = this.0.borrow().edit.file().clone();
            let (updated, rep) = import_fdf(&file, &bytes, &opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Number(
                (rep.fields_updated + rep.annotations_imported) as f64,
            ))
        })
        // Embedded files, Portfolio / Collection, and ZUGFeRD / Factur-X invoices
        .method("countEmbeddedFiles", 0, |this, _, _| {
            let file = this.0.borrow().edit.file().clone();
            Ok(Value::Number(list_attachments(&file).len() as f64))
        })
        .method("getEmbeddedFiles", 0, |this, scope, _| {
            let file = this.0.borrow().edit.file().clone();
            let list = list_attachments(&file);
            let mut out = Vec::with_capacity(list.len());
            for (key, spec) in list {
                let obj = scope.object()?;
                scope.set(&obj, "key", &Value::String(key))?;
                scope.set(&obj, "filename", &Value::String(spec.name.clone()))?;
                scope.set(
                    &obj,
                    "description",
                    &spec
                        .description
                        .as_ref()
                        .map_or(Value::Null, |d| Value::String(d.clone())),
                )?;
                scope.set(
                    &obj,
                    "mimeType",
                    &spec
                        .mime_type
                        .as_ref()
                        .map_or(Value::Null, |m| Value::String(m.clone())),
                )?;
                if let Some(decoded) = spec.data(&file) {
                    let data = decoded.data;
                    scope.charge(data.len())?;
                    scope.set(&obj, "size", &Value::Number(data.len() as f64))?;
                    let buf = scope.create(JsBuffer::new(data))?;
                    scope.set(&obj, "data", &Value::Object(buf))?;
                } else {
                    scope.set(&obj, "size", &Value::Number(0.0))?;
                    scope.set(&obj, "data", &Value::Null)?;
                }
                out.push(Value::Object(obj));
            }
            Ok(Value::Array(out))
        })
        .method("getEmbeddedFile", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let file = this.0.borrow().edit.file().clone();
            for (key, spec) in list_attachments(&file) {
                if key == name || spec.name == name {
                    if let Some(decoded) = spec.data(&file) {
                        let bytes = decoded.data;
                        scope.charge(bytes.len())?;
                        return Ok(Value::Object(scope.create(JsBuffer::new(bytes))?));
                    }
                    return Ok(Value::Null);
                }
            }
            Ok(Value::Null)
        })
        .method("addEmbeddedFile", 4, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            if name.is_empty() {
                return Err(ScriptError::type_error(
                    "addEmbeddedFile(name, data, mimeType?, description?) requires a filename",
                ));
            }
            let bytes = val_to_bytes(scope, arg(args, 1))?;
            let mut spec = FileSpec::default();
            spec.name = name;
            if args.len() >= 3 && !args[2].is_nullish() {
                let mt = val_to_string(scope, &args[2])?;
                if !mt.is_empty() {
                    spec.mime_type = Some(mt);
                }
            }
            if args.len() >= 4 && !args[3].is_nullish() {
                let desc = val_to_string(scope, &args[3])?;
                if !desc.is_empty() {
                    spec.description = Some(desc);
                }
            }
            let file = this.0.borrow().edit.file().clone();
            let updated = attach_file(&file, &spec, &bytes, None);
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Undefined)
        })
        .method("deleteEmbeddedFile", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let file = this.0.borrow().edit.file().clone();
            let (updated, removed) = remove_attachment(&file, &name);
            if removed {
                this.0.borrow_mut().replace_file(updated);
            }
            Ok(Value::Bool(removed))
        })
        .method("getCollection", 0, |this, scope, _| {
            let file = this.0.borrow().edit.file().clone();
            let Some(col) = read_collection(&file) else {
                return Ok(Value::Null);
            };
            let view = match col.view {
                CollectionView::Details => "details",
                CollectionView::Tile => "tile",
                CollectionView::Hidden => "hidden",
                CollectionView::Custom => "custom",
            };
            let obj = scope.object()?;
            scope.set(&obj, "view", &Value::String(view.to_owned()))?;
            scope.set(
                &obj,
                "initialDocument",
                &col.initial_document.map_or(Value::Null, Value::String),
            )?;
            Ok(Value::Object(obj))
        })
        .method("setCollection", 2, |this, scope, args| {
            let first = arg(args, 0);
            if first.is_nullish() {
                let file = this.0.borrow().edit.file().clone();
                let updated = remove_collection(&file);
                this.0.borrow_mut().replace_file(updated);
                return Ok(Value::Undefined);
            }
            let mut col = Collection::default();
            if let Value::Object(obj) = first {
                let v = scope.get(obj, "view")?;
                let init = scope.get(obj, "initialDocument")?;
                if !v.is_nullish() {
                    col.view = parse_collection_view(&val_to_string(scope, &v)?);
                }
                if !init.is_nullish() {
                    col.initial_document = Some(val_to_string(scope, &init)?);
                }
            } else {
                col.view = parse_collection_view(&val_to_string(scope, first)?);
                if args.len() >= 2 && !args[1].is_nullish() {
                    col.initial_document = Some(val_to_string(scope, &args[1])?);
                }
            }
            let file = this.0.borrow().edit.file().clone();
            let updated = set_collection(&file, &col);
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Undefined)
        })
        .method("removeCollection", 0, |this, _, _| {
            let file = this.0.borrow().edit.file().clone();
            let updated = remove_collection(&file);
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Undefined)
        })
        .method("getInvoice", 0, |this, scope, _| {
            let file = this.0.borrow().edit.file().clone();
            let Some(inv) =
                read_invoice(&file).map_err(|err| ScriptError::error(err.to_string()))?
            else {
                return Ok(Value::Null);
            };
            let obj = scope.object()?;
            scope.set(
                &obj,
                "standard",
                &Value::String(format!("{:?}", inv.standard)),
            )?;
            scope.set(
                &obj,
                "profile",
                &Value::String(inv.profile.conformance_level().to_owned()),
            )?;
            scope.set(&obj, "filename", &Value::String(inv.filename))?;
            scope.set(
                &obj,
                "xml",
                &Value::String(String::from_utf8_lossy(&inv.xml).into_owned()),
            )?;
            scope.set(
                &obj,
                "invoiceNumber",
                &inv.invoice_number.map_or(Value::Null, Value::String),
            )?;
            scope.set(
                &obj,
                "issueDate",
                &inv.issue_date.map_or(Value::Null, Value::String),
            )?;
            scope.set(
                &obj,
                "sellerName",
                &inv.seller_name.map_or(Value::Null, Value::String),
            )?;
            scope.set(
                &obj,
                "buyerName",
                &inv.buyer_name.map_or(Value::Null, Value::String),
            )?;
            scope.set(
                &obj,
                "currency",
                &inv.currency.map_or(Value::Null, Value::String),
            )?;
            scope.set(
                &obj,
                "grandTotal",
                &inv.grand_total.map_or(Value::Null, Value::String),
            )?;
            scope.set(
                &obj,
                "duePayable",
                &inv.due_payable.map_or(Value::Null, Value::String),
            )?;
            Ok(Value::Object(obj))
        })
        .method("embedInvoice", 3, |this, scope, args| {
            let xml_bytes = val_to_bytes(scope, arg(args, 0))?;
            let mut standard = InvoiceStandard::FacturX;
            let mut profile = InvoiceProfile::En16931;
            let mut filename: Option<String> = None;
            if let Value::Object(opt_obj) = arg(args, 1) {
                let st_val = scope.get(opt_obj, "standard")?;
                if !st_val.is_nullish() {
                    standard = parse_invoice_standard(&val_to_string(scope, &st_val)?);
                }
                let pr_val = scope.get(opt_obj, "profile")?;
                if !pr_val.is_nullish() {
                    profile = InvoiceProfile::from_guideline(&val_to_string(scope, &pr_val)?);
                }
                let fn_val = scope.get(opt_obj, "filename")?;
                if !fn_val.is_nullish() {
                    filename = Some(val_to_string(scope, &fn_val)?);
                }
            } else {
                if !arg(args, 1).is_nullish() {
                    standard = parse_invoice_standard(&val_to_string(scope, arg(args, 1))?);
                }
                if !arg(args, 2).is_nullish() {
                    profile = InvoiceProfile::from_guideline(&val_to_string(scope, arg(args, 2))?);
                }
            }
            let mut opts = EmbedInvoiceOptions::new(standard, profile, xml_bytes);
            opts.filename = filename;

            // Ensure catalog version is <= 1.7 as required by PDF/A-3b Factur-X / ZUGFeRD.
            let mut file = this.0.borrow().edit.file().clone();
            if file.version() > PdfVersion::new(1, 7) {
                let mut down_edit = Edit::new(&file);
                down_edit.update_root(|r| {
                    r.set("Version", PdfObject::name("1.7"));
                });
                let mut rewritten = write_pdf_file(&down_edit.commit(), &WriteOptions::default())
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                if rewritten.starts_with(b"%PDF-2.") && rewritten.len() >= 8 {
                    rewritten[5..8].copy_from_slice(b"1.7");
                }
                file = PdfFile::open(Arc::from(rewritten), &PdfOpenOptions::default())
                    .map_err(|err| ScriptError::error(err.to_string()))?;
            }
            let updated =
                embed_invoice(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(updated);
            Ok(Value::Undefined)
        })
        // OCR invisible searchable text layer
        .method("addOcrLayer", 1, |this, scope, args| {
            let mut ocr_opts = OcrOptions::default();
            let mut model_dirs: Vec<PathBuf> = Vec::new();
            let mut use_template = false;

            if let Value::Object(obj) = arg(args, 0) {
                let lang_v = scope.get(obj, "language")?;
                if !lang_v.is_nullish() {
                    let s = val_to_string(scope, &lang_v)?;
                    ocr_opts.language = LanguageSpec::parse(&s)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                }
                let dpi_v = scope.get(obj, "dpi")?;
                if !dpi_v.is_nullish() {
                    ocr_opts.dpi = val_to_f32(scope, &dpi_v, 300.0)?.clamp(72.0, 600.0);
                }
                let dir_v = scope.get(obj, "modelDir")?;
                if !dir_v.is_nullish() {
                    let p = val_to_string(scope, &dir_v)?;
                    let resolved = this.0.borrow().file_state.borrow().check_path(&p, false)?;
                    model_dirs.push(resolved);
                }
                let tmpl_v = scope.get(obj, "template")?;
                if val_to_bool(&tmpl_v, false) {
                    use_template = true;
                    ocr_opts.engine = OcrEngineKind::Template;
                }
            } else if !arg(args, 0).is_nullish() {
                let lang = val_to_string(scope, arg(args, 0))?;
                if !lang.is_empty() {
                    ocr_opts.language = LanguageSpec::parse(&lang)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                }
            }

            let (doc, limits, font_lib) = {
                let guard = this.0.borrow();
                let st = guard.file_state.borrow();
                (
                    guard.snapshot_doc(),
                    st.limits,
                    Arc::clone(&st.font_library),
                )
            };

            let engine: Box<dyn rupdf_ocr::OcrEngine> = if use_template || model_dirs.is_empty() {
                let helv = font_lib
                    .standard14("Helvetica")
                    .ok_or_else(|| ScriptError::error("standard Helvetica font unavailable"))?;
                Box::new(
                    TemplateOcrEngine::from_font(&helv, rupdf_ocr::DEFAULT_LATIN_CHARSET)
                        .map_err(|err| ScriptError::error(err.to_string()))?,
                )
            } else {
                build_ocr_engine(&CliOcrEngineRequest {
                    model_dirs: &model_dirs,
                    language: &ocr_opts.language,
                    engine_kind: ocr_opts.engine,
                    explicit_template: use_template,
                    custom_font: None,
                    limits: &limits,
                })
                .map_err(|err| ScriptError::error(err.to_string()))?
                .0
            };

            let ocr_res = ocr_document(&doc, None, engine.as_ref(), &ocr_opts, None)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let orig_bytes = write_pdf_file(
                &this.0.borrow().edit.file().clone(),
                &WriteOptions::default(),
            )
            .map_err(|err| ScriptError::error(err.to_string()))?;
            let pdf_bytes = write_ocr_output(
                &ocr_res,
                OcrOutputFormat::OcrPdf,
                orig_bytes,
                &OcrWriteOptions::default(),
            )
            .map_err(|err| ScriptError::error(err.to_string()))?;
            let reopened = PdfFile::open(Arc::from(pdf_bytes), &PdfOpenOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(reopened);
            Ok(Value::Number(ocr_res.pages.len() as f64))
        })
        // Optional Content Layers (OCGs)
        .method("countLayers", 0, |this, _, _| {
            let mut guard = this.0.borrow_mut();
            let count = guard.ensure_layers().layers().layers().len();
            Ok(Value::Number(count as f64))
        })
        .method("getLayers", 0, |this, scope, _| {
            let rows: Vec<(ObjRef, String, bool)> = {
                let mut guard = this.0.borrow_mut();
                let ls = guard.ensure_layers();
                ls.layers()
                    .layers()
                    .iter()
                    .map(|l| {
                        let vis = ls.visibility(l.id) != Some(LayerVisibility::Hidden);
                        (l.id, l.name.clone(), vis)
                    })
                    .collect()
            };
            let mut out = Vec::with_capacity(rows.len());
            for (idx, (id, name, visible)) in rows.into_iter().enumerate() {
                let obj = scope.object()?;
                scope.set(&obj, "index", &Value::Number(idx as f64))?;
                scope.set(&obj, "id", &Value::Number(f64::from(id.number)))?;
                scope.set(&obj, "name", &Value::String(name))?;
                scope.set(&obj, "visible", &Value::Bool(visible))?;
                let pdf_obj = scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?;
                scope.set(&obj, "object", &Value::Object(pdf_obj))?;
                out.push(Value::Object(obj));
            }
            Ok(Value::Array(out))
        })
        .method("isLayerVisible", 1, |this, scope, args| {
            let id = resolve_layer_ref(scope, &this.0, arg(args, 0))?;
            let mut guard = this.0.borrow_mut();
            let vis = guard.ensure_layers().visibility(id) != Some(LayerVisibility::Hidden);
            Ok(Value::Bool(vis))
        })
        .method("setLayerVisible", 2, |this, scope, args| {
            let id = resolve_layer_ref(scope, &this.0, arg(args, 0))?;
            let on = val_to_bool(arg(args, 1), true);
            let mut guard = this.0.borrow_mut();
            guard.ensure_layers().set_visibility(
                id,
                if on {
                    LayerVisibility::Shown
                } else {
                    LayerVisibility::Hidden
                },
            );
            guard.sync_layers_to_catalog();
            Ok(Value::Undefined)
        })
        .method("countLayerConfigs", 0, |this, _, _| {
            let mut guard = this.0.borrow_mut();
            let count = guard.ensure_layers().layers().configurations().len();
            Ok(Value::Number(count as f64))
        })
        .method("enableLayerConfig", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let mut guard = this.0.borrow_mut();
            let ok = guard.ensure_layers().select_configuration(idx);
            if ok {
                guard.sync_layers_to_catalog();
            }
            Ok(Value::Bool(ok))
        })
        // Validation & Digital Signatures
        .method("validate", 1, |this, scope, args| {
            let target = parse_js_conformance(scope, arg(args, 0))?;
            let doc = this.0.borrow().snapshot_doc();
            validate_doc_to_js(scope, &doc, target)
        })
        .method("countSignatures", 0, |this, _, _| {
            let file = this.0.borrow().edit.file().clone();
            let count = Form::new(&file)
                .fields()
                .iter()
                .filter(|f| f.kind() == Some(FieldKind::Signature) && f.is_signed())
                .count();
            Ok(Value::Number(count as f64))
        })
        .method("verifySignatures", 1, |this, scope, args| {
            let file = this.0.borrow().edit.file().clone();
            let mut opts = VerifyOptions::default();
            if !arg(args, 0).is_nullish() {
                let pem = val_to_bytes(scope, arg(args, 0))?;
                opts.roots = rupdf_pdf::protect::Certificate::all_from_pem(&pem);
            }
            let reports = if file.source().is_empty() {
                let materialized = write_pdf_file(&file, &WriteOptions::default())
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                let reopened = PdfFile::open(Arc::from(materialized), &PdfOpenOptions::default())
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                verify(&reopened, &opts).map_err(|err| ScriptError::error(err.to_string()))?
            } else {
                verify(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?
            };
            let mut out = Vec::with_capacity(reports.len());
            for rep in &reports {
                out.push(signature_report_to_js(scope, rep)?);
            }
            Ok(Value::Array(out))
        })
        .method("sign", 2, |this, scope, args| {
            let Value::Object(signer_obj) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "PDFDocument.sign(signer, options?) requires a PDFPKCS7Signer",
                ));
            };
            let js_signer = scope
                .host_value::<JsPdfPkcs7Signer>(signer_obj)
                .ok_or_else(|| {
                    ScriptError::type_error("first argument must be a PDFPKCS7Signer")
                })?;
            let signer = Arc::clone(&js_signer.signer);
            let mut opts = SignOptions::default();
            opts.level = SignatureLevel::PadesBB;
            if let Value::Object(opt_obj) = arg(args, 1) {
                let fld = scope.get(opt_obj, "field")?;
                if !fld.is_nullish() {
                    opts.field_name = Some(val_to_string(scope, &fld)?);
                }
                let reason = scope.get(opt_obj, "reason")?;
                if !reason.is_nullish() {
                    opts.reason = Some(val_to_string(scope, &reason)?);
                }
                let loc = scope.get(opt_obj, "location")?;
                if !loc.is_nullish() {
                    opts.location = Some(val_to_string(scope, &loc)?);
                }
            } else if !arg(args, 1).is_nullish() {
                opts.field_name = Some(val_to_string(scope, arg(args, 1))?);
            }
            let file = this.0.borrow().edit.file().clone();
            let signed = sign_document(&file, signer.as_ref(), &opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_signed_file(signed);
            Ok(Value::Bool(true))
        })
        .method("clearSignature", 1, |this, scope, args| {
            let field_name = val_to_string(scope, arg(args, 0))?;
            let file = this.0.borrow().edit.file().clone();
            let cleared = clear_signature(&file, &field_name)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.0.borrow_mut().replace_file(cleared);
            Ok(Value::Undefined)
        })
        // Persistence
        .method("save", 2, |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let raw_opts = val_to_string(scope, arg(args, 1))?;
            let opts = parse_pdf_save_options(scope, arg(args, 1))?;
            let (file, verbatim) = {
                let guard = this.0.borrow();
                (guard.edit.file().clone(), guard.signed_verbatim)
            };
            let out = if raw_opts.trim().is_empty() && verbatim && !file.source().is_empty() {
                file.source().to_vec()
            } else {
                write_pdf_file(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?
            };
            let fs_state = Rc::clone(&this.0.borrow().file_state);
            fs_state.borrow().write_file(&path, &out)?;
            this.0.borrow_mut().unsaved_changes = false;
            Ok(Value::Undefined)
        })
        .method("saveToBuffer", 1, |this, scope, args| {
            let raw_opts = val_to_string(scope, arg(args, 0))?;
            let opts = parse_pdf_save_options(scope, arg(args, 0))?;
            let (file, verbatim) = {
                let guard = this.0.borrow();
                (guard.edit.file().clone(), guard.signed_verbatim)
            };
            let out = if raw_opts.trim().is_empty() && verbatim && !file.source().is_empty() {
                file.source().to_vec()
            } else {
                write_pdf_file(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?
            };
            scope.charge(out.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(out))?))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object PDFDocument({} pages)]",
                this.0.borrow().edit.file().page_count()
            )))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "PDFDocument")? else {
            return Ok(());
        };
        set_fn(scope, &ctor, "openDocument", 2, move |scope, args| {
            let pdf = open_pdf_from_args(scope, args, &open_state)?;
            Ok(Value::Object(scope.create(JsPdfDocument(pdf))?))
        })?;
        Ok(())
    })
}

fn parse_collection_view(text: &str) -> CollectionView {
    match text.trim().to_ascii_lowercase().as_str() {
        "t" | "tile" | "tiles" => CollectionView::Tile,
        "h" | "hidden" | "hide" => CollectionView::Hidden,
        "c" | "custom" => CollectionView::Custom,
        _ => CollectionView::Details,
    }
}

fn parse_invoice_standard(text: &str) -> InvoiceStandard {
    match text.trim().to_ascii_lowercase().as_str() {
        "zugferd1" | "zugferd-1" | "zf1" => InvoiceStandard::Zugferd1,
        "zugferd2" | "zugferd" | "zugferd-2" => InvoiceStandard::Zugferd2,
        "xrechnung" => InvoiceStandard::XRechnung,
        "orderx" | "order-x" => InvoiceStandard::OrderX,
        _ => InvoiceStandard::FacturX,
    }
}

fn parse_pdf_save_options(scope: &mut Scope<'_>, v: &Value) -> Result<WriteOptions, ScriptError> {
    let mut opts = WriteOptions::default();
    let text = val_to_string(scope, v)?;
    for raw in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (key, val) = raw.split_once('=').unwrap_or((raw, ""));
        match key.to_ascii_lowercase().as_str() {
            "compress" => {
                opts.streams = StreamMode::Compress;
            }
            "compress-images" => {
                opts.streams = StreamMode::Compress;
                opts.compress_images = Some(val.is_empty() || val != "no");
            }
            "compress-fonts" => {
                opts.streams = StreamMode::Compress;
                opts.compress_fonts = Some(val.is_empty() || val != "no");
            }
            "decompress" => opts.streams = StreamMode::Decompress,
            "ascii" => opts.ascii = true,
            "pretty" => opts.pretty = true,
            "linear" | "linearize" => opts.linearize = true,
            "incremental" => {
                opts.mode = if val.eq_ignore_ascii_case("no") {
                    WriteMode::Snapshot
                } else {
                    WriteMode::Incremental
                };
            }
            "snapshot" => opts.mode = WriteMode::Snapshot,
            "objstms" | "object-streams" => opts.object_streams = val.is_empty() || val != "no",
            "garbage" => {
                let level = val.parse::<u8>().unwrap_or(1);
                opts.garbage = match level {
                    0 => Garbage::None,
                    1 => Garbage::Unused,
                    2 => Garbage::Compact,
                    3 => Garbage::MergeDuplicates,
                    _ => Garbage::MergeStreams,
                };
            }
            _ => {}
        }
    }
    Ok(opts)
}

/// Global `validate(doc, level?)` implementation supporting both `PDFDocument` and `Document`.
pub(crate) fn js_validate_global(
    scope: &mut Scope<'_>,
    args: &[Value],
) -> Result<Value, ScriptError> {
    let Value::Object(doc_obj) = arg(args, 0) else {
        return Err(ScriptError::type_error(
            "validate(doc, level?) requires a PDFDocument or Document",
        ));
    };
    let snapshot = if let Some(pdf_doc) = scope.host_value::<JsPdfDocument>(doc_obj) {
        pdf_doc.0.borrow().snapshot_doc()
    } else if let Some(gen_doc) = scope.host_value::<JsDocument>(doc_obj) {
        gen_doc.doc.borrow().clone()
    } else {
        return Err(ScriptError::type_error(
            "validate(doc, level?) requires a PDFDocument or Document",
        ));
    };
    let target = parse_js_conformance(scope, arg(args, 1))?;
    validate_doc_to_js(scope, &snapshot, target)
}

fn parse_js_conformance(scope: &mut Scope<'_>, v: &Value) -> Result<Conformance, ScriptError> {
    let mut target = Conformance::default();
    match v {
        Value::Undefined | Value::Null => Ok(target),
        Value::Object(obj) => {
            let pdfa_val = scope.get(obj, "pdfa")?;
            if !pdfa_val.is_nullish() {
                let s = val_to_string(scope, &pdfa_val)?;
                apply_conformance_token(&mut target, &s)?;
            }
            let pdfua_val = scope.get(obj, "pdfua")?;
            if !pdfua_val.is_nullish() {
                let s = val_to_string(scope, &pdfua_val)?;
                let normalized = match s.trim().to_ascii_lowercase().as_str() {
                    "1" => "pdfua-1".to_owned(),
                    "2" => "pdfua-2".to_owned(),
                    other => other.to_owned(),
                };
                apply_conformance_token(&mut target, &normalized)?;
            }
            Ok(target)
        }
        other => {
            let raw = val_to_string(scope, other)?;
            for tok in raw
                .split([',', '+', ' '])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                apply_conformance_token(&mut target, tok)?;
            }
            Ok(target)
        }
    }
}

fn apply_conformance_token(target: &mut Conformance, tok: &str) -> Result<(), ScriptError> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "" | "pdf" | "syntax" | "none" | "default" => {}
        "1b" | "a-1b" | "pdfa-1b" | "pdf/a-1b" => target.pdf_a = Some(PdfALevel::A1b),
        "2b" | "a-2b" | "pdfa-2b" | "pdf/a-2b" => target.pdf_a = Some(PdfALevel::A2b),
        "2u" | "a-2u" | "pdfa-2u" | "pdf/a-2u" => target.pdf_a = Some(PdfALevel::A2u),
        "3b" | "a-3b" | "pdfa-3b" | "pdf/a-3b" => target.pdf_a = Some(PdfALevel::A3b),
        "4" | "a-4" | "pdfa-4" | "pdf/a-4" => target.pdf_a = Some(PdfALevel::A4),
        "4f" | "a-4f" | "pdfa-4f" | "pdf/a-4f" => target.pdf_a = Some(PdfALevel::A4f),
        "ua-1" | "ua1" | "pdfua-1" | "pdf/ua-1" => target.pdf_ua = Some(PdfUaLevel::Ua1),
        "ua-2" | "ua2" | "pdfua-2" | "pdf/ua-2" => target.pdf_ua = Some(PdfUaLevel::Ua2),
        other => {
            return Err(ScriptError::range_error(format!(
                "unknown conformance profile {other:?}"
            )));
        }
    }
    Ok(())
}

fn validate_doc_to_js(
    scope: &mut Scope<'_>,
    doc: &Document,
    target: Conformance,
) -> Result<Value, ScriptError> {
    let rep =
        validate_pdf_detailed(doc, target).map_err(|err| ScriptError::error(err.to_string()))?;
    let obj = scope.object()?;
    scope.set(&obj, "valid", &Value::Bool(rep.is_valid()))?;
    scope.set(
        &obj,
        "conformance",
        &Value::String(rep.conformance.conformance.to_string()),
    )?;
    scope.set(
        &obj,
        "violationCount",
        &Value::Number(rep.conformance.violations.len() as f64),
    )?;
    scope.set(
        &obj,
        "syntaxProblemCount",
        &Value::Number(rep.syntax.problems.len() as f64),
    )?;

    let mut violations = Vec::with_capacity(rep.conformance.violations.len());
    for v in &rep.conformance.violations {
        let entry = scope.object()?;
        scope.set(&entry, "standard", &Value::String(v.standard.to_owned()))?;
        scope.set(&entry, "clause", &Value::String(v.clause.to_owned()))?;
        scope.set(&entry, "message", &Value::String(v.message.clone()))?;
        let obj_val = v.object.map_or(Value::Null, |id| {
            Value::String(format!("{} {} R", id.number, id.generation))
        });
        scope.set(&entry, "object", &obj_val)?;
        violations.push(Value::Object(entry));
    }
    scope.set(&obj, "violations", &Value::Array(violations))?;

    let mut syntax_problems = Vec::with_capacity(rep.syntax.problems.len());
    for p in &rep.syntax.problems {
        let entry = scope.object()?;
        scope.set(&entry, "message", &Value::String(p.message.clone()))?;
        scope.set(&entry, "isFixed", &Value::Bool(p.is_fixed))?;
        let obj_val = p.object.map_or(Value::Null, |id| {
            Value::String(format!("{} {} R", id.number, id.generation))
        });
        scope.set(&entry, "object", &obj_val)?;
        syntax_problems.push(Value::Object(entry));
    }
    scope.set(&obj, "syntaxProblems", &Value::Array(syntax_problems))?;

    Ok(Value::Object(obj))
}

fn pdf_obj_container_len(obj: &PdfObject) -> usize {
    match obj {
        PdfObject::Array(a) => a.len(),
        PdfObject::Dict(d) => d.len(),
        PdfObject::Stream(s) => s.dict.len(),
        _ => 0,
    }
}

fn register_pdf_object(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfObject>::new("PDFObject")
        .constructor(0, |_, _| Ok(JsPdfObject::direct(PdfObject::Null)))
        .property("length", |this, _| {
            Ok(Value::Number(pdf_obj_container_len(&this.resolved()) as f64))
        })
        .method("getLength", 0, |this, _, _| {
            Ok(Value::Number(pdf_obj_container_len(&this.resolved()) as f64))
        })
        .method("count", 0, |this, _, _| {
            Ok(Value::Number(pdf_obj_container_len(&this.resolved()) as f64))
        })
        .method("isNull", 0, |this, _, _| {
            Ok(Value::Bool(this.resolved().is_null()))
        })
        .method("isBoolean", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.resolved(), PdfObject::Bool(_))))
        })
        .method("isInteger", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.resolved(), PdfObject::Int(_))))
        })
        .method("isReal", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.resolved(), PdfObject::Real(_))))
        })
        .method("isNumber", 0, |this, _, _| {
            Ok(Value::Bool(matches!(
                this.resolved(),
                PdfObject::Int(_) | PdfObject::Real(_)
            )))
        })
        .method("isName", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.resolved(), PdfObject::Name(_))))
        })
        .method("isString", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.resolved(), PdfObject::String(_))))
        })
        .method("isArray", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.resolved(), PdfObject::Array(_))))
        })
        .method("isDictionary", 0, |this, _, _| {
            Ok(Value::Bool(matches!(
                this.resolved(),
                PdfObject::Dict(_) | PdfObject::Stream(_)
            )))
        })
        .method("isIndirect", 0, |this, _, _| {
            Ok(Value::Bool(matches!(
                this.0,
                PdfObjectBacking::Indirect { .. }
            )))
        })
        .method("isStream", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.resolved(), PdfObject::Stream(_))))
        })
        .method("asBoolean", 0, |this, _, _| {
            Ok(Value::Bool(this.resolved().as_bool().unwrap_or(false)))
        })
        .method("asInteger", 0, |this, _, _| {
            Ok(Value::Number(this.resolved().as_int().unwrap_or(0) as f64))
        })
        .method("asReal", 0, |this, _, _| {
            Ok(Value::Number(this.resolved().as_f64().unwrap_or(0.0)))
        })
        .method("asFloat", 0, |this, _, _| {
            Ok(Value::Number(this.resolved().as_f64().unwrap_or(0.0)))
        })
        .method("asNumber", 0, |this, _, _| {
            Ok(Value::Number(this.resolved().as_f64().unwrap_or(0.0)))
        })
        .method("asName", 0, |this, _, _| {
            Ok(Value::String(
                this.resolved()
                    .as_name()
                    .map_or_else(String::new, |n| n.to_text().into_owned()),
            ))
        })
        .method("asString", 0, |this, _, _| {
            let val = match this.resolved() {
                PdfObject::String(s) => s.to_text(),
                PdfObject::Name(n) => n.to_text().into_owned(),
                other => format_object(&other, FormatStyle::Compact, false),
            };
            Ok(Value::String(val))
        })
        .method("asByteString", 0, |this, scope, _| {
            let bytes = match this.resolved() {
                PdfObject::String(s) => s.as_bytes().to_vec(),
                _ => Vec::new(),
            };
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("asIndirect", 0, |this, _, _| {
            let num = match &this.0 {
                PdfObjectBacking::Indirect { id, .. } => i64::from(id.number),
                _ => 0,
            };
            Ok(Value::Number(num as f64))
        })
        .method("getIndirect", 0, |this, _, _| {
            let num = match &this.0 {
                PdfObjectBacking::Indirect { id, .. } => i64::from(id.number),
                _ => 0,
            };
            Ok(Value::Number(num as f64))
        })
        .method("asGeneration", 0, |this, _, _| {
            let gen_num = match &this.0 {
                PdfObjectBacking::Indirect { id, .. } => i64::from(id.generation),
                _ => 0,
            };
            Ok(Value::Number(gen_num as f64))
        })
        .method("resolve", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsPdfObject::direct(this.resolved()))?,
            ))
        })
        .method("has", 1, |this, scope, args| {
            let key_arg = arg(args, 0);
            let exists = match this.resolved() {
                PdfObject::Array(items) => {
                    let idx = val_to_usize(scope, key_arg, usize::MAX)?;
                    idx < items.len()
                }
                PdfObject::Dict(dict) => {
                    let key = val_to_string(scope, key_arg)?;
                    dict.contains_key(&key)
                }
                PdfObject::Stream(stream) => {
                    let key = val_to_string(scope, key_arg)?;
                    stream.dict.contains_key(&key)
                }
                _ => false,
            };
            Ok(Value::Bool(exists))
        })
        .method("get", 1, |this, scope, args| {
            let key_arg = arg(args, 0);
            let target = match this.resolved() {
                PdfObject::Array(items) => {
                    let idx = val_to_usize(scope, key_arg, 0)?;
                    items.get(idx).cloned().unwrap_or(PdfObject::Null)
                }
                PdfObject::Dict(dict) => {
                    let key = val_to_string(scope, key_arg)?;
                    dict.get(&key).cloned().unwrap_or(PdfObject::Null)
                }
                PdfObject::Stream(stream) => {
                    let key = val_to_string(scope, key_arg)?;
                    stream.dict.get(&key).cloned().unwrap_or(PdfObject::Null)
                }
                _ => PdfObject::Null,
            };
            if let PdfObject::Reference(id) = target
                && let Some(doc) = this.doc_ref()
            {
                return Ok(Value::Object(scope.create(JsPdfObject::indirect(doc, id))?));
            }
            Ok(Value::Object(scope.create(JsPdfObject::direct(target))?))
        })
        .method("put", 2, |this, scope, args| {
            let key_arg = arg(args, 0);
            let new_val = js_value_to_pdf_object(scope, arg(args, 1), 0)?;
            match &this.0 {
                PdfObjectBacking::Trailer { doc } => {
                    let key = val_to_string(scope, key_arg)?;
                    let opt = if new_val.is_null() {
                        None
                    } else {
                        Some(new_val)
                    };
                    let mut guard = doc.borrow_mut();
                    guard.edit.set_trailer_entry(&key, opt);
                    guard.unsaved_changes = true;
                }
                PdfObjectBacking::Indirect { doc, id } => {
                    let current = doc.borrow().edit.file().object(*id);
                    let updated = mutate_pdf_container(current, scope, key_arg, new_val)?;
                    let mut guard = doc.borrow_mut();
                    guard.edit.set(*id, updated);
                    guard.unsaved_changes = true;
                }
                PdfObjectBacking::Direct(cell) => {
                    let current = cell.borrow().clone();
                    let updated = mutate_pdf_container(current, scope, key_arg, new_val)?;
                    *cell.borrow_mut() = updated;
                }
            }
            Ok(Value::Undefined)
        })
        .method("delete", 1, |this, scope, args| {
            let key_arg = arg(args, 0);
            match &this.0 {
                PdfObjectBacking::Trailer { doc } => {
                    let key = val_to_string(scope, key_arg)?;
                    let mut guard = doc.borrow_mut();
                    guard.edit.set_trailer_entry(&key, None);
                    guard.unsaved_changes = true;
                }
                PdfObjectBacking::Indirect { doc, id } => {
                    let current = doc.borrow().edit.file().object(*id);
                    let updated = delete_from_pdf_container(current, scope, key_arg)?;
                    let mut guard = doc.borrow_mut();
                    guard.edit.set(*id, updated);
                    guard.unsaved_changes = true;
                }
                PdfObjectBacking::Direct(cell) => {
                    let current = cell.borrow().clone();
                    let updated = delete_from_pdf_container(current, scope, key_arg)?;
                    *cell.borrow_mut() = updated;
                }
            }
            Ok(Value::Undefined)
        })
        .method("push", 1, |this, scope, args| {
            let item = js_value_to_pdf_object(scope, arg(args, 0), 0)?;
            match &this.0 {
                PdfObjectBacking::Indirect { doc, id } => {
                    let current = doc.borrow().edit.file().object(*id);
                    let mut items = current
                        .as_array()
                        .map(<[PdfObject]>::to_vec)
                        .unwrap_or_default();
                    items.push(item);
                    let mut guard = doc.borrow_mut();
                    guard.edit.set(*id, PdfObject::from(items));
                    guard.unsaved_changes = true;
                }
                PdfObjectBacking::Direct(cell) => {
                    let mut items = cell
                        .borrow()
                        .as_array()
                        .map(<[PdfObject]>::to_vec)
                        .unwrap_or_default();
                    items.push(item);
                    *cell.borrow_mut() = PdfObject::from(items);
                }
                PdfObjectBacking::Trailer { .. } => {
                    return Err(ScriptError::type_error("trailer is not an array"));
                }
            }
            Ok(Value::Undefined)
        })
        .method("writeObject", 1, |this, scope, args| {
            let new_val = js_value_to_pdf_object(scope, arg(args, 0), 0)?;
            match &this.0 {
                PdfObjectBacking::Indirect { doc, id } => {
                    let mut guard = doc.borrow_mut();
                    guard.edit.set(*id, new_val);
                    guard.unsaved_changes = true;
                }
                PdfObjectBacking::Direct(cell) => {
                    *cell.borrow_mut() = new_val;
                }
                PdfObjectBacking::Trailer { .. } => {
                    return Err(ScriptError::type_error("cannot overwrite trailer directly"));
                }
            }
            Ok(Value::Undefined)
        })
        .method("readStream", 0, |this, scope, _| {
            let PdfObject::Stream(stream) = this.resolved() else {
                return Err(ScriptError::type_error("PDFObject is not a stream"));
            };
            let decoded = match this.doc_ref() {
                Some(doc) => doc.borrow().edit.file().stream_bytes(&stream).data,
                None => PdfFile::empty().stream_bytes(&stream).data,
            };
            scope.charge(decoded.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(decoded))?))
        })
        .method("readRawStream", 0, |this, scope, _| {
            let PdfObject::Stream(stream) = this.resolved() else {
                return Err(ScriptError::type_error("PDFObject is not a stream"));
            };
            let raw = match this.doc_ref() {
                Some(doc) => doc.borrow().edit.file().stream_raw(&stream),
                None => PdfFile::empty().stream_raw(&stream),
            };
            scope.charge(raw.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(raw))?))
        })
        .method("writeStream", 1, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            let PdfObjectBacking::Indirect { doc, id } = &this.0 else {
                return Err(ScriptError::type_error(
                    "writeStream requires an indirect PDFObject",
                ));
            };
            let dict = match doc.borrow().edit.file().object(*id) {
                PdfObject::Stream(s) => {
                    let mut d = s.dict.clone();
                    d.remove("Filter");
                    d.remove("DecodeParms");
                    d
                }
                PdfObject::Dict(d) => (*d).clone(),
                _ => Dict::new(),
            };
            let mut guard = doc.borrow_mut();
            guard.edit.set(*id, Stream::new(dict, bytes));
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("writeRawStream", 1, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            let PdfObjectBacking::Indirect { doc, id } = &this.0 else {
                return Err(ScriptError::type_error(
                    "writeRawStream requires an indirect PDFObject",
                ));
            };
            let dict = match doc.borrow().edit.file().object(*id) {
                PdfObject::Stream(s) => s.dict.clone(),
                PdfObject::Dict(d) => (*d).clone(),
                _ => Dict::new(),
            };
            let mut guard = doc.borrow_mut();
            guard.edit.set(*id, Stream::new(dict, bytes));
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("keys", 0, |this, _, _| {
            Ok(Value::Array(collect_pdf_keys(&this.resolved())))
        })
        .method("getKeys", 0, |this, _, _| {
            Ok(Value::Array(collect_pdf_keys(&this.resolved())))
        })
        .method("forEach", 1, |this, scope, args| {
            let Value::Object(callback) = arg(args, 0) else {
                return Err(ScriptError::type_error("forEach requires a function"));
            };
            let doc_opt = this.doc_ref();
            match this.resolved() {
                PdfObject::Array(items) => {
                    for (idx, item) in items.iter().enumerate() {
                        let wrapped = wrap_pdf_child(scope, doc_opt.as_ref(), item)?;
                        scope.call(
                            callback,
                            &Value::Undefined,
                            &[wrapped, Value::Number(idx as f64)],
                        )?;
                    }
                }
                PdfObject::Dict(d) => {
                    for (k, v) in d.iter() {
                        let wrapped = wrap_pdf_child(scope, doc_opt.as_ref(), v)?;
                        scope.call(
                            callback,
                            &Value::Undefined,
                            &[wrapped, Value::String(k.to_text().into_owned())],
                        )?;
                    }
                }
                PdfObject::Stream(s) => {
                    for (k, v) in s.dict.iter() {
                        let wrapped = wrap_pdf_child(scope, doc_opt.as_ref(), v)?;
                        scope.call(
                            callback,
                            &Value::Undefined,
                            &[wrapped, Value::String(k.to_text().into_owned())],
                        )?;
                    }
                }
                _ => {}
            }
            Ok(Value::Undefined)
        })
        .method("print", 1, |this, _, args| {
            let tight = val_to_bool(arg(args, 0), false);
            let style = if tight {
                FormatStyle::Compact
            } else {
                FormatStyle::Pretty
            };
            Ok(Value::String(format_object(&this.resolved(), style, false)))
        })
        .method("toJSON", 0, |this, scope, _| {
            let json_val = object_to_json(&this.resolved());
            json_to_js_value(scope, &json_val)
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format_object(
                &this.resolved(),
                FormatStyle::Compact,
                false,
            )))
        })
        .method("valueOf", 0, |this, _, _| match this.resolved() {
            PdfObject::Null => Ok(Value::Null),
            PdfObject::Bool(b) => Ok(Value::Bool(b)),
            PdfObject::Int(i) => Ok(Value::Number(i as f64)),
            PdfObject::Real(r) => Ok(Value::Number(r.value())),
            PdfObject::Name(n) => Ok(Value::String(n.to_text().into_owned())),
            PdfObject::String(s) => Ok(Value::String(s.to_text())),
            other => Ok(Value::String(format_object(
                &other,
                FormatStyle::Compact,
                false,
            ))),
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "PDFObject")? else {
            return Ok(());
        };
        let null_obj = scope.create(JsPdfObject::direct(PdfObject::Null))?;
        scope.set(&ctor, "NULL", &Value::Object(null_obj))
    })
}

fn collect_pdf_keys(obj: &PdfObject) -> Vec<Value> {
    match obj {
        PdfObject::Dict(d) => d
            .iter()
            .map(|(k, _)| Value::String(k.to_text().into_owned()))
            .collect(),
        PdfObject::Stream(s) => s
            .dict
            .iter()
            .map(|(k, _)| Value::String(k.to_text().into_owned()))
            .collect(),
        PdfObject::Array(a) => (0..a.len()).map(|i| Value::Number(i as f64)).collect(),
        _ => Vec::new(),
    }
}

fn wrap_pdf_child(
    scope: &mut Scope<'_>,
    doc: Option<&SharedPdfDoc>,
    obj: &PdfObject,
) -> Result<Value, ScriptError> {
    if let (PdfObject::Reference(id), Some(doc)) = (obj, doc) {
        Ok(Value::Object(
            scope.create(JsPdfObject::indirect(Rc::clone(doc), *id))?,
        ))
    } else {
        Ok(Value::Object(
            scope.create(JsPdfObject::direct(obj.clone()))?,
        ))
    }
}

fn mutate_pdf_container(
    container: PdfObject,
    scope: &mut Scope<'_>,
    key_arg: &Value,
    value: PdfObject,
) -> Result<PdfObject, ScriptError> {
    match container {
        PdfObject::Array(mut arr) => {
            let idx = val_to_usize(scope, key_arg, 0)?;
            let vec = Arc::make_mut(&mut arr);
            if idx >= vec.len() {
                vec.resize(idx + 1, PdfObject::Null);
            }
            vec[idx] = value;
            Ok(PdfObject::Array(arr))
        }
        PdfObject::Dict(mut dict) => {
            let key = val_to_string(scope, key_arg)?;
            Arc::make_mut(&mut dict).set(key.as_str(), value);
            Ok(PdfObject::Dict(dict))
        }
        PdfObject::Stream(mut stream) => {
            let key = val_to_string(scope, key_arg)?;
            Arc::make_mut(&mut stream).dict.set(key.as_str(), value);
            Ok(PdfObject::Stream(stream))
        }
        _ => {
            let key = val_to_string(scope, key_arg)?;
            let mut dict = Dict::new();
            dict.set(key.as_str(), value);
            Ok(PdfObject::from(dict))
        }
    }
}

fn delete_from_pdf_container(
    container: PdfObject,
    scope: &mut Scope<'_>,
    key_arg: &Value,
) -> Result<PdfObject, ScriptError> {
    match container {
        PdfObject::Array(mut arr) => {
            let idx = val_to_usize(scope, key_arg, 0)?;
            let vec = Arc::make_mut(&mut arr);
            if idx < vec.len() {
                vec.remove(idx);
            }
            Ok(PdfObject::Array(arr))
        }
        PdfObject::Dict(mut dict) => {
            let key = val_to_string(scope, key_arg)?;
            Arc::make_mut(&mut dict).remove(&key);
            Ok(PdfObject::Dict(dict))
        }
        PdfObject::Stream(mut stream) => {
            let key = val_to_string(scope, key_arg)?;
            Arc::make_mut(&mut stream).dict.remove(&key);
            Ok(PdfObject::Stream(stream))
        }
        other => Ok(other),
    }
}

fn parse_field_kind_arg(name: &str) -> FieldKind {
    match name.trim().to_ascii_lowercase().as_str() {
        "button" | "pushbutton" => FieldKind::PushButton,
        "checkbox" | "check" => FieldKind::CheckBox,
        "radiobutton" | "radio" | "radiogroup" => FieldKind::RadioGroup,
        "combobox" | "combo" => FieldKind::ComboBox,
        "listbox" | "list" => FieldKind::ListBox,
        "signature" | "sig" => FieldKind::Signature,
        _ => FieldKind::Text,
    }
}

fn redaction_report_total(rep: &rupdf_pdf::protect::RedactionReport) -> usize {
    rep.removed_glyphs
        + rep.blanked_images
        + rep.removed_images
        + rep.removed_paths
        + rep.removed_annotations
        + rep.scrubbed_structure_entries
        + rep.scrubbed_metadata_entries
        + rep.removed_attachments
}

fn read_page_box_rect(file: &PdfFile, page: &rupdf_pdf::syntax::Page, key: &str) -> Option<Rect> {
    let obj = file.resolve(page.attribute(key)?);
    let arr = obj.as_array()?;
    let corner = |at: usize| {
        let val = file.resolve(arr.get(at)?).as_f64()? as f32;
        val.is_finite().then_some(val)
    };
    let rect = Rect::new(corner(0)?, corner(1)?, corner(2)?, corner(3)?);
    (!rect.is_empty()).then_some(rect)
}

fn dict_has_transparency_group(file: &PdfFile, dict: &Dict) -> bool {
    file.get(dict, "Group")
        .as_dict()
        .and_then(|g| file.get(g, "S").as_name().cloned())
        .is_some_and(|s| s == "Transparency")
}

fn extgstate_has_transparency(file: &PdfFile, gs: &Dict) -> bool {
    if file.get(gs, "ca").as_f64().is_some_and(|v| v < 1.0 - 1e-6)
        || file.get(gs, "CA").as_f64().is_some_and(|v| v < 1.0 - 1e-6)
    {
        return true;
    }
    let bm = file.get(gs, "BM");
    if let Some(name) = bm.as_name()
        && *name != "Normal"
        && *name != "Compatible"
    {
        return true;
    }
    if let Some(arr) = bm.as_array()
        && arr.iter().any(|item| {
            file.resolve(item)
                .as_name()
                .is_some_and(|n| *n != "Normal" && *n != "Compatible")
        })
    {
        return true;
    }
    if let Some(smask) = gs.get("SMask") {
        let resolved = file.resolve(smask);
        if !resolved.is_null() && resolved.as_name().is_none_or(|n| *n != "None") {
            return true;
        }
    }
    false
}

fn extgstate_has_overprint(file: &PdfFile, gs: &Dict) -> bool {
    file.get(gs, "OP").as_bool() == Some(true) || file.get(gs, "op").as_bool() == Some(true)
}

fn walk_resources_for_flag(
    file: &PdfFile,
    resources: &Dict,
    check_transparency: bool,
    visited: &mut HashSet<u32>,
    depth: usize,
) -> bool {
    if depth > 64 {
        return false;
    }
    if let Some(gs_dict) = file.get(resources, "ExtGState").as_dict() {
        for (_, gs_val) in gs_dict.iter() {
            if let Some(gs) = file.resolve(gs_val).as_dict() {
                let matched = if check_transparency {
                    extgstate_has_transparency(file, gs)
                } else {
                    extgstate_has_overprint(file, gs)
                };
                if matched {
                    return true;
                }
            }
        }
    }
    if let Some(xobj_dict) = file.get(resources, "XObject").as_dict() {
        for (_, xobj_val) in xobj_dict.iter() {
            let obj_num = xobj_val.as_reference().map(|r| r.number);
            if obj_num.is_some_and(|n| !visited.insert(n)) {
                continue;
            }
            let resolved = file.resolve(xobj_val);
            let Some(xdict) = resolved.as_dict() else {
                continue;
            };
            let subtype = file.get(xdict, "Subtype");
            if check_transparency && subtype.as_name().is_some_and(|n| *n == "Image") {
                if !file.get(xdict, "SMask").is_null() || !file.get(xdict, "Mask").is_null() {
                    return true;
                }
            } else if subtype.as_name().is_some_and(|n| *n == "Form") {
                if check_transparency && dict_has_transparency_group(file, xdict) {
                    return true;
                }
                if let Some(nested) = file.get(xdict, "Resources").as_dict()
                    && walk_resources_for_flag(file, nested, check_transparency, visited, depth + 1)
                {
                    return true;
                }
            }
        }
    }
    if let Some(pat_dict) = file.get(resources, "Pattern").as_dict() {
        for (_, pat_val) in pat_dict.iter() {
            let obj_num = pat_val.as_reference().map(|r| r.number);
            if obj_num.is_some_and(|n| !visited.insert(n)) {
                continue;
            }
            if let Some(pdict) = file.resolve(pat_val).as_dict() {
                if let Some(gs) = file.get(pdict, "ExtGState").as_dict() {
                    let matched = if check_transparency {
                        extgstate_has_transparency(file, gs)
                    } else {
                        extgstate_has_overprint(file, gs)
                    };
                    if matched {
                        return true;
                    }
                }
                if let Some(nested) = file.get(pdict, "Resources").as_dict()
                    && walk_resources_for_flag(file, nested, check_transparency, visited, depth + 1)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn walk_annots_for_flag(
    file: &PdfFile,
    page_dict: &Dict,
    check_transparency: bool,
    visited: &mut HashSet<u32>,
) -> bool {
    let annots_obj = file.get(page_dict, "Annots");
    let Some(annots) = annots_obj.as_array() else {
        return false;
    };
    for annot_val in annots {
        let annot_resolved = file.resolve(annot_val);
        let Some(adict) = annot_resolved.as_dict() else {
            continue;
        };
        if check_transparency
            && (file
                .get(adict, "CA")
                .as_f64()
                .is_some_and(|v| v < 1.0 - 1e-6)
                || file
                    .get(adict, "ca")
                    .as_f64()
                    .is_some_and(|v| v < 1.0 - 1e-6))
        {
            return true;
        }
        let ap_obj = file.get(adict, "AP");
        let Some(ap_dict) = ap_obj.as_dict() else {
            continue;
        };
        for (_, ap_entry) in ap_dict.iter() {
            let resolved = file.resolve(ap_entry);
            let mut streams = Vec::new();
            if let PdfObject::Stream(st) = &resolved {
                streams.push(Arc::clone(st));
            } else if let Some(sub_dict) = resolved.as_dict() {
                for (_, sub_val) in sub_dict.iter() {
                    if let PdfObject::Stream(st) = file.resolve(sub_val) {
                        streams.push(st);
                    }
                }
            }
            for st in streams {
                if check_transparency && dict_has_transparency_group(file, &st.dict) {
                    return true;
                }
                if let Some(nested) = file.get(&st.dict, "Resources").as_dict()
                    && walk_resources_for_flag(file, nested, check_transparency, visited, 1)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn page_has_transparency(
    file: &PdfFile,
    loader: &Loader,
    index: usize,
) -> Result<bool, ScriptError> {
    let page = file
        .page(index)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    if dict_has_transparency_group(file, page.dict()) {
        return Ok(true);
    }
    let usage = page_usage(loader, index, &CancelToken::new())
        .map_err(|err| ScriptError::error(err.to_string()))?;
    if usage.images.iter().any(|img| {
        !file.get(&img.stream.dict, "SMask").is_null()
            || !file.get(&img.stream.dict, "Mask").is_null()
    }) {
        return Ok(true);
    }
    let mut visited = HashSet::new();
    if let Some(res_obj) = page.attribute("Resources")
        && let Some(res) = file.resolve(res_obj).as_dict()
        && walk_resources_for_flag(file, res, true, &mut visited, 0)
    {
        return Ok(true);
    }
    Ok(walk_annots_for_flag(file, page.dict(), true, &mut visited))
}

fn page_has_overprint(file: &PdfFile, index: usize) -> Result<bool, ScriptError> {
    let page = file
        .page(index)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let mut visited = HashSet::new();
    if let Some(res_obj) = page.attribute("Resources")
        && let Some(res) = file.resolve(res_obj).as_dict()
        && walk_resources_for_flag(file, res, false, &mut visited, 0)
    {
        return Ok(true);
    }
    Ok(walk_annots_for_flag(file, page.dict(), false, &mut visited))
}

fn register_pdf_page(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfPage>::new("PDFPage")
        .constructor(0, |_, _| {
            Err(ScriptError::type_error(
                "PDFPage cannot be constructed directly; use PDFDocument.prototype.loadPage()",
            ))
        })
        .method("getBounds", 0, |this, _, _| {
            let doc = this.doc.borrow().snapshot_doc();
            let bounds = doc
                .page_bounds(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(rect_to_js_array(bounds))
        })
        .method("bound", 0, |this, _, _| {
            let doc = this.doc.borrow().snapshot_doc();
            let bounds = doc
                .page_bounds(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(rect_to_js_array(bounds))
        })
        .method("getPageBox", 1, |this, scope, args| {
            let box_name = val_to_string(scope, arg(args, 0))?;
            let file = this.doc.borrow().edit.file().clone();
            let page = file
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let rect = match box_name.trim().to_ascii_lowercase().as_str() {
                "mediabox" | "media" => page.media_box(&file),
                "bleedbox" | "bleed" => read_page_box_rect(&file, &page, "BleedBox")
                    .unwrap_or_else(|| page.crop_box(&file)),
                "trimbox" | "trim" => read_page_box_rect(&file, &page, "TrimBox")
                    .unwrap_or_else(|| page.crop_box(&file)),
                "artbox" | "art" => read_page_box_rect(&file, &page, "ArtBox")
                    .unwrap_or_else(|| page.crop_box(&file)),
                _ => page.crop_box(&file),
            };
            Ok(rect_to_js_array(rect))
        })
        .method("getTransform", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let page = file
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(matrix_to_js_array(page.geometry(&file).to_page()))
        })
        .method("hasTransparency", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let loader = Loader::new(file.clone(), LoaderOptions::default());
            Ok(Value::Bool(page_has_transparency(
                &file, &loader, this.index,
            )?))
        })
        .method("hasOverprint", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            Ok(Value::Bool(page_has_overprint(&file, this.index)?))
        })
        .method("getDefaultColorSpaces", 0, |this, scope, _| {
            let defaults = this
                .doc
                .borrow()
                .page_default_cs
                .get(&this.index)
                .cloned()
                .unwrap_or_else(|| DefaultColorSpaces {
                    gray: Some(ColorSpace::device_gray()),
                    rgb: Some(ColorSpace::device_rgb()),
                    cmyk: Some(ColorSpace::device_cmyk()),
                    output_intent: None,
                });
            Ok(Value::Object(
                scope.create(JsDefaultColorSpaces::new(defaults))?,
            ))
        })
        .method("setDefaultColorSpaces", 1, |this, scope, args| {
            let Value::Object(obj) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "setDefaultColorSpaces requires a DefaultColorSpaces object",
                ));
            };
            let dcs = scope
                .host_value::<JsDefaultColorSpaces>(obj)
                .ok_or_else(|| ScriptError::type_error("expected a DefaultColorSpaces object"))?
                .snapshot();
            this.doc
                .borrow_mut()
                .page_default_cs
                .insert(this.index, dcs);
            Ok(Value::Undefined)
        })
        .method("getResources", 0, |this, scope, _| {
            let file = this.doc.borrow().edit.file().clone();
            let page = file
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let res = page
                .attribute("Resources")
                .cloned()
                .unwrap_or_else(|| PdfObject::from(Dict::new()));
            wrap_pdf_child(scope, Some(&this.doc), &res)
        })
        .method("getContents", 0, |this, scope, _| {
            let file = this.doc.borrow().edit.file().clone();
            let page = file
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let contents = page
                .dict()
                .get("Contents")
                .cloned()
                .unwrap_or(PdfObject::Null);
            wrap_pdf_child(scope, Some(&this.doc), &contents)
        })
        .method("toPixmap", 3, |this, scope, args| {
            let (doc, fs_state) = {
                let guard = this.doc.borrow();
                (guard.snapshot_doc(), Rc::clone(&guard.file_state))
            };
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            page_to_pixmap(&page, &fs_state, scope, args)
        })
        .method("toDisplayList", 0, |this, scope, _| {
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let list = page
                .display_list()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsDisplayList::from_arc(list))?))
        })
        .method("toStructuredText", 1, |this, scope, args| {
            let opts = parse_stext_options(scope, arg(args, 0))?;
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let tp = page
                .text(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsStructuredText::new(tp))?))
        })
        .method("search", 1, |this, scope, args| {
            let needle = val_to_string(scope, arg(args, 0))?;
            let (tp, idx) = this.extract_text_page()?;
            let searcher = Searcher::new([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let hits = searcher.search_page(&tp, idx);
            Ok(Value::Array(
                hits.into_iter()
                    .map(|h| Value::Array(h.quads.into_iter().map(quad_to_js_array).collect()))
                    .collect(),
            ))
        })
        .method("getLinks", 0, |this, scope, _| {
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let links = page
                .links()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            links_to_js(scope, &links)
        })
        .method("createLink", 2, |this, scope, args| {
            let rect = val_to_rect(scope, arg(args, 0))?;
            let uri = val_to_string(scope, arg(args, 1))?;
            let mut appearances = Appearances::new(LoaderOptions::default());
            let id = {
                let mut guard = this.doc.borrow_mut();
                let mut edit =
                    AnnotationEdit::create(&mut guard.edit, this.index, AnnotationKind::Link, rect)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                let mut action = Dict::new();
                action.set("Type", PdfObject::name("Action"));
                action.set("S", PdfObject::name("URI"));
                action.set("URI", PdfString::from_text(&uri));
                edit.set_entry("A", Some(PdfObject::from(action)));
                let id = edit
                    .finish(&mut appearances)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                appearances
                    .finish(&mut guard.edit)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                guard.unsaved_changes = true;
                id
            };
            Ok(Value::Object(scope.create(JsPdfAnnotation {
                doc: Rc::clone(&this.doc),
                page: this.index,
                id,
            })?))
        })
        .method("deleteLink", 1, |this, scope, args| {
            if let Value::Object(obj) = arg(args, 0)
                && let Some(annot) = scope.host_value::<JsPdfAnnotation>(obj)
            {
                let mut guard = this.doc.borrow_mut();
                delete_annotation(&mut guard.edit, this.index, annot.id)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                guard.unsaved_changes = true;
            }
            Ok(Value::Undefined)
        })
        .method("run", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let list = page
                .display_list()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("runPageContents", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut opts = PageOptions::default();
            opts.parts = PageParts::Contents;
            let list = page
                .display_list_with(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("runPageAnnots", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut opts = PageOptions::default();
            opts.parts = PageParts::Annotations;
            let list = page
                .display_list_with(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("runPageWidgets", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let mut opts = PageOptions::default();
            opts.parts = PageParts::Annotations;
            let list = page
                .display_list_with(&opts)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("getObject", 0, |this, scope, _| {
            let page = this
                .doc
                .borrow()
                .edit
                .file()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            if let Some(id) = page.id() {
                Ok(Value::Object(
                    scope.create(JsPdfObject::indirect(Rc::clone(&this.doc), id))?,
                ))
            } else {
                Ok(Value::Object(scope.create(JsPdfObject::direct(
                    PdfObject::from(page.dict().clone()),
                ))?))
            }
        })
        .method("getAnnotations", 0, |this, scope, _| {
            let entries: Vec<(usize, bool)> = {
                let file = this.doc.borrow().edit.file().clone();
                list_annotations(&file, this.index)
                    .map_err(|err| ScriptError::error(err.to_string()))?
                    .into_iter()
                    .enumerate()
                    .filter(|(_, a)| a.kind() != Some(AnnotationKind::Widget))
                    .map(|(i, a)| (i, a.id().is_none()))
                    .collect()
            };
            let mut out = Vec::with_capacity(entries.len());
            for (i, needs_indirect) in entries {
                let id = make_editable(&mut this.doc.borrow_mut().edit, this.index, i)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                if needs_indirect {
                    this.doc.borrow_mut().unsaved_changes = true;
                }
                out.push(Value::Object(scope.create(JsPdfAnnotation {
                    doc: Rc::clone(&this.doc),
                    page: this.index,
                    id,
                })?));
            }
            Ok(Value::Array(out))
        })
        .method("createAnnotation", 1, |this, scope, args| {
            let kind_name = val_to_string(scope, arg(args, 0))?;
            let kind = AnnotationKind::from_name(&kind_name).ok_or_else(|| {
                ScriptError::type_error(format!("unknown annotation type {kind_name:?}"))
            })?;
            let rect = Rect::new(0.0, 0.0, 100.0, 50.0);
            let mut appearances = Appearances::new(LoaderOptions::default());
            let id = {
                let mut guard = this.doc.borrow_mut();
                let edit = AnnotationEdit::create(&mut guard.edit, this.index, kind, rect)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                let id = edit
                    .finish(&mut appearances)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                appearances
                    .finish(&mut guard.edit)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                guard.unsaved_changes = true;
                id
            };
            Ok(Value::Object(scope.create(JsPdfAnnotation {
                doc: Rc::clone(&this.doc),
                page: this.index,
                id,
            })?))
        })
        .method("deleteAnnotation", 1, |this, scope, args| {
            let Value::Object(obj) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "deleteAnnotation requires a PDFAnnotation",
                ));
            };
            let annot_id = if let Some(annot) = scope.host_value::<JsPdfAnnotation>(obj) {
                annot.id
            } else if let Some(widget) = scope.host_value::<JsPdfWidget>(obj) {
                widget.id
            } else {
                return Err(ScriptError::type_error("expected a PDFAnnotation"));
            };
            let mut guard = this.doc.borrow_mut();
            delete_annotation(&mut guard.edit, this.index, annot_id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getWidgets", 0, |this, scope, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let mut out = Vec::new();
            for field in form.fields() {
                for widget in field.widgets() {
                    if widget.page() == Some(this.index)
                        && let Some(id) = widget.id()
                    {
                        out.push(Value::Object(scope.create(JsPdfWidget {
                            doc: Rc::clone(&this.doc),
                            id,
                        })?));
                    }
                }
            }
            Ok(Value::Array(out))
        })
        .method("createWidget", 3, |this, scope, args| {
            let kind = parse_field_kind_arg(&val_to_string(scope, arg(args, 0))?);
            let name_raw = val_to_string(scope, arg(args, 1))?;
            let rect = if args.len() >= 3 && !args[2].is_nullish() {
                val_to_rect(scope, &args[2])?
            } else {
                Rect::new(0.0, 0.0, 140.0, 24.0)
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let widget_id = {
                let mut guard = this.doc.borrow_mut();
                let name = if name_raw.is_empty() {
                    let existing = Form::new(guard.edit.file()).fields().len();
                    format!("Field{}", existing + 1)
                } else {
                    name_raw
                };
                let mut form_edit = FormEdit::new(&mut guard.edit);
                let fid = form_edit
                    .create_field(this.index, &name, kind, rect, &mut appearances)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                appearances
                    .finish(&mut guard.edit)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                guard.unsaved_changes = true;
                Form::new(guard.edit.file())
                    .find_by_id(fid)
                    .and_then(|f| f.widgets().first().and_then(|w| w.id()))
                    .unwrap_or(fid)
            };
            Ok(Value::Object(scope.create(JsPdfWidget {
                doc: Rc::clone(&this.doc),
                id: widget_id,
            })?))
        })
        .method("createSignatureWidget", 2, |this, scope, args| {
            let name_raw = val_to_string(scope, arg(args, 0))?;
            let rect = if args.len() >= 2 && !args[1].is_nullish() {
                val_to_rect(scope, &args[1])?
            } else {
                Rect::new(0.0, 0.0, 160.0, 48.0)
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let fid = {
                let mut guard = this.doc.borrow_mut();
                let name = if name_raw.is_empty() {
                    let existing = Form::new(guard.edit.file()).fields().len();
                    format!("Signature{}", existing + 1)
                } else {
                    name_raw
                };
                let mut form_edit = FormEdit::new(&mut guard.edit);
                let id = form_edit
                    .create_field(
                        this.index,
                        &name,
                        FieldKind::Signature,
                        rect,
                        &mut appearances,
                    )
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                appearances
                    .finish(&mut guard.edit)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                guard.unsaved_changes = true;
                id
            };
            Ok(Value::Object(scope.create(JsPdfWidget {
                doc: Rc::clone(&this.doc),
                id: fid,
            })?))
        })
        .method("setPageBox", 2, |this, scope, args| {
            let box_name = val_to_string(scope, arg(args, 0))?;
            let key = match box_name.trim().to_ascii_lowercase().as_str() {
                "media" | "mediabox" => "MediaBox",
                "crop" | "cropbox" => "CropBox",
                "bleed" | "bleedbox" => "BleedBox",
                "trim" | "trimbox" => "TrimBox",
                "art" | "artbox" => "ArtBox",
                _ => box_name.trim(),
            };
            let rect = val_to_rect(scope, arg(args, 1))?;
            let page_id = this
                .doc
                .borrow()
                .edit
                .file()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?
                .id()
                .ok_or_else(|| ScriptError::error("page has no indirect object"))?;
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(page_id, |d| {
                    d.set(
                        key,
                        vec![
                            PdfObject::from(f64::from(rect.x0)),
                            PdfObject::from(f64::from(rect.y0)),
                            PdfObject::from(f64::from(rect.x1)),
                            PdfObject::from(f64::from(rect.y1)),
                        ],
                    );
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("setRotation", 1, |this, scope, args| {
            let deg = val_to_i32(scope, arg(args, 0), 0)?;
            let page_id = this
                .doc
                .borrow()
                .edit
                .file()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?
                .id()
                .ok_or_else(|| ScriptError::error("page has no indirect object"))?;
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(page_id, |d| {
                    d.set("Rotate", i64::from(deg.rem_euclid(360)));
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getRotation", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let rot = file
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?
                .geometry(&file)
                .rotation();
            Ok(Value::Number(f64::from(rot)))
        })
        .method("applyRedactions", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let loader = Loader::new(file.clone(), LoaderOptions::default());
            let (redacted, _) = apply_redact_annotations(
                &file,
                &loader,
                &RedactOptions::default(),
                &CancelToken::new(),
            )
            .map_err(|err| ScriptError::error(err.to_string()))?;
            this.doc.borrow_mut().replace_file(redacted);
            Ok(Value::Undefined)
        })
        .method("update", 0, |this, _, _| {
            let ids: Vec<ObjRef> = {
                let file = this.doc.borrow().edit.file().clone();
                list_annotations(&file, this.index)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|a| a.id())
                    .collect()
            };
            if !ids.is_empty() {
                let mut appearances = Appearances::new(LoaderOptions::default());
                let mut guard = this.doc.borrow_mut();
                for id in ids {
                    let _ = appearances.update(&mut guard.edit, id);
                }
                let _ = appearances.finish(&mut guard.edit);
                guard.unsaved_changes = true;
            }
            Ok(Value::Bool(true))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!("[object PDFPage({})]", this.index)))
        });

    runtime.register(&class)
}

fn register_pdf_graft_map(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfGraftMap>::new("PDFGraftMap")
        .constructor(0, |_, _| {
            Err(ScriptError::type_error(
                "PDFGraftMap cannot be constructed directly; use PDFDocument.prototype.newGraftMap()",
            ))
        })
        .method("graftObject", 1, |this, scope, args| {
            let Value::Object(obj) = arg(args, 0) else {
                return Err(ScriptError::type_error("graftObject requires a PDFObject"));
            };
            let pdf_obj = scope
                .host_value::<JsPdfObject>(obj)
                .ok_or_else(|| ScriptError::type_error("expected a PDFObject"))?;
            let Some(src_doc) = pdf_obj.doc_ref() else {
                return Ok(Value::Object(scope.create((*pdf_obj).clone())?));
            };
            let src_file = src_doc.borrow().edit.file().clone();
            let mut slot = this.grafts.borrow_mut();
            let graft = slot.get_or_insert_with(|| Graft::new(&src_file));
            let entry = pdf_obj.as_entry_value();
            let mut guard = this.dst.borrow_mut();
            let copied = graft.object(&mut guard.edit, &entry);
            guard.unsaved_changes = true;
            drop(guard);
            match copied {
                PdfObject::Reference(id) => Ok(Value::Object(
                    scope.create(JsPdfObject::indirect(Rc::clone(&this.dst), id))?,
                )),
                other => Ok(Value::Object(scope.create(JsPdfObject::direct(other))?)),
            }
        })
        .method("graftPage", 3, |this, scope, args| {
            let to = val_to_i32(scope, arg(args, 0), -1)?;
            let Value::Object(src_obj) = arg(args, 1) else {
                return Err(ScriptError::type_error(
                    "graftPage(to, srcDoc, from) requires a PDFDocument",
                ));
            };
            let src_doc = scope
                .host_value::<JsPdfDocument>(src_obj)
                .ok_or_else(|| ScriptError::type_error("second argument must be a PDFDocument"))?;
            let from = val_to_usize(scope, arg(args, 2), 0)?;
            let src_file = src_doc.0.borrow().edit.file().clone();
            let mut slot = this.grafts.borrow_mut();
            let graft = slot.get_or_insert_with(|| Graft::new(&src_file));
            let mut guard = this.dst.borrow_mut();
            let count = guard.edit.file().page_count();
            let at = if to < 0 || (to as usize) > count {
                count
            } else {
                to as usize
            };
            graft
                .pages(&mut guard.edit, &[from], at)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object PDFGraftMap]".to_owned()))
        });

    runtime.register(&class)
}
