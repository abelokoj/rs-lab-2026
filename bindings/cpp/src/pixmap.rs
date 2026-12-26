//! Pixmap C ABI: sample access, color/image operations, and PNG/JPEG encoding.

use std::ffi::c_char;
use std::fs;
use std::ptr;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel, encode};
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind};
use rupdf_core::{ColorRgba8, IntRect};
use rupdf_render::{Background, Depth, Pixmap, Samples, autowarp, deskew};

use crate::context::RupdfColorSpace;
use crate::error::{
    FfiError, RupdfError, cstr_to_str, ffi_catch, ffi_try_code, ffi_try_ptr, free_box, require_mut,
    require_ref,
};
use crate::{RupdfErrorCode, RupdfIRect, bytes_into_raw};

/// Opaque rendered pixel buffer handle (`Send + Sync`).
#[derive(Debug, Clone)]
pub struct RupdfPixmap {
    pub(crate) inner: Pixmap,
}

/// Converts a [`Pixmap`] into an 8-bit [`ImageData`] suitable for PNG or JPEG encoding.
pub(crate) fn pixmap_to_image_data(
    pixmap: &Pixmap,
    drop_alpha: bool,
) -> Result<ImageData, FfiError> {
    let mut work = if pixmap.format().depth == Depth::Sixteen {
        pixmap.to_depth(Depth::Eight)?
    } else {
        pixmap.clone()
    };

    let needs_rgb = !matches!(
        work.color_space().kind(),
        ColorSpaceKind::Gray | ColorSpaceKind::Rgb
    ) || !work.format().spots.is_empty();
    if needs_rgb {
        work = work.convert(&ColorSpace::device_rgb(), ColorParams::default())?;
    }
    if drop_alpha && work.has_alpha() {
        work = work.to_opaque()?;
    }

    let model = match work.color_space().kind() {
        ColorSpaceKind::Gray => SampleModel::Gray,
        _ => SampleModel::Rgb,
    };
    let alpha = if work.has_alpha() {
        AlphaMode::Premultiplied
    } else {
        AlphaMode::None
    };
    let channels = work.channels();
    let width = work.width();
    let height = work.height();
    let tight_stride = (width as usize).saturating_mul(channels);
    let mut data = Vec::with_capacity(tight_stride.saturating_mul(height as usize));
    let area = work.area();
    for y in area.y0..area.y1 {
        if let Some(row) = work.row_8(y) {
            data.extend_from_slice(row);
        }
    }

    Ok(ImageData {
        width,
        height,
        bits_per_component: 8,
        model,
        alpha,
        stride: tight_stride,
        data,
        icc: None,
        dpi: Some(work.resolution()),
        orientation: 1,
    })
}

/// Returns the pixmap width in pixels.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_width(pixmap: *const RupdfPixmap) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pixmap.as_ref() }.map_or(0, |p| p.inner.width())
    })
}

/// Returns the pixmap height in pixels.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_height(pixmap: *const RupdfPixmap) -> u32 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pixmap.as_ref() }.map_or(0, |p| p.inner.height())
    })
}

/// Returns the pixel area rectangle covered by `pixmap` in page pixel coordinates.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_area(pixmap: *const RupdfPixmap) -> RupdfIRect {
    ffi_catch(RupdfIRect::default(), || {
        // SAFETY: checked via `as_ref`.
        unsafe { pixmap.as_ref() }.map_or_else(RupdfIRect::default, |p| p.inner.area().into())
    })
}

/// Returns the number of interleaved channels per pixel (colorants + spots + optional alpha).
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_channels(pixmap: *const RupdfPixmap) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pixmap.as_ref() }.map_or(0, |p| p.inner.channels())
    })
}

/// Returns the row stride in bytes.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_stride_bytes(pixmap: *const RupdfPixmap) -> usize {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pixmap.as_ref() }.map_or(0, |p| p.inner.stride() * p.inner.format().depth.bytes())
    })
}

/// Returns `true` when the pixmap includes a premultiplied alpha channel.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_has_alpha(pixmap: *const RupdfPixmap) -> bool {
    ffi_catch(false, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pixmap.as_ref() }.is_some_and(|p| p.inner.has_alpha())
    })
}

/// Returns the bits per sample (`8` or `16`).
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_bits_per_sample(pixmap: *const RupdfPixmap) -> u8 {
    ffi_catch(0, || {
        // SAFETY: checked via `as_ref`.
        unsafe { pixmap.as_ref() }.map_or(0, |p| match p.inner.format().depth {
            Depth::Eight => 8,
            Depth::Sixteen => 16,
        })
    })
}

