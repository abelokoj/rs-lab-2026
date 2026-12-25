//! Document, Page, DisplayList, Outline, Link, and OfficeDocument (`mu-office-lib` parity) C ABI.

use std::ffi::c_char;
use std::ptr;
use std::sync::Arc;

use rupdf::{Document, Page, RenderConfig, Sink, convert_document};
use rupdf_core::{DocumentFormat, IntRect, Matrix};
use rupdf_display::{
    DisplayList, Layout, Link, LinkTarget, MetadataKey, OutlineItem, PageParts, Usage,
};
use rupdf_output::{OutputFormat, WriterOptions};
use rupdf_render::{AlphaChannel, AntiAliasing, Background, Depth, RenderOptions, Renderer};
use rupdf_stext::{SearchOptions, StextOptions};

use crate::context::RupdfContext;
use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_code, ffi_try_ptr, ffi_try_string,
    free_box, opt_cstr_to_str, require_mut, require_ref,
};
use crate::pixmap::RupdfPixmap;
use crate::text::{RupdfSearchHit, RupdfTextPage};
use crate::{
    RupdfErrorCode, RupdfFormat, RupdfLayout, RupdfOpenOptions, RupdfQuad, RupdfRect,
    RupdfRenderConfig, bytes_into_raw,
};

/// Opaque multi-format document handle (`Send + Sync`, internally reference-counted).
#[derive(Debug, Clone)]
pub struct RupdfDocument {
    pub(crate) inner: Document,
}

/// Opaque numbered page handle (`Send + Sync`).
#[derive(Debug, Clone)]
pub struct RupdfPage {
    pub(crate) inner: Page,
}

/// Opaque recorded page display list handle (`Send + Sync`).
#[derive(Debug, Clone)]
pub struct RupdfDisplayList {
    pub(crate) inner: Arc<DisplayList>,
}

