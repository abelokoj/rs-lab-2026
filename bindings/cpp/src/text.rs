//! Structured text extraction (`rupdf_text_page`) and search hits (`rupdf_search_hit`) C ABI.

use std::ffi::c_char;

use rupdf_core::Point;
use rupdf_stext::{
    BlockContent, OutputFormat as StextFormat, OutputOptions, SearchHit, SearchOptions, Searcher,
    SelectionMode, TextPage,
};

use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_ptr, ffi_try_string, free_box,
    opt_cstr_to_str, require_ref,
};
use crate::{RupdfPoint, RupdfQuad, RupdfRect};

/// Opaque structured text page handle (`Send + Sync`).
#[derive(Debug, Clone)]
pub struct RupdfTextPage {
    pub(crate) inner: TextPage,
    pub(crate) page_index: usize,
}

/// Opaque list of text search hits across one or more pages.
#[derive(Debug, Clone)]
pub struct RupdfSearchHit {
    pub(crate) hits: Vec<SearchHit>,
}

fn parse_stext_format(name: &str) -> Option<StextFormat> {
    match name.trim().to_ascii_lowercase().as_str() {
        "text" | "txt" | "plain" => Some(StextFormat::Text),
        "flat" | "flat-text" | "flattext" => Some(StextFormat::FlatText),
        "html" => Some(StextFormat::Html),
        "xhtml" => Some(StextFormat::Xhtml),
        "xml" | "stext" | "stext.xml" => Some(StextFormat::Xml),
        "json" | "stext.json" => Some(StextFormat::Json),
        "markdown" | "md" => Some(StextFormat::Markdown),
        "csv" => Some(StextFormat::Csv),
        _ => None,
    }
}

/// Formats `text_page` into `format_name` (`"text"`, `"flat"`, `"html"`, `"xhtml"`, `"xml"`,
/// `"json"`, `"markdown"`, `"csv"`). Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `text_page` must be valid; `format_name` and `out_err` may be `NULL` (`NULL` defaults to
/// `"text"`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_to_string(
    text_page: *const RupdfTextPage,
    format_name: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let tp = require_ref(text_page, "text_page")?;
            let fmt = match opt_cstr_to_str(format_name, "format_name")? {
                Some(name) if !name.trim().is_empty() => parse_stext_format(name)
                    .ok_or_else(|| FfiError::invalid_arg(format!("unknown text format: {name}")))?,
                _ => StextFormat::Text,
            };
            let mut out = Vec::new();
            tp.inner
                .write_to(&mut out, fmt, tp.page_index, &OutputOptions::default())?;
            Ok(Some(String::from_utf8_lossy(&out).into_owned()))
        })
    }
}

/// Returns the bounding rectangle of `text_page`.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_bounds(text_page: *const RupdfTextPage) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { text_page.as_ref() }.map_or_else(RupdfRect::default, |tp| tp.inner.bounds().into())
    })
}

/// Returns the number of top-level blocks in `text_page`.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_block_count(text_page: *const RupdfTextPage) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { text_page.as_ref() }.map_or(0, |tp| tp.inner.blocks().len())
    })
}

/// Returns the bounding rectangle of top-level block `index`.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_block_bounds(
    text_page: *const RupdfTextPage,
    index: usize,
) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { text_page.as_ref() }
            .and_then(|tp| tp.inner.blocks().get(index))
            .map_or_else(RupdfRect::default, |b| b.bbox.into())
    })
}

/// Returns the kind of top-level block `index`:
/// `0` = Text, `1` = Image, `2` = Vector, `3` = Structure, `4` = Grid/Table, `-1` = out of range.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_block_kind(
    text_page: *const RupdfTextPage,
    index: usize,
) -> i32 {
    ffi_catch(-1, || {
        // SAFETY: checked via `as_ref`.
        let Some(block) =
            (unsafe { text_page.as_ref() }).and_then(|tp| tp.inner.blocks().get(index))
        else {
            return -1;
        };
        match &block.content {
            BlockContent::Text(_) => 0,
            BlockContent::Image(_) => 1,
            BlockContent::Vector(_) => 2,
            BlockContent::Structure(_) => 3,
            BlockContent::Grid(_) => 4,
            _ => -1,
        }
    })
}

/// Returns the number of lines in reading order in `text_page`.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_line_count(text_page: *const RupdfTextPage) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { text_page.as_ref() }.map_or(0, |tp| tp.inner.lines().len())
    })
}

/// Returns the bounding rectangle of line `index`.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_line_bounds(
    text_page: *const RupdfTextPage,
    index: usize,
) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { text_page.as_ref() }
            .and_then(|tp| tp.inner.lines().get(index))
            .map_or_else(RupdfRect::default, |l| l.bbox.into())
    })
}

/// Returns the font size in points of line `index`.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_line_font_size(
    text_page: *const RupdfTextPage,
    index: usize,
) -> f32 {
    ffi_catch(0.0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { text_page.as_ref() }
            .and_then(|tp| tp.inner.lines().get(index))
            .map_or(0.0, |l| l.size)
    })
}

