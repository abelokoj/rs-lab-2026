//! Error handling, thread-local diagnostics, C string helpers, and panic-safe FFI wrappers.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use rupdf_barcode::BarcodeError;
use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::archive::ArchiveError;
use rupdf_ocr::OcrError;
use rupdf_output::OutputError;
use rupdf_pdf::interactive::InteractiveError;
use rupdf_pdf::protect::ProtectError;
use rupdf_pdf::syntax::SyntaxError;
use rupdf_pdf::writer::WritePdfError;
use rupdf_reflow::html::StoryError;
use rupdf_render::PixmapError;

use crate::RupdfErrorCode;

/// Opaque error object returned via `rupdf_error** out_err`.
#[derive(Debug, Clone)]
pub struct RupdfError {
    pub(crate) code: RupdfErrorCode,
    pub(crate) message: CString,
}

impl RupdfError {
    pub(crate) fn new(code: RupdfErrorCode, message: impl AsRef<str>) -> Self {
        let sanitized = message.as_ref().replace('\0', " ");
        let cstr = CString::new(sanitized)
            .unwrap_or_else(|_| CString::new("error message unavailable").expect("static ascii"));
        Self {
            code,
            message: cstr,
        }
    }
}

/// Internal error passed across Rust FFI helpers before writing `out_err` and thread-local state.
#[derive(Debug, Clone)]
pub(crate) struct FfiError {
    pub(crate) code: RupdfErrorCode,
    pub(crate) message: String,
}

