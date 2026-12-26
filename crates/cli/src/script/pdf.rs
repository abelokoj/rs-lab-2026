//! Document and PDF object manipulation JS host classes:
//! `Document`, `Page`, `PDFDocument`, `PDFObject`, `PDFPage`, `PDFAnnotation`, `PDFWidget`,
//! and `PDFGraftMap`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rupdf::{
    Conformance, Document, OpenOptions, PdfALevel, PdfUaLevel, RenderConfig, validate_pdf_detailed,
};
use rupdf_color::ColorSpaceKind;
use rupdf_core::{CancelToken, Point, Rect};
use rupdf_display::{Layout, MetadataKey};
use rupdf_js::{Class, Runtime, Scope, ScriptError, Value};
use rupdf_pdf::content::TargetColors;
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances, Border, Color,
    FieldKind, FieldValue, Form, FormEdit, PopupState, WritePolicy,
    annotations as list_annotations, delete_annotation, make_editable,
};
use rupdf_pdf::protect::{
    BakeOptions, PageBox, RecolorOptions, RedactOptions, TrimOptions, apply_redact_annotations,
    audit, bake, recolor, trim,
};
use rupdf_pdf::resource::{Loader, LoaderOptions};
use rupdf_pdf::syntax::write::{
    Garbage, StreamMode, WriteMode, WriteOptions, write as write_pdf_file,
};
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, Graft, Name, ObjRef, Object as PdfObject, PdfString, Permissions,
    Stream,
};
use rupdf_render::{AlphaChannel, Background, Samples};
use rupdf_stext::{SearchOptions, Searcher, StextOptions};

use crate::pdf_fmt::{FormatStyle, format_object, object_to_json};
use crate::script::draw::{
    JsDisplayList, JsFont, JsImage, JsPixmap, parse_stext_options, replay_list_to_js_device,
};
use crate::script::geometry::JsBuffer;
use crate::script::state::{
    SharedScriptState, arg, js_value_to_pdf_object, json_to_js_value, quad_to_js_array,
    rect_to_js_array, set_fn, val_to_bool, val_to_bytes, val_to_color_vec, val_to_colorspace,
    val_to_f32, val_to_i32, val_to_matrix, val_to_point, val_to_quad, val_to_rect, val_to_string,
    val_to_usize,
};
use crate::script::stext::{JsStructuredText, links_to_js, outline_items_to_js};

/// Shared mutable PDF document state backing `PDFDocument`, `PDFObject`, `PDFPage`,
/// `PDFAnnotation`, `PDFWidget`, and `PDFGraftMap`.
#[derive(Debug)]
pub(crate) struct PdfDocState {
    pub(crate) edit: Edit,
    pub(crate) file_state: SharedScriptState,
}

