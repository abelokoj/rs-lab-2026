//! JNI entry points for PDF editing, objects, annotations, form widgets, grafting, content
//! processing, digital signatures (`PKCS7Signer`, `PKCS7Verifier`, `PKCS7DistinguishedName`),
//! HTML `Story`, `Barcode`, and `OcrEngine`.

use std::sync::{Arc, Mutex};

use jni::EnvUnowned;
use jni::objects::{JByteArray, JClass, JFloatArray, JIntArray, JLongArray, JString};
use jni::sys::{jboolean, jdouble, jfloat, jint, jlong};
use rupdf::{Conformance, Document, OpenOptions, PdfALevel, PdfUaLevel, validate_pdf};
use rupdf_barcode::{
    BarcodeFormat, DecodeOptions as BarcodeDecodeOptions, EncodeOptions as BarcodeEncodeOptions,
    decode_page, decode_pixmap, encode,
};
use rupdf_core::{CancelToken, Matrix, Rect};
use rupdf_font::FontLibrary;
use rupdf_ocr::{OcrEngine, OcrOptions, TemplateOcrEngine};
use rupdf_pdf::content::{Recolorer, Sanitizer, TargetColors, TextOutliner, rewrite_pages};
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances, Border, Color,
    FieldKind, FieldValue, Form, FormEdit, WritePolicy, annotations, delete_annotation,
    make_editable,
};
use rupdf_pdf::protect::{
    BakeOptions, Certificate, ExportOptions, ImportOptions, KeySigner, RedactOptions, SignOptions,
    VerifyOptions, apply_redact_annotations, bake, clear_signature, export_xfdf, import_xfdf,
    sign_document, verify, verify_signature,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::write::{
    Compression, Garbage, StreamMode, WriteMode, WriteOptions, save as save_pdf_file,
    write as write_pdf_file,
};
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, FileSpec, Graft, Name, ObjRef, Object as PdfObject, PdfString,
    Stream,
};
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{Fit, HtmlSource, NodeId, Story};
use serde::Serialize;

use crate::convert::{
    index_from_jint, matrix_from_coords, new_byte_array, new_float_array, new_jstring,
    new_long_array, quad_to_array, read_bytes, read_floats, read_ints, read_opt_string,
    read_string, rect_from_coords, rect_to_array, to_json_jstring, usize_to_jint,
};
use crate::doc::replay_list_to_device;
use crate::error::{BindingResult, JniBindingError, ThrowRuPdfException};
use crate::handles::{
    DocumentSession, HandleEntry, PdfAnnotationHandle, PdfObjectHandle, global_handles,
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
                Some(rupdf_pdf::protect::RedactOverlay::black())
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

/// Creates a `PDFGraftMap` copying objects from `src_doc_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfGraftMapNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    src_doc_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let src = pdf_file_of(src_doc_handle)?;
            Ok(
                global_handles().insert(HandleEntry::PdfGraftMap(Arc::new(Mutex::new(
                    Graft::new(&src),
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Grafts 0-based page `src_page` into `dst_doc_handle` before `dst_at` (`< 0` appends).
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
            let dst_file = pdf_file_of(dst_doc_handle)?;
            let pos = if dst_at < 0 {
                dst_file.page_count()
            } else {
                (dst_at as usize).min(dst_file.page_count())
            };
            let graft = global_handles().graft_map(graft_handle)?;
            let mut edit = Edit::new(&dst_file);
            graft
                .lock()
                .expect("graft lock poisoned")
                .pages(&mut edit, &[page_idx], pos)?;
            commit_pdf_file(dst_doc_handle, edit.commit(), "graft page")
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
// Internal PDF helpers
// ---------------------------------------------------------------------------

fn pdf_file_of(doc_handle: i64) -> BindingResult<PdfFile> {
    let doc = global_handles().document(doc_handle)?;
    let guard = doc.lock().expect("document lock poisoned");
    guard
        .document
        .pdf_file()
        .cloned()
        .ok_or_else(|| JniBindingError::RuPdf(rupdf::Error::NotPdf))
}

fn commit_pdf_file(doc_handle: i64, file: PdfFile, op_name: &str) -> BindingResult<()> {
    let doc = global_handles().document(doc_handle)?;
    let mut guard = doc.lock().expect("document lock poisoned");
    guard.push_pdf_file(file, op_name)
}

fn insert_pdf_object(doc_handle: Option<i64>, obj_ref: Option<ObjRef>, object: PdfObject) -> i64 {
    global_handles().insert(HandleEntry::PdfObject(Arc::new(Mutex::new(
        PdfObjectHandle {
            doc_handle,
            obj_ref,
            object,
        },
    ))))
}

fn resolve_pdf_object(handle: i64) -> BindingResult<PdfObject> {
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

fn load_annotation(annot_handle: i64) -> BindingResult<(PdfFile, Annotation)> {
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
}
