//! HTML/CSS Story layout and DOM manipulation (`rupdf_story`) C ABI.

use std::ffi::c_char;
use std::sync::Arc;

use rupdf::{Sink, create_pdf_writer};
use rupdf_core::{Matrix, Rect};
use rupdf_display::DisplayList;
use rupdf_font::FontLibrary;
use rupdf_pdf::writer::PdfWriteOptions;
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{Fit, HtmlSource, Placement, Story};

use crate::context::{RupdfArchive, RupdfCancelToken};
use crate::document::RupdfDisplayList;
use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_code, ffi_try_ptr, free_box,
    opt_cstr_to_str, require_mut, require_ref,
};
use crate::writer::RupdfWriter;
use crate::{RupdfErrorCode, RupdfMatrix, RupdfPlacement, RupdfRect, bytes_into_raw};

/// Opaque HTML/CSS reflowable Story handle.
#[derive(Debug)]
pub struct RupdfStory {
    pub(crate) inner: Story,
}

impl From<Placement> for RupdfPlacement {
    fn from(p: Placement) -> Self {
        Self {
            area: p.area.into(),
            filled: p.filled.into(),
            scale: p.scale,
            more: p.more,
        }
    }
}

/// Creates a new [`RupdfStory`] from HTML markup, optional user CSS, and optional resource archive.
///
/// # Safety
///
/// `html` must be valid NUL-terminated UTF-8; `user_css`, `archive`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_new(
    html: *const c_char,
    user_css: *const c_char,
    font_size: f32,
    archive: *const RupdfArchive,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfStory {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let html = cstr_to_str(html, "html")?;
            let mut opts = ReflowOpenOptions::default();
            opts.fonts = Arc::new(FontLibrary::bundled().with_system_fonts());
            if font_size.is_finite() && font_size > 0.0 {
                opts.layout.font_size = font_size;
            }
            if let Some(css) = opt_cstr_to_str(user_css, "user_css")? {
                opts.layout.user_css = css.to_owned();
            }
            if let Some(arch) = archive.as_ref() {
                opts.resources = Some(Arc::clone(&arch.inner));
            }
            let story = Story::new(HtmlSource::new(html, ""), &opts);
            Ok(RupdfStory { inner: story })
        })
    }
}

/// Appends a new element `<tag>` with optional text content to the story's `<body>`, restarting
/// pagination from the beginning.
///
/// # Safety
///
/// `story` and `tag` must be valid; `text`, `style_prop`, `style_val`, and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_append_element(
    story: *mut RupdfStory,
    tag: *const c_char,
    text: *const c_char,
    style_prop: *const c_char,
    style_val: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let st = require_mut(story, "story")?;
            let tag = cstr_to_str(tag, "tag")?;
            let text = opt_cstr_to_str(text, "text")?;
            let prop = opt_cstr_to_str(style_prop, "style_prop")?;
            let val = opt_cstr_to_str(style_val, "style_val")?;
            let dom = st.inner.dom_mut();
            let body = dom.body();
            let elem = dom.create_element(tag);
            if let Some(t) = text {
                dom.append_text(elem, t)
                    .map_err(|e| FfiError::new(RupdfErrorCode::Story, e.to_string()))?;
            }
            if let (Some(p), Some(v)) = (prop, val) {
                dom.set_style(elem, p, v)
                    .map_err(|e| FfiError::new(RupdfErrorCode::Story, e.to_string()))?;
            }
            dom.append(body, elem)
                .map_err(|e| FfiError::new(RupdfErrorCode::Story, e.to_string()))?;
            Ok(())
        })
    }
}

/// Places remaining content into `area`, writing placement metrics to `out_placement`.
///
/// # Safety
///
/// `story` must be valid; `out_placement` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_place(
    story: *mut RupdfStory,
    area: RupdfRect,
    out_placement: *mut RupdfPlacement,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let st = require_mut(story, "story")?;
            let placement = st.inner.place(Rect::from(area))?;
            if !out_placement.is_null() {
                // SAFETY: caller guarantees `out_placement` is writable when non-null.
                *out_placement = placement.into();
            }
            Ok(())
        })
    }
}

