//! PDF-specific editing, annotations (`rupdf_annot`), interactive form widgets (`rupdf_widget`),
//! undo/redo history, XFDF/FDF, optional-content layers, attachments, digital signatures,
//! redaction, baking, optimization, invoices, outlines, OCR layers, and grafting C ABI.

use std::collections::BTreeMap;
use std::ffi::c_char;
use std::ptr;
use std::sync::Arc;

use rupdf::{Document, OpenOptions};
use rupdf_core::{CancelToken, Point, Quad, Rect};
use rupdf_display::{Destination, LinkTarget, OutlineItem};
use rupdf_font::{FontLibrary, WritingMode};
use rupdf_pdf::content::{LayerState, LayerVisibility, Layers, TargetColors};
use rupdf_pdf::interactive::{
    Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances, Border, Color, Field,
    FieldKind, FieldValue, Form, FormEdit, InteractiveAppearances, WritePolicy,
    annotations as list_annotations, delete_annotation,
};
use rupdf_pdf::protect::{
    AuditReport, BakeOptions, Collection, CollectionView, DeduplicateOptions, EmbedInvoiceOptions,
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
use rupdf_pdf::syntax::write::{
    Garbage, StreamMode, WriteMode, WriteOptions, save as save_pdf, write as write_pdf,
};
use rupdf_pdf::syntax::{Dict, Edit, File as PdfFile, FileSpec, Graft, ObjRef, Object};
use rupdf_pdf::writer::{OcrLayerOptions, OcrLine, OcrPage, OcrWord, add_ocr_layer_to_page};

use crate::document::RupdfDocument;
use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_code, ffi_try_ptr, ffi_try_string,
    free_box, opt_cstr_to_str, require_mut, require_ref,
};
use crate::{RupdfErrorCode, RupdfPoint, RupdfQuad, RupdfRect, bytes_into_raw};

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

/// Opaque mutable PDF handle with snapshot undo/redo history supporting page manipulation,
/// annotations, forms, XFDF/FDF, signatures, redaction, baking, optimization, and save.
#[derive(Debug, Clone)]
pub struct RupdfPdf {
    pub(crate) history: SnapshotHistory,
}

/// Opaque PDF annotation handle (snapshot of one annotation plus its [`ObjRef`]).
#[derive(Debug, Clone)]
pub struct RupdfAnnot {
    pub(crate) inner: Annotation,
}

/// Opaque PDF form field / widget handle.
#[derive(Debug, Clone)]
pub struct RupdfWidget {
    pub(crate) field: Field,
    pub(crate) widget_index: usize,
}

/// Opaque digital signature verification report list handle.
#[derive(Debug, Clone)]
pub struct RupdfSignatureReport {
    pub(crate) reports: Vec<SignatureReport>,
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

/// Safely constructs a borrowed slice from a raw FFI pointer and element count.
///
/// # Safety
///
/// When `len > 0`, `ptr` must be non-null, aligned, and valid for `len` contiguous elements.
unsafe fn raw_slice<'a, T>(ptr: *const T, len: usize, param: &str) -> Result<&'a [T], FfiError> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(FfiError::null_ptr(param));
    }
    // SAFETY: caller guarantees `ptr` is valid and aligned for `len` elements when `len > 0`.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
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

// =========================================================================
// PdfDocument (`rupdf_pdf`) C ABI
// =========================================================================

/// Creates a new empty PDF document.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_pdf_new() -> *mut RupdfPdf {
    ffi_catch(ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfPdf {
            history: SnapshotHistory::new(PdfFile::empty()),
        }))
    })
}

/// Creates a [`RupdfPdf`] editing handle from an unlocked PDF [`RupdfDocument`].
///
/// # Safety
///
/// `doc` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_from_document(
    doc: *const RupdfDocument,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPdf {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let d = require_ref(doc, "doc")?;
            if d.inner.needs_password() {
                return Err(rupdf::Error::PasswordRequired.into());
            }
            let file = d.inner.pdf_file().ok_or(rupdf::Error::NotPdf)?.clone();
            Ok(RupdfPdf {
                history: SnapshotHistory::new(file),
            })
        })
    }
}

/// Wraps the current snapshot of `pdf` as a unified [`RupdfDocument`] for rendering/text/search.
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_to_document(
    pdf: *const RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDocument {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let doc = Document::from_pdf_file(p.history.current().clone(), &OpenOptions::default());
            Ok(RupdfDocument { inner: doc })
        })
    }
}

/// Returns the PDF major and minor version as `major * 10 + minor` (e.g., `17` for 1.7, `20` for 2.0).
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_version(pdf: *const RupdfPdf) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.map_or(0, |p| {
            let v = p.history.current().version();
            u32::from(v.major) * 10 + u32::from(v.minor)
        })
    })
}

/// Returns the number of pages in `pdf`.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_page_count(pdf: *const RupdfPdf) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.map_or(0, |p| p.history.current().page_count())
    })
}

/// Returns the raw PDF permissions bitmask (`/P`).
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_permissions(pdf: *const RupdfPdf) -> i32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.map_or(0, |p| p.history.current().permissions().to_entry())
    })
}

/// Inserts a blank page of `width x height` points at 0-based position `at`.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_insert_blank_page(
    pdf: *mut RupdfPdf,
    at: usize,
    width: f32,
    height: f32,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            if !(width.is_finite() && width > 0.0 && height.is_finite() && height > 0.0) {
                return Err(FfiError::invalid_arg("invalid page dimensions"));
            }
            let mut edit = p.history.begin();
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
            edit.insert_page(at, dict)?;
            p.history.push("insert blank page", edit.commit());
            Ok(())
        })
    }
}

/// Deletes the 0-based page `at` from `pdf`.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_delete_page(
    pdf: *mut RupdfPdf,
    at: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let mut edit = p.history.begin();
            edit.delete_page(at)?;
            p.history.push("delete page", edit.commit());
            Ok(())
        })
    }
}

/// Moves 0-based page `from_index` to 0-based `to_index` inside `pdf`.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_move_page(
    pdf: *mut RupdfPdf,
    from_index: usize,
    to_index: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let count = p.history.current().page_count();
            if from_index >= count || to_index >= count {
                return Err(rupdf_pdf::syntax::SyntaxError::PageOutOfRange {
                    index: from_index.max(to_index),
                    count,
                }
                .into());
            }
            if from_index == to_index {
                return Ok(());
            }
            let mut order: Vec<usize> = (0..count).collect();
            let moved = order.remove(from_index);
            order.insert(to_index, moved);
            let mut edit = p.history.begin();
            edit.rearrange_pages(&order)?;
            p.history.push("move page", edit.commit());
            Ok(())
        })
    }
}

/// Appends every page of `src` onto the end of `dst`, deduplicating shared objects.
///
/// # Safety
///
/// `dst` and `src` must be valid pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_merge_from(
    dst: *mut RupdfPdf,
    src: *const RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let dst_ref = require_mut(dst, "dst")?;
            let src_file = require_ref(src, "src")?.history.current().clone();
            let src_count = src_file.page_count();
            if src_count == 0 {
                return Ok(());
            }
            let pages: Vec<usize> = (0..src_count).collect();
            let at = dst_ref.history.current().page_count();
            let mut edit = dst_ref.history.begin();
            let mut graft = Graft::new(&src_file);
            graft.pages(&mut edit, &pages, at)?;
            dst_ref.history.push("merge pdf", edit.commit());
            Ok(())
        })
    }
}

