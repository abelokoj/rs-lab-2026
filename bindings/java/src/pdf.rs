//! JNI entry points for PDF editing, objects, annotations, form widgets, grafting, content
//! processing, digital signatures (`PKCS7Signer`, `PKCS7Verifier`, `PKCS7DistinguishedName`),
//! HTML `Story`, `Barcode`, and `OcrEngine`.

use std::sync::{Arc, Mutex};

use jni::EnvUnowned;
use jni::objects::{JByteArray, JClass, JFloatArray, JIntArray, JLongArray, JObjectArray, JString};
use jni::sys::{jboolean, jdouble, jfloat, jint, jlong};
use rupdf::{Conformance, Document, OpenOptions, PdfALevel, PdfUaLevel, validate_pdf};
use rupdf_barcode::{
    BarcodeFormat, DecodeOptions as BarcodeDecodeOptions, EncodeOptions as BarcodeEncodeOptions,
    decode_page, decode_pixmap, encode,
};
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, IntRect, Limits, Matrix, Rect};
use rupdf_display::{FillRule, LineCap, LineJoin, OutlineItem, ReplayOptions};
use rupdf_font::{FontFormat, FontLibrary, WritingMode};
use rupdf_ocr::{OcrEngine, OcrOptions, TemplateOcrEngine};
use rupdf_pdf::content::{
    LayerState, LayerVisibility, Layers, Operation, OperationParser, PaintTarget, PathPainting,
    Properties, Recolorer, Sanitizer, TargetColors, TextItem, TextOutliner, rewrite_pages,
    write_operations,
};
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances, Border, Color,
    FieldKind, FieldValue, Form, FormEdit, InteractiveAppearances, RefusingFormHost, ScriptConfig,
    ScriptEngine, ScriptMode, WritePolicy, annotations, delete_annotation, make_editable,
};
use rupdf_pdf::protect::{
    BakeOptions, Certificate, Collection, CollectionView, DeduplicateOptions, EmbedInvoiceOptions,
    ExportOptions, FormFontPolicy, HorizontalOrder, ImageClassSettings, ImageCompression,
    ImageRewriteOptions, ImageSubSettings, ImportOptions, InvoiceProfile, InvoiceStandard,
    KeepLarger, KeySigner, PageBox, PosterOptions, RecolorOptions, RedactImageMode, RedactOptions,
    RedactOverlay, ResubsetOptions, SignOptions, StreamDeduplication, TrimOptions, TrimOutside,
    VerifyOptions, VerticalOrder, apply_redact_annotations, audit, bake, clear_signature,
    deduplicate, embed_invoice, export_fdf, export_xfdf, import_fdf, import_xfdf, list_attachments,
    poster, recolor, remove_attachment, remove_collection, resubset_fonts, rewrite_images,
    set_collection, set_outline, sign_document, verify, verify_signature,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::write::{
    Compression, Garbage, StreamMode, WriteMode, WriteOptions, save as save_pdf_file,
    write as write_pdf_file,
};
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, FileSpec, Name, ObjRef, Object as PdfObject, PdfString, Stream,
};
use rupdf_pdf::writer::{
    OcrLayerOptions, OcrLine, OcrPage, OcrWord, PdfBuilder, StandardFont, add_ocr_layer_to_page,
};
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{Fit, HtmlSource, NodeId, Story};
use rupdf_render::{PixelFormat, Pixmap, RasterDevice, RenderOptions};
use serde::Serialize;

use crate::convert::{
    OutlineDto, index_from_jint, matrix_from_coords, new_byte_array, new_float_array,
    new_int_array, new_jstring, new_long_array, new_string_array, quad_to_array, read_bytes,
    read_floats, read_ints, read_opt_string, read_string, rect_from_coords, rect_to_array,
    to_json_jstring, usize_to_jint,
};
use crate::doc::replay_list_to_device;
use crate::error::{BindingResult, JniBindingError, ThrowRuPdfException};
use crate::handles::{
    DocumentSession, GraftSession, HandleEntry, PdfAnnotationHandle, PdfObjectHandle,
    PdfSnapshotHistory, global_handles,
};

// ---------------------------------------------------------------------------
// PDFDocument lifecycle, pages, save, undo/redo, protect
// ---------------------------------------------------------------------------