/// Places remaining content fitted into `area` according to `fit_mode`:
/// `0` = Scale (`min_val..=max_val`), `1` = Width (`min_val..=max_val`), `2` = Height (`<= max_val`).
///
/// # Safety
///
/// `story` must be valid; `out_placement` and `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_place_fitted(
    story: *mut RupdfStory,
    area: RupdfRect,
    fit_mode: i32,
    min_val: f32,
    max_val: f32,
    out_placement: *mut RupdfPlacement,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let st = require_mut(story, "story")?;
            let fit = match fit_mode {
                0 => Fit::Scale {
                    least: min_val,
                    most: max_val,
                },
                1 => Fit::Width {
                    least: min_val,
                    most: max_val,
                },
                2 => Fit::Height { most: max_val },
                _ => {
                    return Err(FfiError::invalid_arg(format!(
                        "unknown story fit_mode: {fit_mode}"
                    )));
                }
            };
            let placement = st.inner.place_fitted(Rect::from(area), fit)?;
            if !out_placement.is_null() {
                // SAFETY: caller guarantees `out_placement` is writable when non-null.
                *out_placement = placement.into();
            }
            Ok(())
        })
    }
}

/// Draws the most recent placement of `story` into a new [`RupdfDisplayList`].
///
/// # Safety
///
/// `story` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_draw_to_display_list(
    story: *const RupdfStory,
    bounds: RupdfRect,
    transform: RupdfMatrix,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfDisplayList {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let st = require_ref(story, "story")?;
            let mut builder = DisplayList::builder(Rect::from(bounds));
            st.inner.draw(&mut builder, Matrix::from(transform))?;
            Ok(RupdfDisplayList {
                inner: Arc::new(builder.finish()),
            })
        })
    }
}

/// Draws the most recent placement of `story` directly onto an open page of `writer`.
///
/// # Safety
///
/// `story` and `writer` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_draw_to_writer(
    story: *const RupdfStory,
    writer: *mut RupdfWriter,
    page_bounds: RupdfRect,
    transform: RupdfMatrix,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let st = require_ref(story, "story")?;
            let w = require_mut(writer, "writer")?;
            let inner = w
                .inner
                .as_mut()
                .ok_or_else(|| FfiError::invalid_arg("writer has already been finished"))?;
            let dev = inner.begin_page(Rect::from(page_bounds))?;
            st.inner.draw(dev, Matrix::from(transform))?;
            inner.end_page()?;
            Ok(())
        })
    }
}

/// Advances `story` past the last placement.
///
/// # Safety
///
/// `story` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_advance(story: *mut RupdfStory) {
    let _ = ffi_catch((), || {
        // SAFETY: checked via `as_mut`.
        if let Some(st) = unsafe { story.as_mut() } {
            st.inner.advance();
        }
    });
}

/// Resets `story` back to the start of its DOM.
///
/// # Safety
///
/// `story` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_restart(story: *mut RupdfStory) {
    let _ = ffi_catch((), || {
        // SAFETY: checked via `as_mut`.
        if let Some(st) = unsafe { story.as_mut() } {
            st.inner.restart();
        }
    });
}

/// Returns `true` when all content of `story` has been placed and advanced.
///
/// # Safety
///
/// `story` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_is_finished(story: *const RupdfStory) -> bool {
    ffi_catch(true, || {
        // SAFETY: checked via `as_ref`.
        unsafe { story.as_ref() }.is_none_or(|st| st.inner.is_finished())
    })
}

/// Returns a cancellation token linked to `story` (caller frees with
/// [`crate::rupdf_cancel_token_free`]).
///
/// # Safety
///
/// `story` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_cancel_token(
    story: *const RupdfStory,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfCancelToken {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let st = require_ref(story, "story")?;
            Ok(RupdfCancelToken {
                inner: st.inner.cancel_token(),
            })
        })
    }
}

/// Paginates the entire `story` onto pages of `page_bounds` with content box `content_rect` and
/// writes the resulting PDF into `(out_data, out_len)`. Caller frees with
/// [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `story`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_write_pdf_bytes(
    story: *mut RupdfStory,
    page_bounds: RupdfRect,
    content_rect: RupdfRect,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let st = require_mut(story, "story")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let (sink, buf) = Sink::memory();
            let mut writer = create_pdf_writer(PdfWriteOptions::default(), sink)?;
            let page_r = Rect::from(page_bounds);
            let content_r = Rect::from(content_rect);
            let mut guard = 0_usize;
            while !st.inner.is_finished() && guard < 10_000 {
                st.inner.place(content_r)?;
                let dev = writer.begin_page(page_r)?;
                st.inner.draw(dev, Matrix::IDENTITY)?;
                writer.end_page()?;
                st.inner.advance();
                guard += 1;
            }
            writer.finish()?;
            let (raw, len) = bytes_into_raw(buf.take());
            // SAFETY: checked non-null.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Frees a [`RupdfStory`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `story` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_story_free(story: *mut RupdfStory) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(story) };
}
