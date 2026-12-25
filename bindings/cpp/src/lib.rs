//! C11 ABI (`rupdf_c`) backing the C, C++20, and C# (.NET) bindings for `RuPDF`.
//!
//! All heap objects cross the FFI boundary as opaque pointers allocated and freed exclusively on
//! the Rust side. Every `extern "C"` entry point validates pointer arguments, wraps its body in
//! [`std::panic::catch_unwind`], and surfaces errors both via an optional `rupdf_error**` out
//! parameter and thread-local error state.

mod context;
mod document;
mod error;
mod extras;
mod pdf;
mod pixmap;
mod story;
mod text;
mod writer;

#[cfg(test)]
mod tests;

use std::ffi::{CString, c_char};
use std::ptr;

use rupdf_core::{DocumentFormat, IntRect, Matrix, Point, Quad, Rect};
use rupdf_display::Layout;

pub use context::*;
pub use document::*;
pub use error::*;
pub use extras::*;
pub use pdf::*;
pub use pixmap::*;
pub use story::*;
pub use text::*;
pub use writer::*;

/// ABI major version constant exported by [`rupdf_abi_version`].
pub const RUPDF_ABI_VERSION: u32 = 1;

/// Static NUL-terminated library version string.
const VERSION_CSTR: &[u8] = b"0.1.0\0";

/// Numeric error codes returned by C API functions and stored inside [`RupdfError`].
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RupdfErrorCode {
    /// Operation completed without error.
    Ok = 0,
    /// A required pointer argument was `NULL`.
    NullPointer = 1,
    /// An argument value, enum discriminant, or UTF-8 string was invalid.
    InvalidArgument = 2,
    /// Filesystem or stream I/O failure.
    Io = 3,
    /// Input bytes and hint did not match any supported document format.
    UnrecognizedFormat = 4,
    /// Document is encrypted and requires a password.
    PasswordRequired = 5,
    /// Supplied password was rejected.
    WrongPassword = 6,
    /// A PDF-only operation was invoked on a non-PDF document.
    NotPdf = 7,
    /// Requested 0-based page index is out of bounds.
    PageOutOfRange = 8,
    /// Operation was cancelled via [`RupdfCancelToken`].
    Cancelled = 9,
    /// A configured memory, stream, bitmap, or nesting limit was exceeded.
    LimitExceeded = 10,
    /// Progressive loading requires additional byte ranges.
    MissingData = 11,
    /// PDF syntax, xref, or serialization failure.
    Syntax = 12,
    /// Rasterization or pixmap failure.
    Render = 13,
    /// Search pattern or regular expression failure.
    Search = 14,
    /// Document writer or output format failure.
    Output = 15,
    /// PDF annotation or interactive form error.
    Interactive = 16,
    /// HTML/CSS Story layout error.
    Story = 17,
    /// Barcode encoding or decoding error.
    Barcode = 18,
    /// OCR recognition or model loading error.
    Ocr = 19,
    /// Archive extraction or lookup error.
    Archive = 20,
    /// Color space or ICC conversion error.
    Color = 21,
    /// PDF protection, signature, or redaction error.
    Protect = 22,
    /// An unexpected Rust panic was caught at the FFI boundary.
    Panic = 99,
    /// Any other error.
    Other = 100,
}