/// Copies pages `src_pages[0..src_count]` from `src` into `dst` before position `at`.
///
/// # Safety
///
/// `dst`, `src`, and `src_pages` (when `src_count > 0`) must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_graft_pages(
    dst: *mut RupdfPdf,
    src: *const RupdfPdf,
    src_pages: *const usize,
    src_count: usize,
    at: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let dst = require_mut(dst, "dst")?;
            let src = require_ref(src, "src")?;
            let pages = raw_slice(src_pages, src_count, "src_pages")?;
            let src_file = src.history.current().clone();
            let mut edit = dst.history.begin();
            let mut graft = Graft::new(&src_file);
            graft.pages(&mut edit, pages, at)?;
            dst.history.push("graft pages", edit.commit());
            Ok(())
        })
    }
}

/// Undoes the last editing step on `pdf`. Returns `true` if a step was undone.
///
/// # Safety
///
/// `pdf` must be `NULL` or a valid mutable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_undo(pdf: *mut RupdfPdf) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_mut`.
        unsafe { pdf.as_mut() }.is_some_and(|p| p.history.undo().is_some())
    })
}

/// Redoes the next editing step on `pdf`. Returns `true` if a step was redone.
///
/// # Safety
///
/// `pdf` must be `NULL` or a valid mutable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_redo(pdf: *mut RupdfPdf) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_mut`.
        unsafe { pdf.as_mut() }.is_some_and(|p| p.history.redo().is_some())
    })
}

/// Returns `true` if [`rupdf_pdf_undo`] can undo a step.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_can_undo(pdf: *const RupdfPdf) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.is_some_and(|p| p.history.can_undo())
    })
}

/// Returns `true` if [`rupdf_pdf_redo`] can redo a step.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_can_redo(pdf: *const RupdfPdf) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.is_some_and(|p| p.history.can_redo())
    })
}

/// Serializes `pdf` into bytes in `(out_data, out_len)`.
/// `incremental == true` appends an incremental update; `garbage` is `0..=4`.
/// Caller frees `out_data` with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `pdf`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_save_to_bytes(
    pdf: *const RupdfPdf,
    incremental: bool,
    garbage: u8,
    compress: bool,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let opts = build_write_options(incremental, garbage, compress);
            let bytes = write_pdf(p.history.current(), &opts)?;
            let (raw, len) = bytes_into_raw(bytes);
            // SAFETY: checked non-null.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Atomically saves `pdf` to `path`.
///
/// # Safety
///
/// `pdf` and `path` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_save_to_path(
    pdf: *const RupdfPdf,
    path: *const c_char,
    incremental: bool,
    garbage: u8,
    compress: bool,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let path = cstr_to_str(path, "path")?;
            let opts = build_write_options(incremental, garbage, compress);
            save_pdf(p.history.current(), path, &opts)?;
            Ok(())
        })
    }
}

fn build_write_options(incremental: bool, garbage: u8, compress: bool) -> WriteOptions {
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

/// Exports annotations and form fields of `pdf` as XFDF XML. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_export_xfdf(
    pdf: *const RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let xml = export_xfdf(p.history.current(), &ExportOptions::default())?;
            Ok(Some(xml))
        })
    }
}

/// Imports XFDF XML (`xfdf_xml`) into `pdf`, updating form field values and annotations.
///
/// # Safety
///
/// `pdf` and `xfdf_xml` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_import_xfdf(
    pdf: *mut RupdfPdf,
    xfdf_xml: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let xml = cstr_to_str(xfdf_xml, "xfdf_xml")?;
            let (updated, _) = import_xfdf(
                p.history.current(),
                xml.as_bytes(),
                &ImportOptions::default(),
            )?;
            p.history.push("import xfdf", updated);
            Ok(())
        })
    }
}

/// Exports annotations and form fields of `pdf` as binary FDF into `(out_data, out_len)`.
/// Caller frees `out_data` with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `pdf`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_export_fdf(
    pdf: *const RupdfPdf,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let fdf = export_fdf(p.history.current(), &ExportOptions::default())?;
            let (raw, len) = bytes_into_raw(fdf);
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Imports binary FDF (`data[0..len]`) into `pdf`, updating form field values and annotations.
///
/// # Safety
///
/// `pdf` and `data` (when `len > 0`) must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_import_fdf(
    pdf: *mut RupdfPdf,
    data: *const u8,
    len: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let bytes = raw_slice(data, len, "data")?;
            let (updated, _) = import_fdf(p.history.current(), bytes, &ImportOptions::default())?;
            p.history.push("import fdf", updated);
            Ok(())
        })
    }
}

/// Frees a [`RupdfPdf`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_free(pdf: *mut RupdfPdf) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(pdf) };
}

// =========================================================================
// Annotations (`rupdf_annot`) C ABI
// =========================================================================

/// Returns the number of annotations on 0-based `page_index`.
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_count(
    pdf: *const RupdfPdf,
    page_index: usize,
    out_err: *mut *mut RupdfError,
) -> usize {
    let mut count = 0_usize;
    // SAFETY: contracts validated below.
    let _ = unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            count = list_annotations(p.history.current(), page_index)?.len();
            Ok(())
        })
    };
    count
}

/// Loads annotation `annot_index` on `page_index`.
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_get(
    pdf: *const RupdfPdf,
    page_index: usize,
    annot_index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfAnnot {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let mut list = list_annotations(p.history.current(), page_index)?;
            if annot_index >= list.len() {
                return Err(FfiError::invalid_arg(format!(
                    "annotation index {annot_index} out of range"
                )));
            }
            Ok(RupdfAnnot {
                inner: list.swap_remove(annot_index),
            })
        })
    }
}

/// Creates a new annotation of subtype `kind_name` (e.g. `"Text"`, `"Highlight"`, `"Square"`,
/// `"FreeText"`, `"Stamp"`, `"Redact"`) on `page_index` with `rect` and optional `contents` and
/// `author`. Returns the created [`RupdfAnnot`].
///
/// # Safety
///
/// `pdf` and `kind_name` must be valid; `contents`, `author`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_create(
    pdf: *mut RupdfPdf,
    page_index: usize,
    kind_name: *const c_char,
    rect: RupdfRect,
    contents: *const c_char,
    author: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfAnnot {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let kind_str = cstr_to_str(kind_name, "kind_name")?;
            let kind = AnnotationKind::from_name(kind_str).ok_or_else(|| {
                FfiError::invalid_arg(format!("unknown annotation kind: {kind_str}"))
            })?;
            let contents = opt_cstr_to_str(contents, "contents")?;
            let author = opt_cstr_to_str(author, "author")?;

            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut builder =
                AnnotationEdit::create(&mut edit, page_index, kind, Rect::from(rect))?;
            if let Some(c) = contents {
                builder.set_contents(c);
            }
            if let Some(a) = author {
                builder.set_author(a);
            }
            let id = builder.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history
                .push(format!("create {kind_str} annotation"), edit.commit());
            let annot = Annotation::find(p.history.current(), id)?;
            Ok(RupdfAnnot { inner: annot })
        })
    }
}

/// Updates the contents string of annotation `annot` inside `pdf`.
///
/// # Safety
///
/// `pdf`, `annot`, and `contents` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_contents(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    contents: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let text = cstr_to_str(contents, "contents")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_contents(text);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation contents", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Updates the author (`/T`) string of annotation `annot` inside `pdf`.
///
/// # Safety
///
/// `pdf`, `annot`, and `author` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_author(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    author: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let text = cstr_to_str(author, "author")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_author(text);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation author", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Moves and resizes annotation `annot` inside `pdf` to `rect`.
///
/// # Safety
///
/// `pdf` and `annot` must be valid mutable pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_rect(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    rect: RupdfRect,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_rect(Rect::from(rect));
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation rect", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

fn parse_annot_color(components: &[f32]) -> Result<Option<Color>, FfiError> {
    match components.len() {
        0 => Ok(None),
        1 | 3 | 4 => Color::from_components(components)
            .map(Some)
            .ok_or_else(|| FfiError::invalid_arg("invalid color component count")),
        n => Err(FfiError::invalid_arg(format!(
            "color must have 0, 1, 3, or 4 components, got {n}"
        ))),
    }
}

