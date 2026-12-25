//! DocumentWriter, multi-format conversion, document comparison, and PDF validation C ABI.

use std::ffi::c_char;

use rupdf::{
    CompareMode, CompareOptions, ComparisonReport, Conformance, DocumentInfo, DocumentWriter,
    OutputFormat, PdfALevel, PdfUaLevel, SharedBuffer, Sink, ValidationReport, WriterOptions,
    compare_documents, convert_document, create_writer, validate_pdf_detailed,
};

use crate::document::{RupdfDisplayList, RupdfDocument};
use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_code, ffi_try_ptr, ffi_try_string,
    free_box, opt_cstr_to_str, require_mut, require_ref,
};
use crate::{RupdfErrorCode, bytes_into_raw};

/// Opaque streaming multi-format document writer handle (`PDF`, `PNG`, `SVG`, `DOCX`, `EPUB`,
/// `Markdown`, `Text`, `CBZ`, `PCL`, `PWG`, etc.).
pub struct RupdfWriter {
    pub(crate) inner: Option<Box<dyn DocumentWriter>>,
    pub(crate) memory: Option<SharedBuffer>,
}

/// Opaque whole-document comparison report handle.
#[derive(Debug, Clone)]
pub struct RupdfComparisonReport {
    pub(crate) inner: ComparisonReport,
}

/// Opaque PDF structural + `PDF/A` / `PDF/UA` validation report handle.
#[derive(Debug, Clone)]
pub struct RupdfValidationReport {
    pub(crate) inner: ValidationReport,
}

// =========================================================================
// DocumentWriter C ABI
// =========================================================================

/// Creates a streaming [`RupdfWriter`] targeting a filesystem path (`out_path`).
///
/// If `format_name` is `NULL` or empty, the output format is inferred from `out_path`'s extension.
///
/// # Safety
///
/// `out_path` must be valid UTF-8; `format_name`, `options_str`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_writer_new_path(
    out_path: *const c_char,
    format_name: *const c_char,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfWriter {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let path = cstr_to_str(out_path, "out_path")?;
            let format = match opt_cstr_to_str(format_name, "format_name")? {
                Some(name) if !name.trim().is_empty() => OutputFormat::from_name(name)?,
                _ => OutputFormat::from_path(path)?,
            };
            let opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
                _ => WriterOptions::default(),
            };
            let writer = create_writer(format, opts, Sink::path(path))?;
            Ok(RupdfWriter {
                inner: Some(writer),
                memory: None,
            })
        })
    }
}

/// Creates a streaming [`RupdfWriter`] writing into an in-memory buffer retrieved on finish.
///
/// # Safety
///
/// `format_name` must be valid UTF-8; `options_str` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_writer_new_memory(
    format_name: *const c_char,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfWriter {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let name = cstr_to_str(format_name, "format_name")?;
            let format = OutputFormat::from_name(name)?;
            let opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
                _ => WriterOptions::default(),
            };
            let (sink, buf) = Sink::memory();
            let writer = create_writer(format, opts, sink)?;
            Ok(RupdfWriter {
                inner: Some(writer),
                memory: Some(buf),
            })
        })
    }
}

/// Sets document metadata (`title`, `author`, `subject`) on `writer` prior to adding pages.
///
/// # Safety
///
/// `writer` must be valid; string fields and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_writer_set_info(
    writer: *mut RupdfWriter,
    title: *const c_char,
    author: *const c_char,
    subject: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let w = require_mut(writer, "writer")?;
            let inner = w
                .inner
                .as_mut()
                .ok_or_else(|| FfiError::invalid_arg("writer has already been finished"))?;
            let mut info = DocumentInfo::default();
            info.title = opt_cstr_to_str(title, "title")?.map(str::to_owned);
            info.author = opt_cstr_to_str(author, "author")?.map(str::to_owned);
            info.subject = opt_cstr_to_str(subject, "subject")?.map(str::to_owned);
            inner.set_info(&info);
            Ok(())
        })
    }
}

/// Writes an entire [`RupdfDisplayList`] page into `writer`.
///
/// # Safety
///
/// `writer` and `list` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_writer_add_page(
    writer: *mut RupdfWriter,
    list: *const RupdfDisplayList,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let w = require_mut(writer, "writer")?;
            let list = require_ref(list, "list")?;
            let inner = w
                .inner
                .as_mut()
                .ok_or_else(|| FfiError::invalid_arg("writer has already been finished"))?;
            inner.add_page(&list.inner)?;
            Ok(())
        })
    }
}