/// Opaque flattened/tree table-of-contents outline handle.
#[derive(Debug, Clone)]
pub struct RupdfOutline {
    pub(crate) items: Vec<OutlineEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct OutlineEntry {
    pub(crate) level: u32,
    pub(crate) title: String,
    pub(crate) page: i32,
    pub(crate) uri: Option<String>,
    pub(crate) open: bool,
}

/// Opaque collection of hyperlinks on a page.
#[derive(Debug, Clone)]
pub struct RupdfLink {
    pub(crate) items: Vec<Link>,
}

/// Dedicated Office document handle (`DOCX`, `XLSX`, `PPTX`, `ODT`, `ODS`, `ODP`, `HWPX`)
/// providing full `mu-office-lib` open, layout, render, text, search, and conversion parity.
#[derive(Debug, Clone)]
pub struct RupdfOfficeDocument {
    pub(crate) doc: Document,
}

fn flatten_outline(items: &[OutlineItem], level: u32, out: &mut Vec<OutlineEntry>) {
    for item in items {
        let (page, uri) = match &item.target {
            Some(LinkTarget::Internal(dest)) => (i32::try_from(dest.page).unwrap_or(-1), None),
            Some(LinkTarget::Uri(u)) => (-1, Some(u.clone())),
            Some(LinkTarget::Named(name)) => (-1, Some(format!("#{name}"))),
            _ => (-1, None),
        };
        out.push(OutlineEntry {
            level,
            title: item.title.clone(),
            page,
            uri,
            open: item.open,
        });
        flatten_outline(&item.children, level + 1, out);
    }
}

pub(crate) fn parse_metadata_key(key: &str) -> Option<MetadataKey> {
    match key.trim().to_ascii_lowercase().as_str() {
        "format" => Some(MetadataKey::Format),
        "encryption" => Some(MetadataKey::Encryption),
        "title" | "info:title" => Some(MetadataKey::Title),
        "author" | "info:author" => Some(MetadataKey::Author),
        "subject" | "info:subject" => Some(MetadataKey::Subject),
        "keywords" | "info:keywords" => Some(MetadataKey::Keywords),
        "creator" | "info:creator" => Some(MetadataKey::Creator),
        "producer" | "info:producer" => Some(MetadataKey::Producer),
        "creationdate" | "creation-date" | "info:creationdate" => Some(MetadataKey::CreationDate),
        "moddate" | "modificationdate" | "modification-date" | "info:moddate" => {
            Some(MetadataKey::ModificationDate)
        }
        "language" => Some(MetadataKey::Language),
        _ => None,
    }
}

/// Converts a C [`RupdfRenderConfig`] pointer into a Rust [`RenderConfig`].
///
/// # Safety
///
/// When `cfg` is non-null, its pointer fields (`color_space`, `cancel`) must be `NULL` or valid.
pub(crate) unsafe fn render_config_from_c(cfg: *const RupdfRenderConfig) -> RenderConfig {
    let mut out = RenderConfig::default();
    if cfg.is_null() {
        return out;
    }
    // SAFETY: caller guarantees `cfg` is valid when non-null.
    let raw = unsafe { &*cfg };
    if raw.dpi.is_finite() && raw.dpi > 0.0 {
        out.dpi = raw.dpi;
    }
    out.rotation = raw.rotation;
    if raw.has_transform {
        out.transform = Some(Matrix::from(raw.transform));
    }
    if raw.has_area {
        out.area = Some(IntRect::from(raw.area));
    }
    if !raw.color_space.is_null() {
        // SAFETY: caller guarantees `color_space` is valid when non-null.
        out.space = unsafe { &*raw.color_space }.inner.clone();
    }
    out.alpha = if raw.alpha {
        AlphaChannel::Premultiplied
    } else {
        AlphaChannel::None
    };
    out.background = if raw.transparent_background {
        Background::Transparent
    } else {
        Background::Paper
    };
    out.depth = if raw.depth_16 {
        Depth::Sixteen
    } else {
        Depth::Eight
    };
    let aa = if raw.anti_aliasing == 0 {
        AntiAliasing::Off
    } else {
        AntiAliasing::Full
    };
    out.anti_aliasing = aa;
    out.text_anti_aliasing = aa;
    out.parts = match raw.parts {
        1 => PageParts::Contents,
        2 => PageParts::Annotations,
        _ => PageParts::All,
    };
    out.usage = match raw.usage {
        1 => Usage::Print,
        2 => Usage::Export,
        _ => Usage::View,
    };
    if !raw.cancel.is_null() {
        // SAFETY: caller guarantees `cancel` is valid when non-null.
        out.cancel = Some(unsafe { &*raw.cancel }.inner.clone());
    }
    out
}

/// Converts a C [`RupdfLayout`] into a Rust [`Layout`].
///
/// # Safety
///
/// `layout.user_css` must be `NULL` or a valid NUL-terminated UTF-8 C string.
pub(crate) unsafe fn layout_from_c(layout: &RupdfLayout) -> Result<Layout, FfiError> {
    let mut out = Layout::default();
    if layout.width > 0.0 {
        out.width = layout.width;
    }
    if layout.height >= 0.0 {
        out.height = layout.height;
    }
    if layout.font_size > 0.0 {
        out.font_size = layout.font_size;
    }
    out.document_css = layout.document_css;
    // SAFETY: caller guarantees `user_css` is valid when non-null.
    if let Some(css) = unsafe { opt_cstr_to_str(layout.user_css, "user_css") }? {
        out.user_css = css.to_owned();
    }
    Ok(out)
}

fn is_office_format(fmt: DocumentFormat) -> bool {
    matches!(
        fmt,
        DocumentFormat::Docx
            | DocumentFormat::Xlsx
            | DocumentFormat::Pptx
            | DocumentFormat::Odt
            | DocumentFormat::Ods
            | DocumentFormat::Odp
            | DocumentFormat::Hwpx
    )
}

// =========================================================================
// Document C ABI
// =========================================================================

/// Opens any supported document format from a filesystem `path`.
///
/// `ctx` and `opts` may be `NULL` to use defaults.
///
/// # Safety
///
/// `path` must be a valid NUL-terminated UTF-8 string; `ctx`, `opts`, and `out_err` must be valid
/// or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_open(
    ctx: *const RupdfContext,
    path: *const c_char,
    opts: *const RupdfOpenOptions,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDocument {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let path = cstr_to_str(path, "path")?;
            let open_opts = if let Some(ctx) = ctx.as_ref() {
                ctx.open_options(opts)?
            } else {
                open_options_without_ctx(opts)?
            };
            let doc = Document::open_with(path, &open_opts)?;
            Ok(RupdfDocument { inner: doc })
        })
    }
}

/// Opens a document from in-memory bytes with an optional filename/extension/MIME `hint`.
///
/// # Safety
///
/// `data` must point to `len` readable bytes; `ctx`, `hint`, `opts`, and `out_err` must be valid
/// or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_open_bytes(
    ctx: *const RupdfContext,
    data: *const u8,
    len: usize,
    hint: *const c_char,
    opts: *const RupdfOpenOptions,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDocument {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            if data.is_null() {
                return Err(FfiError::null_ptr("data"));
            }
            let bytes: Arc<[u8]> = Arc::from(std::slice::from_raw_parts(data, len));
            let hint = opt_cstr_to_str(hint, "hint")?;
            let open_opts = if let Some(ctx) = ctx.as_ref() {
                ctx.open_options(opts)?
            } else {
                open_options_without_ctx(opts)?
            };
            let doc = Document::from_bytes(bytes, hint, &open_opts)?;
            Ok(RupdfDocument { inner: doc })
        })
    }
}