/// Updates the stroke/main color (`/C`) of annotation `annot` (`count`: `0` = none, `1` = gray,
/// `3` = RGB, `4` = CMYK; components in `0.0..=1.0`).
///
/// # Safety
///
/// `pdf`, `annot`, and `components` (when `count > 0`) must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_color(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    components: *const f32,
    count: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let slice = raw_slice(components, count, "components")?;
            let color = parse_annot_color(slice)?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_color(color);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation color", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Updates the interior fill color (`/IC`) of annotation `annot` (`count`: `0` = none, `1` = gray,
/// `3` = RGB, `4` = CMYK; components in `0.0..=1.0`).
///
/// # Safety
///
/// `pdf`, `annot`, and `components` (when `count > 0`) must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_interior_color(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    components: *const f32,
    count: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let slice = raw_slice(components, count, "components")?;
            let color = parse_annot_color(slice)?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_interior_color(color);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history
                .push("edit annotation interior color", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Updates the opacity (`0.0..=1.0`) of annotation `annot`.
///
/// # Safety
///
/// `pdf` and `annot` must be valid mutable pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_opacity(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    opacity: f32,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_opacity(opacity);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation opacity", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Updates the raw PDF annotation flags (`/F`) bitmask on `annot`.
///
/// # Safety
///
/// `pdf` and `annot` must be valid mutable pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_flags(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    flags: u32,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_flags(AnnotationFlags::from_bits(flags));
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation flags", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Updates the border stroke width (in points) on `annot`.
///
/// # Safety
///
/// `pdf` and `annot` must be valid mutable pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_border_width(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    width: f32,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut border = a.inner.border();
            border.width = width.max(0.0);
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_border(&Border { ..border });
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation border", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Sets the text-markup / link / redaction quadrilaterals (`/QuadPoints`) on `annot`.
///
/// # Safety
///
/// `pdf`, `annot`, and `quads` (when `count > 0`) must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_quad_points(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    quads: *const RupdfQuad,
    count: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let raw_quads = raw_slice(quads, count, "quads")?;
            let converted: Vec<Quad> = raw_quads.iter().copied().map(Quad::from).collect();
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_quads(&converted);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation quad points", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Sets the polygon or polyline vertices (`/Vertices`) on `annot`.
///
/// # Safety
///
/// `pdf`, `annot`, and `points` (when `count > 0`) must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_set_vertices(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    points: *const RupdfPoint,
    count: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let raw_pts = raw_slice(points, count, "points")?;
            let converted: Vec<Point> = raw_pts.iter().copied().map(Point::from).collect();
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_vertices(&converted);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.push("edit annotation vertices", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Rebuilds the normal appearance stream (`/AP /N`) of `annot` and refreshes its snapshot.
///
/// # Safety
///
/// `pdf` and `annot` must be valid mutable pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_update(
    pdf: *mut RupdfPdf,
    annot: *mut RupdfAnnot,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_mut(annot, "annot")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            looks.update(&mut edit, id)?;
            looks.finish(&mut edit)?;
            p.history.push("update annotation", edit.commit());
            a.inner = Annotation::find(p.history.current(), id)?;
            Ok(())
        })
    }
}

/// Deletes annotation `annot` from `pdf`.
///
/// # Safety
///
/// `pdf` and `annot` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_annot_delete(
    pdf: *mut RupdfPdf,
    annot: *const RupdfAnnot,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let a = require_ref(annot, "annot")?;
            let id = a
                .inner
                .id()
                .ok_or_else(|| FfiError::invalid_arg("annotation has no indirect object ID"))?;
            let mut edit = p.history.begin();
            delete_annotation(&mut edit, a.inner.page(), id)?;
            p.history.push("delete annotation", edit.commit());
            Ok(())
        })
    }
}

/// Returns the subtype name of `annot` (e.g. `"Text"`, `"Highlight"`).
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `annot` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_subtype(
    annot: *const RupdfAnnot,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let a = require_ref(annot, "annot")?;
            Ok(Some(a.inner.subtype().to_text().into_owned()))
        })
    }
}

/// Returns the rectangle of `annot` in PDF user space.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_rect(annot: *const RupdfAnnot) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }.map_or_else(RupdfRect::default, |a| a.inner.rect().into())
    })
}

/// Returns the plain-text contents of `annot`. Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `annot` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_contents(
    annot: *const RupdfAnnot,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let a = require_ref(annot, "annot")?;
            Ok(Some(a.inner.contents()))
        })
    }
}

/// Returns the author (`/T`) of `annot`, or `NULL` if unset. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `annot` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_author(
    annot: *const RupdfAnnot,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let a = require_ref(annot, "annot")?;
            Ok(a.inner.author())
        })
    }
}

/// Returns the opacity (`0.0..=1.0`) of `annot`.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_opacity(annot: *const RupdfAnnot) -> f32 {
    ffi_catch(1.0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }.map_or(1.0, |a| a.inner.opacity())
    })
}

/// Returns the 0-based page index on which `annot` resides.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_page(annot: *const RupdfAnnot) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }.map_or(0, |a| a.inner.page())
    })
}

/// Returns the raw PDF annotation flags (`/F`) bitmask of `annot`.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_flags(annot: *const RupdfAnnot) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }.map_or(0, |a| a.inner.flags().bits())
    })
}

/// Returns the border stroke width (in points) of `annot`.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_border_width(annot: *const RupdfAnnot) -> f32 {
    ffi_catch(0.0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }.map_or(0.0, |a| a.inner.border().width)
    })
}

/// Reads the stroke/main color (`/C`) of `annot`.
///
/// Returns the number of color components (`0` = none/transparent, `1` = gray, `3` = RGB,
/// `4` = CMYK). When `out_components` is non-null, writes up to 4 float values into it.
///
/// # Safety
///
/// `annot` must be `NULL` or valid; `out_components` must be `NULL` or writable for 4 `f32` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_color(
    annot: *const RupdfAnnot,
    out_components: *mut f32,
) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        let Some(a) = (unsafe { annot.as_ref() }) else {
            return 0;
        };
        let Some(color) = a.inner.color() else {
            return 0;
        };
        let comps = color.components();
        if !out_components.is_null() && !comps.is_empty() {
            let n = comps.len().min(4);
            // SAFETY: caller guarantees `out_components` has space for up to 4 floats.
            unsafe {
                ptr::copy_nonoverlapping(comps.as_ptr(), out_components, n);
            }
        }
        comps.len()
    })
}

/// Returns the number of `/QuadPoints` quadrilaterals on `annot`.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_quad_count(annot: *const RupdfAnnot) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }.map_or(0, |a| a.inner.quads().len())
    })
}

/// Returns the `index`-th quadrilateral of `annot` (or zeroed quad if out of range).
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_quad(annot: *const RupdfAnnot, index: usize) -> RupdfQuad {
    ffi_catch(RupdfQuad::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }
            .and_then(|a| a.inner.quads().get(index).copied())
            .map_or_else(RupdfQuad::default, RupdfQuad::from)
    })
}

/// Returns the number of `/Vertices` points on `annot`.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_vertex_count(annot: *const RupdfAnnot) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }.map_or(0, |a| a.inner.vertices().len())
    })
}

/// Returns the `index`-th vertex of `annot` (or `(0, 0)` if out of range).
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_vertex(annot: *const RupdfAnnot, index: usize) -> RupdfPoint {
    ffi_catch(RupdfPoint::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { annot.as_ref() }
            .and_then(|a| a.inner.vertices().get(index).copied())
            .map_or_else(RupdfPoint::default, RupdfPoint::from)
    })
}