/// Creates a brand-new empty `PDFDocument` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfNewDocument<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let file = PdfFile::empty();
            let doc = Document::from_pdf_file(file, &OpenOptions::default());
            let session = Arc::new(Mutex::new(DocumentSession::new(doc)));
            Ok(global_handles().insert(HandleEntry::Document(session)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the total indirect object count of a `PDFDocument`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfCountObjects<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let file = pdf_file_of(doc_handle)?;
            Ok(usize_to_jint(file.object_ids().len()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the document trailer dictionary as a `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfGetTrailer<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let file = pdf_file_of(doc_handle)?;
            let obj = PdfObject::from(file.trailer().clone());
            Ok(insert_pdf_object(Some(doc_handle), None, obj))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the document catalog (`/Root`) dictionary as a `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfGetRoot<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let file = pdf_file_of(doc_handle)?;
            let root_ref = file.trailer().get("Root").and_then(PdfObject::as_reference);
            let obj = PdfObject::from(file.root());
            Ok(insert_pdf_object(Some(doc_handle), root_ref, obj))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Inserts a blank page of size `(width, height)` before 0-based index `at` (`at < 0` appends).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfInsertPage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    at: jint,
    width: jfloat,
    height: jfloat,
    rotate: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let file = pdf_file_of(doc_handle)?;
            let pos = if at < 0 {
                file.page_count()
            } else {
                (at as usize).min(file.page_count())
            };
            let mut edit = Edit::new(&file);
            let mut page_dict = Dict::new();
            page_dict.set(
                "MediaBox",
                vec![
                    PdfObject::from(0.0_f64),
                    PdfObject::from(0.0_f64),
                    PdfObject::from(f64::from(width)),
                    PdfObject::from(f64::from(height)),
                ],
            );
            page_dict.set("Resources", Dict::new());
            if rotate != 0 {
                page_dict.set("Rotate", PdfObject::Int(i64::from(rotate)));
            }
            let obj_ref = edit.insert_page(pos, page_dict)?;
            let updated = edit.commit();
            let page_obj = updated.object(obj_ref);
            commit_pdf_file(doc_handle, updated, "insert page")?;
            Ok(insert_pdf_object(Some(doc_handle), Some(obj_ref), page_obj))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Deletes the 0-based page `at` from a `PDFDocument`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfDeletePage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    at: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let index = index_from_jint(at, "at")?;
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            edit.delete_page(index)?;
            commit_pdf_file(doc_handle, edit.commit(), "delete page")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Rearranges pages of a `PDFDocument` according to 0-based `order`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfRearrangePages<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    order: JIntArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let raw = read_ints(env, &order, "order")?;
            let mut pages = Vec::with_capacity(raw.len());
            for idx in raw {
                pages.push(index_from_jint(idx, "page index")?);
            }
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            edit.rearrange_pages(&pages)?;
            commit_pdf_file(doc_handle, edit.commit(), "rearrange pages")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Saves a `PDFDocument` to `path` using comma-separated MuPDF/RuPDF write options.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSave<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    path: JString<'local>,
    options: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let path_str = read_string(env, &path, "path")?;
            let opts_str = read_opt_string(env, &options)?;
            let opts = parse_pdf_write_options(opts_str.as_deref());
            let file = pdf_file_of(doc_handle)?;
            save_pdf_file(&file, &path_str, &opts)?;
            let doc = global_handles().document(doc_handle)?;
            if let Some(history) = &mut doc.lock().expect("document lock poisoned").history {
                history.mark_saved();
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Serializes a `PDFDocument` to bytes using comma-separated write options.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSaveToBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    options: JString<'local>,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let opts_str = read_opt_string(env, &options)?;
            let opts = parse_pdf_write_options(opts_str.as_deref());
            let file = pdf_file_of(doc_handle)?;
            let bytes = write_pdf_file(&file, &opts)?;
            let doc = global_handles().document(doc_handle)?;
            if let Some(history) = &mut doc.lock().expect("document lock poisoned").history {
                history.mark_saved();
            }
            new_byte_array(env, &bytes)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Undo/redo & change-tracking operations (`0`=canUndo, `1`=canRedo, `2`=undo, `3`=redo, `4`=hasUnsavedChanges, `5`=canSaveIncrementally).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfHistoryOp<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    op: jint,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let doc = global_handles().document(doc_handle)?;
            let mut guard = doc.lock().expect("document lock poisoned");
            match op {
                0 => Ok(guard.history.as_ref().is_some_and(|h| h.can_undo())),
                1 => Ok(guard.history.as_ref().is_some_and(|h| h.can_redo())),
                2 => {
                    let changed = guard.history.as_mut().and_then(|h| h.undo()).is_some();
                    if changed {
                        guard.sync_from_history()?;
                    }
                    Ok(changed)
                }
                3 => {
                    let changed = guard.history.as_mut().and_then(|h| h.redo()).is_some();
                    if changed {
                        guard.sync_from_history()?;
                    }
                    Ok(changed)
                }
                4 => Ok(guard
                    .history
                    .as_ref()
                    .is_some_and(|h| h.has_unsaved_changes())),
                5 => Ok(guard
                    .document
                    .pdf_file()
                    .is_some_and(|f| !f.source().is_empty())),
                _ => Ok(false),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Begins or ends a named edit batch on a `PDFDocument` (`name == null` ends the batch).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSetOperation<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    name: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let label = read_opt_string(env, &name)?;
            let doc = global_handles().document(doc_handle)?;
            doc.lock()
                .expect("document lock poisoned")
                .pending_operation = label;
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Bakes annotations and/or form fields into PDF page content streams.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfBake<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    bake_annots: jboolean,
    bake_widgets: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let file = pdf_file_of(doc_handle)?;
            let mut opts = BakeOptions::default();
            opts.annotations = bake_annots;
            opts.forms = bake_widgets;
            opts.appearance_builder = Some(Arc::new(InteractiveAppearances::new(
                LoaderOptions::default(),
            )));
            let (updated, _) = bake(&file, &opts, &CancelToken::new())?;
            commit_pdf_file(doc_handle, updated, "bake")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Applies all `/Redact` annotations in the document and removes underlying content.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfApplyRedactions<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    black_boxes: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let doc = global_handles().document(doc_handle)?;
            let pdf_doc = doc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let mut opts = RedactOptions::default();
            opts.default_overlay = if black_boxes {
                Some(RedactOverlay::black())
            } else {
                None
            };
            let (updated, _) = apply_redact_annotations(
                pdf_doc.file(),
                pdf_doc.loader(),
                &opts,
                &CancelToken::new(),
            )?;
            commit_pdf_file(doc_handle, updated, "apply redactions")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Runs a content processor on all PDF pages (`0`=sanitize, `1`=outlineText, `2`=recolorGray, `3`=recolorRgb, `4`=recolorCmyk).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfProcessContents<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    mode: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let doc = global_handles().document(doc_handle)?;
            let pdf_doc = doc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let file = pdf_doc.file().clone();
            let pages: Vec<usize> = (0..file.page_count()).collect();
            let mut edit = Edit::new(&file);
            let cancel = CancelToken::new();
            match mode {
                0 => {
                    let mut filter = Sanitizer::new();
                    rewrite_pages(&mut edit, pdf_doc.loader(), &pages, &mut filter, &cancel)
                        .map_err(|e| JniBindingError::InvalidArgument(e.to_string()))?;
                }
                1 => {
                    let mut filter = TextOutliner::new();
                    rewrite_pages(&mut edit, pdf_doc.loader(), &pages, &mut filter, &cancel)
                        .map_err(|e| JniBindingError::InvalidArgument(e.to_string()))?;
                }
                2..=4 => {
                    let target = match mode {
                        2 => TargetColors::Gray,
                        4 => TargetColors::Cmyk,
                        _ => TargetColors::Rgb,
                    };
                    let mut filter = Recolorer::new(target);
                    rewrite_pages(&mut edit, pdf_doc.loader(), &pages, &mut filter, &cancel)
                        .map_err(|e| JniBindingError::InvalidArgument(e.to_string()))?;
                }
                _ => {
                    return Err(JniBindingError::InvalidArgument(format!(
                        "unknown PDFProcessor mode {mode}"
                    )));
                }
            }
            commit_pdf_file(doc_handle, edit.commit(), "process page contents")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Exports PDF annotations and form fields to XFDF XML.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfExportXfdf<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let file = pdf_file_of(doc_handle)?;
            let xml = export_xfdf(&file, &ExportOptions::default())?;
            new_jstring(env, &xml)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Imports XFDF XML annotations and form values into a `PDFDocument`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfImportXfdf<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    xfdf_xml: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let xml = read_string(env, &xfdf_xml, "xfdf")?;
            let file = pdf_file_of(doc_handle)?;
            let (updated, _) = import_xfdf(&file, xml.as_bytes(), &ImportOptions::default())?;
            commit_pdf_file(doc_handle, updated, "import XFDF")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Attaches an embedded file to a `PDFDocument`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAttachFile<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    filename: JString<'local>,
    description: JString<'local>,
    mime_type: JString<'local>,
    relationship: JString<'local>,
    data: JByteArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let name = read_string(env, &filename, "filename")?;
            let desc = read_opt_string(env, &description)?;
            let mime = read_opt_string(env, &mime_type)?;
            let rel = read_opt_string(env, &relationship)?;
            let bytes = read_bytes(env, &data, "data")?;
            let file = pdf_file_of(doc_handle)?;
            let mut spec = FileSpec::default();
            spec.name = name;
            spec.description = desc;
            spec.mime_type = mime;
            spec.relationship = rel.map(Name::new);
            let mut edit = Edit::new(&file);
            edit.attach_file(&spec, &bytes);
            commit_pdf_file(doc_handle, edit.commit(), "attach file")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Validates PDF structure plus optional PDF/A (`pdfa`) and PDF/UA (`pdfua`) conformance, returning JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfValidateJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    pdfa: JString<'local>,
    pdfua: JString<'local>,
) -> JString<'local> {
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

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let a_str = read_opt_string(env, &pdfa)?;
            let ua_str = read_opt_string(env, &pdfua)?;
            let pdf_a = match a_str.as_deref().map(str::to_ascii_lowercase).as_deref() {
                Some("1b") => Some(PdfALevel::A1b),
                Some("2b") => Some(PdfALevel::A2b),
                Some("2u") => Some(PdfALevel::A2u),
                Some("3b") => Some(PdfALevel::A3b),
                Some("4") => Some(PdfALevel::A4),
                _ => None,
            };
            let pdf_ua = match ua_str.as_deref().map(str::to_ascii_lowercase).as_deref() {
                Some("1") => Some(PdfUaLevel::Ua1),
                Some("2") => Some(PdfUaLevel::Ua2),
                _ => None,
            };
            let doc = global_handles()
                .document(doc_handle)?
                .lock()
                .expect("document lock poisoned")
                .document
                .clone();
            let report = validate_pdf(&doc, Conformance { pdf_a, pdf_ua })?;
            let dto = ReportDto {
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
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Enables or disables JavaScript execution state on a `PDFDocument`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSetJsEnabled<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    enabled: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let doc = global_handles().document(doc_handle)?;
            doc.lock().expect("document lock poisoned").js_enabled = enabled;
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

// ---------------------------------------------------------------------------
// PDFObject
// ---------------------------------------------------------------------------

/// Creates a primitive `PDFObject` (`0`=null, `1`=bool, `2`=int, `3`=real, `4`=string, `5`=name, `6`=array, `7`=dict).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    kind: jint,
    bool_val: jboolean,
    int_val: jlong,
    double_val: jdouble,
    str_val: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let obj = match kind {
                0 => PdfObject::Null,
                1 => PdfObject::Bool(bool_val),
                2 => PdfObject::Int(int_val),
                3 => PdfObject::from(double_val),
                4 => {
                    let text = read_opt_string(env, &str_val)?.unwrap_or_default();
                    PdfObject::String(PdfString::from_text(&text))
                }
                5 => {
                    let text = read_string(env, &str_val, "name")?;
                    PdfObject::name(text)
                }
                6 => PdfObject::from(Vec::<PdfObject>::new()),
                7 => PdfObject::from(Dict::new()),
                _ => {
                    return Err(JniBindingError::InvalidArgument(format!(
                        "unknown PDFObject kind {kind}"
                    )));
                }
            };
            let owner = (doc_handle > 0).then_some(doc_handle);
            Ok(insert_pdf_object(owner, None, obj))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Adds a `PDFObject` as a new indirect object inside `doc_handle` and returns its indirect handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAddObject<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    obj_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let inner = global_handles()
                .pdf_object(obj_handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .object
                .clone();
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            let obj_ref = edit.add(inner.clone());
            commit_pdf_file(doc_handle, edit.commit(), "add object")?;
            Ok(insert_pdf_object(Some(doc_handle), Some(obj_ref), inner))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Adds a new indirect stream object with `data` and optional dictionary `dict_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAddStream<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    dict_handle: jlong,
    data: JByteArray<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let bytes = read_bytes(env, &data, "data")?;
            let dict = if dict_handle > 0 {
                global_handles()
                    .pdf_object(dict_handle)?
                    .lock()
                    .expect("pdf object lock poisoned")
                    .object
                    .as_dict()
                    .cloned()
                    .unwrap_or_default()
            } else {
                Dict::new()
            };
            let stream_obj = PdfObject::from(Stream::new(dict, bytes));
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            let obj_ref = edit.add(stream_obj.clone());
            commit_pdf_file(doc_handle, edit.commit(), "add stream")?;
            Ok(insert_pdf_object(
                Some(doc_handle),
                Some(obj_ref),
                stream_obj,
            ))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns kind code (`0`=null, `1`=bool, `2`=int, `3`=real, `4`=string, `5`=name, `6`=array, `7`=dict, `8`=stream, `9`=ref).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectKind<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let obj = resolve_pdf_object(handle)?;
            let code = match obj {
                PdfObject::Null => 0,
                PdfObject::Bool(_) => 1,
                PdfObject::Int(_) => 2,
                PdfObject::Real(_) => 3,
                PdfObject::String(_) => 4,
                PdfObject::Name(_) => 5,
                PdfObject::Array(_) => 6,
                PdfObject::Dict(_) => 7,
                PdfObject::Stream(_) => 8,
                PdfObject::Reference(_) => 9,
            };
            Ok(code)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns a `PDFObject` as a double (for int/real) or integer/boolean/string/name representation.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectAsDouble<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jdouble {
    unowned_env
        .with_env(|_env| -> BindingResult<jdouble> {
            let obj = resolve_pdf_object(handle)?;
            Ok(obj.as_f64().unwrap_or(0.0))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns a `PDFObject` string/name/formatted representation as a Java `String`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectAsString<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let obj = resolve_pdf_object(handle)?;
            let s = match obj {
                PdfObject::Null => "null".to_owned(),
                PdfObject::Bool(b) => b.to_string(),
                PdfObject::Int(i) => i.to_string(),
                PdfObject::Real(r) => r.value().to_string(),
                PdfObject::String(ps) => ps.to_text(),
                PdfObject::Name(n) => n.to_text().into_owned(),
                PdfObject::Reference(r) => r.to_string(),
                other => format!("{other:?}"),
            };
            new_jstring(env, &s)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the number of entries in an array or dictionary `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectSize<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let obj = resolve_pdf_object(handle)?;
            let size = match obj {
                PdfObject::Array(items) => items.len(),
                PdfObject::Dict(dict) => dict.len(),
                PdfObject::Stream(stream) => stream.dict.len(),
                _ => 0,
            };
            Ok(usize_to_jint(size))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Gets a dictionary entry by key from a `PDFObject` and returns a new `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectGetKey<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let k = read_string(env, &key, "key")?;
            let owner = global_handles()
                .pdf_object(handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .doc_handle;
            let obj = resolve_pdf_object(handle)?;
            let val = obj
                .as_dict()
                .and_then(|d| d.get(&k))
                .cloned()
                .unwrap_or(PdfObject::Null);
            let obj_ref = val.as_reference();
            Ok(insert_pdf_object(owner, obj_ref, val))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Gets an array element at `index` from a `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectGetIndex<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    index: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let idx = index_from_jint(index, "index")?;
            let owner = global_handles()
                .pdf_object(handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .doc_handle;
            let obj = resolve_pdf_object(handle)?;
            let val = obj
                .as_array()
                .and_then(|arr| arr.get(idx))
                .cloned()
                .unwrap_or(PdfObject::Null);
            let obj_ref = val.as_reference();
            Ok(insert_pdf_object(owner, obj_ref, val))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Sets a dictionary entry on a `PDFObject` (persisting back to the PDF if indirect).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectPutKey<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
    val_handle: jlong,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let k = read_string(env, &key, "key")?;
            let val_entry = global_handles()
                .pdf_object(val_handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .clone();
            let val_to_store = match val_entry.obj_ref {
                Some(r) => PdfObject::Reference(r),
                None => val_entry.object,
            };
            let target_arc = global_handles().pdf_object(handle)?;
            let mut guard = target_arc.lock().expect("pdf object lock poisoned");
            match &mut guard.object {
                PdfObject::Dict(dict) => {
                    Arc::make_mut(dict).set(&k, val_to_store);
                }
                PdfObject::Stream(stream) => {
                    Arc::make_mut(stream).dict.set(&k, val_to_store);
                }
                _ => {
                    return Err(JniBindingError::InvalidArgument(
                        "PDFObject is not a dictionary or stream".into(),
                    ));
                }
            }
            let updated_obj = guard.object.clone();
            let owner = guard.doc_handle;
            let obj_ref = guard.obj_ref;
            drop(guard);
            if let (Some(dh), Some(id)) = (owner, obj_ref) {
                let file = pdf_file_of(dh)?;
                let mut edit = Edit::new(&file);
                edit.set(id, updated_obj);
                commit_pdf_file(dh, edit.commit(), "update PDF dictionary")?;
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Pushes an element onto an array `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectPush<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    val_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let val_entry = global_handles()
                .pdf_object(val_handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .clone();
            let val_to_store = match val_entry.obj_ref {
                Some(r) => PdfObject::Reference(r),
                None => val_entry.object,
            };
            let target_arc = global_handles().pdf_object(handle)?;
            let mut guard = target_arc.lock().expect("pdf object lock poisoned");
            match &mut guard.object {
                PdfObject::Array(items) => Arc::make_mut(items).push(val_to_store),
                _ => {
                    return Err(JniBindingError::InvalidArgument(
                        "PDFObject is not an array".into(),
                    ));
                }
            }
            let updated_obj = guard.object.clone();
            let owner = guard.doc_handle;
            let obj_ref = guard.obj_ref;
            drop(guard);
            if let (Some(dh), Some(id)) = (owner, obj_ref) {
                let file = pdf_file_of(dh)?;
                let mut edit = Edit::new(&file);
                edit.set(id, updated_obj);
                commit_pdf_file(dh, edit.commit(), "push PDF array item")?;
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Reads decoded (`raw == false`) or raw (`raw == true`) bytes from a stream `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectReadStream<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    raw: jboolean,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let entry = global_handles()
                .pdf_object(handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .clone();
            let resolved = resolve_pdf_object(handle)?;
            let stream = resolved.as_stream().ok_or_else(|| {
                JniBindingError::InvalidArgument("PDFObject is not a stream".into())
            })?;
            let bytes = if let Some(dh) = entry.doc_handle {
                let file = pdf_file_of(dh)?;
                if raw {
                    file.stream_raw(stream)
                } else {
                    file.stream_bytes(stream).data
                }
            } else {
                PdfFile::empty().stream_bytes(stream).data
            };
            new_byte_array(env, &bytes)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// PDFGraftMap
// ---------------------------------------------------------------------------

/// Creates a `PDFGraftMap` bound to `owner_doc_handle` (usable as either source or destination).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfGraftMapNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    owner_doc_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let _ = pdf_file_of(owner_doc_handle)?;
            Ok(
                global_handles().insert(HandleEntry::PdfGraftMap(Arc::new(Mutex::new(
                    GraftSession::new(owner_doc_handle),
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Grafts 0-based page `src_page` from the graft map's owner into `dst_doc_handle` before `dst_at` (`< 0` appends).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfGraftPage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    graft_handle: jlong,
    dst_doc_handle: jlong,
    dst_at: jint,
    src_page: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let page_idx = index_from_jint(src_page, "srcPage")?;
            let graft = global_handles().graft_map(graft_handle)?;
            let src_doc_handle = graft.lock().expect("graft lock poisoned").owner_doc;
            let src_file = pdf_file_of(src_doc_handle)?;
            let dst_file = pdf_file_of(dst_doc_handle)?;
            let pos = if dst_at < 0 {
                dst_file.page_count()
            } else {
                (dst_at as usize).min(dst_file.page_count())
            };
            let mut edit = Edit::new(&dst_file);
            graft
                .lock()
                .expect("graft lock poisoned")
                .get_or_create(src_doc_handle, &src_file, dst_doc_handle)
                .pages(&mut edit, &[page_idx], pos)?;
            commit_pdf_file(dst_doc_handle, edit.commit(), "graft page")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Copies a `PDFObject` from `src_doc_handle` into `dst_doc_handle` via `graft_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfGraftObject<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    graft_handle: jlong,
    src_doc_handle: jlong,
    dst_doc_handle: jlong,
    obj_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let entry = global_handles()
                .pdf_object(obj_handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .clone();
            let effective_src = if src_doc_handle > 0 {
                src_doc_handle
            } else {
                entry.doc_handle.unwrap_or(dst_doc_handle)
            };
            let src_file = pdf_file_of(effective_src)?;
            let dst_file = pdf_file_of(dst_doc_handle)?;
            let to_copy = match entry.obj_ref {
                Some(r) => PdfObject::Reference(r),
                None => entry.object,
            };
            let mut edit = Edit::new(&dst_file);
            let copied = if graft_handle > 0 {
                let graft = global_handles().graft_map(graft_handle)?;
                let mut guard = graft.lock().expect("graft lock poisoned");
                guard
                    .get_or_create(effective_src, &src_file, dst_doc_handle)
                    .object(&mut edit, &to_copy)
            } else {
                let mut one_off = rupdf_pdf::syntax::Graft::new(&src_file);
                one_off.object(&mut edit, &to_copy)
            };
            let updated = edit.commit();
            let obj_ref = copied.as_reference();
            let stored = match obj_ref {
                Some(id) => updated.object(id),
                None => copied,
            };
            commit_pdf_file(dst_doc_handle, updated, "graft object")?;
            Ok(insert_pdf_object(Some(dst_doc_handle), obj_ref, stored))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Grafts or merges (`merge_structures == true`) `src_page` (`< 0` = all pages) from `src_doc_handle` into `dst_doc_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfGraftPagesFrom<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    graft_handle: jlong,
    src_doc_handle: jlong,
    dst_doc_handle: jlong,
    dst_at: jint,
    src_page: jint,
    merge_structures: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let src_file = pdf_file_of(src_doc_handle)?;
            let dst_file = pdf_file_of(dst_doc_handle)?;
            let pages: Vec<usize> = if src_page < 0 {
                (0..src_file.page_count()).collect()
            } else {
                vec![index_from_jint(src_page, "srcPage")?]
            };
            let pos = if dst_at < 0 {
                dst_file.page_count()
            } else {
                (dst_at as usize).min(dst_file.page_count())
            };
            let mut edit = Edit::new(&dst_file);
            if graft_handle > 0 {
                let graft = global_handles().graft_map(graft_handle)?;
                let mut guard = graft.lock().expect("graft lock poisoned");
                let g = guard.get_or_create(src_doc_handle, &src_file, dst_doc_handle);
                if merge_structures {
                    g.merge_pages(&mut edit, &pages, pos)?;
                } else {
                    g.pages(&mut edit, &pages, pos)?;
                }
            } else {
                let mut one_off = rupdf_pdf::syntax::Graft::new(&src_file);
                if merge_structures {
                    one_off.merge_pages(&mut edit, &pages, pos)?;
                } else {
                    one_off.pages(&mut edit, &pages, pos)?;
                }
            }
            let op_name = if merge_structures {
                "merge pages"
            } else {
                "graft page"
            };
            commit_pdf_file(dst_doc_handle, edit.commit(), op_name)
        })
        .resolve::<ThrowRuPdfException>();
}

// ---------------------------------------------------------------------------
// PDFPage, PDFAnnotation, PDFWidget
// ---------------------------------------------------------------------------

/// Lists all annotation handles on a `PDFPage`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageGetAnnotations<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
) -> JLongArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JLongArray<'local>> {
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let list = annotations(&file, page.index())?;
            let handles: Vec<i64> = list
                .into_iter()
                .map(|a| {
                    global_handles().insert(HandleEntry::PdfAnnotation(Arc::new(Mutex::new(
                        PdfAnnotationHandle {
                            doc_handle,
                            page_index: a.page(),
                            annot_index: a.index(),
                            obj_ref: a.id(),
                        },
                    ))))
                })
                .collect();
            new_long_array(env, &handles)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a new PDF annotation of subtype `kind_name` on `page_handle` and returns its handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageCreateAnnotation<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    kind_name: JString<'local>,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let name = read_string(env, &kind_name, "type")?;
            let kind = AnnotationKind::from_name(&name).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("unknown annotation type: {name}"))
            })?;
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            let mut looks = Appearances::new(LoaderOptions::default());
            let rect = rect_from_coords(x0, y0, x1, y1);
            let id = if kind == AnnotationKind::Widget {
                FormEdit::new(&mut edit).create_field(
                    page.index(),
                    "Field",
                    FieldKind::Text,
                    rect,
                    &mut looks,
                )?
            } else {
                AnnotationEdit::create(&mut edit, page.index(), kind, rect)?.finish(&mut looks)?
            };
            looks.finish(&mut edit)?;
            let updated = edit.commit();
            let list = annotations(&updated, page.index())?;
            let annot_index = list
                .iter()
                .position(|a| a.id() == Some(id))
                .unwrap_or_else(|| list.len().saturating_sub(1));
            commit_pdf_file(doc_handle, updated, "create annotation")?;
            Ok(
                global_handles().insert(HandleEntry::PdfAnnotation(Arc::new(Mutex::new(
                    PdfAnnotationHandle {
                        doc_handle,
                        page_index: page.index(),
                        annot_index,
                        obj_ref: Some(id),
                    },
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Deletes an annotation from its owning `PDFPage`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageDeleteAnnotation<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let annot_ref = global_handles()
                .pdf_annotation(annot_handle)?
                .lock()
                .expect("annotation lock poisoned")
                .clone();
            let file = pdf_file_of(annot_ref.doc_handle)?;
            let mut edit = Edit::new(&file);
            let id = match annot_ref.obj_ref {
                Some(id) => id,
                None => make_editable(&mut edit, annot_ref.page_index, annot_ref.annot_index)?,
            };
            delete_annotation(&mut edit, annot_ref.page_index, id)?;
            commit_pdf_file(annot_ref.doc_handle, edit.commit(), "delete annotation")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns full JSON properties of a `PDFAnnotation` / `PDFWidget`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotInfoJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) -> JString<'local> {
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

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let (file, annot) = load_annotation(annot_handle)?;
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
            let dto = AnnotDto {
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
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Updates an annotation's contents, rect, flags, opacity, or colors.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotUpdate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    contents: JString<'local>,
    rect_arr: JFloatArray<'local>,
    flags: jint,
    opacity: jfloat,
    color_arr: JFloatArray<'local>,
    border_width: jfloat,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let contents_opt = read_opt_string(env, &contents)?;
            let rect_vec = if rect_arr.is_null() {
                None
            } else {
                Some(read_floats(env, &rect_arr, "rect")?)
            };
            let color_vec = if color_arr.is_null() {
                None
            } else {
                Some(read_floats(env, &color_arr, "color")?)
            };
            let handle_arc = global_handles().pdf_annotation(annot_handle)?;
            let mut info = handle_arc.lock().expect("annotation lock poisoned").clone();
            let file = pdf_file_of(info.doc_handle)?;
            let mut edit = Edit::new(&file);
            let id = match info.obj_ref {
                Some(id) => id,
                None => {
                    let created = make_editable(&mut edit, info.page_index, info.annot_index)?;
                    info.obj_ref = Some(created);
                    handle_arc.lock().expect("annotation lock poisoned").obj_ref = Some(created);
                    created
                }
            };
            let mut looks = Appearances::new(LoaderOptions::default());
            {
                let mut ae = AnnotationEdit::new(&mut edit, id)?;
                if let Some(ref text) = contents_opt {
                    ae.set_contents(text);
                }
                if let Some(ref r) = rect_vec
                    && r.len() >= 4
                {
                    ae.set_rect(rect_from_coords(r[0], r[1], r[2], r[3]));
                }
                if flags >= 0 {
                    ae.set_flags(AnnotationFlags::from_bits(flags as u32));
                }
                if opacity >= 0.0 {
                    ae.set_opacity(opacity);
                }
                if let Some(ref c) = color_vec {
                    ae.set_color(Color::from_components(c));
                }
                if border_width >= 0.0 {
                    ae.set_border(&Border::solid(border_width));
                }
                ae.finish(&mut looks)?;
            }
            looks.finish(&mut edit)?;
            commit_pdf_file(info.doc_handle, edit.commit(), "update annotation")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sets a form widget's text or choice value and regenerates its appearance stream.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetSetValue<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    value: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let val = read_string(env, &value, "value")?;
            let info = global_handles()
                .pdf_annotation(annot_handle)?
                .lock()
                .expect("annotation lock poisoned")
                .clone();
            let file = pdf_file_of(info.doc_handle)?;
            let mut edit = Edit::new(&file);
            let id = match info.obj_ref {
                Some(id) => id,
                None => make_editable(&mut edit, info.page_index, info.annot_index)?,
            };
            let mut looks = Appearances::new(LoaderOptions::default());
            FormEdit::new(&mut edit).set_value(
                id,
                &FieldValue::Text(val),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )?;
            looks.finish(&mut edit)?;
            commit_pdf_file(info.doc_handle, edit.commit(), "set widget value")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Toggles a checkbox or radio button widget.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetToggle<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let info = global_handles()
                .pdf_annotation(annot_handle)?
                .lock()
                .expect("annotation lock poisoned")
                .clone();
            let file = pdf_file_of(info.doc_handle)?;
            let mut edit = Edit::new(&file);
            let id = match info.obj_ref {
                Some(id) => id,
                None => make_editable(&mut edit, info.page_index, info.annot_index)?,
            };
            let mut looks = Appearances::new(LoaderOptions::default());
            let state = FormEdit::new(&mut edit).toggle_button(
                id,
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )?;
            looks.finish(&mut edit)?;
            commit_pdf_file(info.doc_handle, edit.commit(), "toggle widget")?;
            Ok(!state.is_empty())
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Digital Signatures (PKCS7Signer, PKCS7Verifier, PKCS7DistinguishedName)
// ---------------------------------------------------------------------------

/// Opens a PKCS#12 (`.p12` / `.pfx`) keystore as a [`PKCS7Signer`](KeySigner) handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pkcs7SignerFromPkcs12<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    pkcs12_bytes: JByteArray<'local>,
    password: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let bytes = read_bytes(env, &pkcs12_bytes, "pkcs12Bytes")?;
            let pwd = read_string(env, &password, "password")?;
            let signer = KeySigner::from_pkcs12(&bytes, &pwd)?;
            Ok(global_handles().insert(HandleEntry::Pkcs7Signer(Arc::new(signer))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the signer certificate's distinguished name (`subject` / `common_name` / `issuer`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pkcs7SignerNameJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    signer_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct DnDto {
        subject: String,
        issuer: String,
        common_name: String,
        serial: String,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let signer = global_handles().pkcs7_signer(signer_handle)?;
            use rupdf_pdf::protect::Signer as _;
            let cert = signer.certificates().first().ok_or_else(|| {
                JniBindingError::InvalidArgument("signer has no certificate".into())
            })?;
            let dto = DnDto {
                subject: cert.subject(),
                issuer: cert.issuer(),
                common_name: cert.common_name(),
                serial: cert.serial_number(),
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Signs a `PDFDocument` incrementally with a `PKCS7Signer` (PAdES B-B / SHA-256).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSign<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    signer_handle: jlong,
    field_name: JString<'local>,
    reason: JString<'local>,
    location: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let file = pdf_file_of(doc_handle)?;
            let signer = global_handles().pkcs7_signer(signer_handle)?;
            let mut opts = SignOptions::default();
            opts.field_name = read_opt_string(env, &field_name)?;
            opts.reason = read_opt_string(env, &reason)?;
            opts.location = read_opt_string(env, &location)?;
            let signed = sign_document(&file, signer.as_ref(), &opts)?;
            commit_pdf_file(doc_handle, signed, "sign document")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Clears a signature field by name.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfClearSignature<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    field_name: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let name = read_string(env, &field_name, "fieldName")?;
            let file = pdf_file_of(doc_handle)?;
            let cleared = clear_signature(&file, &name)?;
            commit_pdf_file(doc_handle, cleared, "clear signature")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Creates a new `PKCS7Verifier` (`VerifyOptions`) handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pkcs7VerifierNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(
                global_handles().insert(HandleEntry::Pkcs7Verifier(Arc::new(Mutex::new(
                    VerifyOptions::default(),
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Adds a DER or PEM trusted root certificate to a `PKCS7Verifier`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pkcs7VerifierAddRoot<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    verifier_handle: jlong,
    cert_bytes: JByteArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let bytes = read_bytes(env, &cert_bytes, "certBytes")?;
            let cert = Certificate::from_bytes(&bytes)?;
            let verifier = global_handles().pkcs7_verifier(verifier_handle)?;
            verifier
                .lock()
                .expect("verifier lock poisoned")
                .roots
                .push(cert);
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Verifies all signatures (or one `field_name` if non-null) on a `PDFDocument` and returns JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pkcs7VerifyJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    verifier_handle: jlong,
    doc_handle: jlong,
    field_name: JString<'local>,
) -> JString<'local> {
    #[derive(Serialize)]
    struct SigReportDto {
        field_name: String,
        subfilter: String,
        signer_name: Option<String>,
        reason: Option<String>,
        location: Option<String>,
        digest_matches: bool,
        signature_valid: bool,
        warnings: Vec<String>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let field_opt = read_opt_string(env, &field_name)?;
            let file = pdf_file_of(doc_handle)?;
            let opts = if verifier_handle > 0 {
                global_handles()
                    .pkcs7_verifier(verifier_handle)?
                    .lock()
                    .expect("verifier lock poisoned")
                    .clone()
            } else {
                VerifyOptions::default()
            };
            let reports = match field_opt {
                Some(name) if !name.is_empty() => vec![verify_signature(&file, &name, &opts)?],
                _ => verify(&file, &opts)?,
            };
            let dtos: Vec<SigReportDto> = reports
                .into_iter()
                .map(|r| SigReportDto {
                    field_name: r.field_name,
                    subfilter: r.subfilter,
                    signer_name: r.signer_name,
                    reason: r.reason,
                    location: r.location,
                    digest_matches: r.digest_matches,
                    signature_valid: r.signature_check == rupdf_pdf::protect::SignatureCheck::Valid,
                    warnings: r.warnings,
                })
                .collect();
            to_json_jstring(env, &dtos)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Story (HTML layout + DOM editing)
// ---------------------------------------------------------------------------

/// Creates an HTML `Story` with optional user CSS and optional resource `Archive` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_storyNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    html: JString<'local>,
    user_css: JString<'local>,
    archive_handle: jlong,
    em: jfloat,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let markup = read_string(env, &html, "html")?;
            let css = read_opt_string(env, &user_css)?;
            let mut opts = ReflowOpenOptions::default();
            opts.fonts = Arc::new(FontLibrary::bundled().with_system_fonts());
            if em.is_finite() && em > 0.0 {
                opts.layout.font_size = em;
            }
            if let Some(style) = css {
                opts.layout.user_css = style;
            }
            if archive_handle > 0 {
                opts.resources = Some(global_handles().archive(archive_handle)?);
            }
            let story = Story::new(HtmlSource::new(markup, ""), &opts);
            Ok(global_handles().insert(HandleEntry::Story(Arc::new(Mutex::new(story)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Places the next slice of a `Story` into `[x0, y0, x1, y1]` and returns `[more(0/1), fx0, fy0, fx1, fy1, scale]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_storyPlace<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let story = global_handles().story(handle)?;
            let placement = story
                .lock()
                .expect("story lock poisoned")
                .place(rect_from_coords(x0, y0, x1, y1))?;
            let out = [
                if placement.more { 1.0 } else { 0.0 },
                placement.filled.x0,
                placement.filled.y0,
                placement.filled.x1,
                placement.filled.y1,
                placement.scale,
            ];
            new_float_array(env, &out)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Fits and places a `Story` (`fit_mode`: `0`=Scale, `1`=Width, `2`=Height).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_storyPlaceFitted<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
    fit_mode: jint,
    least: jfloat,
    most: jfloat,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let fit = match fit_mode {
                1 => Fit::Width { least, most },
                2 => Fit::Height { most },
                _ => Fit::Scale { least, most },
            };
            let story = global_handles().story(handle)?;
            let placement = story
                .lock()
                .expect("story lock poisoned")
                .place_fitted(rect_from_coords(x0, y0, x1, y1), fit)?;
            let out = [
                if placement.more { 1.0 } else { 0.0 },
                placement.filled.x0,
                placement.filled.y0,
                placement.filled.x1,
                placement.filled.y1,
                placement.scale,
            ];
            new_float_array(env, &out)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Draws the current placed slice of a `Story` to a native `Device` with matrix `(a..f)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_storyDraw<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    story_handle: jlong,
    device_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let story = global_handles().story(story_handle)?;
            let guard = story.lock().expect("story lock poisoned");
            let mut builder = rupdf_display::DisplayList::builder(Rect::INFINITE);
            {
                let mut rec = BuilderDevice(&mut builder);
                guard.draw(&mut rec, Matrix::IDENTITY)?;
            }
            let list = builder.finish();
            drop(guard);
            replay_list_to_device(
                &list,
                device_handle,
                matrix_from_coords(a, b, c, d, e, f),
                CancelToken::new(),
            )
        })
        .resolve::<ThrowRuPdfException>();
}

/// Advances (`op == 0`) or restarts (`op == 1`) a `Story`, returning `isFinished`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_storyStep<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    op: jint,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let story = global_handles().story(handle)?;
            let mut guard = story.lock().expect("story lock poisoned");
            match op {
                0 => guard.advance(),
                1 => guard.restart(),
                _ => {}
            }
            Ok(guard.is_finished())
        })
        .resolve::<ThrowRuPdfException>()
}

/// Appends an element with text and optional inline style to the `Story`'s DOM `<body>`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_storyAppendBodyElement<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    tag: JString<'local>,
    text: JString<'local>,
    style_prop: JString<'local>,
    style_val: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let tag_str = read_string(env, &tag, "tag")?;
            let text_opt = read_opt_string(env, &text)?;
            let prop_opt = read_opt_string(env, &style_prop)?;
            let val_opt = read_opt_string(env, &style_val)?;
            let story = global_handles().story(handle)?;
            let mut guard = story.lock().expect("story lock poisoned");
            let dom = guard.dom_mut();
            let body: NodeId = dom.body();
            let elem = dom.create_element(&tag_str);
            if let Some(content) = text_opt {
                dom.append_text(elem, &content)?;
            }
            if let (Some(prop), Some(val)) = (prop_opt, val_opt) {
                dom.set_style(elem, &prop, &val)?;
            }
            dom.append(body, elem)?;
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

struct BuilderDevice<'a>(&'a mut rupdf_display::DisplayListBuilder);

impl rupdf_display::Device for BuilderDevice<'_> {
    fn event(&mut self, event: &rupdf_display::Event) -> Result<(), rupdf_display::DeviceError> {
        self.0.push(event.clone());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Barcode (all 20 1D & 2D symbologies)
// ---------------------------------------------------------------------------

/// Encodes `payload` as a barcode in `format_name` and returns a crisp sRGB `Pixmap` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeEncodeToPixmap<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    format_name: JString<'local>,
    payload: JString<'local>,
    scale: jint,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let fmt_str = read_string(env, &format_name, "format")?;
            let text = read_string(env, &payload, "payload")?;
            let fmt = BarcodeFormat::from_name(&fmt_str).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("unknown barcode format: {fmt_str}"))
            })?;
            let symbol = encode(fmt, &text, &BarcodeEncodeOptions::default())?;
            let pixmap = symbol.to_pixmap(u32::try_from(scale.max(1)).unwrap_or(4))?;
            Ok(global_handles().insert(HandleEntry::Pixmap(Arc::new(Mutex::new(pixmap)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Encodes `payload` as a barcode and returns its SVG markup.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeEncodeToSvg<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    format_name: JString<'local>,
    payload: JString<'local>,
    scale: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let fmt_str = read_string(env, &format_name, "format")?;
            let text = read_string(env, &payload, "payload")?;
            let fmt = BarcodeFormat::from_name(&fmt_str).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("unknown barcode format: {fmt_str}"))
            })?;
            let symbol = encode(fmt, &text, &BarcodeEncodeOptions::default())?;
            let svg = symbol.to_svg(scale.max(1) as f32);
            new_jstring(env, &svg)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Decodes barcodes from a `Pixmap` (`is_page == false`) or `Page` (`is_page == true`), returning JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeDecodeJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    is_page: jboolean,
    cookie_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct BarcodeDto {
        format: &'static str,
        text: String,
        quad: [f32; 8],
        orientation_degrees: f32,
        errors_corrected: usize,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let mut opts = BarcodeDecodeOptions::default();
            opts.cancel = cancel;
            let found = if is_page {
                let (page, _) = global_handles().page(handle)?;
                let list = page.display_list()?;
                decode_page(&list, &opts)?
            } else {
                let pix = global_handles().pixmap(handle)?;
                let guard = pix.lock().expect("pixmap lock poisoned");
                decode_pixmap(&guard, &opts)?
            };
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
            to_json_jstring(env, &dtos)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// OcrEngine
// ---------------------------------------------------------------------------

/// Creates the built-in pure-Rust template OCR engine handle (zero downloads required).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_ocrEngineBuiltin<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let engine: Arc<dyn OcrEngine> = Arc::new(TemplateOcrEngine::builtin_latin());
            Ok(global_handles().insert(HandleEntry::OcrEngine(engine)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Runs OCR on a `Pixmap` and returns recognized text, blocks, and confidence as JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_ocrRecognizePixmapJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    engine_handle: jlong,
    pixmap_handle: jlong,
    language: JString<'local>,
    cookie_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct OcrWordDto {
        text: String,
        bounds: [f32; 4],
        confidence: f32,
    }
    #[derive(Serialize)]
    struct OcrResultDto {
        text: String,
        mean_confidence: f32,
        skew_degrees: f32,
        words: Vec<OcrWordDto>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let engine = global_handles().ocr_engine(engine_handle)?;
            let pix = global_handles().pixmap(pixmap_handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let lang_opt = read_opt_string(env, &language)?;
            let mut opts = match lang_opt {
                Some(ref l) if !l.trim().is_empty() => OcrOptions::for_language(l)?,
                _ => OcrOptions::default(),
            };
            opts.cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let res = engine.recognize_pixmap(&guard, &opts)?;
            let words = res
                .blocks
                .iter()
                .flat_map(|b| &b.lines)
                .flat_map(|l| &l.words)
                .map(|w| OcrWordDto {
                    text: w.text.clone(),
                    bounds: rect_to_array(w.bounds),
                    confidence: w.confidence,
                })
                .collect();
            let dto = OcrResultDto {
                text: res.plain_text(),
                mean_confidence: res.mean_confidence(),
                skew_degrees: res.skew_degrees,
                words,
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Extended PDFDocument, PDFObject, PDFPage, and PDFProcessor JNI entry points
// ---------------------------------------------------------------------------

/// Allocates a new indirect null object inside `doc_handle` and returns its `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfCreateObject<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            let id = edit.add(PdfObject::Null);
            commit_pdf_file(doc_handle, edit.commit(), "create object")?;
            Ok(insert_pdf_object(
                Some(doc_handle),
                Some(id),
                PdfObject::Null,
            ))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Deletes indirect object `obj_num` from `doc_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfDeleteObject<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    obj_num: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let num = u32::try_from(obj_num).map_err(|_| {
                JniBindingError::InvalidArgument("object number must be positive".into())
            })?;
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            edit.delete(ObjRef::new(num, 0));
            commit_pdf_file(doc_handle, edit.commit(), "delete object")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Creates an indirect `PDFObject` handle referencing `(obj_num, obj_gen)` in `doc_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfNewIndirect<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    obj_num: jint,
    obj_gen: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let num = u32::try_from(obj_num).map_err(|_| {
                JniBindingError::InvalidArgument("object number must be non-negative".into())
            })?;
            let generation = u16::try_from(obj_gen.max(0)).unwrap_or(0);
            let id = ObjRef::new(num, generation);
            let file = pdf_file_of(doc_handle)?;
            let obj = file.object(id);
            Ok(insert_pdf_object(Some(doc_handle), Some(id), obj))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Finds the page dictionary of 0-based `page_index` as a `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfFindPage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    page_index: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let idx = index_from_jint(page_index, "pageIndex")?;
            let file = pdf_file_of(doc_handle)?;
            let page = file.page(idx)?;
            let obj = PdfObject::from(page.to_standalone_dict());
            Ok(insert_pdf_object(Some(doc_handle), page.id(), obj))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Inserts a `PDFObject` page dictionary before `at` (`< 0` appends) and returns its indirect handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfInsertPageObject<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    at: jint,
    page_obj_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let resolved = resolve_pdf_object(page_obj_handle)?;
            let mut dict = resolved
                .as_dict()
                .ok_or_else(|| {
                    JniBindingError::InvalidArgument("page PDFObject must be a dictionary".into())
                })?
                .clone();
            if !dict.contains_key("MediaBox") {
                dict.set(
                    "MediaBox",
                    vec![
                        PdfObject::from(0.0_f64),
                        PdfObject::from(0.0_f64),
                        PdfObject::from(612.0_f64),
                        PdfObject::from(792.0_f64),
                    ],
                );
            }
            if !dict.contains_key("Resources") {
                dict.set("Resources", Dict::new());
            }
            let file = pdf_file_of(doc_handle)?;
            let pos = if at < 0 {
                file.page_count()
            } else {
                (at as usize).min(file.page_count())
            };
            let mut edit = Edit::new(&file);
            let id = edit.insert_page(pos, dict)?;
            let updated = edit.commit();
            let stored = updated.object(id);
            commit_pdf_file(doc_handle, updated, "insert page")?;
            Ok(insert_pdf_object(Some(doc_handle), Some(id), stored))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Moves 0-based page `from` to 0-based position `to`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfMovePage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    from: jint,
    to: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let src = index_from_jint(from, "from")?;
            let file = pdf_file_of(doc_handle)?;
            let count = file.page_count();
            if src >= count {
                return Err(JniBindingError::InvalidArgument(format!(
                    "page index {src} out of range (0..{count})"
                )));
            }
            let dst = if to < 0 {
                count.saturating_sub(1)
            } else {
                (to as usize).min(count.saturating_sub(1))
            };
            if src == dst {
                return Ok(());
            }
            let mut order: Vec<usize> = (0..count).collect();
            let item = order.remove(src);
            order.insert(dst, item);
            let mut edit = Edit::new(&file);
            edit.rearrange_pages(&order)?;
            commit_pdf_file(doc_handle, edit.commit(), "move page")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Adds an already-encoded raw stream with optional `dict_handle` to `doc_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAddRawStream<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    dict_handle: jlong,
    raw_data: JByteArray<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let bytes = read_bytes(env, &raw_data, "rawData")?;
            let mut dict = if dict_handle > 0 {
                resolve_pdf_object(dict_handle)?
                    .as_dict()
                    .cloned()
                    .unwrap_or_default()
            } else {
                Dict::new()
            };
            dict.set("Length", i64::try_from(bytes.len()).unwrap_or(i64::MAX));
            let stream_obj = PdfObject::from(Stream::new(dict, bytes));
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            let obj_ref = edit.add(stream_obj.clone());
            commit_pdf_file(doc_handle, edit.commit(), "add raw stream")?;
            Ok(insert_pdf_object(
                Some(doc_handle),
                Some(obj_ref),
                stream_obj,
            ))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Embeds an `Image` into `doc_handle` as an indirect `/XObject` `/Image` and returns its `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAddImage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    image_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let image = global_handles().image(image_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let before: std::collections::HashSet<u32> =
                file.object_ids().into_iter().map(|r| r.number).collect();
            let mut builder = PdfBuilder::from_file(&file);
            let _ = builder.add_image(&image)?;
            let updated = builder.commit()?;
            let found_ref = updated
                .object_ids()
                .into_iter()
                .find(|id| {
                    !before.contains(&id.number)
                        && updated.object(*id).as_stream().is_some_and(|s| {
                            s.dict
                                .get("Subtype")
                                .and_then(PdfObject::as_name)
                                .is_some_and(|n| *n == "Image")
                        })
                })
                .ok_or_else(|| {
                    JniBindingError::InvalidArgument("failed to locate embedded image".into())
                })?;
            let obj = updated.object(found_ref);
            commit_pdf_file(doc_handle, updated, "add image")?;
            Ok(insert_pdf_object(Some(doc_handle), Some(found_ref), obj))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Embeds a `Font` into `doc_handle` (`mode`: `0`=simple, `1`=CID Type0, `2`=CJK Type0) and returns its `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAddFont<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    font_handle: jlong,
    mode: jint,
    encoding_or_ordering: JString<'local>,
    vertical: jboolean,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let font = global_handles().font(font_handle)?;
            let extra = read_opt_string(env, &encoding_or_ordering)?;
            let file = pdf_file_of(doc_handle)?;

            if mode == 0
                && let Some(std_font) = match_standard_font(font.name())
            {
                let before: std::collections::HashSet<u32> =
                    file.object_ids().into_iter().map(|r| r.number).collect();
                let mut builder = PdfBuilder::from_file(&file);
                let _ = builder.add_standard_font(std_font)?;
                let mut updated = builder.commit()?;
                let fref = updated
                    .object_ids()
                    .into_iter()
                    .find(|id| !before.contains(&id.number))
                    .ok_or_else(|| {
                        JniBindingError::InvalidArgument("failed to allocate standard font".into())
                    })?;
                if let Some(enc) = extra.as_deref().filter(|s| !s.is_empty()) {
                    let mut edit = Edit::new(&updated);
                    edit.update_dict(fref, |d| d.set("Encoding", PdfObject::name(enc)))?;
                    updated = edit.commit();
                }
                let obj = updated.object(fref);
                commit_pdf_file(doc_handle, updated, "add simple font")?;
                return Ok(insert_pdf_object(Some(doc_handle), Some(fref), obj));
            }

            let mut edit = Edit::new(&file);
            let ps_name: String = font
                .name()
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let base_name = if ps_name.is_empty() {
                "EmbeddedFont".to_owned()
            } else {
                ps_name
            };
            let bbox = font.bbox();
            let mut desc = Dict::new();
            desc.set("Type", PdfObject::name("FontDescriptor"));
            desc.set("FontName", PdfObject::name(&base_name));
            let mut flags = 32_i64;
            if font.is_monospace() {
                flags |= 1;
            }
            if font.is_serif() {
                flags |= 2;
            }
            if font.is_italic() {
                flags |= 64;
            }
            desc.set("Flags", flags);
            desc.set(
                "FontBBox",
                vec![
                    PdfObject::from(f64::from(bbox.x0 * 1000.0)),
                    PdfObject::from(f64::from(bbox.y0 * 1000.0)),
                    PdfObject::from(f64::from(bbox.x1 * 1000.0)),
                    PdfObject::from(f64::from(bbox.y1 * 1000.0)),
                ],
            );
            desc.set("ItalicAngle", if font.is_italic() { -12 } else { 0 });
            desc.set("Ascent", (font.ascent() * 1000.0).round() as i64);
            desc.set("Descent", (font.descent() * 1000.0).round() as i64);
            desc.set("CapHeight", (font.ascent() * 700.0).round() as i64);
            desc.set("StemV", if font.is_bold() { 120 } else { 80 });

            if let Some(program) = font.to_bytes() {
                let mut stream_dict = Dict::new();
                match font.format() {
                    FontFormat::TrueType => {
                        stream_dict
                            .set("Length1", i64::try_from(program.len()).unwrap_or(i64::MAX));
                        let ff_ref = edit.add(Stream::new(stream_dict, program));
                        desc.set("FontFile2", ff_ref);
                    }
                    FontFormat::OpenTypeCff => {
                        stream_dict.set("Subtype", PdfObject::name("OpenType"));
                        let ff_ref = edit.add(Stream::new(stream_dict, program));
                        desc.set("FontFile3", ff_ref);
                    }
                    FontFormat::Cff => {
                        stream_dict.set("Subtype", PdfObject::name("Type1C"));
                        let ff_ref = edit.add(Stream::new(stream_dict, program));
                        desc.set("FontFile3", ff_ref);
                    }
                    _ => {}
                }
            }
            let desc_ref = edit.add(desc);

            let font_ref = if mode == 0 {
                let mut fdict = Dict::new();
                fdict.set("Type", PdfObject::name("Font"));
                let subtype = match font.format() {
                    FontFormat::TrueType => "TrueType",
                    _ => "Type1",
                };
                fdict.set("Subtype", PdfObject::name(subtype));
                fdict.set("BaseFont", PdfObject::name(&base_name));
                fdict.set("FontDescriptor", desc_ref);
                let enc = extra
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("WinAnsiEncoding");
                fdict.set("Encoding", PdfObject::name(enc));
                edit.add(fdict)
            } else {
                let ordering = if mode == 2 {
                    extra
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Identity")
                } else {
                    "Identity"
                };
                let registry = if ordering == "Identity" {
                    "Adobe"
                } else {
                    "Adobe"
                };
                let mut sys_info = Dict::new();
                sys_info.set("Registry", PdfString::from_text(registry));
                sys_info.set("Ordering", PdfString::from_text(ordering));
                sys_info.set("Supplement", 0);

                let mut cid_dict = Dict::new();
                cid_dict.set("Type", PdfObject::name("Font"));
                let cid_subtype = match font.format() {
                    FontFormat::TrueType => "CIDFontType2",
                    _ => "CIDFontType0",
                };
                cid_dict.set("Subtype", PdfObject::name(cid_subtype));
                cid_dict.set("BaseFont", PdfObject::name(&base_name));
                cid_dict.set("CIDSystemInfo", sys_info);
                cid_dict.set("FontDescriptor", desc_ref);
                cid_dict.set("DW", 1000);
                if cid_subtype == "CIDFontType2" {
                    cid_dict.set("CIDToGIDMap", PdfObject::name("Identity"));
                }
                let cid_ref = edit.add(cid_dict);

                let mut type0 = Dict::new();
                type0.set("Type", PdfObject::name("Font"));
                type0.set("Subtype", PdfObject::name("Type0"));
                type0.set("BaseFont", PdfObject::name(&base_name));
                let cmap_name = if vertical { "Identity-V" } else { "Identity-H" };
                type0.set("Encoding", PdfObject::name(cmap_name));
                type0.set("DescendantFonts", vec![PdfObject::Reference(cid_ref)]);
                edit.add(type0)
            };

            let updated = edit.commit();
            let stored = updated.object(font_ref);
            commit_pdf_file(doc_handle, updated, "add font")?;
            Ok(insert_pdf_object(Some(doc_handle), Some(font_ref), stored))
        })
        .resolve::<ThrowRuPdfException>()
}

fn match_standard_font(name: &str) -> Option<StandardFont> {
    match name {
        "Helvetica" | "Helv" => Some(StandardFont::Helvetica),
        "Helvetica-Bold" | "HeBo" => Some(StandardFont::HelveticaBold),
        "Helvetica-Oblique" => Some(StandardFont::HelveticaOblique),
        "Helvetica-BoldOblique" => Some(StandardFont::HelveticaBoldOblique),
        "Times-Roman" | "TiRo" => Some(StandardFont::TimesRoman),
        "Times-Bold" => Some(StandardFont::TimesBold),
        "Times-Italic" => Some(StandardFont::TimesItalic),
        "Times-BoldItalic" => Some(StandardFont::TimesBoldItalic),
        "Courier" | "Cour" => Some(StandardFont::Courier),
        "Courier-Bold" => Some(StandardFont::CourierBold),
        "Courier-Oblique" => Some(StandardFont::CourierOblique),
        "Courier-BoldOblique" => Some(StandardFont::CourierBoldOblique),
        "Symbol" => Some(StandardFont::Symbol),
        "ZapfDingbats" | "ZaDb" => Some(StandardFont::ZapfDingbats),
        _ => None,
    }
}

/// Returns `[isEncrypted, wasRepaired, hasAcroForm, hasXfa, isJsEnabled, isJournalEnabled, undoSteps, redoSteps]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfDocFlags<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let doc = global_handles().document(doc_handle)?;
            let guard = doc.lock().expect("document lock poisoned");
            let file = guard
                .document
                .pdf_file()
                .ok_or(JniBindingError::RuPdf(rupdf::Error::NotPdf))?;
            let form = Form::new(file);
            let (undo_steps, redo_steps) = guard
                .history
                .as_ref()
                .map_or((0, 0), |h| (h.undo_steps(), h.redo_steps()));
            let out = [
                i32::from(file.is_encrypted()),
                i32::from(file.was_repaired()),
                i32::from(form.has_form()),
                i32::from(form.has_xfa()),
                i32::from(guard.js_enabled),
                i32::from(guard.journal_enabled),
                usize_to_jint(undo_steps),
                usize_to_jint(redo_steps),
            ];
            new_int_array(env, &out)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Controls journal state (`0`=enableJournal, `1`=disableJournal, `2`=beginImplicitOp, `3`=endImplicitOp).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfJournalControl<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    op: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let doc = global_handles().document(doc_handle)?;
            let mut guard = doc.lock().expect("document lock poisoned");
            match op {
                0 => {
                    guard.journal_enabled = true;
                    if guard.history.is_none()
                        && let Some(file) = guard.document.pdf_file().cloned()
                    {
                        guard.history = Some(PdfSnapshotHistory::new(file));
                    }
                }
                1 => {
                    guard.journal_enabled = false;
                    guard.implicit_operation = false;
                    guard.pending_operation = None;
                    if let Some(file) = guard.document.pdf_file().cloned() {
                        guard.history = Some(PdfSnapshotHistory::new(file));
                    }
                }
                2 => {
                    guard.implicit_operation = true;
                }
                3 => {
                    guard.implicit_operation = false;
                    guard.pending_operation = None;
                }
                _ => {}
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns the operation name of the next undo (`redo == false`) or redo (`redo == true`) step.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfJournalOpName<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    redo: jboolean,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let doc = global_handles().document(doc_handle)?;
            let guard = doc.lock().expect("document lock poisoned");
            let name = guard
                .history
                .as_ref()
                .and_then(|h| if redo { h.redo_name() } else { h.undo_name() })
                .unwrap_or("");
            new_jstring(env, name)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Runs `/AcroForm /CO` calculation scripts across all calculated fields and updates appearances.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfCalculate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let file = pdf_file_of(doc_handle)?;
            let mut config = ScriptConfig::default();
            config.mode = ScriptMode::Enabled;
            let mut engine = ScriptEngine::new(
                &file,
                Appearances::new(LoaderOptions::default()),
                config,
                RefusingFormHost,
            )?;
            let updated_names = engine.calculate_all()?;
            if !updated_names.is_empty() {
                let updated_file = engine.commit()?;
                commit_pdf_file(doc_handle, updated_file, "calculate form")?;
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Applies `/Redact` annotations with custom options (`image_mode`: `0`=BlankPixels, `1`=Remove, `2`=Keep).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfRedactWithOptions<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    black_boxes: jboolean,
    image_mode: jint,
    overlay_text: JString<'local>,
    repeat_overlay: jboolean,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let text_opt = read_opt_string(env, &overlay_text)?;
            let doc = global_handles().document(doc_handle)?;
            let pdf_doc = doc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let mut opts = RedactOptions::default();
            opts.images = match image_mode {
                1 => RedactImageMode::Remove,
                2 => RedactImageMode::Keep,
                _ => RedactImageMode::BlankPixels,
            };
            opts.default_overlay = if let Some(t) = text_opt.filter(|s| !s.is_empty()) {
                let mut ov = RedactOverlay::with_text([0.0, 0.0, 0.0], t, [1.0, 1.0, 1.0]);
                ov.repeat = repeat_overlay;
                Some(ov)
            } else if black_boxes {
                Some(RedactOverlay::black())
            } else {
                None
            };
            let (updated, _) = apply_redact_annotations(
                pdf_doc.file(),
                pdf_doc.loader(),
                &opts,
                &CancelToken::new(),
            )?;
            commit_pdf_file(doc_handle, updated, "redact")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Rewrites and downsamples embedded images across a `PDFDocument`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfRewriteImages<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    target_dpi: jfloat,
    threshold_dpi: jfloat,
    jpeg_quality: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let doc = global_handles().document(doc_handle)?;
            let pdf_doc = doc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let mut sub = ImageSubSettings::default();
            if target_dpi > 0.0 {
                let thresh = if threshold_dpi >= target_dpi {
                    threshold_dpi
                } else {
                    target_dpi * 1.5
                };
                sub.target_dpi = Some(target_dpi);
                sub.threshold_dpi = Some(thresh);
            }
            if jpeg_quality > 0 {
                let q = u8::try_from(jpeg_quality.clamp(1, 100)).unwrap_or(75);
                sub.compression = ImageCompression::Jpeg(q);
            } else {
                sub.compression = ImageCompression::Flate(6);
            }
            sub.keep_larger = KeepLarger::Never;
            let mut opts = ImageRewriteOptions::default();
            opts.color = ImageClassSettings::uniform(sub.clone());
            opts.gray = ImageClassSettings::uniform(sub);
            let (updated, _) =
                rewrite_images(pdf_doc.file(), pdf_doc.loader(), &opts, &CancelToken::new())?;
            commit_pdf_file(doc_handle, updated, "rewrite images")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Subsets all embedded `TrueType` and CFF fonts in `doc_handle` to used glyphs.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSubsetFonts<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    subset_form_fonts: jboolean,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let doc = global_handles().document(doc_handle)?;
            let pdf_doc = doc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let mut opts = ResubsetOptions::new();
            if subset_form_fonts {
                opts.form_fonts = FormFontPolicy::SubsetAll;
            }
            let (updated, report) =
                resubset_fonts(pdf_doc.file(), pdf_doc.loader(), &opts, &CancelToken::new())?;
            commit_pdf_file(doc_handle, updated, "subset fonts")?;
            let saved = report.bytes_before.saturating_sub(report.bytes_after);
            let out = [
                usize_to_jint(report.fonts_inspected),
                usize_to_jint(report.fonts_resubsetted),
                usize_to_jint(saved),
            ];
            new_int_array(env, &out)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Deduplicates identical indirect objects and streams in `doc_handle`, returning `[mergedObjects, mergedStreams, savedBytes]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfDeduplicate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    include_streams: jboolean,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let file = pdf_file_of(doc_handle)?;
            let mut opts = DeduplicateOptions::default();
            opts.streams = if include_streams {
                StreamDeduplication::IncludeStreams
            } else {
                StreamDeduplication::NonStreamsOnly
            };
            let (updated, report) = deduplicate(&file, &opts, &CancelToken::new())?;
            commit_pdf_file(doc_handle, updated, "deduplicate")?;
            let out = [
                usize_to_jint(report.merged_objects),
                usize_to_jint(report.merged_streams),
                usize_to_jint(report.saved_stream_bytes),
            ];
            new_int_array(env, &out)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Recolors all pages of `doc_handle` (`target_mode`: `0`=Gray, `1`=Rgb, `2`=Cmyk).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfRecolor<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    target_mode: jint,
    strip_output_intents: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let doc = global_handles().document(doc_handle)?;
            let pdf_doc = doc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let target = match target_mode {
                0 => TargetColors::Gray,
                2 => TargetColors::Cmyk,
                _ => TargetColors::Rgb,
            };
            let mut opts = RecolorOptions::new(target);
            opts.strip_output_intents = strip_output_intents;
            let updated = recolor(pdf_doc.file(), pdf_doc.loader(), &opts, &CancelToken::new())?;
            commit_pdf_file(doc_handle, updated, "recolor")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Trims pages of `doc_handle` to `box_kind` (`0`=Media, `1`=Crop, `2`=Bleed, `3`=Trim, `4`=Art).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfTrim<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    box_kind: jint,
    keep_outside_content: jboolean,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let doc = global_handles().document(doc_handle)?;
            let pdf_doc = doc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let mut opts = TrimOptions::default();
            opts.box_kind = match box_kind {
                0 => PageBox::Media,
                2 => PageBox::Bleed,
                3 => PageBox::Trim,
                4 => PageBox::Art,
                _ => PageBox::Crop,
            };
            if keep_outside_content {
                opts.outside = TrimOutside::KeepContent;
                opts.trim_annotations = TrimOutside::KeepContent;
            }
            let (updated, report) = rupdf_pdf::protect::trim(
                pdf_doc.file(),
                pdf_doc.loader(),
                &opts,
                &CancelToken::new(),
            )?;
            commit_pdf_file(doc_handle, updated, "trim")?;
            Ok(usize_to_jint(report.pages_trimmed))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Splits pages of `doc_handle` into an `x_divs` by `y_divs` poster grid.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPoster<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    x_divs: jint,
    y_divs: jint,
    overlap: jfloat,
    rtl: jboolean,
    bottom_to_top: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let x = u32::try_from(x_divs).map_err(|_| {
                JniBindingError::InvalidArgument("xDivisions must be at least 1".into())
            })?;
            let y = u32::try_from(y_divs).map_err(|_| {
                JniBindingError::InvalidArgument("yDivisions must be at least 1".into())
            })?;
            let file = pdf_file_of(doc_handle)?;
            let mut opts = PosterOptions::new(x, y);
            opts.overlap = overlap;
            if rtl {
                opts.horizontal = HorizontalOrder::RightToLeft;
            }
            if bottom_to_top {
                opts.vertical = VerticalOrder::BottomToTop;
            }
            let updated = poster(&file, &opts, &CancelToken::new())?;
            commit_pdf_file(doc_handle, updated, "poster")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Runs a structural byte-budget audit on `doc_handle` and returns JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAuditJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    top_n: jint,
) -> JString<'local> {
    #[derive(Serialize)]
    struct CategoryDto {
        category: String,
        object_count: usize,
        total_bytes: usize,
        share: f64,
    }
    #[derive(Serialize)]
    struct AuditDto {
        file_bytes: usize,
        total_objects: usize,
        reachable_objects: usize,
        unused_objects: usize,
        unused_bytes: usize,
        xref_and_overhead_bytes: usize,
        categories: Vec<CategoryDto>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let file = pdf_file_of(doc_handle)?;
            let n = usize::try_from(top_n.max(0)).unwrap_or(10);
            let rep = audit(&file, n, &CancelToken::new())?;
            let dto = AuditDto {
                file_bytes: rep.file_bytes,
                total_objects: rep.total_objects,
                reachable_objects: rep.reachable_objects,
                unused_objects: rep.unused_objects,
                unused_bytes: rep.unused_bytes,
                xref_and_overhead_bytes: rep.xref_and_overhead_bytes,
                categories: rep
                    .categories
                    .into_iter()
                    .map(|c| CategoryDto {
                        category: format!("{:?}", c.category),
                        object_count: c.object_count,
                        total_bytes: c.total_bytes,
                        share: c.share,
                    })
                    .collect(),
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Exports form fields and annotations of `doc_handle` as FDF bytes.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfExportFdf<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let file = pdf_file_of(doc_handle)?;
            let fdf = export_fdf(&file, &ExportOptions::default())?;
            new_byte_array(env, &fdf)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Imports form fields and annotations from FDF bytes into `doc_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfImportFdf<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    fdf_bytes: JByteArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let bytes = read_bytes(env, &fdf_bytes, "fdf")?;
            let file = pdf_file_of(doc_handle)?;
            let (updated, _) = import_fdf(&file, &bytes, &ImportOptions::default())?;
            commit_pdf_file(doc_handle, updated, "import FDF")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Lists all embedded file attachments in `/Names /EmbeddedFiles` as JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfListEmbeddedFilesJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct EmbeddedFileDto {
        key: String,
        filename: String,
        description: Option<String>,
        mime_type: Option<String>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let file = pdf_file_of(doc_handle)?;
            let items: Vec<EmbeddedFileDto> = list_attachments(&file)
                .into_iter()
                .map(|(key, spec)| EmbeddedFileDto {
                    key,
                    filename: spec.name,
                    description: spec.description,
                    mime_type: spec.mime_type,
                })
                .collect();
            to_json_jstring(env, &items)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Extracts the raw payload bytes of an embedded file attachment by name.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfExtractEmbeddedFile<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    name: JString<'local>,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let target = read_string(env, &name, "name")?;
            let file = pdf_file_of(doc_handle)?;
            let found = list_attachments(&file)
                .into_iter()
                .find(|(k, spec)| k == &target || spec.name == target)
                .ok_or_else(|| {
                    JniBindingError::InvalidArgument(format!("embedded file not found: {target}"))
                })?;
            let decoded = found.1.data(&file).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("embedded file has no data: {target}"))
            })?;
            new_byte_array(env, &decoded.data)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Removes an embedded file attachment by name, returning `true` if removed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfDeleteEmbeddedFile<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    name: JString<'local>,
) -> jboolean {
    unowned_env
        .with_env(|env| -> BindingResult<jboolean> {
            let target = read_string(env, &name, "name")?;
            let file = pdf_file_of(doc_handle)?;
            let (updated, removed) = remove_attachment(&file, &target);
            if removed {
                commit_pdf_file(doc_handle, updated, "delete embedded file")?;
            }
            Ok(removed)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Configures (`view_mode` `0..=3`) or removes (`view_mode < 0`) `/Catalog /Collection` portfolio view.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSetCollection<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    view_mode: jint,
    initial_doc: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let initial = read_opt_string(env, &initial_doc)?;
            let file = pdf_file_of(doc_handle)?;
            let updated = if view_mode < 0 {
                remove_collection(&file)
            } else {
                let mut col = Collection::default();
                col.view = match view_mode {
                    1 => CollectionView::Tile,
                    2 => CollectionView::Hidden,
                    3 => CollectionView::Custom,
                    _ => CollectionView::Details,
                };
                col.initial_document = initial.filter(|s| !s.is_empty());
                set_collection(&file, &col)
            };
            commit_pdf_file(doc_handle, updated, "set collection")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Embeds a `ZUGFeRD` / Factur-X / `XRechnung` / Order-X XML invoice (`standard_code`: `0`=FacturX, `1`=Zugferd2, `2`=Zugferd1, `3`=XRechnung, `4`=OrderX).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfEmbedInvoice<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    standard_code: jint,
    profile_name: JString<'local>,
    xml_bytes: JByteArray<'local>,
    filename: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let xml = read_bytes(env, &xml_bytes, "xml")?;
            let profile_opt = read_opt_string(env, &profile_name)?;
            let fname_opt = read_opt_string(env, &filename)?;
            let standard = match standard_code {
                1 => InvoiceStandard::Zugferd2,
                2 => InvoiceStandard::Zugferd1,
                3 => InvoiceStandard::XRechnung,
                4 => InvoiceStandard::OrderX,
                _ => InvoiceStandard::FacturX,
            };
            let profile = match profile_opt.as_deref().filter(|s| !s.is_empty()) {
                Some(p) => InvoiceProfile::from_guideline(p),
                None => InvoiceProfile::En16931,
            };
            let mut opts = EmbedInvoiceOptions::new(standard, profile, xml);
            opts.filename = fname_opt.filter(|s| !s.is_empty());
            let file = pdf_file_of(doc_handle)?;
            let updated = embed_invoice(&file, &opts)?;
            commit_pdf_file(doc_handle, updated, "embed invoice")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Rasterizes `page_index`, runs OCR, and overlays an invisible searchable `3 Tr` OCR text layer.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAddOcrLayer<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    page_index: jint,
    engine_handle: jlong,
    dpi: jfloat,
    language: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let idx = index_from_jint(page_index, "pageIndex")?;
            let lang_opt = read_opt_string(env, &language)?;
            let eff_dpi = if dpi.is_finite() && dpi >= 36.0 {
                dpi
            } else {
                150.0
            };
            let scale = eff_dpi / 72.0;
            let doc = global_handles()
                .document(doc_handle)?
                .lock()
                .expect("document lock poisoned")
                .document
                .clone();
            let page = doc.page(idx)?;
            let bounds = page.bounds();
            let list = page.display_list()?;
            use rupdf_display::Device as _;

            let w = ((bounds.width() * scale).ceil().max(1.0)) as i32;
            let h = ((bounds.height() * scale).ceil().max(1.0)) as i32;
            let mut pix = Pixmap::new(
                IntRect::new(0, 0, w, h),
                PixelFormat::new(ColorSpace::device_rgb()),
                Limits::default().max_bitmap,
            )?;
            pix.fill(&[1.0, 1.0, 1.0]);
            let mut dev = RasterDevice::new(pix, RenderOptions::default())?;
            let mut replay = ReplayOptions::default();
            replay.transform =
                Matrix::translate(-bounds.x0, -bounds.y0).concat(Matrix::scale(scale, scale));
            list.replay(&mut dev, &replay)?;
            dev.finish()?;
            let rendered = dev.into_pixmap();

            let engine: Arc<dyn OcrEngine> = if engine_handle > 0 {
                global_handles().ocr_engine(engine_handle)?
            } else {
                Arc::new(TemplateOcrEngine::builtin_latin())
            };
            let ocr_opts = match lang_opt.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(l) => OcrOptions::for_language(l)?,
                None => OcrOptions::default(),
            };
            let recognized = engine.recognize_pixmap(&rendered, &ocr_opts)?;
            let inv_scale = 1.0 / scale;
            let map_rect = |r: Rect| {
                Rect::new(
                    bounds.x0 + r.x0 * inv_scale,
                    bounds.y0 + r.y0 * inv_scale,
                    bounds.x0 + r.x1 * inv_scale,
                    bounds.y0 + r.y1 * inv_scale,
                )
            };
            let lines: Vec<OcrLine> = recognized
                .blocks
                .iter()
                .flat_map(|b| &b.lines)
                .map(|line| OcrLine {
                    words: line
                        .words
                        .iter()
                        .map(|w| OcrWord {
                            text: w.text.clone(),
                            bounds: map_rect(w.bounds),
                            baseline: None,
                            confidence: Some(w.confidence),
                        })
                        .collect(),
                    bounds: map_rect(line.bounds),
                    language: lang_opt.clone(),
                    writing_mode: WritingMode::Horizontal,
                })
                .collect();
            let ocr_page = OcrPage {
                lines,
                bounds,
                language: lang_opt,
            };
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            add_ocr_layer_to_page(&mut edit, idx, &ocr_page, &OcrLayerOptions::new())?;
            commit_pdf_file(doc_handle, edit.commit(), "add OCR layer")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Replaces the document `/Outlines` bookmark tree from a JSON array of [`OutlineDto`].
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSetOutlineJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    outline_json: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let json = read_opt_string(env, &outline_json)?;
            let items: Vec<OutlineItem> = match json.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(raw) => {
                    let dtos: Vec<OutlineDto> = serde_json::from_str(raw)?;
                    dtos.iter().map(OutlineDto::to_item).collect()
                }
                None => Vec::new(),
            };
            let file = pdf_file_of(doc_handle)?;
            let updated = set_outline(&file, &items)?;
            commit_pdf_file(doc_handle, updated, "set outline")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Lists all optional-content layers (`/OCProperties`) and their default visibility as JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfLayersJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct LayerDto {
        index: usize,
        obj_num: u32,
        name: String,
        visible: bool,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let file = pdf_file_of(doc_handle)?;
            let layers = Arc::new(Layers::read(&file));
            let state = LayerState::new(Arc::clone(&layers));
            let dtos: Vec<LayerDto> = layers
                .layers()
                .iter()
                .enumerate()
                .map(|(idx, l)| LayerDto {
                    index: idx,
                    obj_num: l.id.number,
                    name: l.name.clone(),
                    visible: state.visibility(l.id) != Some(LayerVisibility::Hidden),
                })
                .collect();
            to_json_jstring(env, &dtos)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Sets default visibility of an optional-content layer by 0-based `layer_index` (`>= 0`) or `layer_name`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSetLayerVisible<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    layer_index: jint,
    layer_name: JString<'local>,
    visible: jboolean,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let name_opt = read_opt_string(env, &layer_name)?;
            let file = pdf_file_of(doc_handle)?;
            let layers = Layers::read(&file);
            let target = if layer_index >= 0 {
                layers.layers().get(layer_index as usize)
            } else if let Some(ref name) = name_opt {
                layers.layers().iter().find(|l| &l.name == name)
            } else {
                None
            };
            let layer = target.ok_or_else(|| {
                JniBindingError::InvalidArgument("optional content layer not found".into())
            })?;
            let id = layer.id;

            let root = file.root();
            let mut ocp = file
                .get(&root, "OCProperties")
                .as_dict()
                .cloned()
                .unwrap_or_default();
            let mut d_dict = file.get(&ocp, "D").as_dict().cloned().unwrap_or_default();
            let mut on_list: Vec<PdfObject> = file
                .get(&d_dict, "ON")
                .as_array()
                .map(|a| a.to_vec())
                .unwrap_or_default();
            let mut off_list: Vec<PdfObject> = file
                .get(&d_dict, "OFF")
                .as_array()
                .map(|a| a.to_vec())
                .unwrap_or_default();
            on_list.retain(|o| o.as_reference() != Some(id));
            off_list.retain(|o| o.as_reference() != Some(id));
            if visible {
                on_list.push(PdfObject::Reference(id));
            } else {
                off_list.push(PdfObject::Reference(id));
            }
            d_dict.set("ON", on_list);
            d_dict.set("OFF", off_list);
            ocp.set("D", d_dict);
            let mut edit = Edit::new(&file);
            edit.update_root(|r| r.set("OCProperties", ocp));
            commit_pdf_file(doc_handle, edit.commit(), "set layer visibility")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Counts signature fields (signed or unsigned) in `doc_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfCountSignatures<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let file = pdf_file_of(doc_handle)?;
            let form_sigs = Form::new(&file)
                .fields()
                .into_iter()
                .filter(|f| f.kind() == Some(FieldKind::Signature))
                .count();
            let verified_sigs =
                verify(&file, &VerifyOptions::default()).map_or(0, |reports| reports.len());
            Ok(usize_to_jint(form_sigs.max(verified_sigs)))
        })
        .resolve::<ThrowRuPdfException>()
}

// --- Extended PDFObject operations ---

/// Returns `[kind, objNum, objGen, size]` for a `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectInfo<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let entry = global_handles()
                .pdf_object(handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .clone();
            let indirect = entry.obj_ref.or_else(|| entry.object.as_reference());
            let (num, generation) = indirect.map_or((0, 0), |r| {
                (
                    i32::try_from(r.number).unwrap_or(i32::MAX),
                    i32::from(r.generation),
                )
            });
            let resolved = resolve_pdf_object(handle)?;
            let (kind, size) = match &resolved {
                PdfObject::Null => (0, 0),
                PdfObject::Bool(_) => (1, 0),
                PdfObject::Int(_) => (2, 0),
                PdfObject::Real(_) => (3, 0),
                PdfObject::String(s) => (4, s.as_bytes().len()),
                PdfObject::Name(_) => (5, 0),
                PdfObject::Array(items) => (6, items.len()),
                PdfObject::Dict(dict) => (7, dict.len()),
                PdfObject::Stream(stream) => (8, stream.dict.len()),
                PdfObject::Reference(_) => (9, 0),
            };
            new_int_array(env, &[kind, num, generation, usize_to_jint(size)])
        })
        .resolve::<ThrowRuPdfException>()
}

/// Resolves an indirect `PDFObject` into a direct `PDFObject` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectResolve<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let owner = global_handles()
                .pdf_object(handle)?
                .lock()
                .expect("pdf object lock poisoned")
                .doc_handle;
            let resolved = resolve_pdf_object(handle)?;
            Ok(insert_pdf_object(owner, None, resolved))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a `PDFObject` byte string from raw `byte[]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectNewByteString<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    bytes: JByteArray<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let raw = read_bytes(env, &bytes, "bytes")?;
            let owner = (doc_handle > 0).then_some(doc_handle);
            Ok(insert_pdf_object(
                owner,
                None,
                PdfObject::String(PdfString::new(&raw)),
            ))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the raw byte slice of a string or name `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectAsBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let resolved = resolve_pdf_object(handle)?;
            let bytes: Vec<u8> = match resolved {
                PdfObject::String(s) => s.as_bytes().to_vec(),
                PdfObject::Name(n) => n.as_bytes().to_vec(),
                other => format!("{other:?}").into_bytes(),
            };
            new_byte_array(env, &bytes)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Lists all dictionary keys of a dictionary or stream `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectKeys<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JObjectArray<'local, JString<'local>> {
    unowned_env
        .with_env(
            |env| -> BindingResult<JObjectArray<'local, JString<'local>>> {
                let resolved = resolve_pdf_object(handle)?;
                let keys: Vec<String> = match resolved {
                    PdfObject::Dict(dict) => {
                        dict.iter().map(|(k, _)| k.to_text().into_owned()).collect()
                    }
                    PdfObject::Stream(stream) => stream
                        .dict
                        .iter()
                        .map(|(k, _)| k.to_text().into_owned())
                        .collect(),
                    _ => Vec::new(),
                };
                new_string_array(env, &keys)
            },
        )
        .resolve::<ThrowRuPdfException>()
}

/// Returns `true` if a dictionary or stream `PDFObject` contains `key`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectContainsKey<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
) -> jboolean {
    unowned_env
        .with_env(|env| -> BindingResult<jboolean> {
            let k = read_string(env, &key, "key")?;
            let resolved = resolve_pdf_object(handle)?;
            let has = match resolved {
                PdfObject::Dict(dict) => dict.contains_key(&k),
                PdfObject::Stream(stream) => stream.dict.contains_key(&k),
                _ => false,
            };
            Ok(has)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Deletes `key` from a dictionary or stream `PDFObject` (persisting if indirect).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectDeleteKey<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    key: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let k = read_string(env, &key, "key")?;
            mutate_pdf_object(handle, "delete PDF dictionary key", |obj| match obj {
                PdfObject::Dict(dict) => {
                    Arc::make_mut(dict).remove(&k);
                    Ok(())
                }
                PdfObject::Stream(stream) => {
                    Arc::make_mut(stream).dict.remove(&k);
                    Ok(())
                }
                _ => Err(JniBindingError::InvalidArgument(
                    "PDFObject is not a dictionary or stream".into(),
                )),
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Replaces element at `index` in an array `PDFObject` (expanding with nulls if needed).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectPutIndex<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    index: jint,
    val_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let idx = index_from_jint(index, "index")?;
            let val = object_value_to_store(val_handle)?;
            mutate_pdf_object(handle, "put PDF array item", |obj| match obj {
                PdfObject::Array(items) => {
                    let vec = Arc::make_mut(items);
                    if idx >= vec.len() {
                        vec.resize(idx + 1, PdfObject::Null);
                    }
                    vec[idx] = val;
                    Ok(())
                }
                _ => Err(JniBindingError::InvalidArgument(
                    "PDFObject is not an array".into(),
                )),
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Inserts element at `index` in an array `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectInsertIndex<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    index: jint,
    val_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let idx = index_from_jint(index, "index")?;
            let val = object_value_to_store(val_handle)?;
            mutate_pdf_object(handle, "insert PDF array item", |obj| match obj {
                PdfObject::Array(items) => {
                    let vec = Arc::make_mut(items);
                    let pos = idx.min(vec.len());
                    vec.insert(pos, val);
                    Ok(())
                }
                _ => Err(JniBindingError::InvalidArgument(
                    "PDFObject is not an array".into(),
                )),
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Deletes element at `index` from an array `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectDeleteIndex<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    index: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let idx = index_from_jint(index, "index")?;
            mutate_pdf_object(handle, "delete PDF array item", |obj| match obj {
                PdfObject::Array(items) => {
                    let vec = Arc::make_mut(items);
                    if idx < vec.len() {
                        vec.remove(idx);
                    }
                    Ok(())
                }
                _ => Err(JniBindingError::InvalidArgument(
                    "PDFObject is not an array".into(),
                )),
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Clears all entries from an array or dictionary `PDFObject`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectClear<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            mutate_pdf_object(handle, "clear PDFObject", |obj| match obj {
                PdfObject::Array(items) => {
                    Arc::make_mut(items).clear();
                    Ok(())
                }
                PdfObject::Dict(dict) => {
                    *Arc::make_mut(dict) = Dict::new();
                    Ok(())
                }
                _ => Err(JniBindingError::InvalidArgument(
                    "PDFObject is not an array or dictionary".into(),
                )),
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Replaces the stream payload bytes of a stream `PDFObject` (`raw == false` strips existing `/Filter`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfObjectWriteStream<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    data: JByteArray<'local>,
    raw: jboolean,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let bytes = read_bytes(env, &data, "data")?;
            mutate_pdf_object(handle, "write PDF stream", |obj| match obj {
                PdfObject::Stream(stream) => {
                    let mut dict = stream.dict.clone();
                    if !raw {
                        dict.remove("Filter");
                        dict.remove("DecodeParms");
                    }
                    dict.set("Length", i64::try_from(bytes.len()).unwrap_or(i64::MAX));
                    *obj = PdfObject::from(Stream::new(dict, bytes));
                    Ok(())
                }
                PdfObject::Dict(dict) => {
                    let mut d = (**dict).clone();
                    if !raw {
                        d.remove("Filter");
                        d.remove("DecodeParms");
                    }
                    d.set("Length", i64::try_from(bytes.len()).unwrap_or(i64::MAX));
                    *obj = PdfObject::from(Stream::new(d, bytes));
                    Ok(())
                }
                _ => Err(JniBindingError::InvalidArgument(
                    "PDFObject is not a stream or dictionary".into(),
                )),
            })
        })
        .resolve::<ThrowRuPdfException>();
}

fn object_value_to_store(val_handle: jlong) -> BindingResult<PdfObject> {
    let val_entry = global_handles()
        .pdf_object(val_handle)?
        .lock()
        .expect("pdf object lock poisoned")
        .clone();
    Ok(match val_entry.obj_ref {
        Some(r) => PdfObject::Reference(r),
        None => val_entry.object,
    })
}

fn mutate_pdf_object(
    handle: jlong,
    op_name: &str,
    mutate: impl FnOnce(&mut PdfObject) -> BindingResult<()>,
) -> BindingResult<()> {
    let target_arc = global_handles().pdf_object(handle)?;
    let mut guard = target_arc.lock().expect("pdf object lock poisoned");
    if let (Some(dh), Some(id)) = (guard.doc_handle, guard.obj_ref) {
        let file = pdf_file_of(dh)?;
        guard.object = file.object(id);
    }
    mutate(&mut guard.object)?;
    let updated_obj = guard.object.clone();
    let owner = guard.doc_handle;
    let obj_ref = guard.obj_ref;
    drop(guard);
    if let (Some(dh), Some(id)) = (owner, obj_ref) {
        let file = pdf_file_of(dh)?;
        let mut edit = Edit::new(&file);
        edit.set(id, updated_obj);
        commit_pdf_file(dh, edit.commit(), op_name)?;
    }
    Ok(())
}

// --- Extended PDFPage and PDFProcessor operations ---

/// Returns the underlying page dictionary `PDFObject` handle of a `PDFPage`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageObject<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let p = file.page(page.index())?;
            Ok(insert_pdf_object(
                Some(doc_handle),
                p.id(),
                PdfObject::from(p.to_standalone_dict()),
            ))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the clockwise `/Rotate` angle (`0`, `90`, `180`, `270`) of a `PDFPage`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageGetRotation<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let p = file.page(page.index())?;
            Ok(p.geometry(&file).rotation())
        })
        .resolve::<ThrowRuPdfException>()
}

/// Sets the clockwise `/Rotate` angle (`0`, `90`, `180`, `270`) of a `PDFPage`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageSetRotation<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    rotation: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let p = file.page(page.index())?;
            let id = p.id().ok_or_else(|| {
                JniBindingError::InvalidArgument("page has no indirect dictionary".into())
            })?;
            let norm = rotation.rem_euclid(360);
            let mut edit = Edit::new(&file);
            edit.update_dict(id, |d| d.set("Rotate", i64::from(norm)))?;
            commit_pdf_file(doc_handle, edit.commit(), "set page rotation")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns `[x0, y0, x1, y1]` of a named PDF page box (`MediaBox`, `CropBox`, `BleedBox`, `TrimBox`, `ArtBox`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageGetBox<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    box_name: JString<'local>,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let key = read_string(env, &box_name, "boxName")?;
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let p = file.page(page.index())?;
            let rect = p
                .attribute(&key)
                .and_then(|obj| {
                    let resolved = file.resolve(obj);
                    let arr = resolved.as_array()?;
                    if arr.len() < 4 {
                        return None;
                    }
                    let c = |i: usize| file.resolve(&arr[i]).as_f64().map(|v| v as f32);
                    Some(Rect::new(c(0)?, c(1)?, c(2)?, c(3)?))
                })
                .unwrap_or_else(|| {
                    if key == "MediaBox" {
                        p.media_box(&file)
                    } else {
                        p.crop_box(&file)
                    }
                });
            new_float_array(env, &rect_to_array(rect))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Updates a named PDF page box (`MediaBox`, `CropBox`, `BleedBox`, `TrimBox`, `ArtBox`) on a `PDFPage`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageSetBox<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    box_name: JString<'local>,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let key = read_string(env, &box_name, "boxName")?;
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let p = file.page(page.index())?;
            let id = p.id().ok_or_else(|| {
                JniBindingError::InvalidArgument("page has no indirect dictionary".into())
            })?;
            let mut edit = Edit::new(&file);
            edit.update_dict(id, |d| {
                d.set(
                    &key,
                    vec![
                        PdfObject::from(f64::from(x0)),
                        PdfObject::from(f64::from(y0)),
                        PdfObject::from(f64::from(x1)),
                        PdfObject::from(f64::from(y1)),
                    ],
                );
            })?;
            commit_pdf_file(doc_handle, edit.commit(), "set page box")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Creates a new form widget on `page_handle` (`kind_code`: `1`=PushButton, `2`=CheckBox, `3`=ComboBox, `4`=ListBox, `5`=RadioGroup, `6`=Signature, `7`=Text).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageCreateWidget<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    kind_code: jint,
    field_name: JString<'local>,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let name = read_string(env, &field_name, "fieldName")?;
            let kind = match kind_code {
                1 => FieldKind::PushButton,
                2 => FieldKind::CheckBox,
                3 => FieldKind::ComboBox,
                4 => FieldKind::ListBox,
                5 => FieldKind::RadioGroup,
                6 => FieldKind::Signature,
                _ => FieldKind::Text,
            };
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let mut edit = Edit::new(&file);
            let mut looks = Appearances::new(LoaderOptions::default());
            let id = FormEdit::new(&mut edit).create_field(
                page.index(),
                &name,
                kind,
                rect_from_coords(x0, y0, x1, y1),
                &mut looks,
            )?;
            looks.finish(&mut edit)?;
            let updated = edit.commit();
            let list = annotations(&updated, page.index())?;
            let annot_index = list
                .iter()
                .position(|a| a.id() == Some(id))
                .unwrap_or_else(|| list.len().saturating_sub(1));
            commit_pdf_file(doc_handle, updated, "create widget")?;
            Ok(
                global_handles().insert(HandleEntry::PdfAnnotation(Arc::new(Mutex::new(
                    PdfAnnotationHandle {
                        doc_handle,
                        page_index: page.index(),
                        annot_index,
                        obj_ref: Some(id),
                    },
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a `/Link` annotation on `page_handle` targeting a URI (`target_page < 0`) or internal page (`target_page >= 0`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageCreateLink<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
    uri: JString<'local>,
    target_page: jint,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let uri_opt = read_opt_string(env, &uri)?;
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let dest_page_ref = if target_page >= 0 {
                file.page(target_page as usize)?.id()
            } else {
                None
            };
            let mut edit = Edit::new(&file);
            let mut looks = Appearances::new(LoaderOptions::default());
            let mut ae = AnnotationEdit::create(
                &mut edit,
                page.index(),
                AnnotationKind::Link,
                rect_from_coords(x0, y0, x1, y1),
            )?;
            ae.set_border(&Border::solid(0.0));
            if let Some(pref) = dest_page_ref {
                ae.set_entry(
                    "Dest",
                    Some(vec![PdfObject::Reference(pref), PdfObject::name("Fit")].into()),
                );
            } else if let Some(u) = uri_opt {
                let mut act = Dict::new();
                act.set("Type", PdfObject::name("Action"));
                act.set("S", PdfObject::name("URI"));
                act.set("URI", PdfString::from_text(&u));
                ae.set_entry("A", Some(act.into()));
            }
            let id = ae.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            let updated = edit.commit();
            let list = annotations(&updated, page.index())?;
            let annot_index = list
                .iter()
                .position(|a| a.id() == Some(id))
                .unwrap_or_else(|| list.len().saturating_sub(1));
            commit_pdf_file(doc_handle, updated, "create link")?;
            Ok(
                global_handles().insert(HandleEntry::PdfAnnotation(Arc::new(Mutex::new(
                    PdfAnnotationHandle {
                        doc_handle,
                        page_index: page.index(),
                        annot_index,
                        obj_ref: Some(id),
                    },
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Regenerates any missing or dirty annotation appearances on `page_handle`, returning `true` if updated.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfPageUpdate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    page_handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let (page, doc_handle) = global_handles().page(page_handle)?;
            let file = pdf_file_of(doc_handle)?;
            let list = annotations(&file, page.index())?;
            if list.is_empty() {
                return Ok(false);
            }
            let mut edit = Edit::new(&file);
            let mut looks = Appearances::new(LoaderOptions::default());
            let mut any = false;
            for annot in &list {
                if !annot.has_appearance()
                    && let Some(id) = annot.id()
                    && looks.update(&mut edit, id).is_ok()
                {
                    any = true;
                }
            }
            if any {
                looks.finish(&mut edit)?;
                commit_pdf_file(doc_handle, edit.commit(), "update page appearances")?;
            }
            Ok(any)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Parses PDF content-stream operations from `page_index` (`>= 0`) or raw `stream_bytes` (`page_index < 0`) into JSON for `PDFProcessor`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfParseOperationsJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    page_index: jint,
    stream_bytes: JByteArray<'local>,
) -> JString<'local> {
    #[derive(Serialize)]
    struct OpDto {
        op: &'static str,
        nums: Vec<f32>,
        strs: Vec<String>,
        raw: String,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let data: Vec<u8> = if page_index >= 0 {
                let file = pdf_file_of(doc_handle)?;
                let p = file.page(page_index as usize)?;
                collect_page_content_bytes(&file, p.dict())
            } else {
                read_bytes(env, &stream_bytes, "streamBytes")?
            };
            let mut dtos = Vec::new();
            for operation in OperationParser::new(&data, 64) {
                let raw_bytes = write_operations(std::slice::from_ref(&operation));
                let raw = String::from_utf8_lossy(&raw_bytes).into_owned();
                let (op, nums, strs) = describe_operation(&operation);
                dtos.push(OpDto {
                    op,
                    nums,
                    strs,
                    raw,
                });
            }
            to_json_jstring(env, &dtos)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Replaces the `/Contents` stream of `page_index` on `doc_handle` with `content_bytes`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfSetPageContentBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    doc_handle: jlong,
    page_index: jint,
    content_bytes: JByteArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let idx = index_from_jint(page_index, "pageIndex")?;
            let bytes = read_bytes(env, &content_bytes, "contentBytes")?;
            let file = pdf_file_of(doc_handle)?;
            let page = file.page(idx)?;
            let page_id = page.id().ok_or_else(|| {
                JniBindingError::InvalidArgument("page has no indirect dictionary".into())
            })?;
            let mut edit = Edit::new(&file);
            let stream_ref = edit.add(Stream::new(Dict::new(), bytes));
            edit.update_dict(page_id, |d| d.set("Contents", stream_ref))?;
            commit_pdf_file(doc_handle, edit.commit(), "rewrite page content")
        })
        .resolve::<ThrowRuPdfException>();
}

fn collect_page_content_bytes(file: &PdfFile, page_dict: &Dict) -> Vec<u8> {
    let contents = file.get(page_dict, "Contents");
    match contents {
        PdfObject::Stream(s) => file.stream_bytes(&s).data,
        PdfObject::Array(items) => {
            let mut out = Vec::new();
            for item in items.iter() {
                if let PdfObject::Stream(s) = file.resolve(item) {
                    if !out.is_empty() && !out.ends_with(b"\n") {
                        out.push(b'\n');
                    }
                    out.extend_from_slice(&file.stream_bytes(&s).data);
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn describe_operation(operation: &Operation) -> (&'static str, Vec<f32>, Vec<String>) {
    match operation {
        Operation::Save => ("q", Vec::new(), Vec::new()),
        Operation::Restore => ("Q", Vec::new(), Vec::new()),
        Operation::Concat(m) => ("cm", vec![m.a, m.b, m.c, m.d, m.e, m.f], Vec::new()),
        Operation::LineWidth(w) => ("w", vec![*w], Vec::new()),
        Operation::LineCap(cap) => {
            let code = match cap {
                LineCap::Butt => 0.0,
                LineCap::Round => 1.0,
                LineCap::Square | LineCap::Triangle => 2.0,
            };
            ("J", vec![code], Vec::new())
        }
        Operation::LineJoin(join) => {
            let code = match join {
                LineJoin::Miter | LineJoin::MiterClip => 0.0,
                LineJoin::Round => 1.0,
                LineJoin::Bevel => 2.0,
            };
            ("j", vec![code], Vec::new())
        }
        Operation::MiterLimit(m) => ("M", vec![*m], Vec::new()),
        Operation::Dash { lengths, phase } => {
            let mut nums = Vec::with_capacity(lengths.len() + 1);
            nums.push(*phase);
            nums.extend_from_slice(lengths);
            ("d", nums, Vec::new())
        }
        Operation::RenderingIntent(n) => ("ri", Vec::new(), vec![n.to_text().into_owned()]),
        Operation::Flatness(i) => ("i", vec![*i], Vec::new()),
        Operation::ExtGState(n) => ("gs", Vec::new(), vec![n.to_text().into_owned()]),
        Operation::MoveTo(p) => ("m", vec![p.x, p.y], Vec::new()),
        Operation::LineTo(p) => ("l", vec![p.x, p.y], Vec::new()),
        Operation::CurveTo(p1, p2, p3) => {
            ("c", vec![p1.x, p1.y, p2.x, p2.y, p3.x, p3.y], Vec::new())
        }
        Operation::CurveFromCurrent(p2, p3) => ("v", vec![p2.x, p2.y, p3.x, p3.y], Vec::new()),
        Operation::CurveToFinal(p1, p3) => ("y", vec![p1.x, p1.y, p3.x, p3.y], Vec::new()),
        Operation::ClosePath => ("h", Vec::new(), Vec::new()),
        Operation::Rectangle {
            origin,
            width,
            height,
        } => ("re", vec![origin.x, origin.y, *width, *height], Vec::new()),
        Operation::PaintPath(painting) => {
            let op = match painting {
                PathPainting::Stroke => "S",
                PathPainting::CloseStroke => "s",
                PathPainting::Fill(FillRule::NonZero) => "f",
                PathPainting::Fill(FillRule::EvenOdd) => "f*",
                PathPainting::FillStroke(FillRule::NonZero) => "B",
                PathPainting::FillStroke(FillRule::EvenOdd) => "B*",
                PathPainting::CloseFillStroke(FillRule::NonZero) => "b",
                PathPainting::CloseFillStroke(FillRule::EvenOdd) => "b*",
                PathPainting::Discard => "n",
            };
            (op, Vec::new(), Vec::new())
        }
        Operation::Clip(rule) => (
            match rule {
                FillRule::NonZero => "W",
                FillRule::EvenOdd => "W*",
            },
            Vec::new(),
            Vec::new(),
        ),
        Operation::BeginText => ("BT", Vec::new(), Vec::new()),
        Operation::EndText => ("ET", Vec::new(), Vec::new()),
        Operation::CharSpacing(v) => ("Tc", vec![*v], Vec::new()),
        Operation::WordSpacing(v) => ("Tw", vec![*v], Vec::new()),
        Operation::HorizontalScale(v) => ("Tz", vec![*v], Vec::new()),
        Operation::Leading(v) => ("TL", vec![*v], Vec::new()),
        Operation::Font { name, size } => ("Tf", vec![*size], vec![name.to_text().into_owned()]),
        Operation::TextMode(mode) => ("Tr", vec![f32::from(mode.number())], Vec::new()),
        Operation::Rise(v) => ("Ts", vec![*v], Vec::new()),
        Operation::MoveText(p) => ("Td", vec![p.x, p.y], Vec::new()),
        Operation::MoveTextSetLeading(p) => ("TD", vec![p.x, p.y], Vec::new()),
        Operation::TextMatrix(m) => ("Tm", vec![m.a, m.b, m.c, m.d, m.e, m.f], Vec::new()),
        Operation::NextLine => ("T*", Vec::new(), Vec::new()),
        Operation::ShowText(s) => ("Tj", Vec::new(), vec![s.to_text()]),
        Operation::ShowAdjusted(items) => {
            let mut nums = Vec::with_capacity(items.len() * 2);
            let mut strs = Vec::new();
            for item in items.iter() {
                match item {
                    TextItem::Text(s) => {
                        nums.push(0.0);
                        nums.push(0.0);
                        strs.push(s.to_text());
                    }
                    TextItem::Adjust(adj) => {
                        nums.push(1.0);
                        nums.push(*adj);
                    }
                }
            }
            ("TJ", nums, strs)
        }
        Operation::NextLineShow(s) => ("'", Vec::new(), vec![s.to_text()]),
        Operation::NextLineShowSpaced {
            word_spacing,
            char_spacing,
            text,
        } => (
            "\"",
            vec![*word_spacing, *char_spacing],
            vec![text.to_text()],
        ),
        Operation::GlyphWidth(p) => ("d0", vec![p.x, p.y], Vec::new()),
        Operation::GlyphShape { advance, bbox } => (
            "d1",
            vec![advance.x, advance.y, bbox.x0, bbox.y0, bbox.x1, bbox.y1],
            Vec::new(),
        ),
        Operation::ColorSpace(target, name) => (
            match target {
                PaintTarget::Stroke => "CS",
                PaintTarget::Fill => "cs",
            },
            Vec::new(),
            vec![name.to_text().into_owned()],
        ),
        Operation::Color {
            target,
            components,
            pattern,
        } => {
            let op = match (target, pattern.is_some()) {
                (PaintTarget::Stroke, true) => "SCN",
                (PaintTarget::Stroke, false) => "SC",
                (PaintTarget::Fill, true) => "scn",
                (PaintTarget::Fill, false) => "sc",
            };
            let strs = pattern
                .as_ref()
                .map_or_else(Vec::new, |n| vec![n.to_text().into_owned()]);
            (op, components.to_vec(), strs)
        }
        Operation::Gray(target, g) => (
            match target {
                PaintTarget::Stroke => "G",
                PaintTarget::Fill => "g",
            },
            vec![*g],
            Vec::new(),
        ),
        Operation::Rgb(target, [r, g, b]) => (
            match target {
                PaintTarget::Stroke => "RG",
                PaintTarget::Fill => "rg",
            },
            vec![*r, *g, *b],
            Vec::new(),
        ),
        Operation::Cmyk(target, [c, m, y, k]) => (
            match target {
                PaintTarget::Stroke => "K",
                PaintTarget::Fill => "k",
            },
            vec![*c, *m, *y, *k],
            Vec::new(),
        ),
        Operation::Shading(n) => ("sh", Vec::new(), vec![n.to_text().into_owned()]),
        Operation::InlineImage(s) => ("BI", vec![s.data.len() as f32], Vec::new()),
        Operation::XObject(n) => ("Do", Vec::new(), vec![n.to_text().into_owned()]),
        Operation::MarkPoint { tag, properties } => {
            let op = if properties.is_some() { "DP" } else { "MP" };
            let mut strs = vec![tag.to_text().into_owned()];
            if let Some(prop) = properties {
                strs.push(format_properties(prop));
            }
            (op, Vec::new(), strs)
        }
        Operation::BeginMarked { tag, properties } => {
            let op = if properties.is_some() { "BDC" } else { "BMC" };
            let mut strs = vec![tag.to_text().into_owned()];
            if let Some(prop) = properties {
                strs.push(format_properties(prop));
            }
            (op, Vec::new(), strs)
        }
        Operation::EndMarked => ("EMC", Vec::new(), Vec::new()),
        Operation::BeginCompatibility => ("BX", Vec::new(), Vec::new()),
        Operation::EndCompatibility => ("EX", Vec::new(), Vec::new()),
        Operation::Other { operator, .. } => {
            ("?", Vec::new(), vec![operator.to_text().into_owned()])
        }
    }
}

fn format_properties(prop: &Properties) -> String {
    match prop {
        Properties::Named(n) => n.to_text().into_owned(),
        Properties::Inline(d) => format!("{d:?}"),
    }
}

// ---------------------------------------------------------------------------
// Internal PDF helpers
// ---------------------------------------------------------------------------

pub(crate) fn pdf_file_of(doc_handle: i64) -> BindingResult<PdfFile> {
    let doc = global_handles().document(doc_handle)?;
    let guard = doc.lock().expect("document lock poisoned");
    guard
        .document
        .pdf_file()
        .cloned()
        .ok_or_else(|| JniBindingError::RuPdf(rupdf::Error::NotPdf))
}

pub(crate) fn commit_pdf_file(doc_handle: i64, file: PdfFile, op_name: &str) -> BindingResult<()> {
    let doc = global_handles().document(doc_handle)?;
    let mut guard = doc.lock().expect("document lock poisoned");
    guard.push_pdf_file(file, op_name)
}

pub(crate) fn insert_pdf_object(
    doc_handle: Option<i64>,
    obj_ref: Option<ObjRef>,
    object: PdfObject,
) -> i64 {
    global_handles().insert(HandleEntry::PdfObject(Arc::new(Mutex::new(
        PdfObjectHandle {
            doc_handle,
            obj_ref,
            object,
        },
    ))))
}

pub(crate) fn resolve_pdf_object(handle: i64) -> BindingResult<PdfObject> {
    let entry = global_handles()
        .pdf_object(handle)?
        .lock()
        .expect("pdf object lock poisoned")
        .clone();
    if let (Some(dh), Some(id)) = (entry.doc_handle, entry.obj_ref) {
        let file = pdf_file_of(dh)?;
        return Ok(file.object(id));
    }
    if let (Some(dh), PdfObject::Reference(id)) = (entry.doc_handle, &entry.object) {
        let file = pdf_file_of(dh)?;
        return Ok(file.object(*id));
    }
    Ok(entry.object)
}

pub(crate) fn load_annotation(annot_handle: i64) -> BindingResult<(PdfFile, Annotation)> {
    let info = global_handles()
        .pdf_annotation(annot_handle)?
        .lock()
        .expect("annotation lock poisoned")
        .clone();
    let file = pdf_file_of(info.doc_handle)?;
    let annot = if let Some(id) = info.obj_ref {
        Annotation::find(&file, id)?
    } else {
        annotations(&file, info.page_index)?
            .into_iter()
            .find(|a| a.index() == info.annot_index)
            .ok_or(rupdf_pdf::interactive::InteractiveError::NotAnAnnotation)?
    };
    Ok((file, annot))
}

/// Parses MuPDF/RuPDF comma-separated save option strings into [`WriteOptions`].
#[must_use]
pub fn parse_pdf_write_options(raw: Option<&str>) -> WriteOptions {
    let mut opts = WriteOptions::default();
    let Some(text) = raw else {
        return opts;
    };
    for token in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (k, v) = token.split_once('=').unwrap_or((token, "yes"));
        let enabled = !matches!(v.to_ascii_lowercase().as_str(), "no" | "false" | "0");
        match k.to_ascii_lowercase().as_str() {
            "incremental" if enabled => opts.mode = WriteMode::Incremental,
            "snapshot" if enabled => opts.mode = WriteMode::Snapshot,
            "compress" | "deflate" if enabled => {
                opts.streams = StreamMode::Compress;
                opts.compression = Compression::Flate(6);
            }
            "decompress" | "expand" if enabled => opts.streams = StreamMode::Decompress,
            "pretty" if enabled => opts.pretty = true,
            "ascii" if enabled => opts.ascii = true,
            "linear" | "linearize" if enabled => opts.linearize = true,
            "clean" | "deterministic" if enabled => opts.deterministic = true,
            "use-objstms" | "object-streams" => opts.object_streams = enabled,
            "garbage" => {
                opts.garbage = match v {
                    "1" | "yes" | "true" => Garbage::Unused,
                    "2" | "compact" => Garbage::Compact,
                    "3" | "deduplicate" => Garbage::MergeDuplicates,
                    "4" | "streams" => Garbage::MergeStreams,
                    _ => Garbage::None,
                };
            }
            _ => {}
        }
    }
    opts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_write_options_parse_mupdf_flags() {
        let opts = parse_pdf_write_options(Some("garbage=4,compress,linearize,pretty"));
        assert_eq!(opts.garbage, Garbage::MergeStreams);
        assert_eq!(opts.streams, StreamMode::Compress);
        assert!(opts.linearize);
        assert!(opts.pretty);

        let inc = parse_pdf_write_options(Some("incremental"));
        assert_eq!(inc.mode, WriteMode::Incremental);
    }

    #[test]
    fn empty_pdf_document_session_supports_insert_delete_and_undo() {
        let file = PdfFile::empty();
        let doc = Document::from_pdf_file(file, &OpenOptions::default());
        let mut session = DocumentSession::new(doc);
        assert_eq!(session.document.page_count(), 0);

        let mut edit = Edit::new(session.document.pdf_file().expect("pdf"));
        edit.insert_page(0, Dict::new()).expect("insert");
        session
            .push_pdf_file(edit.commit(), "insert page")
            .expect("commit");
        assert_eq!(session.document.page_count(), 1);
        assert!(session.history.as_ref().expect("hist").can_undo());

        session.history.as_mut().expect("hist").undo();
        session.sync_from_history().expect("sync");
        assert_eq!(session.document.page_count(), 0);
    }

    #[test]
    fn bake_options_wire_interactive_appearances_and_operation_parser_describes_ops() {
        let mut opts = BakeOptions::default();
        opts.appearance_builder = Some(Arc::new(InteractiveAppearances::new(
            LoaderOptions::default(),
        )));
        let (baked, report) = bake(&PdfFile::empty(), &opts, &CancelToken::new()).expect("bake");
        assert_eq!(baked.page_count(), 0);
        assert_eq!(report.baked_annotations, 0);

        let stream = b"q 2 w 1 0 0 rg 10 20 30 40 re f Q\n";
        let ops: Vec<Operation> = OperationParser::new(stream, 64).collect();
        assert_eq!(ops.len(), 6);
        assert_eq!(describe_operation(&ops[0]).0, "q");
        assert_eq!(describe_operation(&ops[1]).0, "w");
        assert_eq!(describe_operation(&ops[2]).0, "rg");
        assert_eq!(describe_operation(&ops[3]).0, "re");
        assert_eq!(describe_operation(&ops[4]).0, "f");
        assert_eq!(describe_operation(&ops[5]).0, "Q");
    }
}