/// Opens a document from in-memory bytes using an explicit [`RupdfFormat`].
///
/// # Safety
///
/// `data` must point to `len` readable bytes; `ctx`, `opts`, and `out_err` must be valid or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_open_bytes_as(
    ctx: *const RupdfContext,
    data: *const u8,
    len: usize,
    format: RupdfFormat,
    opts: *const RupdfOpenOptions,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDocument {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            if data.is_null() {
                return Err(FfiError::null_ptr("data"));
            }
            let fmt = DocumentFormat::try_from(format).map_err(FfiError::invalid_arg)?;
            let bytes: Arc<[u8]> = Arc::from(std::slice::from_raw_parts(data, len));
            let open_opts = if let Some(ctx) = ctx.as_ref() {
                ctx.open_options(opts)?
            } else {
                open_options_without_ctx(opts)?
            };
            let doc = Document::from_bytes_as(bytes, fmt, &open_opts)?;
            Ok(RupdfDocument { inner: doc })
        })
    }
}

unsafe fn open_options_without_ctx(
    opts: *const RupdfOpenOptions,
) -> Result<rupdf::OpenOptions, FfiError> {
    let mut open = rupdf::OpenOptions::default();
    if opts.is_null() {
        return Ok(open);
    }
    // SAFETY: caller guarantees `opts` is valid when non-null.
    let raw = unsafe { &*opts };
    if !raw.password.is_null() {
        // SAFETY: caller guarantees `password` is valid NUL-terminated UTF-8.
        open.password = Some(unsafe { cstr_to_str(raw.password, "password") }?.to_owned());
    }
    if raw.layout.width > 0.0 {
        // SAFETY: caller guarantees `raw.layout.user_css` is valid or NULL.
        open.layout = unsafe { layout_from_c(&raw.layout) }?;
    }
    if raw.max_bitmap_bytes > 0 {
        open.limits.max_bitmap = raw.max_bitmap_bytes;
    }
    if raw.max_decoded_stream_bytes > 0 {
        open.limits.max_decoded_stream = raw.max_decoded_stream_bytes;
    }
    if !raw.cancel.is_null() {
        // SAFETY: caller guarantees `cancel` is valid when non-null.
        open.cancel = unsafe { &*raw.cancel }.inner.clone();
    }
    if !raw.resources.is_null() {
        // SAFETY: caller guarantees `resources` is valid when non-null.
        open.resources = Some(Arc::clone(&unsafe { &*raw.resources }.inner));
    }
    Ok(open)
}

/// Cheaply clones a [`RupdfDocument`] handle (thread-safe `Arc` increment).
///
/// # Safety
///
/// `doc` must be `NULL` or a valid [`RupdfDocument`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_clone(doc: *const RupdfDocument) -> *mut RupdfDocument {
    ffi_catch(ptr::null_mut(), || {
        // SAFETY: checked via `as_ref`.
        let Some(d) = (unsafe { doc.as_ref() }) else {
            return ptr::null_mut();
        };
        Box::into_raw(Box::new(d.clone()))
    })
}

/// Returns the detected [`RupdfFormat`] of `doc`.
///
/// # Safety
///
/// `doc` must be `NULL` or a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_format(doc: *const RupdfDocument) -> RupdfFormat {
    ffi_catch(RupdfFormat::Unknown, || {
        // SAFETY: checked via `as_ref`.
        unsafe { doc.as_ref() }.map_or(RupdfFormat::Unknown, |d| d.inner.format().into())
    })
}

/// Returns the number of pages in `doc`, writing `0` and an error on locked/failed documents.
///
/// # Safety
///
/// `doc` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_page_count(
    doc: *const RupdfDocument,
    out_err: *mut *mut RupdfError,
) -> usize {
    let mut count = 0_usize;
    // SAFETY: contracts validated below.
    let _ = unsafe {
        ffi_try_code(out_err, || {
            let d = require_ref(doc, "doc")?;
            count = d.inner.try_page_count(d.inner.cancel_token())?;
            Ok(())
        })
    };
    count
}

/// Returns `true` when `doc` is an encrypted PDF waiting for a password.
///
/// # Safety
///
/// `doc` must be `NULL` or a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_needs_password(doc: *const RupdfDocument) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { doc.as_ref() }.is_some_and(|d| d.inner.needs_password())
    })
}