/// Frees a [`RupdfAnnot`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `annot` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_annot_free(annot: *mut RupdfAnnot) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(annot) };
}

// =========================================================================
// Form fields & widgets (`rupdf_widget`) C ABI
// =========================================================================

/// Returns the number of terminal interactive form fields in `pdf`.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_widget_count(pdf: *const RupdfPdf) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.map_or(0, |p| Form::new(p.history.current()).fields().len())
    })
}

/// Returns the `index`-th interactive form field / widget handle in `pdf`.
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_widget_get(
    pdf: *const RupdfPdf,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfWidget {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let mut fields = Form::new(p.history.current()).fields();
            if index >= fields.len() {
                return Err(FfiError::invalid_arg(format!(
                    "widget index {index} out of range"
                )));
            }
            Ok(RupdfWidget {
                field: fields.swap_remove(index),
                widget_index: 0,
            })
        })
    }
}

/// Finds a form field / widget by fully qualified dot-separated `name`, or returns `NULL` if not
/// found.
///
/// # Safety
///
/// `pdf` and `name` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_widget_find(
    pdf: *const RupdfPdf,
    name: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfWidget {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let name = cstr_to_str(name, "name")?;
            let field = Form::new(p.history.current())
                .find(name)
                .ok_or_else(|| FfiError::invalid_arg(format!("form field not found: {name}")))?;
            Ok(RupdfWidget {
                field,
                widget_index: 0,
            })
        })
    }
}

/// Creates a new form field (`"text"`, `"checkbox"`, `"radio"`, `"button"`, `"combobox"`,
/// `"listbox"`, `"signature"`) on `page_index` at `rect`.
///
/// # Safety
///
/// `pdf`, `name`, and `kind_name` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_widget_create(
    pdf: *mut RupdfPdf,
    page_index: usize,
    name: *const c_char,
    kind_name: *const c_char,
    rect: RupdfRect,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfWidget {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let name = cstr_to_str(name, "name")?;
            let kind_str = cstr_to_str(kind_name, "kind_name")?;
            let kind = parse_field_kind(kind_str).ok_or_else(|| {
                FfiError::invalid_arg(format!("unknown form field kind: {kind_str}"))
            })?;
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            let id = FormEdit::new(&mut edit).create_field(
                page_index,
                name,
                kind,
                Rect::from(rect),
                &mut looks,
            )?;
            looks.finish(&mut edit)?;
            p.history
                .push(format!("create field {name}"), edit.commit());
            let field = Form::new(p.history.current())
                .find_by_id(id)
                .ok_or_else(|| {
                    FfiError::new(RupdfErrorCode::Interactive, "created field missing")
                })?;
            Ok(RupdfWidget {
                field,
                widget_index: 0,
            })
        })
    }
}

/// Sets the text/button value of form field `widget` inside `pdf`.
///
/// # Safety
///
/// `pdf`, `widget`, and `value` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_widget_set_value(
    pdf: *mut RupdfPdf,
    widget: *mut RupdfWidget,
    value: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let w = require_mut(widget, "widget")?;
            let val_str = cstr_to_str(value, "value")?;
            let id = w
                .field
                .id()
                .ok_or_else(|| FfiError::invalid_arg("form field has no indirect object ID"))?;
            let field_val = match w.field.kind() {
                Some(FieldKind::CheckBox | FieldKind::RadioGroup) => {
                    FieldValue::Button(val_str.to_owned())
                }
                _ => FieldValue::Text(val_str.to_owned()),
            };
            let mut edit = p.history.begin();
            let mut looks = default_appearances();
            FormEdit::new(&mut edit).set_value(
                id,
                &field_val,
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )?;
            looks.finish(&mut edit)?;
            p.history.push("set field value", edit.commit());
            if let Some(updated) = Form::new(p.history.current()).find_by_id(id) {
                w.field = updated;
            }
            Ok(())
        })
    }
}

/// Returns the fully qualified dot-separated name of `widget`. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `widget` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_name(
    widget: *const RupdfWidget,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let w = require_ref(widget, "widget")?;
            Ok(Some(w.field.full_name().to_owned()))
        })
    }
}

/// Returns the kind name of `widget` (`"text"`, `"checkbox"`, `"radiobutton"`, `"button"`,
/// `"combobox"`, `"listbox"`, `"signature"`, or `"unknown"`). Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `widget` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_kind(
    widget: *const RupdfWidget,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let w = require_ref(widget, "widget")?;
            let kind = w.field.kind().map_or("unknown", FieldKind::js_name);
            Ok(Some(kind.to_owned()))
        })
    }
}

/// Returns the current value of `widget` as a plain UTF-8 string. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `widget` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_value(
    widget: *const RupdfWidget,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let w = require_ref(widget, "widget")?;
            Ok(Some(w.field.value().to_plain_string()))
        })
    }
}

/// Returns the bounding rectangle of `widget` in PDF user space.
///
/// # Safety
///
/// `widget` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_rect(widget: *const RupdfWidget) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { widget.as_ref() }
            .and_then(|w| w.field.widgets().get(w.widget_index))
            .map_or_else(RupdfRect::default, |wg| wg.rect().into())
    })
}

/// Returns `true` if `widget` is marked read-only.
///
/// # Safety
///
/// `widget` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_is_read_only(widget: *const RupdfWidget) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { widget.as_ref() }.is_some_and(|w| w.field.is_read_only())
    })
}

/// Returns `true` if `widget` is checked (for checkboxes / radio buttons).
///
/// # Safety
///
/// `widget` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_is_checked(widget: *const RupdfWidget) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { widget.as_ref() }.is_some_and(|w| w.field.is_checked())
    })
}

/// Returns the PDF object number of `widget`, or `0` if direct.
///
/// # Safety
///
/// `widget` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_object_number(widget: *const RupdfWidget) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { widget.as_ref() }
            .and_then(|w| w.field.id())
            .map_or(0, |id: ObjRef| id.number)
    })
}

/// Frees a [`RupdfWidget`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `widget` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_widget_free(widget: *mut RupdfWidget) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(widget) };
}

// =========================================================================
// Digital Signatures (`rupdf_signature_report`) C ABI
// =========================================================================

/// Verifies all digital signatures in `pdf`, returning a [`RupdfSignatureReport`] list.
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_verify_signatures(
    pdf: *const RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfSignatureReport {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let reports = verify(p.history.current(), &VerifyOptions::default())?;
            Ok(RupdfSignatureReport { reports })
        })
    }
}

/// Returns the number of signatures verified in `report`.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_signature_report_count(
    report: *const RupdfSignatureReport,
) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { report.as_ref() }.map_or(0, |r| r.reports.len())
    })
}

/// Returns `true` when signature `index` passed both digest verification and cryptographic check.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_signature_report_is_valid(
    report: *const RupdfSignatureReport,
    index: usize,
) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { report.as_ref() }
            .and_then(|r| r.reports.get(index))
            .is_some_and(|s| s.digest_matches && s.signature_check == SignatureCheck::Valid)
    })
}

/// Returns the signature field name of signature `index`. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `report` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_signature_report_field_name(
    report: *const RupdfSignatureReport,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let r = require_ref(report, "report")?;
            let item = r.reports.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("signature index {index} out of range"))
            })?;
            Ok(Some(item.field_name.clone()))
        })
    }
}

/// Returns the signer name of signature `index`, or `NULL` if unavailable. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `report` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_signature_report_signer_name(
    report: *const RupdfSignatureReport,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let r = require_ref(report, "report")?;
            let item = r.reports.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("signature index {index} out of range"))
            })?;
            Ok(item.signer_name.clone())
        })
    }
}

/// Frees a [`RupdfSignatureReport`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_signature_report_free(report: *mut RupdfSignatureReport) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(report) };
}