/// Finalizes `writer`, flushing all output to disk or its memory buffer.
///
/// # Safety
///
/// `writer` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_writer_finish(
    writer: *mut RupdfWriter,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let w = require_mut(writer, "writer")?;
            let inner = w
                .inner
                .take()
                .ok_or_else(|| FfiError::invalid_arg("writer has already been finished"))?;
            inner.finish()?;
            Ok(())
        })
    }
}

/// Finalizes an in-memory `writer` and returns the written bytes in `(out_data, out_len)`.
/// Caller frees `out_data` with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `writer`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_writer_finish_bytes(
    writer: *mut RupdfWriter,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let w = require_mut(writer, "writer")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            if let Some(inner) = w.inner.take() {
                inner.finish()?;
            }
            let buf = w
                .memory
                .as_ref()
                .ok_or_else(|| FfiError::invalid_arg("writer was not created in memory mode"))?;
            let (raw, len) = bytes_into_raw(buf.take());
            // SAFETY: checked non-null.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Frees a [`RupdfWriter`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `writer` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_writer_free(writer: *mut RupdfWriter) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(writer) };
}

// =========================================================================
// One-shot conversion C ABI
// =========================================================================

/// Converts `doc` (or a page subset `pages[0..page_count]` when `pages != NULL`) into `format_name`
/// written to `out_path`.
///
/// # Safety
///
/// `doc` and `out_path` must be valid; `format_name`, `options_str`, `pages`, and `out_err` may
/// be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_convert_to_path(
    doc: *const RupdfDocument,
    out_path: *const c_char,
    format_name: *const c_char,
    options_str: *const c_char,
    pages: *const usize,
    page_count: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let d = require_ref(doc, "doc")?;
            let path = cstr_to_str(out_path, "out_path")?;
            let format = match opt_cstr_to_str(format_name, "format_name")? {
                Some(name) if !name.trim().is_empty() => OutputFormat::from_name(name)?,
                _ => OutputFormat::from_path(path)?,
            };
            let opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
                _ => WriterOptions::default(),
            };
            let selected = if !pages.is_null() && page_count > 0 {
                // SAFETY: caller guarantees `pages` has `page_count` readable `usize` elements.
                Some(std::slice::from_raw_parts(pages, page_count))
            } else {
                None
            };
            convert_document(&d.inner, format, opts, Sink::path(path), selected)?;
            Ok(())
        })
    }
}

/// Converts `doc` into `format_name` in memory, writing allocated bytes to `(out_data, out_len)`.
/// Caller frees `out_data` with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `doc`, `format_name`, `out_data`, and `out_len` must be valid; `options_str`, `pages`, and
/// `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_convert_to_bytes(
    doc: *const RupdfDocument,
    format_name: *const c_char,
    options_str: *const c_char,
    pages: *const usize,
    page_count: usize,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let d = require_ref(doc, "doc")?;
            let name = cstr_to_str(format_name, "format_name")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let format = OutputFormat::from_name(name)?;
            let opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
                _ => WriterOptions::default(),
            };
            let selected = if !pages.is_null() && page_count > 0 {
                // SAFETY: caller guarantees `pages` has `page_count` readable elements.
                Some(std::slice::from_raw_parts(pages, page_count))
            } else {
                None
            };
            let (sink, buf) = Sink::memory();
            convert_document(&d.inner, format, opts, sink, selected)?;
            let (raw, len) = bytes_into_raw(buf.take());
            // SAFETY: checked non-null.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

// =========================================================================
// Document comparison & PDF validation C ABI
// =========================================================================

/// Compares two documents in parallel by text (`mode == 0`), visual appearance (`mode == 1`), or
/// both (`mode == 2`, default).
///
/// # Safety
///
/// `left` and `right` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_compare(
    left: *const RupdfDocument,
    right: *const RupdfDocument,
    mode: i32,
    dpi: f32,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfComparisonReport {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let l = require_ref(left, "left")?;
            let r = require_ref(right, "right")?;
            let mut opts = CompareOptions::default();
            opts.mode = match mode {
                0 => CompareMode::TextOnly,
                1 => CompareMode::VisualOnly,
                _ => CompareMode::TextAndVisual,
            };
            if dpi.is_finite() && dpi > 0.0 {
                opts.dpi = dpi;
            }
            let report = compare_documents(&l.inner, &r.inner, &opts)?;
            Ok(RupdfComparisonReport { inner: report })
        })
    }
}