/// Supported document formats exposed across the C ABI.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RupdfFormat {
    /// Unrecognized or unspecified format.
    Unknown = 0,
    /// Portable Document Format (PDF 1.0–2.0).
    Pdf = 1,
    /// Electronic Publication (EPUB 2/3).
    Epub = 2,
    /// Scalable Vector Graphics (SVG).
    Svg = 3,
    /// HTML document.
    Html = 4,
    /// XHTML document.
    Xhtml = 5,
    /// XPS / OpenXPS fixed-layout document.
    Xps = 6,
    /// Comic book archive (CBZ, CBT, CBR, CB7).
    Cbz = 7,
    /// Single or multi-frame raster image.
    Image = 8,
    /// FictionBook 2 e-book.
    Fb2 = 9,
    /// Markdown document.
    Markdown = 10,
    /// Mobipocket / Kindle e-book (MOBI, AZW, AZW3).
    Mobi = 11,
    /// Plain UTF-8 text document.
    Text = 12,
    /// Microsoft Word DOCX.
    Docx = 13,
    /// Microsoft Excel XLSX.
    Xlsx = 14,
    /// Microsoft PowerPoint PPTX.
    Pptx = 15,
    /// Hancom Office HWPX.
    Hwpx = 16,
    /// OpenDocument Text ODT.
    Odt = 17,
    /// OpenDocument Spreadsheet ODS.
    Ods = 18,
    /// OpenDocument Presentation ODP.
    Odp = 19,
    /// Gzip wrapper around another document.
    Gzip = 20,
}

impl From<DocumentFormat> for RupdfFormat {
    fn from(fmt: DocumentFormat) -> Self {
        match fmt {
            DocumentFormat::Pdf => Self::Pdf,
            DocumentFormat::Epub => Self::Epub,
            DocumentFormat::Svg => Self::Svg,
            DocumentFormat::Html => Self::Html,
            DocumentFormat::Xhtml => Self::Xhtml,
            DocumentFormat::Xps => Self::Xps,
            DocumentFormat::Cbz => Self::Cbz,
            DocumentFormat::Image => Self::Image,
            DocumentFormat::Fb2 => Self::Fb2,
            DocumentFormat::Markdown => Self::Markdown,
            DocumentFormat::Mobi => Self::Mobi,
            DocumentFormat::Text => Self::Text,
            DocumentFormat::Docx => Self::Docx,
            DocumentFormat::Xlsx => Self::Xlsx,
            DocumentFormat::Pptx => Self::Pptx,
            DocumentFormat::Hwpx => Self::Hwpx,
            DocumentFormat::Odt => Self::Odt,
            DocumentFormat::Ods => Self::Ods,
            DocumentFormat::Odp => Self::Odp,
            DocumentFormat::Gzip => Self::Gzip,
            _ => Self::Unknown,
        }
    }
}

impl TryFrom<RupdfFormat> for DocumentFormat {
    type Error = &'static str;

    fn try_from(fmt: RupdfFormat) -> Result<Self, Self::Error> {
        match fmt {
            RupdfFormat::Pdf => Ok(Self::Pdf),
            RupdfFormat::Epub => Ok(Self::Epub),
            RupdfFormat::Svg => Ok(Self::Svg),
            RupdfFormat::Html => Ok(Self::Html),
            RupdfFormat::Xhtml => Ok(Self::Xhtml),
            RupdfFormat::Xps => Ok(Self::Xps),
            RupdfFormat::Cbz => Ok(Self::Cbz),
            RupdfFormat::Image => Ok(Self::Image),
            RupdfFormat::Fb2 => Ok(Self::Fb2),
            RupdfFormat::Markdown => Ok(Self::Markdown),
            RupdfFormat::Mobi => Ok(Self::Mobi),
            RupdfFormat::Text => Ok(Self::Text),
            RupdfFormat::Docx => Ok(Self::Docx),
            RupdfFormat::Xlsx => Ok(Self::Xlsx),
            RupdfFormat::Pptx => Ok(Self::Pptx),
            RupdfFormat::Hwpx => Ok(Self::Hwpx),
            RupdfFormat::Odt => Ok(Self::Odt),
            RupdfFormat::Ods => Ok(Self::Ods),
            RupdfFormat::Odp => Ok(Self::Odp),
            RupdfFormat::Gzip => Ok(Self::Gzip),
            RupdfFormat::Unknown => Err("unknown document format"),
        }
    }
}