impl FfiError {
    pub(crate) fn new(code: RupdfErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn null_ptr(param: &str) -> Self {
        Self::new(
            RupdfErrorCode::NullPointer,
            format!("null pointer argument: {param}"),
        )
    }

    pub(crate) fn invalid_arg(message: impl Into<String>) -> Self {
        Self::new(RupdfErrorCode::InvalidArgument, message)
    }
}

impl From<rupdf::Error> for FfiError {
    fn from(err: rupdf::Error) -> Self {
        let code = match &err {
            rupdf::Error::Io(_) => RupdfErrorCode::Io,
            rupdf::Error::UnrecognizedFormat => RupdfErrorCode::UnrecognizedFormat,
            rupdf::Error::PasswordRequired => RupdfErrorCode::PasswordRequired,
            rupdf::Error::WrongPassword => RupdfErrorCode::WrongPassword,
            rupdf::Error::NotPdf => RupdfErrorCode::NotPdf,
            rupdf::Error::PageOutOfRange { .. } => RupdfErrorCode::PageOutOfRange,
            rupdf::Error::Cancelled => RupdfErrorCode::Cancelled,
            rupdf::Error::LimitExceeded(_) => RupdfErrorCode::LimitExceeded,
            rupdf::Error::MissingData(_) => RupdfErrorCode::MissingData,
            rupdf::Error::InvalidOption(_) | rupdf::Error::Option(_) => {
                RupdfErrorCode::InvalidArgument
            }
            rupdf::Error::Syntax(_) => RupdfErrorCode::Syntax,
            rupdf::Error::Render(_) | rupdf::Error::Pixmap(_) | rupdf::Error::Device(_) => {
                RupdfErrorCode::Render
            }
            rupdf::Error::Search(_) => RupdfErrorCode::Search,
            rupdf::Error::Output(_) | rupdf::Error::WritePdf(_) => RupdfErrorCode::Output,
            rupdf::Error::Interactive(_) => RupdfErrorCode::Interactive,
            rupdf::Error::Archive(_) => RupdfErrorCode::Archive,
            rupdf::Error::Color(_) => RupdfErrorCode::Color,
            _ => RupdfErrorCode::Other,
        };
        Self::new(code, err.to_string())
    }
}

impl From<SyntaxError> for FfiError {
    fn from(err: SyntaxError) -> Self {
        rupdf::Error::from(err).into()
    }
}

impl From<InteractiveError> for FfiError {
    fn from(err: InteractiveError) -> Self {
        Self::new(RupdfErrorCode::Interactive, err.to_string())
    }
}

impl From<ProtectError> for FfiError {
    fn from(err: ProtectError) -> Self {
        Self::new(RupdfErrorCode::Protect, err.to_string())
    }
}

impl From<StoryError> for FfiError {
    fn from(err: StoryError) -> Self {
        let code = match err {
            StoryError::Cancelled => RupdfErrorCode::Cancelled,
            StoryError::InvalidArea => RupdfErrorCode::InvalidArgument,
            _ => RupdfErrorCode::Story,
        };
        Self::new(code, err.to_string())
    }
}

impl From<BarcodeError> for FfiError {
    fn from(err: BarcodeError) -> Self {
        let code = match err {
            BarcodeError::Cancelled => RupdfErrorCode::Cancelled,
            BarcodeError::LimitExceeded(_) => RupdfErrorCode::LimitExceeded,
            _ => RupdfErrorCode::Barcode,
        };
        Self::new(code, err.to_string())
    }
}

impl From<OcrError> for FfiError {
    fn from(err: OcrError) -> Self {
        let code = match err {
            OcrError::Cancelled => RupdfErrorCode::Cancelled,
            OcrError::LimitExceeded(_) => RupdfErrorCode::LimitExceeded,
            _ => RupdfErrorCode::Ocr,
        };
        Self::new(code, err.to_string())
    }
}

impl From<PixmapError> for FfiError {
    fn from(err: PixmapError) -> Self {
        let code = match err {
            PixmapError::LimitExceeded => RupdfErrorCode::LimitExceeded,
            _ => RupdfErrorCode::Render,
        };
        Self::new(code, err.to_string())
    }
}

impl From<ColorError> for FfiError {
    fn from(err: ColorError) -> Self {
        Self::new(RupdfErrorCode::Color, err.to_string())
    }
}

impl From<CodecError> for FfiError {
    fn from(err: CodecError) -> Self {
        Self::new(RupdfErrorCode::Render, err.to_string())
    }
}

impl From<ArchiveError> for FfiError {
    fn from(err: ArchiveError) -> Self {
        Self::new(RupdfErrorCode::Archive, err.to_string())
    }
}

impl From<OutputError> for FfiError {
    fn from(err: OutputError) -> Self {
        rupdf::Error::from(err).into()
    }
}

impl From<WritePdfError> for FfiError {
    fn from(err: WritePdfError) -> Self {
        Self::new(RupdfErrorCode::Output, err.to_string())
    }
}

impl From<std::io::Error> for FfiError {
    fn from(err: std::io::Error) -> Self {
        Self::new(RupdfErrorCode::Io, err.to_string())
    }
}

thread_local! {
    static LAST_ERROR: RefCell<Option<RupdfError>> = const { RefCell::new(None) };
}

static EMPTY_CSTR: &[u8] = b"\0";

pub(crate) fn clear_last_error() {
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

/// Records `err` into thread-local state and optionally writes a heap-allocated `RupdfError` to
/// `out_err`.
///
/// # Safety
///
/// `out_err` must be `NULL` or a valid writable pointer to `*mut RupdfError`.
pub(crate) unsafe fn record_error(out_err: *mut *mut RupdfError, err: FfiError) -> RupdfErrorCode {
    let code = err.code;
    let obj = RupdfError::new(code, err.message);
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = Some(obj.clone());
    });
    if !out_err.is_null() {
        // SAFETY: caller guarantees `out_err` is valid when non-null.
        unsafe {
            *out_err = Box::into_raw(Box::new(obj));
        }
    }
    code
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("internal panic: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("internal panic: {s}")
    } else {
        "internal panic across FFI boundary".to_owned()
    }
}

/// Runs a fallible closure returning `T` behind `catch_unwind`, writing errors to `out_err` and
/// returning `RupdfErrorCode::Ok` on success.
///
/// # Safety
///
/// `out_err` must be `NULL` or a valid writable pointer.
pub(crate) unsafe fn ffi_try_code<F>(out_err: *mut *mut RupdfError, f: F) -> RupdfErrorCode
where
    F: FnOnce() -> Result<(), FfiError>,
{
    clear_last_error();
    if !out_err.is_null() {
        // SAFETY: caller guarantees `out_err` is valid when non-null.
        unsafe {
            *out_err = ptr::null_mut();
        }
    }
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => RupdfErrorCode::Ok,
        // SAFETY: `out_err` validated by caller contract.
        Ok(Err(err)) => unsafe { record_error(out_err, err) },
        Err(payload) => {
            // SAFETY: `out_err` validated by caller contract.
            unsafe {
                record_error(
                    out_err,
                    FfiError::new(RupdfErrorCode::Panic, panic_payload_to_string(payload)),
                )
            }
        }
    }
}