// =========================================================================
// Minimal Zero-Dependency JSON Formatter & Parser for C ABI Payloads
// =========================================================================

fn json_escape(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_opt_str(opt: Option<&str>) -> String {
    opt.map_or_else(|| "null".to_owned(), json_escape)
}

#[derive(Debug, Clone)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Self>),
    Obj(BTreeMap<String, Self>),
}

impl JsonVal {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Num(n) => Some(*n),
            _ => None,
        }
    }

    fn as_usize(&self) -> Option<usize> {
        let n = self.as_f64()?;
        if n.is_finite() && n >= 0.0 {
            Some(n as usize)
        } else {
            None
        }
    }

    fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Arr(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    fn as_object(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Obj(m) => Some(m),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(text: &'a str) -> Result<JsonVal, FfiError> {
        let mut p = Self {
            src: text.as_bytes(),
            pos: 0,
        };
        let val = p.parse_value(0)?;
        p.skip_ws();
        if p.pos != p.src.len() {
            return Err(FfiError::invalid_arg("trailing characters in JSON input"));
        }
        Ok(val)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.src.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, FfiError> {
        if depth > 64 {
            return Err(FfiError::invalid_arg("JSON nesting limit exceeded"));
        }
        self.skip_ws();
        let Some(&b) = self.src.get(self.pos) else {
            return Err(FfiError::invalid_arg("unexpected end of JSON input"));
        };
        match b {
            b'"' => self.parse_string().map(JsonVal::Str),
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b't' if self.src[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(JsonVal::Bool(true))
            }
            b'f' if self.src[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(JsonVal::Bool(false))
            }
            b'n' if self.src[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(JsonVal::Null)
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(FfiError::invalid_arg("unexpected token in JSON input")),
        }
    }

    fn parse_string(&mut self) -> Result<String, FfiError> {
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.src.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&esc) = self.src.get(self.pos) else {
                        return Err(FfiError::invalid_arg("unterminated JSON escape"));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code)
                                && self.src.get(self.pos..self.pos + 2) == Some(b"\\u")
                            {
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let cp = 0x10000
                                        + ((u32::from(code - 0xD800)) << 10)
                                        + u32::from(low - 0xDC00);
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                        continue;
                                    }
                                }
                            }
                            let ch = char::from_u32(u32::from(code)).unwrap_or('\u{FFFD}');
                            out.push(ch);
                        }
                        _ => return Err(FfiError::invalid_arg("invalid JSON escape sequence")),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    while let Some(&nb) = self.src.get(self.pos) {
                        if nb == b'"' || nb == b'\\' {
                            break;
                        }
                        self.pos += 1;
                    }
                    let chunk = std::str::from_utf8(&self.src[start..self.pos])
                        .map_err(|_| FfiError::invalid_arg("invalid UTF-8 in JSON string"))?;
                    out.push_str(chunk);
                }
            }
        }
        Err(FfiError::invalid_arg("unterminated JSON string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, FfiError> {
        let slice = self
            .src
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| FfiError::invalid_arg("truncated \\uXXXX escape"))?;
        let text = std::str::from_utf8(slice)
            .map_err(|_| FfiError::invalid_arg("invalid \\uXXXX escape"))?;
        let val = u16::from_str_radix(text, 16)
            .map_err(|_| FfiError::invalid_arg("invalid hex digits in \\uXXXX escape"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonVal, FfiError> {
        let start = self.pos;
        while let Some(&b) = self.src.get(self.pos) {
            if matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let text = std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|_| FfiError::invalid_arg("invalid JSON number"))?;
        let val: f64 = text
            .parse()
            .map_err(|_| FfiError::invalid_arg("malformed JSON number"))?;
        if !val.is_finite() {
            return Err(FfiError::invalid_arg("non-finite JSON number"));
        }
        Ok(JsonVal::Num(val))
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonVal, FfiError> {
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.src.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.src.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                _ => return Err(FfiError::invalid_arg("expected ',' or ']' in JSON array")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonVal, FfiError> {
        self.pos += 1;
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.src.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            self.skip_ws();
            if self.src.get(self.pos) != Some(&b'"') {
                return Err(FfiError::invalid_arg("expected string key in JSON object"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.src.get(self.pos) != Some(&b':') {
                return Err(FfiError::invalid_arg("expected ':' after JSON key"));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.src.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                _ => return Err(FfiError::invalid_arg("expected ',' or '}' in JSON object")),
            }
        }
    }
}

// =========================================================================
// Signing, Signature Verification JSON & Clearing Signatures
// =========================================================================

/// Signs `pdf` using a PKCS#12 / PFX bundle (`pkcs12_data[0..pkcs12_len]`) unlocked with
/// `password`. `field_name`, `reason`, and `location` may be `NULL`.
///
/// # Safety
///
/// `pdf`, `pkcs12_data` (when `pkcs12_len > 0`), and `password` must be valid; optional C strings
/// and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_sign_pkcs12(
    pdf: *mut RupdfPdf,
    pkcs12_data: *const u8,
    pkcs12_len: usize,
    password: *const c_char,
    field_name: *const c_char,
    reason: *const c_char,
    location: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let p12 = raw_slice(pkcs12_data, pkcs12_len, "pkcs12_data")?;
            let pw = cstr_to_str(password, "password")?;
            let signer = KeySigner::from_pkcs12(p12, pw)?;
            let mut opts = SignOptions::default();
            opts.field_name = opt_cstr_to_str(field_name, "field_name")?
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            opts.reason = opt_cstr_to_str(reason, "reason")?
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            opts.location = opt_cstr_to_str(location, "location")?
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let signed = sign_document(p.history.current(), &signer, &opts)?;
            p.history.push("sign document", signed);
            Ok(())
        })
    }
}

/// Verifies all digital signatures in `pdf` and returns a JSON array of reports.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_verify_signatures_json(
    pdf: *const RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let reports = verify(p.history.current(), &VerifyOptions::default())?;
            let mut json = String::from("[");
            for (i, rep) in reports.iter().enumerate() {
                if i > 0 {
                    json.push(',');
                }
                let sig_valid = rep.signature_check == SignatureCheck::Valid;
                let is_valid = rep.digest_matches && sig_valid;
                json.push_str(&format!(
                    "{{\"field_name\":{},\"subfilter\":{},\"signer_name\":{},\"reason\":{},\"location\":{},\"digest_matches\":{},\"signature_valid\":{},\"is_valid\":{},\"has_later_changes\":{}}}",
                    json_escape(&rep.field_name),
                    json_escape(&rep.subfilter),
                    json_opt_str(rep.signer_name.as_deref()),
                    json_opt_str(rep.reason.as_deref()),
                    json_opt_str(rep.location.as_deref()),
                    rep.digest_matches,
                    sig_valid,
                    is_valid,
                    rep.later_changes.has_changes,
                ));
            }
            json.push(']');
            Ok(Some(json))
        })
    }
}

/// Clears a digital signature field named `field_name`, or clears every signed signature field in
/// `pdf` when `field_name` is `NULL` or empty.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `field_name` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_clear_signatures(
    pdf: *mut RupdfPdf,
    field_name: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let target = opt_cstr_to_str(field_name, "field_name")?.filter(|s| !s.is_empty());
            let mut working = p.history.current().clone();
            if let Some(name) = target {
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
            p.history.push("clear signatures", working);
            Ok(())
        })
    }
}

// =========================================================================
// Bake, Redact, Image Rewriting, Font Subsetting, Deduplicate, Recolor, Trim, Poster, Audit
// =========================================================================