/// Authenticates an encrypted PDF with `password`. Returns `true` if unlocked.
///
/// # Safety
///
/// `doc` must be a valid mutable pointer; `password` must be valid UTF-8; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_authenticate(
    doc: *mut RupdfDocument,
    password: *const c_char,
    out_err: *mut *mut RupdfError,
) -> bool {
    let mut ok = false;
    // SAFETY: contracts validated below.
    let _ = unsafe {
        ffi_try_code(out_err, || {
            let d = require_mut(doc, "doc")?;
            let pw = cstr_to_str(password, "password")?;
            ok = d.inner.authenticate(pw)?;
            Ok(())
        })
    };
    ok
}

/// Returns `true` when `doc` is a reflowable format supporting [`rupdf_document_layout`].
///
/// # Safety
///
/// `doc` must be `NULL` or a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_is_reflowable(doc: *const RupdfDocument) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { doc.as_ref() }.is_some_and(|d| d.inner.is_reflowable())
    })
}

/// Re-paginates a reflowable document to `layout` in place. Returns `true` if re-laid out.
///
/// # Safety
///
/// `doc` must be a valid mutable pointer; `layout` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_layout(
    doc: *mut RupdfDocument,
    layout: *const RupdfLayout,
    out_err: *mut *mut RupdfError,
) -> bool {
    let mut changed = false;
    // SAFETY: contracts validated below.
    let _ = unsafe {
        ffi_try_code(out_err, || {
            let d = require_mut(doc, "doc")?;
            let raw_layout = require_ref(layout, "layout")?;
            let rust_layout = layout_from_c(raw_layout)?;
            if let Some(relaid) = d.inner.with_layout(&rust_layout) {
                d.inner = relaid;
                changed = true;
            }
            Ok(())
        })
    };
    changed
}

/// Reads a metadata field by key name (`"title"`, `"author"`, `"subject"`, `"keywords"`,
/// `"creator"`, `"producer"`, `"format"`, `"encryption"`, `"language"`, `"creationDate"`,
/// `"modDate"`). Returns `NULL` if absent. Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `doc` and `key` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_metadata(
    doc: *const RupdfDocument,
    key: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let d = require_ref(doc, "doc")?;
            let key_str = cstr_to_str(key, "key")?;
            let Some(k) = parse_metadata_key(key_str) else {
                return Err(FfiError::invalid_arg(format!(
                    "unknown metadata key: {key_str}"
                )));
            };
            Ok(d.inner.metadata(k))
        })
    }
}

/// Returns the custom page label for 0-based `page_index`, or `NULL` if default.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `doc` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_page_label(
    doc: *const RupdfDocument,
    page_index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let d = require_ref(doc, "doc")?;
            Ok(d.inner.page_label(page_index))
        })
    }
}

/// Loads the document outline (table of contents / bookmarks).
///
/// # Safety
///
/// `doc` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_outline(
    doc: *const RupdfDocument,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfOutline {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let d = require_ref(doc, "doc")?;
            let mut items = Vec::new();
            flatten_outline(&d.inner.outline(), 0, &mut items);
            Ok(RupdfOutline { items })
        })
    }
}

/// Loads 0-based page `index` from `doc`.
///
/// # Safety
///
/// `doc` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_load_page(
    doc: *const RupdfDocument,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPage {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let d = require_ref(doc, "doc")?;
            let page = d.inner.page(index)?;
            Ok(RupdfPage { inner: page })
        })
    }
}

/// Searches all pages of `doc` in parallel for `needle`, returning a [`RupdfSearchHit`] collection.
///
/// # Safety
///
/// `doc` and `needle` must be valid; `options_str` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_search(
    doc: *const RupdfDocument,
    needle: *const c_char,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfSearchHit {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let d = require_ref(doc, "doc")?;
            let needle = cstr_to_str(needle, "needle")?;
            let search_opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => {
                    SearchOptions::parse(s)
                        .map_err(|e| FfiError::invalid_arg(e.to_string()))?
                        .0
                }
                _ => SearchOptions::default(),
            };
            let hits = d.inner.search_all([needle], &search_opts)?;
            Ok(RupdfSearchHit { hits })
        })
    }
}

/// Drains collected non-fatal warnings from `doc`, joined by `\n`, or `NULL` if none.
///
/// # Safety
///
/// `doc` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_take_warnings(
    doc: *const RupdfDocument,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let d = require_ref(doc, "doc")?;
            let warnings = d.inner.take_warnings();
            if warnings.is_empty() {
                Ok(None)
            } else {
                Ok(Some(warnings.join("\n")))
            }
        })
    }
}