/// Runs a fallible closure returning a heap-allocated `T` behind `catch_unwind`, returning a raw
/// pointer on success or `NULL` on error/panic.
///
/// # Safety
///
/// `out_err` must be `NULL` or a valid writable pointer.
pub(crate) unsafe fn ffi_try_ptr<T, F>(out_err: *mut *mut RupdfError, f: F) -> *mut T
where
    F: FnOnce() -> Result<T, FfiError>,
{
    clear_last_error();
    if !out_err.is_null() {
        // SAFETY: caller guarantees `out_err` is valid when non-null.
        unsafe {
            *out_err = ptr::null_mut();
        }
    }
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(val)) => Box::into_raw(Box::new(val)),
        Ok(Err(err)) => {
            // SAFETY: `out_err` validated by caller contract.
            unsafe {
                let _ = record_error(out_err, err);
            }
            ptr::null_mut()
        }
        Err(payload) => {
            // SAFETY: `out_err` validated by caller contract.
            unsafe {
                let _ = record_error(
                    out_err,
                    FfiError::new(RupdfErrorCode::Panic, panic_payload_to_string(payload)),
                );
            }
            ptr::null_mut()
        }
    }
}

/// Runs a fallible closure returning a newly allocated C string (`*mut c_char`), or `NULL` on
/// error/panic.
///
/// # Safety
///
/// `out_err` must be `NULL` or a valid writable pointer.
pub(crate) unsafe fn ffi_try_string<F>(out_err: *mut *mut RupdfError, f: F) -> *mut c_char
where
    F: FnOnce() -> Result<Option<String>, FfiError>,
{
    clear_last_error();
    if !out_err.is_null() {
        // SAFETY: caller guarantees `out_err` is valid when non-null.
        unsafe {
            *out_err = ptr::null_mut();
        }
    }
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(Some(text))) => string_to_c(text),
        Ok(Ok(None)) => ptr::null_mut(),
        Ok(Err(err)) => {
            // SAFETY: `out_err` validated by caller contract.
            unsafe {
                let _ = record_error(out_err, err);
            }
            ptr::null_mut()
        }
        Err(payload) => {
            // SAFETY: `out_err` validated by caller contract.
            unsafe {
                let _ = record_error(
                    out_err,
                    FfiError::new(RupdfErrorCode::Panic, panic_payload_to_string(payload)),
                );
            }
            ptr::null_mut()
        }
    }
}

/// Runs a closure returning a value `T` with fallback `default` if a panic occurs.
pub(crate) fn ffi_catch<T, F>(default: T, f: F) -> T
where
    F: FnOnce() -> T,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(payload) => {
            let err = FfiError::new(RupdfErrorCode::Panic, panic_payload_to_string(payload));
            LAST_ERROR.with(|slot| {
                *slot.borrow_mut() = Some(RupdfError::new(err.code, err.message));
            });
            default
        }
    }
}

/// Converts a required NUL-terminated UTF-8 C string pointer into `&str`.
///
/// # Safety
///
/// When non-null, `ptr` must point to a valid NUL-terminated string readable for the lifetime `'a`.
pub(crate) unsafe fn cstr_to_str<'a>(ptr: *const c_char, param: &str) -> Result<&'a str, FfiError> {
    if ptr.is_null() {
        return Err(FfiError::null_ptr(param));
    }
    // SAFETY: caller guarantees `ptr` points to a valid NUL-terminated C string.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| FfiError::invalid_arg(format!("invalid UTF-8 in {param}")))
}

/// Converts an optional NUL-terminated UTF-8 C string pointer into `Option<&str>`.
///
/// # Safety
///
/// When non-null, `ptr` must point to a valid NUL-terminated string readable for the lifetime `'a`.
pub(crate) unsafe fn opt_cstr_to_str<'a>(
    ptr: *const c_char,
    param: &str,
) -> Result<Option<&'a str>, FfiError> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: caller guarantees `ptr` points to a valid NUL-terminated C string.
    unsafe { cstr_to_str(ptr, param).map(Some) }
}

/// Converts a Rust `String` into a heap-allocated NUL-terminated UTF-8 C string.
/// Embedded NUL bytes are replaced with spaces so conversion never fails.
pub(crate) fn string_to_c(s: String) -> *mut c_char {
    let clean = if s.contains('\0') {
        s.replace('\0', " ")
    } else {
        s
    };
    match CString::new(clean) {
        Ok(c) => c.into_raw(),
        Err(_) => ptr::null_mut(),
    }
}