/// Returns a read-only pointer to the contiguous sample bytes of `pixmap` and writes its byte
/// length to `out_len`.
///
/// The returned pointer is borrowed from `pixmap` and remains valid until `pixmap` is mutated or
/// freed. For 16-bit pixmaps, bytes are in native endianness.
///
/// # Safety
///
/// `pixmap` must be `NULL` or valid; `out_len` must be `NULL` or a valid writable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_samples(
    pixmap: *const RupdfPixmap,
    out_len: *mut usize,
) -> *const u8 {
    ffi_catch(ptr::null(), || {
        // SAFETY: checked via `as_ref`.
        let Some(p) = (unsafe { pixmap.as_ref() }) else {
            if !out_len.is_null() {
                // SAFETY: caller guarantees `out_len` is writable when non-null.
                unsafe { *out_len = 0 };
            }
            return ptr::null();
        };
        let (ptr_out, len) = match p.inner.samples() {
            Samples::Eight(v) => (v.as_ptr(), v.len()),
            Samples::Sixteen(v) => (v.as_ptr().cast::<u8>(), v.len().saturating_mul(2)),
        };
        if !out_len.is_null() {
            // SAFETY: caller guarantees `out_len` is writable when non-null.
            unsafe { *out_len = len };
        }
        ptr_out
    })
}

/// Returns the horizontal and vertical resolution (DPI) of `pixmap`.
///
/// # Safety
///
/// `pixmap`, `out_x_dpi`, and `out_y_dpi` must be valid or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_resolution(
    pixmap: *const RupdfPixmap,
    out_x_dpi: *mut f32,
    out_y_dpi: *mut f32,
) {
    let _ = ffi_catch((), || {
        // SAFETY: checked via `as_ref`.
        if let Some(p) = unsafe { pixmap.as_ref() } {
            let (rx, ry) = p.inner.resolution();
            if !out_x_dpi.is_null() {
                // SAFETY: checked non-null.
                unsafe { *out_x_dpi = rx };
            }
            if !out_y_dpi.is_null() {
                // SAFETY: checked non-null.
                unsafe { *out_y_dpi = ry };
            }
        }
    });
}

/// Fills the pixmap with white paper (`transparent == false`) or transparent zero pixels.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid mutable [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_clear(pixmap: *mut RupdfPixmap, transparent: bool) {
    let _ = ffi_catch((), || {
        // SAFETY: checked via `as_mut`.
        if let Some(p) = unsafe { pixmap.as_mut() } {
            p.inner.clear(if transparent {
                Background::Transparent
            } else {
                Background::Paper
            });
        }
    });
}

/// Inverts every color component of `pixmap` in place.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid mutable [`RupdfPixmap`] pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_invert(pixmap: *mut RupdfPixmap) {
    let _ = ffi_catch((), || {
        // SAFETY: checked via `as_mut`.
        if let Some(p) = unsafe { pixmap.as_mut() } {
            p.inner.invert();
        }
    });
}

/// Inverts luminance while preserving hues (ideal for dark mode).
///
/// # Safety
///
/// `pixmap` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_invert_luminance(
    pixmap: *mut RupdfPixmap,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pixmap, "pixmap")?;
            p.inner.invert_luminance()?;
            Ok(())
        })
    }
}

/// Applies gamma correction (`power > 0`) to `pixmap` in place.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a valid mutable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_gamma(pixmap: *mut RupdfPixmap, power: f32) {
    let _ = ffi_catch((), || {
        // SAFETY: checked via `as_mut`.
        if let Some(p) = unsafe { pixmap.as_mut() } {
            p.inner.gamma(power);
        }
    });
}

/// Maps black to `(black_r, black_g, black_b)` and white to `(white_r, white_g, white_b)`.
///
/// # Safety
///
/// `pixmap` must be a valid mutable pointer; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_tint(
    pixmap: *mut RupdfPixmap,
    black_r: u8,
    black_g: u8,
    black_b: u8,
    white_r: u8,
    white_g: u8,
    white_b: u8,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_mut(pixmap, "pixmap")?;
            p.inner.tint(
                ColorRgba8::rgb(black_r, black_g, black_b),
                ColorRgba8::rgb(white_r, white_g, white_b),
            )?;
            Ok(())
        })
    }
}

/// Converts `pixmap` into another [`RupdfColorSpace`], returning a new [`RupdfPixmap`].
///
/// # Safety
///
/// `pixmap` and `cs` must be valid pointers; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_convert(
    pixmap: *const RupdfPixmap,
    cs: *const RupdfColorSpace,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let cs = require_ref(cs, "cs")?;
            let converted = p.inner.convert(&cs.inner, ColorParams::default())?;
            Ok(RupdfPixmap { inner: converted })
        })
    }
}

/// Returns an opaque copy of `pixmap` composited over white paper.
///
/// # Safety
///
/// `pixmap` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_to_opaque(
    pixmap: *const RupdfPixmap,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let opaque = p.inner.to_opaque()?;
            Ok(RupdfPixmap { inner: opaque })
        })
    }
}

/// Returns a cropped copy of `pixmap` intersecting `area`.
///
/// # Safety
///
/// `pixmap` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_crop(
    pixmap: *const RupdfPixmap,
    area: RupdfIRect,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let cropped = p.inner.crop(IntRect::from(area))?;
            Ok(RupdfPixmap { inner: cropped })
        })
    }
}

