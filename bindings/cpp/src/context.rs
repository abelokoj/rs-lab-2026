//! Context, cancellation token, color space, and archive C ABI handles.

use std::ffi::c_char;
use std::ptr;
use std::sync::{Arc, Mutex};

use rupdf_color::{ColorSpace, ColorSpaceKind};
use rupdf_core::archive::{Archive, FolderArchive, open as open_archive_bytes};
use rupdf_core::{CancelToken, Diagnostics, Limits};
use rupdf_display::Layout;
use rupdf_font::FontLibrary;

use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_code, ffi_try_ptr, ffi_try_string,
    free_box, require_ref,
};
use crate::{RupdfErrorCode, RupdfOpenOptions, bytes_into_raw};

/// Thread-safe context holding shared defaults (limits, font library, diagnostics, layout).
///
/// Unlike legacy single-threaded PDF libraries, a [`RupdfContext`] may be shared concurrently
/// across OS threads without locking.
#[derive(Debug)]
pub struct RupdfContext {
    pub(crate) limits: Mutex<Limits>,
    pub(crate) fonts: Arc<FontLibrary>,
    pub(crate) diagnostics: Diagnostics,
    pub(crate) layout: Mutex<Layout>,
}

impl RupdfContext {
    pub(crate) fn snapshot_limits(&self) -> Limits {
        *self.limits.lock().expect("context limits lock poisoned")
    }

    pub(crate) fn snapshot_layout(&self) -> Layout {
        self.layout
            .lock()
            .expect("context layout lock poisoned")
            .clone()
    }

    /// Builds [`rupdf::OpenOptions`] combining context defaults with optional caller overrides.
    ///
    /// # Safety
    ///
    /// When `opts` is non-null, its pointer fields (`password`, `layout.user_css`, `cancel`,
    /// `resources`) must be `NULL` or valid for the duration of this call.
    pub(crate) unsafe fn open_options(
        &self,
        opts: *const RupdfOpenOptions,
    ) -> Result<rupdf::OpenOptions, FfiError> {
        let mut open = rupdf::OpenOptions::default();
        open.limits = self.snapshot_limits();
        open.layout = self.snapshot_layout();
        open.fonts = Some(Arc::clone(&self.fonts));
        open.diagnostics = self.diagnostics.clone();

        if !opts.is_null() {
            // SAFETY: caller guarantees `opts` is valid when non-null.
            let raw = unsafe { &*opts };
            if !raw.password.is_null() {
                // SAFETY: caller guarantees `password` is valid NUL-terminated UTF-8.
                open.password = Some(unsafe { cstr_to_str(raw.password, "password") }?.to_owned());
            }
            if raw.layout.width > 0.0 {
                open.layout.width = raw.layout.width;
            }
            if raw.layout.height >= 0.0 && raw.layout.width > 0.0 {
                open.layout.height = raw.layout.height;
            }
            if raw.layout.font_size > 0.0 {
                open.layout.font_size = raw.layout.font_size;
            }
            open.layout.document_css = raw.layout.document_css;
            if !raw.layout.user_css.is_null() {
                // SAFETY: caller guarantees `user_css` is valid NUL-terminated UTF-8.
                open.layout.user_css =
                    unsafe { cstr_to_str(raw.layout.user_css, "user_css") }?.to_owned();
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
        }
        Ok(open)
    }
}

/// Opaque cooperative cancellation token handle (`Send + Sync`).
#[derive(Debug, Clone)]
pub struct RupdfCancelToken {
    pub(crate) inner: CancelToken,
}

/// Opaque color space handle (`Send + Sync`).
#[derive(Debug, Clone)]
pub struct RupdfColorSpace {
    pub(crate) inner: ColorSpace,
}

/// Opaque read-only archive container handle (`ZIP`, `TAR`, `CFB`, `RAR`, folder).
pub struct RupdfArchive {
    pub(crate) inner: Arc<dyn Archive>,
}

// =========================================================================
// Context C ABI
// =========================================================================

/// Creates a new thread-safe [`RupdfContext`] with default limits and system-backed font library.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_context_new() -> *mut RupdfContext {
    ffi_catch(ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfContext {
            limits: Mutex::new(Limits::default()),
            fonts: Arc::new(FontLibrary::bundled().with_system_fonts()),
            diagnostics: Diagnostics::new(),
            layout: Mutex::new(Layout::default()),
        }))
    })
}