/// Converts a const pointer into a shared reference, returning `NullPointer` when `NULL`.
///
/// # Safety
///
/// When non-null, `ptr` must point to a valid, initialized `T` alive for lifetime `'a`.
pub(crate) unsafe fn require_ref<'a, T>(ptr: *const T, param: &str) -> Result<&'a T, FfiError> {
    if ptr.is_null() {
        return Err(FfiError::null_ptr(param));
    }
    // SAFETY: caller guarantees `ptr` is valid and properly aligned when non-null.
    Ok(unsafe { &*ptr })
}

/// Converts a mut pointer into a unique reference, returning `NullPointer` when `NULL`.
///
/// # Safety
///
/// When non-null, `ptr` must point to a valid, exclusively owned `T` alive for lifetime `'a`.
pub(crate) unsafe fn require_mut<'a, T>(ptr: *mut T, param: &str) -> Result<&'a mut T, FfiError> {
    if ptr.is_null() {
        return Err(FfiError::null_ptr(param));
    }
    // SAFETY: caller guarantees `ptr` is valid, aligned, and uniquely owned when non-null.
    Ok(unsafe { &mut *ptr })
}

/// Frees an opaque boxed handle previously created via `Box::into_raw`.
///
/// # Safety
///
/// `ptr` must be `NULL` or a pointer returned by `Box::into_raw` of the matching type.
pub(crate) unsafe fn free_box<T>(ptr: *mut T) {
    if ptr.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `ptr` was allocated with `Box::into_raw` by this library.
        unsafe {
            let _ = Box::from_raw(ptr);
        }
    }));
}

// =========================================================================
// Public C ABI for `rupdf_error` and thread-local error inspection
// =========================================================================

/// Returns the error code of `err`, or `RUPDF_ERR_OK` if `err` is `NULL`.
///
/// # Safety
///
/// `err` must be `NULL` or a valid pointer returned by a `rupdf_*` API.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_error_get_code(err: *const RupdfError) -> RupdfErrorCode {
    ffi_catch(RupdfErrorCode::Panic, || {
        if err.is_null() {
            RupdfErrorCode::Ok
        } else {
            // SAFETY: caller guarantees `err` is valid when non-null.
            unsafe { (*err).code }
        }
    })
}

/// Returns a borrowed UTF-8 error message pointer valid until `rupdf_error_free(err)`.
///
/// # Safety
///
/// `err` must be `NULL` or a valid pointer returned by a `rupdf_*` API.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_error_message(err: *const RupdfError) -> *const c_char {
    ffi_catch(EMPTY_CSTR.as_ptr().cast::<c_char>(), || {
        if err.is_null() {
            EMPTY_CSTR.as_ptr().cast::<c_char>()
        } else {
            // SAFETY: caller guarantees `err` is valid when non-null.
            unsafe { (*err).message.as_ptr() }
        }
    })
}

/// Frees a [`RupdfError`] handle. Passing `NULL` is a safe no-op.
///
/// # Safety
///
/// `err` must be `NULL` or a pointer written to `out_err` by this library.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rupdf_error_free(err: *mut RupdfError) {
    // SAFETY: delegated to `free_box`.
    unsafe { free_box(err) };
}

/// Returns the error code of the most recent failed call on the current thread.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_last_error_code() -> RupdfErrorCode {
    ffi_catch(RupdfErrorCode::Panic, || {
        LAST_ERROR.with(|slot| {
            slot.borrow()
                .as_ref()
                .map_or(RupdfErrorCode::Ok, |e| e.code)
        })
    })
}

/// Returns a borrowed UTF-8 error message from the most recent failed call on the current thread.
///
/// The returned pointer remains valid until the next `rupdf_*` call on the same thread.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_last_error_message() -> *const c_char {
    ffi_catch(EMPTY_CSTR.as_ptr().cast::<c_char>(), || {
        LAST_ERROR.with(|slot| {
            slot.borrow()
                .as_ref()
                .map_or(EMPTY_CSTR.as_ptr().cast::<c_char>(), |e| e.message.as_ptr())
        })
    })
}

/// Clears the current thread's last-error slot.
#[unsafe(no_mangle)]
pub extern "C" fn rupdf_clear_error() {
    let _ = ffi_catch((), clear_last_error);
}