impl PdfDocState {
    pub(crate) fn new(file: PdfFile, file_state: SharedScriptState) -> SharedPdfDoc {
        Rc::new(RefCell::new(Self {
            edit: Edit::new(&file),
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

/// Multi-format page exposed as `Page`.
#[derive(Debug, Clone)]
pub(crate) struct JsPage {
    doc: Rc<RefCell<Document>>,
    index: usize,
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

    fn doc_ref(&self) -> Option<SharedPdfDoc> {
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
    doc: SharedPdfDoc,
    index: usize,
}

/// Editable PDF annotation exposed as `PDFAnnotation`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfAnnotation {
    doc: SharedPdfDoc,
    page: usize,
    id: ObjRef,
}

/// Interactive PDF form widget exposed as `PDFWidget`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfWidget {
    doc: SharedPdfDoc,
    id: ObjRef,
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
    register_pdf_document(runtime, state)?;
    register_pdf_object(runtime)?;
    register_pdf_page(runtime)?;
    register_pdf_annotation(runtime)?;
    register_pdf_widget(runtime)?;
    register_pdf_graft_map(runtime)?;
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
        .method("hasPermission", 1, |this, scope, args| {
            let perms = this.doc.borrow().permissions();
            let key = val_to_string(scope, arg(args, 0))?.to_ascii_lowercase();
            let allowed = match key.as_str() {
                "print" => perms.allows(Permissions::PRINT),
                "copy" => perms.allows(Permissions::COPY),
                "edit" => perms.allows(Permissions::MODIFY),
                "annotate" => perms.allows(Permissions::ANNOTATE),
                "form" => perms.allows(Permissions::FILL_FORMS),
                "accessibility" => perms.allows(Permissions::ACCESSIBILITY),
                "assemble" => perms.allows(Permissions::ASSEMBLE),
                "print-hq" => perms.allows(Permissions::PRINT_HIGH_QUALITY),
                _ => false,
            };
            Ok(Value::Bool(allowed))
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
    scope: &mut Scope<'_>,
    args: &[Value],
) -> Result<Value, ScriptError> {
    let ctm = val_to_matrix(scope, arg(args, 0))?;
    let cs = val_to_colorspace(scope, arg(args, 1))?;
    let alpha = val_to_bool(arg(args, 2), false);
    let mut cfg = RenderConfig::default();
    cfg.transform = Some(ctm);
    cfg.space = cs;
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

fn register_page(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPage>::new("Page")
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
        .method("toPixmap", 3, |this, scope, args| {
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            page_to_pixmap(&page, scope, args)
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
        .method("search", 1, |this, scope, args| {
            let needle = val_to_string(scope, arg(args, 0))?;
            let page = this
                .doc
                .borrow()
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let tp = page
                .text(&StextOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let searcher = Searcher::new([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let hits = searcher.search_page(&tp, this.index);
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
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!("[object Page({})]", this.index)))
        });

    runtime.register(&class)
}

fn register_pdf_document(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let ctor_state = Rc::clone(&state);
    let open_state = Rc::clone(&state);

    let class = Class::<JsPdfDocument>::new("PDFDocument")
        .constructor(1, move |scope, args| {
            let pdf = open_pdf_from_args(scope, args, &ctor_state)?;
            Ok(JsPdfDocument(pdf))
        })
        .method("isPDF", 0, |_, _, _| Ok(Value::Bool(true)))
        .method("asPDF", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(this.clone())?))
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
        .method("isEncrypted", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().edit.file().access().is_some()))
        })
        .method("canBeSavedIncrementally", 0, |_, _, _| {
            Ok(Value::Bool(true))
        })
        .method("getMetaData", 1, |this, scope, args| {
            let key_name = val_to_string(scope, arg(args, 0))?;
            let Some(key) = metadata_key_from_name(&key_name) else {
                return Ok(Value::Null);
            };
            let doc = this.0.borrow().snapshot_doc();
            Ok(doc.metadata(key).map_or(Value::Null, Value::String))
        })
        .method("loadOutline", 0, |this, scope, _| {
            let doc = this.0.borrow().snapshot_doc();
            outline_items_to_js(scope, &doc.outline())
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
            let id = this.0.borrow_mut().edit.allocate();
            Ok(Value::Object(
                scope.create(JsPdfObject::indirect(Rc::clone(&this.0), id))?,
            ))
        })
        .method("addObject", 1, |this, scope, args| {
            let pdf_val = js_value_to_pdf_object(scope, arg(args, 0), 0)?;
            let id = this.0.borrow_mut().edit.add(pdf_val);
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
            this.0.borrow_mut().edit.delete(id);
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
            let id = this.0.borrow_mut().edit.add(stream);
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
            let id = this.0.borrow_mut().edit.add(stream);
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
            let page_id = this.0.borrow_mut().edit.add(page_dict);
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
            this.0
                .borrow_mut()
                .edit
                .insert_page(at, page_dict)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
        .method("deletePage", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            this.0
                .borrow_mut()
                .edit
                .delete_page(idx)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
        .method("addSimpleFont", 1, |this, scope, args| {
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
            let id = this.0.borrow_mut().edit.add(dict);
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
            let id = this.0.borrow_mut().edit.add(dict);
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
            let id = this.0.borrow_mut().edit.add(Stream::new(dict, raw));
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
            let copied = graft.object(&mut this.0.borrow_mut().edit, &entry);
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
            let count = this.0.borrow().edit.file().page_count();
            let at = if to < 0 || (to as usize) > count {
                count
            } else {
                to as usize
            };
            graft
                .pages(&mut this.0.borrow_mut().edit, &[from], at)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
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
        .method("validate", 1, |this, scope, args| {
            let target = parse_js_conformance(scope, arg(args, 0))?;
            let doc = this.0.borrow().snapshot_doc();
            validate_doc_to_js(scope, &doc, target)
        })
        .method("save", 2, |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let opts = parse_pdf_save_options(scope, arg(args, 1))?;
            let file = this.0.borrow().edit.file().clone();
            let out =
                write_pdf_file(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?;
            let fs_state = Rc::clone(&this.0.borrow().file_state);
            fs_state.borrow().write_file(&path, &out)?;
            Ok(Value::Undefined)
        })
        .method("saveToBuffer", 1, |this, scope, args| {
            let opts = parse_pdf_save_options(scope, arg(args, 0))?;
            let file = this.0.borrow().edit.file().clone();
            let out =
                write_pdf_file(&file, &opts).map_err(|err| ScriptError::error(err.to_string()))?;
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

fn register_pdf_object(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfObject>::new("PDFObject")
        .constructor(0, |_, _| Ok(JsPdfObject::direct(PdfObject::Null)))
        .property("length", |this, _| {
            let len = match this.resolved() {
                PdfObject::Array(a) => a.len(),
                PdfObject::Dict(d) => d.len(),
                PdfObject::Stream(s) => s.dict.len(),
                _ => 0,
            };
            Ok(Value::Number(len as f64))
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
        .method("resolve", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsPdfObject::direct(this.resolved()))?,
            ))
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
                    doc.borrow_mut().edit.set_trailer_entry(&key, opt);
                }
                PdfObjectBacking::Indirect { doc, id } => {
                    let current = doc.borrow().edit.file().object(*id);
                    let updated = mutate_pdf_container(current, scope, key_arg, new_val)?;
                    doc.borrow_mut().edit.set(*id, updated);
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
                    doc.borrow_mut().edit.set_trailer_entry(&key, None);
                }
                PdfObjectBacking::Indirect { doc, id } => {
                    let current = doc.borrow().edit.file().object(*id);
                    let updated = delete_from_pdf_container(current, scope, key_arg)?;
                    doc.borrow_mut().edit.set(*id, updated);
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
                    doc.borrow_mut().edit.set(*id, PdfObject::from(items));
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
        .method("readStream", 0, |this, scope, _| {
            let PdfObject::Stream(stream) = this.resolved() else {
                return Err(ScriptError::type_error("PDFObject is not a stream"));
            };
            let decoded = match this.doc_ref() {
                Some(doc) => doc.borrow().edit.file().stream_bytes(&stream).data,
                None => Vec::new(),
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
                None => Vec::new(),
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
            doc.borrow_mut().edit.set(*id, Stream::new(dict, bytes));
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
            doc.borrow_mut().edit.set(*id, Stream::new(dict, bytes));
            Ok(Value::Undefined)
        })
        .method("keys", 0, |this, _, _| {
            let keys: Vec<Value> = match this.resolved() {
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
            };
            Ok(Value::Array(keys))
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

fn register_pdf_page(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfPage>::new("PDFPage")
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
        .method("toPixmap", 3, |this, scope, args| {
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            page_to_pixmap(&page, scope, args)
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
            let doc = this.doc.borrow().snapshot_doc();
            let page = doc
                .page(this.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let tp = page
                .text(&StextOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let searcher = Searcher::new([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let hits = searcher.search_page(&tp, this.index);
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
            let count = {
                let file = this.doc.borrow().edit.file().clone();
                list_annotations(&file, this.index)
                    .map_err(|err| ScriptError::error(err.to_string()))?
                    .len()
            };
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let id = make_editable(&mut this.doc.borrow_mut().edit, this.index, i)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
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
            let annot = scope
                .host_value::<JsPdfAnnotation>(obj)
                .ok_or_else(|| ScriptError::type_error("expected a PDFAnnotation"))?;
            delete_annotation(&mut this.doc.borrow_mut().edit, this.index, annot.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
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
        .method("setPageBox", 2, |this, scope, args| {
            let box_name = val_to_string(scope, arg(args, 0))?;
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
            this.doc
                .borrow_mut()
                .edit
                .update_dict(page_id, |d| {
                    d.set(
                        box_name.as_str(),
                        vec![
                            PdfObject::from(f64::from(rect.x0)),
                            PdfObject::from(f64::from(rect.y0)),
                            PdfObject::from(f64::from(rect.x1)),
                            PdfObject::from(f64::from(rect.y1)),
                        ],
                    );
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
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
            this.doc
                .borrow_mut()
                .edit
                .update_dict(page_id, |d| {
                    d.set("Rotate", i64::from(deg.rem_euclid(360)));
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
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
        .method("update", 0, |_, _, _| Ok(Value::Bool(true)))
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!("[object PDFPage({})]", this.index)))
        });

    runtime.register(&class)
}

fn edit_annot(
    annot: &JsPdfAnnotation,
    mutate: impl FnOnce(&mut AnnotationEdit<'_>),
) -> Result<(), ScriptError> {
    let mut appearances = Appearances::new(LoaderOptions::default());
    let mut guard = annot.doc.borrow_mut();
    let mut change = AnnotationEdit::new(&mut guard.edit, annot.id)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    mutate(&mut change);
    change
        .finish(&mut appearances)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    appearances
        .finish(&mut guard.edit)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    Ok(())
}

fn read_annot(annot: &JsPdfAnnotation) -> Result<Annotation, ScriptError> {
    let file = annot.doc.borrow().edit.file().clone();
    Annotation::find(&file, annot.id).map_err(|err| ScriptError::error(err.to_string()))
}

fn register_pdf_annotation(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfAnnotation>::new("PDFAnnotation")
        .method("getObject", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsPdfObject::indirect(
                Rc::clone(&this.doc),
                this.id,
            ))?))
        })
        .method("getType", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.subtype().to_text().into_owned()))
        })
        .method("getRect", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(rect_to_js_array(a.rect()))
        })
        .method("setRect", 1, |this, scope, args| {
            let r = val_to_rect(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_rect(r);
            })?;
            Ok(Value::Undefined)
        })
        .method("getContents", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.contents()))
        })
        .method("setContents", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_contents(&text);
            })?;
            Ok(Value::Undefined)
        })
        .method("getAuthor", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.author().unwrap_or_default()))
        })
        .method("setAuthor", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_author(&text);
            })?;
            Ok(Value::Undefined)
        })
        .method("getSubject", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.subject().unwrap_or_default()))
        })
        .method("setSubject", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_subject(&text);
            })?;
            Ok(Value::Undefined)
        })
        .method("getFlags", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(f64::from(a.flags().bits())))
        })
        .method("setFlags", 1, |this, scope, args| {
            let bits = val_to_i32(scope, arg(args, 0), 0)? as u32;
            edit_annot(this, |e| {
                e.set_flags(AnnotationFlags::from_bits(bits));
            })?;
            Ok(Value::Undefined)
        })
        .method("getColor", 0, |this, _, _| {
            let a = read_annot(this)?;
            let comps: Vec<f32> = a.color().map_or_else(Vec::new, |c| c.components().to_vec());
            Ok(Value::Array(
                comps.iter().map(|&v| Value::Number(f64::from(v))).collect(),
            ))
        })
        .method("setColor", 1, |this, scope, args| {
            let comps = val_to_color_vec(scope, arg(args, 0))?;
            let color = Color::from_components(&comps);
            edit_annot(this, |e| {
                e.set_color(color);
            })?;
            Ok(Value::Undefined)
        })
        .method("getInteriorColor", 0, |this, _, _| {
            let a = read_annot(this)?;
            let comps: Vec<f32> = a
                .interior_color()
                .map_or_else(Vec::new, |c| c.components().to_vec());
            Ok(Value::Array(
                comps.iter().map(|&v| Value::Number(f64::from(v))).collect(),
            ))
        })
        .method("setInteriorColor", 1, |this, scope, args| {
            let comps = val_to_color_vec(scope, arg(args, 0))?;
            let color = Color::from_components(&comps);
            edit_annot(this, |e| {
                e.set_interior_color(color);
            })?;
            Ok(Value::Undefined)
        })
        .method("getOpacity", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(f64::from(a.opacity())))
        })
        .method("setOpacity", 1, |this, scope, args| {
            let op = val_to_f32(scope, arg(args, 0), 1.0)?;
            edit_annot(this, |e| {
                e.set_opacity(op);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBorder", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(f64::from(a.border().width)))
        })
        .method("setBorder", 1, |this, scope, args| {
            let w = val_to_f32(scope, arg(args, 0), 1.0)?;
            let border = Border {
                width: w.max(0.0),
                ..Border::default()
            };
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getQuadPoints", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Array(
                a.quads().into_iter().map(quad_to_js_array).collect(),
            ))
        })
        .method("setQuadPoints", 1, |this, scope, args| {
            let Value::Array(items) = arg(args, 0) else {
                return Err(ScriptError::type_error("setQuadPoints requires an array"));
            };
            let mut quads = Vec::with_capacity(items.len());
            for item in items {
                quads.push(val_to_quad(scope, item)?);
            }
            edit_annot(this, |e| {
                e.set_quads(&quads);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLine", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(match a.line() {
                Some((p0, p1)) => Value::Array(vec![
                    Value::Array(vec![
                        Value::Number(f64::from(p0.x)),
                        Value::Number(f64::from(p0.y)),
                    ]),
                    Value::Array(vec![
                        Value::Number(f64::from(p1.x)),
                        Value::Number(f64::from(p1.y)),
                    ]),
                ]),
                None => Value::Null,
            })
        })
        .method("setLine", 2, |this, scope, args| {
            let p0 = val_to_point(scope, arg(args, 0))?;
            let p1 = val_to_point(scope, arg(args, 1))?;
            edit_annot(this, |e| {
                e.set_line(p0, p1);
            })?;
            Ok(Value::Undefined)
        })
        .method("getVertices", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Array(
                a.vertices()
                    .into_iter()
                    .map(|p| {
                        Value::Array(vec![
                            Value::Number(f64::from(p.x)),
                            Value::Number(f64::from(p.y)),
                        ])
                    })
                    .collect(),
            ))
        })
        .method("setVertices", 1, |this, scope, args| {
            let Value::Array(items) = arg(args, 0) else {
                return Err(ScriptError::type_error("setVertices requires an array"));
            };
            let mut pts = Vec::with_capacity(items.len());
            for item in items {
                pts.push(val_to_point(scope, item)?);
            }
            edit_annot(this, |e| {
                e.set_vertices(&pts);
            })?;
            Ok(Value::Undefined)
        })
        .method("getInkList", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Array(
                a.ink()
                    .into_iter()
                    .map(|stroke| {
                        Value::Array(
                            stroke
                                .into_iter()
                                .map(|p| {
                                    Value::Array(vec![
                                        Value::Number(f64::from(p.x)),
                                        Value::Number(f64::from(p.y)),
                                    ])
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            ))
        })
        .method("setInkList", 1, |this, scope, args| {
            let Value::Array(strokes) = arg(args, 0) else {
                return Err(ScriptError::type_error("setInkList requires an array"));
            };
            let mut out = Vec::with_capacity(strokes.len());
            for stroke in strokes {
                if let Value::Array(pts) = stroke {
                    let mut list: Vec<Point> = Vec::with_capacity(pts.len());
                    for pt in pts {
                        list.push(val_to_point(scope, pt)?);
                    }
                    out.push(list);
                }
            }
            edit_annot(this, |e| {
                e.set_ink(&out);
            })?;
            Ok(Value::Undefined)
        })
        .method("getIcon", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.icon().unwrap_or_default()))
        })
        .method("setIcon", 1, |this, scope, args| {
            let icon = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_icon(&icon);
            })?;
            Ok(Value::Undefined)
        })
        .method("isOpen", 0, |this, _, _| {
            Ok(Value::Bool(read_annot(this)?.is_open()))
        })
        .method("setIsOpen", 1, |this, _, args| {
            let state = if val_to_bool(arg(args, 0), true) {
                PopupState::Open
            } else {
                PopupState::Closed
            };
            edit_annot(this, |e| {
                e.set_open(state);
            })?;
            Ok(Value::Undefined)
        })
        .method("update", 0, |this, _, _| {
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            appearances
                .update(&mut guard.edit, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Bool(true))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object PDFAnnotation(page={}, obj={})]",
                this.page, this.id
            )))
        });

    runtime.register(&class)
}