/// Frees a [`RupdfDocument`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `doc` must be `NULL` or a valid pointer returned by `rupdf_document_*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_document_free(doc: *mut RupdfDocument) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(doc) };
}

// =========================================================================
// Page C ABI
// =========================================================================

/// Returns the 0-based page index of `page`.
///
/// # Safety
///
/// `page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_index(page: *const RupdfPage) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { page.as_ref() }.map_or(0, |p| p.inner.index())
    })
}

/// Returns the page bounding rectangle in points (origin at top-left, y down).
///
/// # Safety
///
/// `page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_bounds(page: *const RupdfPage) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { page.as_ref() }.map_or_else(RupdfRect::default, |p| p.inner.bounds().into())
    })
}

/// Rasterizes `page` into a [`RupdfPixmap`] according to `config` (may be `NULL` for defaults).
///
/// # Safety
///
/// `page` must be valid; `config` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_render(
    page: *const RupdfPage,
    config: *const RupdfRenderConfig,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(page, "page")?;
            let cfg = render_config_from_c(config);
            let pixmap = p.inner.render(&cfg)?;
            Ok(RupdfPixmap { inner: pixmap })
        })
    }
}

/// Records `page` into a reusable, thread-safe [`RupdfDisplayList`].
///
/// # Safety
///
/// `page` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_display_list(
    page: *const RupdfPage,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDisplayList {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(page, "page")?;
            let list = p.inner.display_list()?;
            Ok(RupdfDisplayList { inner: list })
        })
    }
}

/// Extracts structured text from `page` using optional `options_str` (MuPDF stext option syntax).
///
/// # Safety
///
/// `page` must be valid; `options_str` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_text(
    page: *const RupdfPage,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfTextPage {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(page, "page")?;
            let opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => {
                    StextOptions::parse(s)
                        .map_err(|e| FfiError::invalid_arg(e.to_string()))?
                        .0
                }
                _ => StextOptions::default(),
            };
            let text_page = p.inner.text(&opts)?;
            Ok(RupdfTextPage {
                inner: text_page,
                page_index: p.inner.index(),
            })
        })
    }
}

/// Searches `page` for `needle` using optional `options_str`.
///
/// # Safety
///
/// `page` and `needle` must be valid; `options_str` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_search(
    page: *const RupdfPage,
    needle: *const c_char,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfSearchHit {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(page, "page")?;
            let needle = cstr_to_str(needle, "needle")?;
            let search_opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => {
                    SearchOptions::parse(s)
                        .map_err(|e| FfiError::invalid_arg(e.to_string()))?
                        .0
                }
                _ => SearchOptions::default(),
            };
            let hits = p.inner.search([needle], &search_opts)?;
            Ok(RupdfSearchHit { hits })
        })
    }
}

/// Returns all hyperlinks on `page`.
///
/// # Safety
///
/// `page` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_links(
    page: *const RupdfPage,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfLink {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(page, "page")?;
            let items = p.inner.links()?;
            Ok(RupdfLink { items })
        })
    }
}

/// Frees a [`RupdfPage`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `page` must be `NULL` or a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_page_free(page: *mut RupdfPage) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(page) };
}

// =========================================================================
// DisplayList C ABI
// =========================================================================

/// Returns the bounding rectangle of `list`.
///
/// # Safety
///
/// `list` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_display_list_bounds(list: *const RupdfDisplayList) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { list.as_ref() }.map_or_else(RupdfRect::default, |l| l.inner.bounds().into())
    })
}

/// Returns the number of recorded drawing events in `list`.
///
/// # Safety
///
/// `list` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_display_list_len(list: *const RupdfDisplayList) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { list.as_ref() }.map_or(0, |l| l.inner.len())
    })
}

/// Renders a recorded [`RupdfDisplayList`] into a [`RupdfPixmap`].
///
/// # Safety
///
/// `list` must be valid; `config` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_display_list_render(
    list: *const RupdfDisplayList,
    config: *const RupdfRenderConfig,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let list = require_ref(list, "list")?;
            let cfg = render_config_from_c(config);
            let mut render_opts = RenderOptions::for_resolution(cfg.dpi);
            if let Some(m) = cfg.transform {
                render_opts.transform = m;
            } else if cfg.rotation.is_finite() && cfg.rotation != 0.0 {
                let scale = cfg.dpi / 72.0;
                let base = Matrix::scale(scale, scale).concat(Matrix::rotate(cfg.rotation));
                let r = base.transform_rect(list.inner.bounds());
                render_opts.transform = if r.is_valid() && !r.is_infinite() {
                    base.concat(Matrix::translate(-r.x0, -r.y0))
                } else {
                    base
                };
            }
            render_opts.area = cfg.area;
            render_opts.space = cfg.space;
            render_opts.alpha = cfg.alpha;
            render_opts.background = cfg.background;
            render_opts.depth = cfg.depth;
            render_opts.anti_aliasing = cfg.anti_aliasing;
            render_opts.text_anti_aliasing = cfg.text_anti_aliasing;
            if let Some(cancel) = cfg.cancel {
                render_opts.cancel = cancel;
            }
            let renderer = Renderer::new(render_opts);
            let pixmap = renderer.render(&list.inner).map_err(rupdf::Error::from)?;
            Ok(RupdfPixmap { inner: pixmap })
        })
    }
}