/// 2D point in page points or pixel coordinates.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RupdfPoint {
    /// Horizontal coordinate.
    pub x: f32,
    /// Vertical coordinate.
    pub y: f32,
}

impl From<Point> for RupdfPoint {
    fn from(p: Point) -> Self {
        Self { x: p.x, y: p.y }
    }
}

impl From<RupdfPoint> for Point {
    fn from(p: RupdfPoint) -> Self {
        Self::new(p.x, p.y)
    }
}

/// Axis-aligned floating-point bounding rectangle (`[x0, x1) x [y0, y1)`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RupdfRect {
    /// Minimum x coordinate.
    pub x0: f32,
    /// Minimum y coordinate.
    pub y0: f32,
    /// Maximum x coordinate.
    pub x1: f32,
    /// Maximum y coordinate.
    pub y1: f32,
}

impl From<Rect> for RupdfRect {
    fn from(r: Rect) -> Self {
        Self {
            x0: r.x0,
            y0: r.y0,
            x1: r.x1,
            y1: r.y1,
        }
    }
}

impl From<RupdfRect> for Rect {
    fn from(r: RupdfRect) -> Self {
        Self::new(r.x0, r.y0, r.x1, r.y1)
    }
}

/// Integer pixel bounding rectangle (`[x0, x1) x [y0, y1)`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RupdfIRect {
    /// First column.
    pub x0: i32,
    /// First row.
    pub y0: i32,
    /// One past the last column.
    pub x1: i32,
    /// One past the last row.
    pub y1: i32,
}

impl From<IntRect> for RupdfIRect {
    fn from(r: IntRect) -> Self {
        Self {
            x0: r.x0,
            y0: r.y0,
            x1: r.x1,
            y1: r.y1,
        }
    }
}

impl From<RupdfIRect> for IntRect {
    fn from(r: RupdfIRect) -> Self {
        Self::new(r.x0, r.y0, r.x1, r.y1)
    }
}

/// Oriented four-corner quadrilateral in page space.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RupdfQuad {
    /// Upper-left corner.
    pub ul: RupdfPoint,
    /// Upper-right corner.
    pub ur: RupdfPoint,
    /// Lower-left corner.
    pub ll: RupdfPoint,
    /// Lower-right corner.
    pub lr: RupdfPoint,
}

impl From<Quad> for RupdfQuad {
    fn from(q: Quad) -> Self {
        Self {
            ul: q.ul.into(),
            ur: q.ur.into(),
            ll: q.ll.into(),
            lr: q.lr.into(),
        }
    }
}

impl From<RupdfQuad> for Quad {
    fn from(q: RupdfQuad) -> Self {
        Self {
            ul: q.ul.into(),
            ur: q.ur.into(),
            ll: q.ll.into(),
            lr: q.lr.into(),
        }
    }
}

/// 2D affine matrix `[a b 0; c d 0; e f 1]` in PDF row-vector convention.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RupdfMatrix {
    /// Horizontal scale component.
    pub a: f32,
    /// Vertical shear component.
    pub b: f32,
    /// Horizontal shear component.
    pub c: f32,
    /// Vertical scale component.
    pub d: f32,
    /// Horizontal translation component.
    pub e: f32,
    /// Vertical translation component.
    pub f: f32,
}

impl Default for RupdfMatrix {
    fn default() -> Self {
        Matrix::IDENTITY.into()
    }
}

impl From<Matrix> for RupdfMatrix {
    fn from(m: Matrix) -> Self {
        Self {
            a: m.a,
            b: m.b,
            c: m.c,
            d: m.d,
            e: m.e,
            f: m.f,
        }
    }
}

impl From<RupdfMatrix> for Matrix {
    fn from(m: RupdfMatrix) -> Self {
        Self::new(m.a, m.b, m.c, m.d, m.e, m.f)
    }
}