/// Sets the maximum bitmap allocation limit in bytes on `ctx`.
///
/// # Safety
///
/// `ctx` must be a valid pointer returned by [`rupdf_context_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_context_set_max_bitmap(ctx: *mut RupdfContext, max_bytes: usize) {
    let _ = ffi_catch((), || {
        // SAFETY: checked for null via `as_ref`.
        if let Some(ctx) = unsafe { ctx.as_ref() } {
            ctx.limits
                .lock()
                .expect("context limits lock poisoned")
                .max_bitmap = max_bytes;
        }
    });
}

/// Sets the maximum decoded stream size limit in bytes on `ctx`.
///
/// # Safety
///
/// `ctx` must be a valid pointer returned by [`rupdf_context_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_context_set_max_decoded_stream(
    ctx: *mut RupdfContext,
    max_bytes: usize,
) {
    let _ = ffi_catch((), || {
        // SAFETY: checked for null via `as_ref`.
        if let Some(ctx) = unsafe { ctx.as_ref() } {
            ctx.limits
                .lock()
                .expect("context limits lock poisoned")
                .max_decoded_stream = max_bytes;
        }
    });
}

/// Returns the maximum bitmap limit in bytes configured on `ctx`.
///
/// # Safety
///
/// `ctx` must be `NULL` or a valid pointer returned by [`rupdf_context_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_context_max_bitmap(ctx: *const RupdfContext) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked for null via `as_ref`.
        unsafe { ctx.as_ref() }.map_or(0, RupdfContext::snapshot_limits_bitmap)
    })
}

impl RupdfContext {
    fn snapshot_limits_bitmap(&self) -> usize {
        self.snapshot_limits().max_bitmap
    }
}

/// Drains collected warnings from `ctx`, returning them separated by `\n`, or `NULL` if none.
///
/// # Safety
///
/// `ctx` must be a valid pointer returned by [`rupdf_context_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_context_take_warnings(
    ctx: *const RupdfContext,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: `out_err` contract passed through.
    unsafe {
        ffi_try_string(out_err, || {
            let ctx = require_ref(ctx, "ctx")?;
            let warnings = ctx.diagnostics.take();
            if warnings.is_empty() {
                Ok(None)
            } else {
                Ok(Some(warnings.join("\n")))
            }
        })
    }
}

/// Frees a [`RupdfContext`]. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `ctx` must be `NULL` or a pointer returned by [`rupdf_context_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_context_free(ctx: *mut RupdfContext) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(ctx) };
}

// =========================================================================
// CancelToken C ABI
// =========================================================================

/// Creates a new cooperative cancellation token.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_cancel_token_new() -> *mut RupdfCancelToken {
    ffi_catch(ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfCancelToken {
            inner: CancelToken::new(),
        }))
    })
}

/// Clones a cancellation token sharing the same atomic cancellation flag.
///
/// # Safety
///
/// `token` must be `NULL` or a valid [`RupdfCancelToken`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_cancel_token_clone(
    token: *const RupdfCancelToken,
) -> *mut RupdfCancelToken {
    ffi_catch(ptr::null_mut(), || {
        // SAFETY: checked via `as_ref`.
        let Some(tok) = (unsafe { token.as_ref() }) else {
            return ptr::null_mut();
        };
        Box::into_raw(Box::new(tok.clone()))
    })
}

/// Signals cancellation on `token` (and all clones sharing its state). Thread-safe.
///
/// # Safety
///
/// `token` must be `NULL` or a valid [`RupdfCancelToken`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_cancel_token_cancel(token: *const RupdfCancelToken) {
    let _ = ffi_catch((), || {
        // SAFETY: checked via `as_ref`.
        if let Some(tok) = unsafe { token.as_ref() } {
            tok.inner.cancel();
        }
    });
}