/// Extracts structured text from a [`RupdfDisplayList`].
///
/// # Safety
///
/// `list` must be valid; `options_str` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_display_list_text(
    list: *const RupdfDisplayList,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfTextPage {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let list = require_ref(list, "list")?;
            let opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => {
                    StextOptions::parse(s)
                        .map_err(|e| FfiError::invalid_arg(e.to_string()))?
                        .0
                }
                _ => StextOptions::default(),
            };
            let cancel = rupdf_core::CancelToken::new();
            let text_page = rupdf_stext::TextPage::from_display_list(&list.inner, &opts, &cancel)
                .map_err(rupdf::Error::from)?;
            Ok(RupdfTextPage {
                inner: text_page,
                page_index: 0,
            })
        })
    }
}

/// Frees a [`RupdfDisplayList`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `list` must be `NULL` or a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_display_list_free(list: *mut RupdfDisplayList) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(list) };
}

// =========================================================================
// Outline C ABI
// =========================================================================

/// Returns the total number of flattened outline entries.
///
/// # Safety
///
/// `outline` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_outline_count(outline: *const RupdfOutline) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { outline.as_ref() }.map_or(0, |o| o.items.len())
    })
}

/// Returns the nesting depth (0 = root) of outline item `index`.
///
/// # Safety
///
/// `outline` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_outline_level(outline: *const RupdfOutline, index: usize) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { outline.as_ref() }
            .and_then(|o| o.items.get(index))
            .map_or(0, |e| e.level)
    })
}

/// Returns the 0-based destination page of outline item `index`, or `-1` if external/none.
///
/// # Safety
///
/// `outline` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_outline_page(outline: *const RupdfOutline, index: usize) -> i32 {
    ffi_catch(-1, || {
        // SAFETY: checked via `as_ref`.
        unsafe { outline.as_ref() }
            .and_then(|o| o.items.get(index))
            .map_or(-1, |e| e.page)
    })
}

/// Returns `true` if outline item `index` is expanded by default.
///
/// # Safety
///
/// `outline` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_outline_is_open(outline: *const RupdfOutline, index: usize) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { outline.as_ref() }
            .and_then(|o| o.items.get(index))
            .is_some_and(|e| e.open)
    })
}

/// Returns the title of outline item `index` (caller frees with [`crate::rupdf_string_free`]).
///
/// # Safety
///
/// `outline` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_outline_title(
    outline: *const RupdfOutline,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let o = require_ref(outline, "outline")?;
            let item = o.items.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("outline index {index} out of range"))
            })?;
            Ok(Some(item.title.clone()))
        })
    }
}

/// Returns the external URI of outline item `index`, or `NULL` if internal/none.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `outline` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_outline_uri(
    outline: *const RupdfOutline,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let o = require_ref(outline, "outline")?;
            let item = o.items.get(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("outline index {index} out of range"))
            })?;
            Ok(item.uri.clone())
        })
    }
}

/// Frees a [`RupdfOutline`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `outline` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_outline_free(outline: *mut RupdfOutline) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(outline) };
}

// =========================================================================
// Link C ABI
// =========================================================================

/// Returns the number of links in `links`.
///
/// # Safety
///
/// `links` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_link_count(links: *const RupdfLink) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { links.as_ref() }.map_or(0, |l| l.items.len())
    })
}

/// Returns the bounding box of link `index` in page space.
///
/// # Safety
///
/// `links` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_link_rect(links: *const RupdfLink, index: usize) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        let Some(link) = (unsafe { links.as_ref() }).and_then(|l| l.items.get(index)) else {
            return RupdfRect::default();
        };
        let bounds = link
            .areas
            .iter()
            .fold(rupdf_core::Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
        if bounds.is_valid() {
            bounds.into()
        } else {
            RupdfRect::default()
        }
    })
}