/// Returns the UTF-8 text of line `index`. Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `text_page` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_line_text(
    text_page: *const RupdfTextPage,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let tp = require_ref(text_page, "text_page")?;
            let line =
                tp.inner.lines().get(index).ok_or_else(|| {
                    FfiError::invalid_arg(format!("line index {index} out of range"))
                })?;
            Ok(Some(tp.inner.line_text(line)))
        })
    }
}

/// Returns the number of detected tables on `text_page`.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_table_count(text_page: *const RupdfTextPage) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { text_page.as_ref() }.map_or(0, |tp| tp.inner.tables().count())
    })
}

/// Exports the `index`-th detected table as CSV. Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `text_page` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_table_csv(
    text_page: *const RupdfTextPage,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let tp = require_ref(text_page, "text_page")?;
            let table = tp.inner.tables().nth(index).ok_or_else(|| {
                FfiError::invalid_arg(format!("table index {index} out of range"))
            })?;
            let mut out = Vec::new();
            tp.inner.write_table(table, &mut out)?;
            Ok(Some(String::from_utf8_lossy(&out).into_owned()))
        })
    }
}

/// Copies the selected text between points `a` and `b` using `mode`:
/// `0` = Character, `1` = Word, `2` = Line, `3` = Block.
/// Caller frees with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `text_page` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_copy_selection(
    text_page: *const RupdfTextPage,
    a: RupdfPoint,
    b: RupdfPoint,
    mode: i32,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_string(out_err, || {
            let tp = require_ref(text_page, "text_page")?;
            let sel_mode = match mode {
                1 => SelectionMode::Word,
                2 => SelectionMode::Line,
                3 => SelectionMode::Block,
                _ => SelectionMode::Character,
            };
            let sel = tp.inner.select(Point::from(a), Point::from(b), sel_mode);
            Ok(Some(tp.inner.copy(sel.chars)))
        })
    }
}

/// Searches `text_page` for `needle` using optional `options_str`.
///
/// # Safety
///
/// `text_page` and `needle` must be valid; `options_str` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_search(
    text_page: *const RupdfTextPage,
    needle: *const c_char,
    options_str: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfSearchHit {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let tp = require_ref(text_page, "text_page")?;
            let needle = cstr_to_str(needle, "needle")?;
            let search_opts = match opt_cstr_to_str(options_str, "options_str")? {
                Some(s) if !s.trim().is_empty() => {
                    SearchOptions::parse(s)
                        .map_err(|e| FfiError::invalid_arg(e.to_string()))?
                        .0
                }
                _ => SearchOptions::default(),
            };
            let searcher = Searcher::new([needle], &search_opts).map_err(rupdf::Error::from)?;
            let hits = searcher.search_page(&tp.inner, tp.page_index);
            Ok(RupdfSearchHit { hits })
        })
    }
}

/// Frees a [`RupdfTextPage`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `text_page` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_text_page_free(text_page: *mut RupdfTextPage) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(text_page) };
}

// =========================================================================
// SearchHit C ABI
// =========================================================================

/// Returns the number of hits in `hits`.
///
/// # Safety
///
/// `hits` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_search_hit_count(hits: *const RupdfSearchHit) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { hits.as_ref() }.map_or(0, |h| h.hits.len())
    })
}

/// Returns the 0-based page index of hit `index`.
///
/// # Safety
///
/// `hits` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_search_hit_page(hits: *const RupdfSearchHit, index: usize) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { hits.as_ref() }
            .and_then(|h| h.hits.get(index))
            .map_or(0, |hit| hit.page)
    })
}

/// Returns the number of line quadrilaterals spanned by hit `index`.
///
/// # Safety
///
/// `hits` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_search_hit_quad_count(
    hits: *const RupdfSearchHit,
    index: usize,
) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { hits.as_ref() }
            .and_then(|h| h.hits.get(index))
            .map_or(0, |hit| hit.quads.len())
    })
}

/// Returns the `quad_index`-th quadrilateral of hit `index`.
///
/// # Safety
///
/// `hits` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_search_hit_quad(
    hits: *const RupdfSearchHit,
    index: usize,
    quad_index: usize,
) -> RupdfQuad {
    ffi_catch(RupdfQuad::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { hits.as_ref() }
            .and_then(|h| h.hits.get(index))
            .and_then(|hit| hit.quads.get(quad_index))
            .copied()
            .map_or_else(RupdfQuad::default, Into::into)
    })
}

/// Returns the overall bounding box enclosing all quads of hit `index`.
///
/// # Safety
///
/// `hits` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_search_hit_rect(
    hits: *const RupdfSearchHit,
    index: usize,
) -> RupdfRect {
    ffi_catch(RupdfRect::default(), || {
        // SAFETY: checked via `as_ref`.
        let Some(hit) = (unsafe { hits.as_ref() }).and_then(|h| h.hits.get(index)) else {
            return RupdfRect::default();
        };
        let bounds = hit
            .quads
            .iter()
            .fold(rupdf_core::Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
        if bounds.is_valid() {
            bounds.into()
        } else {
            RupdfRect::default()
        }
    })
}

/// Frees a [`RupdfSearchHit`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `hits` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_search_hit_free(hits: *mut RupdfSearchHit) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(hits) };
}
