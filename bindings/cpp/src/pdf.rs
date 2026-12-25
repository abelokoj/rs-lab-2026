//! PDF-specific editing, annotations (`rupdf_annot`), interactive form widgets (`rupdf_widget`),
//! undo/redo history, XFDF, grafting, and signature verification (`rupdf_signature_report`) C ABI.

use std::ffi::c_char;
use std::sync::Arc;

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
use rupdf_pdf::syntax::write::{
    Garbage, StreamMode, WriteMode, WriteOptions, save as save_pdf, write as write_pdf,
};
use rupdf_pdf::syntax::{Dict, File as PdfFile, Graft, History, ObjRef, Object};

use crate::document::RupdfDocument;
use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_code, ffi_try_ptr, ffi_try_string,
    free_box, opt_cstr_to_str, require_mut, require_ref,
};
use crate::{RupdfErrorCode, RupdfRect, bytes_into_raw};

/// Opaque mutable PDF handle with snapshot [`History`] supporting undo/redo, page manipulation,
/// annotations, forms, XFDF, and incremental or full save.
#[derive(Debug, Clone)]
pub struct RupdfPdf {
    pub(crate) history: History,
}

/// Opaque PDF annotation handle (read-only snapshot of one annotation plus its [`ObjRef`]).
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

fn default_appearances() -> Appearances {
    let mut opts = LoaderOptions::default();
    opts.fonts = Arc::new(FontLibrary::new().with_system_fonts());
    opts.cmaps = Arc::new(NoCMaps);
    Appearances::new(opts)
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
    ffi_catch(std::ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfPdf {
            history: History::new(PdfFile::empty()),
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
                history: History::new(file),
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
            let mut edit = p.history.begin("insert blank page");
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
            edit.insert_page(at, dict)?;
            p.history.commit(edit)?;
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
            let mut edit = p.history.begin("delete page");
            edit.delete_page(at)?;
            p.history.commit(edit)?;
            Ok(())
        })
    }
}

/// Copies pages `src_pages[0..src_count]` from `src` into `dst` before position `at`.
///
/// # Safety
///
/// `dst`, `src`, and `src_pages` must be valid; `out_err` may be `NULL`.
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
            if src_pages.is_null() {
                return Err(FfiError::null_ptr("src_pages"));
            }
            let pages = std::slice::from_raw_parts(src_pages, src_count);
            let mut edit = dst.history.begin("graft pages");
            let mut graft = Graft::new(src.history.current());
            graft.pages(&mut edit, pages, at)?;
            dst.history.commit(edit)?;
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
        unsafe { pdf.as_ref() }.is_some_and(|p| p.history.undo_name().is_some())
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
        unsafe { pdf.as_ref() }.is_some_and(|p| p.history.redo_name().is_some())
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

            let mut edit = p.history.begin(format!("create {kind_str} annotation"));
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
            p.history.commit(edit)?;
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
            let mut edit = p.history.begin("edit annotation contents");
            let mut looks = default_appearances();
            let mut change = AnnotationEdit::new(&mut edit, id)?;
            change.set_contents(text);
            change.finish(&mut looks)?;
            looks.finish(&mut edit)?;
            p.history.commit(edit)?;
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
            let mut edit = p.history.begin("delete annotation");
            delete_annotation(&mut edit, a.inner.page(), id)?;
            p.history.commit(edit)?;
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
            let mut edit = p.history.begin(format!("create field {name}"));
            let mut looks = default_appearances();
            let id = FormEdit::new(&mut edit).create_field(
                page_index,
                name,
                kind,
                Rect::from(rect),
                &mut looks,
            )?;
            looks.finish(&mut edit)?;
            p.history.commit(edit)?;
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
            let mut edit = p.history.begin("set field value");
            let mut looks = default_appearances();
            FormEdit::new(&mut edit).set_value(
                id,
                &field_val,
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )?;
            looks.finish(&mut edit)?;
            p.history.commit(edit)?;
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