/// Returns the 0-based destination page of link `index`, or `-1` if external/non-internal.
///
/// # Safety
///
/// `links` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_link_dest_page(links: *const RupdfLink, index: usize) -> i32 {
    ffi_catch(-1, || {
        // SAFETY: checked via `as_ref`.
        let Some(link) = (unsafe { links.as_ref() }).and_then(|l| l.items.get(index)) else {
            return -1;
        };
        match &link.target {
            LinkTarget::Internal(dest) => i32::try_from(dest.page).unwrap_or(-1),
            _ => -1,
        }
    })
}

/// Returns the URI or target string of link `index`, or `NULL` for internal page links.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `links` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_link_uri(
    links: *const RupdfLink,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let l = require_ref(links, "links")?;
            let link = l
                .items
                .get(index)
                .ok_or_else(|| FfiError::invalid_arg(format!("link index {index} out of range")))?;
            let uri = match &link.target {
                LinkTarget::Uri(u) => Some(u.clone()),
                LinkTarget::File { path, .. } => Some(path.clone()),
                LinkTarget::Named(name) => Some(format!("#{name}")),
                LinkTarget::Launch(cmd) => Some(cmd.clone()),
                LinkTarget::Attachment { name, .. } => Some(name.clone()),
                _ => None,
            };
            Ok(uri)
        })
    }
}

/// Returns the primary quad of link `index` in page space.
///
/// # Safety
///
/// `links` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_link_quad(links: *const RupdfLink, index: usize) -> RupdfQuad {
    ffi_catch(RupdfQuad::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { links.as_ref() }
            .and_then(|l| l.items.get(index))
            .and_then(|link| link.areas.first().copied())
            .map_or_else(RupdfQuad::default, Into::into)
    })
}

/// Frees a [`RupdfLink`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `links` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_link_free(links: *mut RupdfLink) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(links) };
}

// =========================================================================
// OfficeDocument C ABI (`mu-office-lib` parity)
// =========================================================================

/// Opens an Office document (`DOCX`, `XLSX`, `PPTX`, `ODT`, `ODS`, `ODP`, `HWPX`) from `path`.
///
/// # Safety
///
/// `path` must be a valid UTF-8 path; `ctx`, `layout`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_open(
    ctx: *const RupdfContext,
    path: *const c_char,
    layout: *const RupdfLayout,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfOfficeDocument {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let path = cstr_to_str(path, "path")?;
            let mut open = if let Some(ctx) = ctx.as_ref() {
                ctx.open_options(ptr::null())?
            } else {
                rupdf::OpenOptions::default()
            };
            if let Some(raw_layout) = layout.as_ref() {
                open.layout = layout_from_c(raw_layout)?;
            }
            let doc = Document::open_with(path, &open)?;
            if !is_office_format(doc.format()) {
                return Err(FfiError::new(
                    RupdfErrorCode::UnrecognizedFormat,
                    format!("expected an Office format, detected {:?}", doc.format()),
                ));
            }
            Ok(RupdfOfficeDocument { doc })
        })
    }
}

/// Opens an Office document from in-memory bytes with an optional filename/extension/MIME `hint`.
///
/// # Safety
///
/// `data` must point to `len` readable bytes; `ctx`, `hint`, `layout`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_open_bytes(
    ctx: *const RupdfContext,
    data: *const u8,
    len: usize,
    hint: *const c_char,
    layout: *const RupdfLayout,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfOfficeDocument {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            if data.is_null() {
                return Err(FfiError::null_ptr("data"));
            }
            let bytes: Arc<[u8]> = Arc::from(std::slice::from_raw_parts(data, len));
            let hint = opt_cstr_to_str(hint, "hint")?;
            let mut open = if let Some(ctx) = ctx.as_ref() {
                ctx.open_options(ptr::null())?
            } else {
                rupdf::OpenOptions::default()
            };
            if let Some(raw_layout) = layout.as_ref() {
                open.layout = layout_from_c(raw_layout)?;
            }
            let doc = Document::from_bytes(bytes, hint, &open)?;
            if !is_office_format(doc.format()) {
                return Err(FfiError::new(
                    RupdfErrorCode::UnrecognizedFormat,
                    format!("expected an Office format, detected {:?}", doc.format()),
                ));
            }
            Ok(RupdfOfficeDocument { doc })
        })
    }
}

/// Returns the Office [`RupdfFormat`] (`DOCX`, `XLSX`, `PPTX`, `ODT`, `ODS`, `ODP`, `HWPX`).
///
/// # Safety
///
/// `office` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_format(
    office: *const RupdfOfficeDocument,
) -> RupdfFormat {
    ffi_catch(RupdfFormat::Unknown, || {
        // SAFETY: checked via `as_ref`.
        unsafe { office.as_ref() }.map_or(RupdfFormat::Unknown, |o| o.doc.format().into())
    })
}