fn register_pdf_widget(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfWidget>::new("PDFWidget")
        .method("getObject", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsPdfObject::indirect(
                Rc::clone(&this.doc),
                this.id,
            ))?))
        })
        .method("getName", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let name = form
                .find_by_id(this.id)
                .map(|f| f.full_name().to_owned())
                .unwrap_or_default();
            Ok(Value::String(name))
        })
        .method("getLabel", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let label = form
                .find_by_id(this.id)
                .and_then(|f| f.alternate_name())
                .unwrap_or_default();
            Ok(Value::String(label))
        })
        .method("getRect", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let annot = Annotation::find(&file, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(rect_to_js_array(annot.rect()))
        })
        .method("getFieldType", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let kind =
                form.find_by_id(this.id)
                    .and_then(|f| f.kind())
                    .map_or("Unknown", |k| match k {
                        FieldKind::PushButton => "Button",
                        FieldKind::CheckBox => "CheckBox",
                        FieldKind::RadioGroup => "RadioButton",
                        FieldKind::Text => "Text",
                        FieldKind::ComboBox => "ComboBox",
                        FieldKind::ListBox => "ListBox",
                        FieldKind::Signature => "Signature",
                    });
            Ok(Value::String(kind.to_owned()))
        })
        .method("getFieldFlags", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let bits = form.find_by_id(this.id).map_or(0, |f| f.flags().bits());
            Ok(Value::Number(f64::from(bits)))
        })
        .method("isReadOnly", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            Ok(Value::Bool(
                form.find_by_id(this.id).is_some_and(|f| f.is_read_only()),
            ))
        })
        .method("isChecked", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            Ok(Value::Bool(
                form.find_by_id(this.id).is_some_and(|f| f.is_checked()),
            ))
        })
        .method("getValue", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let val = form
                .find_by_id(this.id)
                .map(|f| f.value().to_plain_string())
                .unwrap_or_default();
            Ok(Value::String(val))
        })
        .method("setValue", 1, |this, scope, args| {
            let val_str = val_to_string(scope, arg(args, 0))?;
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            let mut form_edit = FormEdit::new(&mut guard.edit);
            form_edit
                .set_value(
                    this.id,
                    &FieldValue::Text(val_str),
                    WritePolicy::BypassReadOnly,
                    &mut appearances,
                )
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Bool(true))
        })
        .method("toggle", 0, |this, _, _| {
            let checked = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file)
                    .find_by_id(this.id)
                    .is_some_and(|f| f.is_checked())
            };
            let next = if checked {
                FieldValue::Button("Off".to_owned())
            } else {
                FieldValue::Button("Yes".to_owned())
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            let mut form_edit = FormEdit::new(&mut guard.edit);
            form_edit
                .set_value(
                    this.id,
                    &next,
                    WritePolicy::BypassReadOnly,
                    &mut appearances,
                )
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Bool(!checked))
        })
        .method("getOptions", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let opts: Vec<Value> = Form::new(&file)
                .find_by_id(this.id)
                .map(|f| {
                    f.options()
                        .into_iter()
                        .map(|o| Value::String(o.label))
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(opts))
        })
        .method("update", 0, |this, _, _| {
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            appearances
                .update(&mut guard.edit, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Bool(true))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!("[object PDFWidget({})]", this.id)))
        });

    runtime.register(&class)
}

fn register_pdf_graft_map(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfGraftMap>::new("PDFGraftMap")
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
            let copied = graft.object(&mut this.dst.borrow_mut().edit, &entry);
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
            let count = this.dst.borrow().edit.file().page_count();
            let at = if to < 0 || (to as usize) > count {
                count
            } else {
                to as usize
            };
            graft
                .pages(&mut this.dst.borrow_mut().edit, &[from], at)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object PDFGraftMap]".to_owned()))
        });

    runtime.register(&class)
}