/// Returns a downsampled copy shrunk by averaging `2^shift x 2^shift` pixel blocks.
///
/// # Safety
///
/// `pixmap` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_subsample(
    pixmap: *const RupdfPixmap,
    shift: u8,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let shrunk = p.inner.subsample(shift)?;
            Ok(RupdfPixmap { inner: shrunk })
        })
    }
}

/// Detects scan skew (up to 15 degrees) and returns a straightened copy of `pixmap`.
///
/// # Safety
///
/// `pixmap` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_deskew(
    pixmap: *const RupdfPixmap,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_ptr(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let straightened = deskew(&p.inner)?;
            Ok(RupdfPixmap {
                inner: straightened,
            })
        })
    }
}

/// Finds a photographed document quadrilateral inside `pixmap` and perspective-rectifies it into a
/// new [`RupdfPixmap`]. Returns `NULL` (with `*out_err == NULL`) when no document quadrilateral is
/// detected in the image.
///
/// # Safety
///
/// `pixmap` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_autowarp(
    pixmap: *const RupdfPixmap,
    out_err: *mut *mut RupdfError,
) -> *mut RupdfPixmap {
    crate::error::clear_last_error();
    if !out_err.is_null() {
        // SAFETY: caller guarantees `out_err` is valid when non-null.
        unsafe {
            *out_err = ptr::null_mut();
        }
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<Option<RupdfPixmap>, FfiError> {
            // SAFETY: caller guarantees `pixmap` is valid when non-null.
            let p = unsafe { require_ref(pixmap, "pixmap") }?;
            let warped = autowarp(&p.inner)?;
            Ok(warped.map(|inner| RupdfPixmap { inner }))
        },
    ));
    match result {
        Ok(Ok(Some(val))) => Box::into_raw(Box::new(val)),
        Ok(Ok(None)) => ptr::null_mut(),
        Ok(Err(err)) => {
            // SAFETY: `out_err` validated by caller contract.
            unsafe {
                let _ = crate::error::record_error(out_err, err);
            }
            ptr::null_mut()
        }
        Err(_) => {
            // SAFETY: `out_err` validated by caller contract.
            unsafe {
                let _ = crate::error::record_error(
                    out_err,
                    FfiError::new(RupdfErrorCode::Panic, "internal panic in autowarp"),
                );
            }
            ptr::null_mut()
        }
    }
}

/// Encodes `pixmap` as PNG bytes into `(out_data, out_len)`. Caller frees with
/// [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `pixmap`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_encode_png(
    pixmap: *const RupdfPixmap,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let image = pixmap_to_image_data(&p.inner, false)?;
            let png = encode::png(&image)?;
            let (raw, len) = bytes_into_raw(png);
            // SAFETY: checked non-null.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Encodes `pixmap` as JPEG bytes (`quality` in `1..=100`) into `(out_data, out_len)`.
/// Caller frees with [`crate::rupdf_bytes_free`].
///
/// # Safety
///
/// `pixmap`, `out_data`, and `out_len` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_encode_jpeg(
    pixmap: *const RupdfPixmap,
    quality: u8,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            if out_data.is_null() {
                return Err(FfiError::null_ptr("out_data"));
            }
            if out_len.is_null() {
                return Err(FfiError::null_ptr("out_len"));
            }
            let q = quality.clamp(1, 100);
            let image = pixmap_to_image_data(&p.inner, true)?;
            let jpg = encode::jpeg(&image, q)?;
            let (raw, len) = bytes_into_raw(jpg);
            // SAFETY: checked non-null.
            *out_data = raw;
            *out_len = len;
            Ok(())
        })
    }
}

/// Saves `pixmap` as a PNG file to `path`.
///
/// # Safety
///
/// `pixmap` and `path` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_save_png(
    pixmap: *const RupdfPixmap,
    path: *const c_char,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let path = cstr_to_str(path, "path")?;
            let image = pixmap_to_image_data(&p.inner, false)?;
            let png = encode::png(&image)?;
            fs::write(path, png)?;
            Ok(())
        })
    }
}

/// Saves `pixmap` as a JPEG file (`quality` in `1..=100`) to `path`.
///
/// # Safety
///
/// `pixmap` and `path` must be valid; `out_err` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_save_jpeg(
    pixmap: *const RupdfPixmap,
    path: *const c_char,
    quality: u8,
    out_err: *mut *mut RupdfError,
) -> RupdfErrorCode {
    // SAFETY: contracts validated below.
    unsafe {
        ffi_try_code(out_err, || {
            let p = require_ref(pixmap, "pixmap")?;
            let path = cstr_to_str(path, "path")?;
            let q = quality.clamp(1, 100);
            let image = pixmap_to_image_data(&p.inner, true)?;
            let jpg = encode::jpeg(&image, q)?;
            fs::write(path, jpg)?;
            Ok(())
        })
    }
}

/// Frees a [`RupdfPixmap`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `pixmap` must be `NULL` or a pointer returned by a `rupdf_*` function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_pixmap_free(pixmap: *mut RupdfPixmap) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(pixmap) };
}