/// Returns `true` if `token` has been cancelled.
///
/// # Safety
///
/// `token` must be `NULL` or a valid [`RupdfCancelToken`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_cancel_token_is_cancelled(token: *const RupdfCancelToken) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { token.as_ref() }.is_some_and(|tok| tok.inner.is_cancelled())
    })
}

/// Frees a [`RupdfCancelToken`]. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `token` must be `NULL` or a pointer returned by [`rupdf_cancel_token_new`] or
/// [`rupdf_cancel_token_clone`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_cancel_token_free(token: *mut RupdfCancelToken) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(token) };
}

// =========================================================================
// ColorSpace C ABI
// =========================================================================

/// Creates a device gray color space handle.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_color_space_device_gray() -> *mut RupdfColorSpace {
    ffi_catch(ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfColorSpace {
            inner: ColorSpace::device_gray(),
        }))
    })
}

/// Creates a device sRGB color space handle.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_color_space_device_rgb() -> *mut RupdfColorSpace {
    ffi_catch(ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfColorSpace {
            inner: ColorSpace::device_rgb(),
        }))
    })
}

/// Creates a device BGR color space handle.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_color_space_device_bgr() -> *mut RupdfColorSpace {
    ffi_catch(ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfColorSpace {
            inner: ColorSpace::device_bgr(),
        }))
    })
}

/// Creates a device CMYK color space handle.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_color_space_device_cmyk() -> *mut RupdfColorSpace {
    ffi_catch(ptr::null_mut(), || {
        Box::into_raw(Box::new(RupdfColorSpace {
            inner: ColorSpace::device_cmyk(),
        }))
    })
}

/// Creates an ICC-based color space from raw ICC profile bytes.
///
/// # Safety
///
/// `data` must point to `len` readable bytes; `out_err` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_color_space_from_icc(
    data: *const u8,
    len: usize,
    components: usize,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfColorSpace {
    // SAFETY: `out_err` contract forwarded; `data` validated non-null.
    unsafe {
        ffi_try_ptr(out_err, || {
            if data.is_null() {
                return Err(FfiError::null_ptr("data"));
            }
            // SAFETY: caller guarantees `data` has `len` readable bytes.
            let slice = std::slice::from_raw_parts(data, len);
            let space = ColorSpace::from_icc(slice, components)?;
            Ok(RupdfColorSpace { inner: space })
        })
    }
}

/// Returns the number of color components in `cs`, or `0` if `cs` is `NULL`.
///
/// # Safety
///
/// `cs` must be `NULL` or a valid [`RupdfColorSpace`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_color_space_components(cs: *const RupdfColorSpace) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { cs.as_ref() }.map_or(0, |s| s.inner.components())
    })
}

/// Returns the kind name of `cs` (e.g. `"Gray"`, `"Rgb"`, `"Bgr"`, `"Cmyk"`, `"Lab"`, `"Icc"`).
/// Caller must free the returned string with [`crate::rupdf_string_free`].
///
/// # Safety
///
/// `cs` and `out_err` must be valid or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_color_space_name(
    cs: *const RupdfColorSpace,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts forwarded.
    unsafe {
        ffi_try_string(out_err, || {
            let cs = require_ref(cs, "cs")?;
            let label = match cs.inner.kind() {
                ColorSpaceKind::Gray => "DeviceGray",
                ColorSpaceKind::Rgb => "DeviceRGB",
                ColorSpaceKind::Bgr => "DeviceBGR",
                ColorSpaceKind::Cmyk => "DeviceCMYK",
                ColorSpaceKind::Lab => "Lab",
                ColorSpaceKind::CalGray => "CalGray",
                ColorSpaceKind::CalRgb => "CalRGB",
                ColorSpaceKind::Icc => "ICCBased",
                ColorSpaceKind::Indexed => "Indexed",
                ColorSpaceKind::Separation => "Separation",
                ColorSpaceKind::DeviceN => "DeviceN",
                _ => "Unknown",
            };
            Ok(Some(label.to_owned()))
        })
    }
}