/// Flattens annotations (`annotations == true`) and/or interactive form widgets (`forms == true`)
/// permanently into page content streams (`PRO-08`).
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_bake(
    pdf: *mut RupdfPdf,
    annotations: bool,
    forms: bool,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let mut opts = BakeOptions::default();
            opts.annotations = annotations;
            opts.forms = forms;
            opts.appearance_builder = Some(Arc::new(InteractiveAppearances::new(
                default_loader_options(),
            )));
            let (baked, _) = bake(p.history.current(), &opts, &CancelToken::new())?;
            p.history.push("bake", baked);
            Ok(())
        })
    }
}

/// Permanently redacts `rects[0..rect_count]` (in page space: origin top-left, y down) on 0-based
/// `page_index`, optionally drawing `overlay_text` inside redacted boxes. When `rect_count == 0`,
/// applies all pending `/Redact` annotations across `pdf`.
///
/// # Safety
///
/// `pdf` and `rects` (when `rect_count > 0`) must be valid; `overlay_text` and `out_err` may be
/// `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_redact_rects(
    pdf: *mut RupdfPdf,
    page_index: usize,
    rects: *const RupdfRect,
    rect_count: usize,
    overlay_text: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let raw_rects = raw_slice(rects, rect_count, "rects")?;
            let label = opt_cstr_to_str(overlay_text, "overlay_text")?.filter(|s| !s.is_empty());
            let file = p.history.current();
            let loader = default_loader(file);
            let opts = RedactOptions::default();
            let cancel = CancelToken::new();
            let (redacted, _) = if raw_rects.is_empty() {
                apply_redact_annotations(file, &loader, &opts, &cancel)?
            } else {
                let mut overlay = RedactOverlay::black();
                if let Some(txt) = label {
                    overlay.text = Some(txt.to_owned());
                }
                let areas: Vec<RedactionArea> = raw_rects
                    .iter()
                    .map(|r| {
                        let area = RedactionArea::rect(page_index, Rect::from(*r));
                        if label.is_some() {
                            area.with_overlay(overlay.clone())
                        } else {
                            area
                        }
                    })
                    .collect();
                redact(file, &loader, &areas, &opts, &cancel)?
            };
            p.history.push("redact", redacted);
            Ok(())
        })
    }
}

/// Rewrites and optionally downsamples images in `pdf` (`target_dpi > 0.0` downsamples images
/// above `1.5 * target_dpi`; `jpeg_quality` in `1..=100` selects JPEG compression, or `0` for
/// lossless Flate).
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_rewrite_images(
    pdf: *mut RupdfPdf,
    target_dpi: f32,
    jpeg_quality: u8,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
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
            let file = p.history.current();
            let loader = default_loader(file);
            let (updated, _) = rewrite_images(file, &loader, &opts, &CancelToken::new())?;
            p.history.push("rewrite images", updated);
            Ok(())
        })
    }
}

/// Subsets embedded fonts in `pdf` down to the glyphs actually used on pages.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_subset_fonts(
    pdf: *mut RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let file = p.history.current();
            let loader = default_loader(file);
            let (updated, _) = resubset_fonts(
                file,
                &loader,
                &ResubsetOptions::default(),
                &CancelToken::new(),
            )?;
            p.history.push("subset fonts", updated);
            Ok(())
        })
    }
}

/// Deduplicates identical indirect objects and streams across `pdf`.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_deduplicate(
    pdf: *mut RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let (updated, _) = deduplicate(
                p.history.current(),
                &DeduplicateOptions::default(),
                &CancelToken::new(),
            )?;
            p.history.push("deduplicate", updated);
            Ok(())
        })
    }
}

fn parse_target_colors(name: &str) -> Result<TargetColors, FfiError> {
    match name.trim().to_ascii_lowercase().as_str() {
        "gray" | "grey" | "grayscale" | "devicegray" => Ok(TargetColors::Gray),
        "rgb" | "srgb" | "devicergb" => Ok(TargetColors::Rgb),
        "cmyk" | "devicecmyk" => Ok(TargetColors::Cmyk),
        other => Err(FfiError::invalid_arg(format!(
            "unknown target color model: {other}"
        ))),
    }
}

/// Converts all page colors and images in `pdf` to `target_colors` (`"gray"`, `"rgb"`, `"cmyk"`).
///
/// # Safety
///
/// `pdf` and `target_colors` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_recolor(
    pdf: *mut RupdfPdf,
    target_colors: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let target_str = cstr_to_str(target_colors, "target_colors")?;
            let target = parse_target_colors(target_str)?;
            let file = p.history.current();
            let loader = default_loader(file);
            let updated = recolor(
                file,
                &loader,
                &RecolorOptions::new(target),
                &CancelToken::new(),
            )?;
            p.history.push("recolor", updated);
            Ok(())
        })
    }
}

fn parse_page_box(name: Option<&str>) -> Result<PageBox, FfiError> {
    match name.unwrap_or("crop").trim().to_ascii_lowercase().as_str() {
        "" | "crop" | "cropbox" => Ok(PageBox::Crop),
        "media" | "mediabox" => Ok(PageBox::Media),
        "bleed" | "bleedbox" => Ok(PageBox::Bleed),
        "trim" | "trimbox" => Ok(PageBox::Trim),
        "art" | "artbox" => Ok(PageBox::Art),
        other => Err(FfiError::invalid_arg(format!(
            "unknown PDF page box: {other}"
        ))),
    }
}

/// Trims pages in `pdf` to `box_name` (`"crop"`, `"media"`, `"bleed"`, `"trim"`, `"art"`, or
/// `NULL` for `"crop"`) and removes content completely outside the target box.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `box_name` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_trim(
    pdf: *mut RupdfPdf,
    box_name: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let box_str = opt_cstr_to_str(box_name, "box_name")?;
            let mut opts = TrimOptions::default();
            opts.box_kind = parse_page_box(box_str)?;
            let file = p.history.current();
            let loader = default_loader(file);
            let (updated, _) = trim(file, &loader, &opts, &CancelToken::new())?;
            p.history.push("trim", updated);
            Ok(())
        })
    }
}

/// Splits every page of `pdf` into a `cols x rows` poster grid of sub-pages.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_poster(
    pdf: *mut RupdfPdf,
    cols: u32,
    rows: u32,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            if cols == 0 || rows == 0 {
                return Err(FfiError::invalid_arg("poster cols and rows must be >= 1"));
            }
            let opts = PosterOptions::new(cols as usize, rows as usize);
            let updated = poster(p.history.current(), &opts, &CancelToken::new())?;
            p.history.push("poster", updated);
            Ok(())
        })
    }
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

fn format_audit_json(rep: &AuditReport) -> String {
    let mut cats = String::from("[");
    for (i, c) in rep.categories.iter().enumerate() {
        if i > 0 {
            cats.push(',');
        }
        cats.push_str(&format!(
            "{{\"category\":{},\"object_count\":{},\"total_bytes\":{}}}",
            json_escape(category_name(c.category)),
            c.object_count,
            c.total_bytes,
        ));
    }
    cats.push(']');
    format!(
        "{{\"file_bytes\":{},\"total_objects\":{},\"reachable_objects\":{},\"unused_objects\":{},\"unused_bytes\":{},\"categories\":{cats}}}",
        rep.file_bytes,
        rep.total_objects,
        rep.reachable_objects,
        rep.unused_objects,
        rep.unused_bytes,
    )
}

/// Computes a structural byte-budget audit report for `pdf` as JSON.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_audit_json(
    pdf: *const RupdfPdf,
    top_n: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let report = audit(p.history.current(), top_n, &CancelToken::new())?;
            Ok(Some(format_audit_json(&report)))
        })
    }
}

// =========================================================================
// Optional-Content Layers (`OCGs`)
// =========================================================================