/// Re-lays out an Office document to `width x height` points with default `font_size` points.
///
/// # Safety
///
/// `office` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_layout(
    office: *mut RupdfOfficeDocument,
    width: f32,
    height: f32,
    font_size: f32,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let o = require_mut(office, "office")?;
            if !(width.is_finite() && width > 0.0 && height.is_finite() && height >= 0.0) {
                return Err(FfiError::invalid_arg("invalid office page dimensions"));
            }
            let mut next = o.doc.layout().clone();
            next.width = width;
            next.height = height;
            if font_size.is_finite() && font_size > 0.0 {
                next.font_size = font_size;
            }
            if let Some(relaid) = o.doc.with_layout(&next) {
                o.doc = relaid;
            }
            Ok(())
        })
    }
}

/// Returns the page count of `office`.
///
/// # Safety
///
/// `office` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_page_count(
    office: *const RupdfOfficeDocument,
    out_err: *mut *mut RupdfError,
) -> usize {
    let mut count = 0_usize;
    // SAFETY: contracts validated below.
    let _ = unsafe {
        ffi_try_code(out_err, || {
            let o = require_ref(office, "office")?;
            count = o.doc.try_page_count(o.doc.cancel_token())?;
            Ok(())
        })
    };
    count
}

/// Returns the bounds of 0-based page `page_index` in `office`.
///
/// # Safety
///
/// `office` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_page_bounds(
    office: *const RupdfOfficeDocument,
    page_index: usize,
    out_err: *mut *mut RupdfError,
) -> RupdfRect {
    let mut rect = RupdfRect::default();
    // SAFETY: contracts validated below.
    let _ = unsafe {
        ffi_try_code(out_err, || {
            let o = require_ref(office, "office")?;
            rect = o.doc.page_bounds(page_index)?.into();
            Ok(())
        })
    };
    rect
}

/// Renders 0-based page `page_index` of `office` into a [`RupdfPixmap`].
///
/// # Safety
///
/// `office` must be valid; `config` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_render_page(
    office: *const RupdfOfficeDocument,
    page_index: usize,
    config: *const RupdfRenderConfig,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let o = require_ref(office, "office")?;
            let page = o.doc.page(page_index)?;
            let cfg = render_config_from_c(config);
            let pixmap = page.render(&cfg)?;
            Ok(RupdfPixmap { inner: pixmap })
        })
    }
}

/// Converts an Office document to PDF bytes into `(out_data, out_len)`.
/// Caller frees with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `office`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_to_pdf_bytes(
    office: *const RupdfOfficeDocument,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let o = require_ref(office, "office")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let (sink, buf) = Sink::memory();
            convert_document(
                &o.doc,
                OutputFormat::Pdf,
                WriterOptions::default(),
                sink,
                None,
            )?;
            let (raw, len) = bytes_into_raw(buf.take());
            // SAFETY: checked non-null.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Converts an Office document to any output format (`"pdf"`, `"png"`, `"svg"`, `"html"`,
/// `"markdown"`, `"txt"`, etc.) saved at `out_path`.
///
/// # Safety
///
/// `office`, `out_path`, and `format_name` must be valid; `options_str` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_convert(
    office: *const RupdfOfficeDocument,
    out_path: *const c_char,
    format_name: *const c_char,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let o = require_ref(office, "office")?;
            let path = cstr_to_str(out_path, "out_path")?;
            let format = match opt_cstr_to_str(format_name, "format_name")? {
                Some(name) if !name.trim().is_empty() => OutputFormat::from_name(name)?,
                _ => OutputFormat::from_path(path)?,
            };
            let writer_opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
                _ => WriterOptions::default(),
            };
            convert_document(&o.doc, format, writer_opts, Sink::path(path), None)?;
            Ok(())
        })
    }
}

/// Borrows/clones a general [`RupdfDocument`] handle backed by this [`RupdfOfficeDocument`].
/// Caller frees the returned [`RupdfDocument`] independently with [`rupdf_document_free`].
///
/// # Safety
///
/// `office` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_as_document(
    office: *const RupdfOfficeDocument,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDocument {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let o = require_ref(office, "office")?;
            Ok(RupdfDocument {
                inner: o.doc.clone(),
            })
        })
    }
}

/// Frees a [`RupdfOfficeDocument`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `office` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_office_document_free(office: *mut RupdfOfficeDocument) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(office) };
}