/// Frees a [`RupdfColorSpace`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `cs` must be `NULL` or a pointer returned by a `rupdf_color_space_*` constructor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_color_space_free(cs: *mut RupdfColorSpace) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(cs) };
}

// =========================================================================
// Archive C ABI
// =========================================================================

/// Opens an archive (ZIP, TAR, CFB, RAR) from in-memory bytes.
///
/// # Safety
///
/// `data` must point to `len` readable bytes; `out_err` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_archive_open_bytes(
    data: *const u8,
    len: usize,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfArchive {
    // SAFETY: contracts forwarded.
    unsafe {
        ffi_try_ptr(out_err, || {
            if data.is_null() {
                return Err(FfiError::null_ptr("data"));
            }
            // SAFETY: caller guarantees `data` has `len` readable bytes.
            let bytes: Arc<[u8]> = Arc::from(std::slice::from_raw_parts(data, len));
            let archive = open_archive_bytes(bytes)?;
            Ok(RupdfArchive {
                inner: Arc::from(archive),
            })
        })
    }
}

/// Opens a directory on disk as a read-only [`RupdfArchive`].
///
/// # Safety
///
/// `path` must be a valid NUL-terminated UTF-8 path; `out_err` must be `NULL` or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_archive_open_folder(
    path: *const c_char,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfArchive {
    // SAFETY: contracts forwarded.
    unsafe {
        ffi_try_ptr(out_err, || {
            let path = cstr_to_str(path, "path")?;
            let folder = FolderArchive::open(path)?;
            Ok(RupdfArchive {
                inner: Arc::new(folder),
            })
        })
    }
}

/// Returns the number of entries in `archive`.
///
/// # Safety
///
/// `archive` must be `NULL` or a valid [`RupdfArchive`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_archive_entry_count(archive: *const RupdfArchive) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { archive.as_ref() }.map_or(0, |a| a.inner.names().len())
    })
}

/// Returns the `index`-th entry name in `archive` (caller frees with [`crate::rupdf_string_free`]).
///
/// # Safety
///
/// `archive` and `out_err` must be valid or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_archive_entry_name(
    archive: *const RupdfArchive,
    index: usize,
    out_err: *mut *mut RupdfError,
) -> *mut c_char {
    // SAFETY: contracts forwarded.
    unsafe {
        ffi_try_string(out_err, || {
            let archive = require_ref(archive, "archive")?;
            let names = archive.inner.names();
            let Some(name) = names.into_iter().nth(index) else {
                return Err(FfiError::invalid_arg(format!(
                    "archive entry index {index} out of range"
                )));
            };
            Ok(Some(name))
        })
    }
}

/// Returns `true` if `archive` contains an entry named `name`.
///
/// # Safety
///
/// `archive` and `name` must be valid or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_archive_contains(
    archive: *const RupdfArchive,
    name: *const c_char,
) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked for null.
        let Some(arch) = (unsafe { archive.as_ref() }) else {
            return false;
        };
        // SAFETY: checked for null.
        let Ok(name) = (unsafe { cstr_to_str(name, "name") }) else {
            return false;
        };
        arch.inner.contains(name)
    })
}

/// Reads an entry by `name` from `archive`, writing allocated bytes to `out_data`/`out_len`.
/// Caller frees `out_data` with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `archive`, `name`, `out_data`, `out_len` must be valid pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_archive_read_entry(
    archive: *const RupdfArchive,
    name: *const c_char,
    max_bytes: usize,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let archive = require_ref(archive, "archive")?;
            let name = cstr_to_str(name, "name")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let limit = if max_bytes == 0 {
                Limits::default().max_decoded_stream
            } else {
                max_bytes
            };
            let bytes = archive.inner.read(name, limit)?;
            let (raw, len) = bytes_into_raw(bytes);
            // SAFETY: checked non-null above.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Frees a [`RupdfArchive`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `archive` must be `NULL` or a valid [`RupdfArchive`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_archive_free(archive: *mut RupdfArchive) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(archive) };
}