fn apply_layer_visibility(
    file: &PdfFile,
    index: usize,
    visible: bool,
) -> Result<PdfFile, FfiError> {
    let layers = Arc::new(Layers::read(file));
    let target_id = layers
        .layers()
        .get(index)
        .map(|l| l.id)
        .ok_or_else(|| FfiError::invalid_arg(format!("layer index {index} out of range")))?;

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

/// Returns the number of optional-content layers (`OCGs`) in `pdf`.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_layer_count(pdf: *const RupdfPdf) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.map_or(0, |p| Layers::read(p.history.current()).layers().len())
    })
}

/// Returns the display name of optional-content layer `index`.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_layer_name(
    pdf: *const RupdfPdf,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let layers = Layers::read(p.history.current());
            let layer = layers.layers().get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("layer index {index} out of range"))
            })?;
            Ok(Some(layer.name.clone()))
        })
    }
}

/// Returns `true` when optional-content layer `index` is visible in the default configuration.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_layer_is_visible(pdf: *const RupdfPdf, index: usize) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        let Some(p) = (unsafe { pdf.as_ref() }) else {
            return false;
        };
        let layers = Arc::new(Layers::read(p.history.current()));
        let Some(layer) = layers.layers().get(index) else {
            return false;
        };
        let state = LayerState::new(Arc::clone(&layers));
        state.visibility(layer.id) != Some(LayerVisibility::Hidden)
    })
}

/// Shows (`visible == true`) or hides (`visible == false`) optional-content layer `index` in `pdf`.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_layer_set_visible(
    pdf: *mut RupdfPdf,
    index: usize,
    visible: bool,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let updated = apply_layer_visibility(p.history.current(), index, visible)?;
            p.history.push("set layer visibility", updated);
            Ok(())
        })
    }
}

// =========================================================================
// Embedded Files & Portfolios (`/EmbeddedFiles` & `/Collection`)
// =========================================================================

/// Returns the number of embedded file attachments in `pdf`.
///
/// # Safety
///
/// `pdf` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_embedded_file_count(pdf: *const RupdfPdf) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pdf.as_ref() }.map_or(0, |p| list_attachments(p.history.current()).len())
    })
}

/// Returns the key/filename of embedded file `index`.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_embedded_file_name(
    pdf: *const RupdfPdf,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let list = list_attachments(p.history.current());
            let (name, _) = list.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("embedded file index {index} out of range"))
            })?;
            Ok(Some(name.clone()))
        })
    }
}

/// Extracts the raw bytes of embedded file `name` into `(out_data, out_len)`.
/// Caller frees `out_data` with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `pdf`, `name`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_embedded_file_extract(
    pdf: *const RupdfPdf,
    name: *const c_char,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let wanted = cstr_to_str(name, "name")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let file = p.history.current();
            let list = list_attachments(file);
            let (_, spec) = list
                .iter()
                .find(|(key, s)| key == wanted || s.name == wanted)
                .ok_or_else(|| {
                    FfiError::invalid_arg(format!("embedded file not found: {wanted}"))
                })?;
            let decoded = spec.data(file).ok_or_else(|| {
                FfiError::invalid_arg(format!("embedded file has no stream data: {wanted}"))
            })?;
            let (raw, len) = bytes_into_raw(decoded.data);
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Embeds `data[0..len]` under `name` in `pdf`, with optional `mime_type` and `description`.
///
/// # Safety
///
/// `pdf`, `name`, and `data` (when `len > 0`) must be valid; `mime_type`, `description`, and
/// `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_embedded_file_add(
    pdf: *mut RupdfPdf,
    name: *const c_char,
    data: *const u8,
    len: usize,
    mime_type: *const c_char,
    description: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let name = cstr_to_str(name, "name")?;
            if name.is_empty() {
                return Err(FfiError::invalid_arg(
                    "embedded file name must not be empty",
                ));
            }
            let payload = raw_slice(data, len, "data")?;
            let mut spec = FileSpec::default();
            spec.name = name.to_owned();
            spec.mime_type = opt_cstr_to_str(mime_type, "mime_type")?
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            spec.description = opt_cstr_to_str(description, "description")?
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let updated = attach_file(p.history.current(), &spec, payload, None);
            p.history.push(format!("attach {name}"), updated);
            Ok(())
        })
    }
}

/// Removes embedded file `name` from `pdf`.
///
/// # Safety
///
/// `pdf` and `name` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_embedded_file_delete(
    pdf: *mut RupdfPdf,
    name: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let name = cstr_to_str(name, "name")?;
            let (updated, removed) = remove_attachment(p.history.current(), name);
            if !removed {
                return Err(FfiError::invalid_arg(format!(
                    "embedded file not found: {name}"
                )));
            }
            p.history.push(format!("delete attachment {name}"), updated);
            Ok(())
        })
    }
}

/// Configures or removes a PDF portfolio (`/Collection`) on `pdf`.
/// `view_mode` accepts `"details"` (`"D"`), `"tile"` (`"T"`), `"hidden"` (`"H"`),
/// `"custom"` (`"C"`), or `"none"` / `"remove"` to clear `/Collection`.
///
/// # Safety
///
/// `pdf` must be a valid mutable pointer; `view_mode`, `initial_doc`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_set_collection(
    pdf: *mut RupdfPdf,
    view_mode: *const c_char,
    initial_doc: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let mode = opt_cstr_to_str(view_mode, "view_mode")?
                .unwrap_or("details")
                .trim()
                .to_ascii_lowercase();
            if matches!(mode.as_str(), "none" | "remove" | "off") {
                let updated = remove_collection(p.history.current());
                p.history.push("remove collection", updated);
                return Ok(());
            }
            let view = match mode.as_str() {
                "" | "d" | "details" => CollectionView::Details,
                "t" | "tile" => CollectionView::Tile,
                "h" | "hidden" => CollectionView::Hidden,
                "c" | "custom" => CollectionView::Custom,
                other => {
                    return Err(FfiError::invalid_arg(format!(
                        "unknown collection view mode: {other}"
                    )));
                }
            };
            let mut col = Collection::default();
            col.view = view;
            col.initial_document = opt_cstr_to_str(initial_doc, "initial_doc")?
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let updated = set_collection(p.history.current(), &col);
            p.history.push("set collection", updated);
            Ok(())
        })
    }
}

// =========================================================================
// ZUGFeRD / Factur-X Invoices, Outlines & Invisible OCR Layers
// =========================================================================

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

fn parse_invoice_standard(name: Option<&str>) -> Result<InvoiceStandard, FfiError> {
    match name
        .unwrap_or("factur-x")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "factur-x" | "facturx" => Ok(InvoiceStandard::FacturX),
        "zugferd2" | "zugferd" | "zugferd-2" => Ok(InvoiceStandard::Zugferd2),
        "zugferd1" | "zugferd-1" => Ok(InvoiceStandard::Zugferd1),
        "xrechnung" => Ok(InvoiceStandard::XRechnung),
        "order-x" | "orderx" => Ok(InvoiceStandard::OrderX),
        other => Err(FfiError::invalid_arg(format!(
            "unknown invoice standard: {other}"
        ))),
    }
}

/// Extracts an embedded `ZUGFeRD` / Factur-X / `XRechnung` / Order-X invoice from `pdf` as JSON,
/// or returns `NULL` (with `*out_err == NULL`) when no invoice is present.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `pdf` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_extract_invoice(
    pdf: *const RupdfPdf,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let p = require_ref(pdf, "pdf")?;
            let Some(info) = read_invoice(p.history.current())? else {
                return Ok(None);
            };
            let xml_str = String::from_utf8_lossy(&info.xml);
            let checksum = match info.checksum_matches {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            };
            let json = format!(
                "{{\"standard\":{},\"profile\":{},\"filename\":{},\"invoice_number\":{},\"issue_date\":{},\"seller_name\":{},\"buyer_name\":{},\"currency\":{},\"grand_total\":{},\"due_payable\":{},\"checksum_matches\":{checksum},\"xml\":{}}}",
                json_escape(invoice_standard_name(info.standard)),
                json_escape(info.profile.conformance_level()),
                json_escape(&info.filename),
                json_opt_str(info.invoice_number.as_deref()),
                json_opt_str(info.issue_date.as_deref()),
                json_opt_str(info.seller_name.as_deref()),
                json_opt_str(info.buyer_name.as_deref()),
                json_opt_str(info.currency.as_deref()),
                json_opt_str(info.grand_total.as_deref()),
                json_opt_str(info.due_payable.as_deref()),
                json_escape(&xml_str),
            );
            Ok(Some(json))
        })
    }
}