/// Pagination parameters for reflowable documents (HTML, EPUB, MOBI, Markdown, Office).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RupdfLayout {
    /// Page width in points.
    pub width: f32,
    /// Page height in points (`0.0` for continuous height per chapter).
    pub height: f32,
    /// Default font size in points.
    pub font_size: f32,
    /// Optional user CSS stylesheet (UTF-8 NUL-terminated, may be `NULL`).
    pub user_css: *const c_char,
    /// Whether embedded document stylesheets are enabled.
    pub document_css: bool,
}

impl Default for RupdfLayout {
    fn default() -> Self {
        let def = Layout::default();
        Self {
            width: def.width,
            height: def.height,
            font_size: def.font_size,
            user_css: ptr::null(),
            document_css: def.document_css,
        }
    }
}

/// Options for opening a document.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RupdfOpenOptions {
    /// Optional password for encrypted PDFs (`NULL` opens encrypted PDFs in locked state).
    pub password: *const c_char,
    /// Initial layout for reflowable documents.
    pub layout: RupdfLayout,
    /// Maximum bitmap memory limit in bytes (`0` uses context/default limit).
    pub max_bitmap_bytes: usize,
    /// Maximum decoded stream limit in bytes (`0` uses context/default limit).
    pub max_decoded_stream_bytes: usize,
    /// Optional cooperative cancellation token (`NULL` creates a fresh token).
    pub cancel: *const RupdfCancelToken,
    /// Optional external resource archive for standalone HTML/SVG (`NULL` for none).
    pub resources: *const RupdfArchive,
}

impl Default for RupdfOpenOptions {
    fn default() -> Self {
        Self {
            password: ptr::null(),
            layout: RupdfLayout::default(),
            max_bitmap_bytes: 0,
            max_decoded_stream_bytes: 0,
            cancel: ptr::null(),
            resources: ptr::null(),
        }
    }
}

/// High-level page rasterization settings.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RupdfRenderConfig {
    /// Target DPI (`72.0` = 1:1 points to pixels).
    pub dpi: f32,
    /// Clockwise rotation in degrees (ignored when `has_transform` is `true`).
    pub rotation: f32,
    /// Whether `transform` overrides `dpi` and `rotation`.
    pub has_transform: bool,
    /// Explicit affine matrix mapping page space to pixel space.
    pub transform: RupdfMatrix,
    /// Whether rendering is clipped to `area`.
    pub has_area: bool,
    /// Pixel sub-rectangle when `has_area` is `true`.
    pub area: RupdfIRect,
    /// Optional target color space (`NULL` selects device sRGB).
    pub color_space: *const RupdfColorSpace,
    /// Include premultiplied alpha channel when `true`.
    pub alpha: bool,
    /// Use transparent backdrop when `true` (and `alpha` is `true`); otherwise opaque paper.
    pub transparent_background: bool,
    /// Render 16-bit samples instead of 8-bit samples when `true`.
    pub depth_16: bool,
    /// Anti-aliasing level: `0` = off, `1` = full (default).
    pub anti_aliasing: i32,
    /// Page parts: `0` = all, `1` = contents only, `2` = annotations only.
    pub parts: i32,
    /// Usage mode: `0` = view, `1` = print, `2` = export.
    pub usage: i32,
    /// Optional cancellation token (`NULL` inherits the document's token).
    pub cancel: *const RupdfCancelToken,
}

impl Default for RupdfRenderConfig {
    fn default() -> Self {
        Self {
            dpi: 72.0,
            rotation: 0.0,
            has_transform: false,
            transform: RupdfMatrix::default(),
            has_area: false,
            area: RupdfIRect::default(),
            color_space: ptr::null(),
            alpha: false,
            transparent_background: false,
            depth_16: false,
            anti_aliasing: 1,
            parts: 0,
            usage: 0,
            cancel: ptr::null(),
        }
    }
}