/// Returns `true` when the two compared documents matched across all checked pages.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_comparison_report_is_equal(
    report: *const RupdfComparisonReport,
) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { report.as_ref() }.is_some_and(|r| r.inner.is_equal())
    })
}

/// Returns the number of differing pages in `report`.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_comparison_report_differing_page_count(
    report: *const RupdfComparisonReport,
) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { report.as_ref() }.map_or(0, |r| r.inner.differing_pages().len())
    })
}

/// Returns a JSON summary of `report`. Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `report` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_comparison_report_summary(
    report: *const RupdfComparisonReport,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let r = require_ref(report, "report")?;
            let diff_pages = r.inner.differing_pages();
            let pages_str = diff_pages
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(",");
            Ok(Some(format!(
                "{{\"equal\":{},\"page_count_a\":{},\"page_count_b\":{},\"differing_pages\":[{}]}}",
                r.inner.is_equal(),
                r.inner.page_count_a,
                r.inner.page_count_b,
                pages_str
            )))
        })
    }
}

/// Frees a [`RupdfComparisonReport`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_comparison_report_free(report: *mut RupdfComparisonReport) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(report) };
}

/// Validates a PDF document against structural PDF rules plus optional `PDF/A` (`"1b"`, `"2b"`,
/// `"2u"`, `"3b"`, `"4"`) and `PDF/UA` (`"1"`, `"2"`) profile strings.
///
/// # Safety
///
/// `doc` must be valid; `pdfa_level`, `pdfua_level`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_validate_pdf(
    doc: *const RupdfDocument,
    pdfa_level: *const c_char,
    pdfua_level: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfValidationReport {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let d = require_ref(doc, "doc")?;
            let pdf_a = match opt_cstr_to_str(pdfa_level, "pdfa_level")? {
                None | Some("") | Some("none") => None,
                Some(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "1b" | "pdf/a-1b" => Some(PdfALevel::A1b),
                    "2b" | "pdf/a-2b" => Some(PdfALevel::A2b),
                    "2u" | "pdf/a-2u" => Some(PdfALevel::A2u),
                    "3b" | "pdf/a-3b" => Some(PdfALevel::A3b),
                    "4" | "pdf/a-4" => Some(PdfALevel::A4),
                    _ => return Err(FfiError::invalid_arg(format!("unknown PDF/A level: {s}"))),
                },
            };
            let pdf_ua = match opt_cstr_to_str(pdfua_level, "pdfua_level")? {
                None | Some("") | Some("none") => None,
                Some(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "1" | "pdf/ua-1" => Some(PdfUaLevel::Ua1),
                    "2" | "pdf/ua-2" => Some(PdfUaLevel::Ua2),
                    _ => return Err(FfiError::invalid_arg(format!("unknown PDF/UA level: {s}"))),
                },
            };
            let report = validate_pdf_detailed(&d.inner, Conformance { pdf_a, pdf_ua })?;
            Ok(RupdfValidationReport { inner: report })
        })
    }
}

/// Returns `true` when `report` has zero structural or conformance violations.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_validation_report_is_valid(
    report: *const RupdfValidationReport,
) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { report.as_ref() }.is_some_and(|r| r.inner.is_valid())
    })
}

/// Returns the number of violations recorded in `report`.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_validation_report_violation_count(
    report: *const RupdfValidationReport,
) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { report.as_ref() }.map_or(0, |r| r.inner.conformance.violations.len())
    })
}

/// Returns the `index`-th violation description in `report`. Caller frees with
/// [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `report` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_validation_report_violation(
    report: *const RupdfValidationReport,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let r = require_ref(report, "report")?;
            let v = r.inner.conformance.violations.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("violation index {index} out of range"))
            })?;
            Ok(Some(v.to_string()))
        })
    }
}

/// Frees a [`RupdfValidationReport`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `report` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_validation_report_free(report: *mut RupdfValidationReport) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(report) };
}