/// Embeds `ZUGFeRD` / Factur-X / `XRechnung` / Order-X invoice XML (`xml_data[0..xml_len]`) into
/// `pdf` with optional `standard` (default `"factur-x"`) and `profile` (default `"EN 16931"`).
///
/// # Safety
///
/// `pdf` and `xml_data` (when `xml_len > 0`) must be valid; `standard`, `profile`, and `out_err`
/// may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_embed_invoice(
    pdf: *mut RupdfPdf,
    xml_data: *const u8,
    xml_len: usize,
    standard: *const c_char,
    profile: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let xml = raw_slice(xml_data, xml_len, "xml_data")?;
            let std_val = parse_invoice_standard(opt_cstr_to_str(standard, "standard")?)?;
            let prof_val = match opt_cstr_to_str(profile, "profile")?.filter(|s| !s.is_empty()) {
                Some(text) => InvoiceProfile::from_guideline(text),
                None => InvoiceProfile::En16931,
            };
            let opts = EmbedInvoiceOptions::new(std_val, prof_val, xml.to_vec());
            let updated = embed_invoice(p.history.current(), &opts)?;
            p.history.push("embed invoice", updated);
            Ok(())
        })
    }
}

fn json_to_outline_items(val: &JsonVal) -> Result<Vec<OutlineItem>, FfiError> {
    let arr = val
        .as_array()
        .ok_or_else(|| FfiError::invalid_arg("outline JSON must be an array of items"))?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let obj = entry
            .as_object()
            .ok_or_else(|| FfiError::invalid_arg("each outline entry must be a JSON object"))?;
        let title = obj
            .get("title")
            .and_then(JsonVal::as_str)
            .unwrap_or_default()
            .to_owned();
        let open = obj.get("open").and_then(JsonVal::as_bool).unwrap_or(true);
        let bold = obj.get("bold").and_then(JsonVal::as_bool).unwrap_or(false);
        let italic = obj
            .get("italic")
            .and_then(JsonVal::as_bool)
            .unwrap_or(false);
        let target = if let Some(uri) = obj
            .get("uri")
            .and_then(JsonVal::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(LinkTarget::Uri(uri.to_owned()))
        } else {
            obj.get("page").and_then(JsonVal::as_usize).map(|page| {
                LinkTarget::Internal(Destination {
                    page,
                    view: rupdf_display::DestinationView::Fit,
                })
            })
        };
        let children = match obj.get("children") {
            Some(c) => json_to_outline_items(c)?,
            None => Vec::new(),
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
    Ok(out)
}

/// Replaces the document outline (bookmarks) of `pdf` from a JSON array
/// (`[{"title":"Chapter 1","page":0,"open":true,"children":[...]}]`).
///
/// # Safety
///
/// `pdf` and `outline_json` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_set_outline_json(
    pdf: *mut RupdfPdf,
    outline_json: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let raw = cstr_to_str(outline_json, "outline_json")?;
            let parsed = JsonParser::parse(raw)?;
            let items = json_to_outline_items(&parsed)?;
            let updated = set_outline(p.history.current(), &items)?;
            p.history.push("set outline", updated);
            Ok(())
        })
    }
}

fn json_rect_of_word(obj: &BTreeMap<String, JsonVal>) -> Result<Rect, FfiError> {
    if let Some(arr) = obj
        .get("rect")
        .or_else(|| obj.get("bounds"))
        .or_else(|| obj.get("bbox"))
        .and_then(JsonVal::as_array)
        && arr.len() >= 4
    {
        let x0 = arr[0].as_f64().unwrap_or(0.0) as f32;
        let y0 = arr[1].as_f64().unwrap_or(0.0) as f32;
        let x1 = arr[2].as_f64().unwrap_or(0.0) as f32;
        let y1 = arr[3].as_f64().unwrap_or(0.0) as f32;
        return Ok(Rect::new(x0, y0, x1, y1));
    }
    if let (Some(x0), Some(y0), Some(x1), Some(y1)) = (
        obj.get("x0").and_then(JsonVal::as_f64),
        obj.get("y0").and_then(JsonVal::as_f64),
        obj.get("x1").and_then(JsonVal::as_f64),
        obj.get("y1").and_then(JsonVal::as_f64),
    ) {
        return Ok(Rect::new(x0 as f32, y0 as f32, x1 as f32, y1 as f32));
    }
    Err(FfiError::invalid_arg(
        "OCR word object requires 'rect'/'bounds' [x0, y0, x1, y1] or x0/y0/x1/y1",
    ))
}

fn parse_ocr_page_json(raw: &str, page_bounds: Rect) -> Result<OcrPage, FfiError> {
    let val = JsonParser::parse(raw)?;
    let (lang, words_val) = match &val {
        JsonVal::Arr(_) => (None, &val),
        JsonVal::Obj(map) => {
            let l = map
                .get("language")
                .and_then(JsonVal::as_str)
                .map(str::to_owned);
            let w = map.get("words").ok_or_else(|| {
                FfiError::invalid_arg("OCR JSON object must contain a 'words' array")
            })?;
            (l, w)
        }
        _ => {
            return Err(FfiError::invalid_arg(
                "OCR JSON must be a word array or object with 'words'",
            ));
        }
    };
    let arr = words_val
        .as_array()
        .ok_or_else(|| FfiError::invalid_arg("OCR 'words' must be a JSON array"))?;

    let mut lines = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| FfiError::invalid_arg("each OCR word must be a JSON object"))?;
        let text = obj
            .get("text")
            .and_then(JsonVal::as_str)
            .unwrap_or_default()
            .to_owned();
        if text.is_empty() {
            continue;
        }
        let bounds = json_rect_of_word(obj)?;
        let confidence = obj
            .get("confidence")
            .and_then(JsonVal::as_f64)
            .map(|c| c as f32);
        let word = OcrWord {
            text,
            bounds,
            baseline: None,
            confidence,
        };
        lines.push(OcrLine {
            words: vec![word],
            bounds,
            language: lang.clone(),
            writing_mode: WritingMode::Horizontal,
        });
    }

    Ok(OcrPage {
        lines,
        bounds: page_bounds,
        language: lang,
    })
}

/// Overlays an invisible searchable OCR text layer (`Tr = 3`) onto 0-based `page_index` of `pdf`
/// from a JSON word list (`[{"text":"Hello","rect":[10,20,80,36],"confidence":0.99}]`).
///
/// # Safety
///
/// `pdf` and `words_json` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pdf_add_ocr_layer_json(
    pdf: *mut RupdfPdf,
    page_index: usize,
    words_json: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pdf, "pdf")?;
            let raw = cstr_to_str(words_json, "words_json")?;
            let file = p.history.current();
            let page = file.page(page_index)?;
            let bounds = page.geometry(file).bounds();
            let ocr_page = parse_ocr_page_json(raw, bounds)?;
            let mut edit = p.history.begin();
            add_ocr_layer_to_page(&mut edit, page_index, &ocr_page, &OcrLayerOptions::new())?;
            p.history.push("add ocr layer", edit.commit());
            Ok(())
        })
    }
}