/// Result of placing HTML content into an area via [`rupdf_story_place`].
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RupdfPlacement {
    /// Target area (possibly adjusted when fitting).
    pub area: RupdfRect,
    /// Filled content sub-rectangle inside `area`.
    pub filled: RupdfRect,
    /// Content scale factor (`1.0` unless fitted by scale).
    pub scale: f32,
    /// `true` when remaining content still awaits subsequent areas.
    pub more: bool,
}

/// Returns the NUL-terminated library version string (static lifetime; do not free).
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_version() -> *const c_char {
    VERSION_CSTR.as_ptr().cast::<c_char>()
}

/// Returns the C ABI major version number.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_abi_version() -> u32 {
    RUPDF_ABI_VERSION
}

/// Returns default reflow layout settings.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_layout_default() -> RupdfLayout {
    RupdfLayout::default()
}

/// Returns default document open options.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_open_options_default() -> RupdfOpenOptions {
    RupdfOpenOptions::default()
}

/// Returns default page render settings (`72.0` DPI, opaque 8-bit sRGB on white paper).
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_render_config_default() -> RupdfRenderConfig {
    RupdfRenderConfig::default()
}

/// Returns the identity affine transformation matrix.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_matrix_identity() -> RupdfMatrix {
    Matrix::IDENTITY.into()
}

/// Concatenates two affine matrices (`a` followed by `b`).
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_matrix_concat(a: RupdfMatrix, b: RupdfMatrix) -> RupdfMatrix {
    Matrix::from(a).concat(Matrix::from(b)).into()
}

/// Inverts an affine matrix. Returns `false` if singular.
///
/// # Safety
///
/// `out` must be a valid writable pointer to [`RupdfMatrix`] or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_matrix_invert(m: RupdfMatrix, out: *mut RupdfMatrix) -> bool {
    if out.is_null() {
        return false;
    }
    match Matrix::from(m).invert() {
        Some(inv) => {
            // SAFETY: caller guarantees `out` is a valid non-null writable pointer.
            unsafe {
                *out = inv.into();
            }
            true
        }
        None => false,
    }
}

/// Transforms a point by an affine matrix.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_matrix_transform_point(m: RupdfMatrix, p: RupdfPoint) -> RupdfPoint {
    Matrix::from(m).transform_point(Point::from(p)).into()
}

/// Transforms a rectangle by an affine matrix, returning its axis-aligned bounding box.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_matrix_transform_rect(m: RupdfMatrix, r: RupdfRect) -> RupdfRect {
    Matrix::from(m).transform_rect(Rect::from(r)).into()
}

/// Frees a UTF-8 string previously returned by any `rupdf_*` function.
///
/// Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `ptr` must either be `NULL` or a pointer returned by a `rupdf_*` string-returning API that has
/// not yet been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_string_free(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: `ptr` was allocated via `CString::into_raw` by this library.
    unsafe {
        let _ = CString::from_raw(ptr);
    }
}

/// Frees a byte buffer previously returned by a `rupdf_*` API via `(out_data, out_len)`.
///
/// Passing `NULL` or `len == 0` is a safe no-op.
///
/// # Safety
///
/// `(ptr, len)` must match the exact pointer and length returned by a `rupdf_*` function and must
/// not have been freed previously.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_bytes_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    // SAFETY: `(ptr, len)` was allocated via `into_boxed_slice` + `Box::into_raw` in `bytes_into_raw`.
    unsafe {
        let slice = ptr::slice_from_raw_parts_mut(ptr, len);
        let _ = Box::from_raw(slice);
    }
}

/// Allocates an exact-sized byte slice owned by the caller until [`rupdf_bytes_free`].
pub(crate) fn bytes_into_raw(bytes: Vec<u8>) -> (*mut u8, usize) {
    if bytes.is_empty() {
        return (ptr::null_mut(), 0);
    }
    let boxed: Box<[u8]> = bytes.into_boxed_slice();
    let len = boxed.len();
    let raw = Box::into_raw(boxed).cast::<u8>();
    (raw, len)
}
