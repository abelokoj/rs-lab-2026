//! Error types and JNI exception translation policy for `rupdf-java`.

use std::any::Any;
use std::error::Error as StdError;
use std::fmt;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};

use jni::Env;
use jni::errors::{Error as JniError, ErrorPolicy};
use jni::jni_str;
use jni::strings::JNIString;
use rupdf::Error as RuPdfError;
use rupdf_barcode::BarcodeError;
use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::archive::ArchiveError;
use rupdf_core::options::OptionError;
use rupdf_core::xml::XmlError;
use rupdf_display::DeviceError;
use rupdf_font::FontError;
use rupdf_ocr::OcrError;
use rupdf_output::OutputError;
use rupdf_pdf::content::ContentError;
use rupdf_pdf::interactive::InteractiveError;
use rupdf_pdf::protect::ProtectError;
use rupdf_pdf::syntax::SyntaxError;
use rupdf_pdf::writer::WritePdfError;
use rupdf_reflow::html::{DomError, StoryError};
use rupdf_render::{PixmapError, RenderError};
use rupdf_stext::SearchError;

/// Error returned by native JNI binding operations before translation into a Java exception.
#[derive(Debug)]
pub enum JniBindingError {
    /// Progressive loading requires additional byte range `[start, end)` before continuing.
    TryLater {
        /// Inclusive byte offset where missing data starts.
        start: u64,
        /// Exclusive byte offset where missing data ends.
        end: u64,
    },
    /// Handle was zero, closed, or referenced an object of a different native type.
    InvalidHandle {
        /// Expected native object kind.
        expected: &'static str,
        /// Raw handle value passed from Java.
        handle: i64,
    },
    /// Caller passed an invalid argument from Java.
    InvalidArgument(String),
    /// Underlying `rupdf` facade error.
    RuPdf(RuPdfError),
    /// PDF syntax, edit, or writing error.
    Syntax(SyntaxError),
    /// PDF interactive annotation or form error.
    Interactive(InteractiveError),
    /// PDF signature, redaction, or protection error.
    Protect(ProtectError),
    /// PDF content-stream parsing or rewriting error.
    Content(ContentError),
    /// PDF builder or OCR layer writer error.
    WritePdf(WritePdfError),
    /// XML parsing error.
    Xml(XmlError),
    /// Rendering or raster device error.
    Render(RenderError),
    /// Pixmap allocation or pixel format error.
    Pixmap(PixmapError),
    /// Display device error.
    Device(DeviceError),
    /// Color space or conversion error.
    Color(ColorError),
    /// Font loading or shaping error.
    Font(FontError),
    /// Codec or image encoding/decoding error.
    Codec(CodecError),
    /// Archive container error.
    Archive(ArchiveError),
    /// HTML `Story` layout error.
    Story(StoryError),
    /// HTML `Story` DOM editing error.
    Dom(DomError),
    /// Text search error.
    Search(SearchError),
    /// Output writer error.
    Output(OutputError),
    /// Option parsing error.
    Option(OptionError),
    /// Barcode encoding or decoding error.
    Barcode(BarcodeError),
    /// OCR recognition error.
    Ocr(OcrError),
    /// JSON serialization error for structured DTO transfer.
    Json(serde_json::Error),
    /// Underlying `jni` crate error.
    Jni(JniError),
}

impl JniBindingError {
    /// Returns the Java exception class descriptor to throw for this error.
    #[must_use]
    pub const fn java_exception_class(&self) -> &'static str {
        match self {
            Self::TryLater { .. } => "org/rupdf/TryLaterException",
            _ => "org/rupdf/RuPdfException",
        }
    }

    /// Returns the missing byte range if this error is [`Self::TryLater`].
    #[must_use]
    pub const fn missing_range(&self) -> Option<Range<u64>> {
        match self {
            Self::TryLater { start, end } => Some(*start..*end),
            _ => None,
        }
    }
}

impl fmt::Display for JniBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TryLater { start, end } => {
                write!(f, "try later: bytes {start}..{end} are not yet available")
            }
            Self::InvalidHandle { expected, handle } => {
                write!(f, "invalid or closed {expected} handle ({handle})")
            }
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::RuPdf(err) => err.fmt(f),
            Self::Syntax(err) => err.fmt(f),
            Self::Interactive(err) => err.fmt(f),
            Self::Protect(err) => err.fmt(f),
            Self::Content(err) => err.fmt(f),
            Self::WritePdf(err) => err.fmt(f),
            Self::Xml(err) => err.fmt(f),
            Self::Render(err) => err.fmt(f),
            Self::Pixmap(err) => err.fmt(f),
            Self::Device(err) => err.fmt(f),
            Self::Color(err) => err.fmt(f),
            Self::Font(err) => err.fmt(f),
            Self::Codec(err) => err.fmt(f),
            Self::Archive(err) => err.fmt(f),
            Self::Story(err) => err.fmt(f),
            Self::Dom(err) => err.fmt(f),
            Self::Search(err) => err.fmt(f),
            Self::Output(err) => err.fmt(f),
            Self::Option(err) => err.fmt(f),
            Self::Barcode(err) => err.fmt(f),
            Self::Ocr(err) => err.fmt(f),
            Self::Json(err) => write!(f, "serialization error: {err}"),
            Self::Jni(err) => write!(f, "JNI error: {err}"),
        }
    }
}

impl StdError for JniBindingError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::RuPdf(err) => Some(err),
            Self::Syntax(err) => Some(err),
            Self::Interactive(err) => Some(err),
            Self::Protect(err) => Some(err),
            Self::Content(err) => Some(err),
            Self::WritePdf(err) => Some(err),
            Self::Xml(err) => Some(err),
            Self::Render(err) => Some(err),
            Self::Pixmap(err) => Some(err),
            Self::Device(err) => Some(err),
            Self::Color(err) => Some(err),
            Self::Font(err) => Some(err),
            Self::Codec(err) => Some(err),
            Self::Archive(err) => Some(err),
            Self::Story(err) => Some(err),
            Self::Dom(err) => Some(err),
            Self::Search(err) => Some(err),
            Self::Output(err) => Some(err),
            Self::Option(err) => Some(err),
            Self::Barcode(err) => Some(err),
            Self::Ocr(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Jni(err) => Some(err),
            Self::TryLater { .. } | Self::InvalidHandle { .. } | Self::InvalidArgument(_) => None,
        }
    }
}

impl From<RuPdfError> for JniBindingError {
    fn from(value: RuPdfError) -> Self {
        if let Some(range) = value.missing_data() {
            Self::TryLater {
                start: range.start,
                end: range.end,
            }
        } else {
            Self::RuPdf(value)
        }
    }
}

impl From<SyntaxError> for JniBindingError {
    fn from(value: SyntaxError) -> Self {
        match value {
            SyntaxError::MissingData { start, end } => Self::TryLater {
                start: start as u64,
                end: end as u64,
            },
            other => Self::Syntax(other),
        }
    }
}

impl From<InteractiveError> for JniBindingError {
    fn from(value: InteractiveError) -> Self {
        Self::Interactive(value)
    }
}

impl From<ProtectError> for JniBindingError {
    fn from(value: ProtectError) -> Self {
        Self::Protect(value)
    }
}

impl From<ContentError> for JniBindingError {
    fn from(value: ContentError) -> Self {
        Self::Content(value)
    }
}

impl From<WritePdfError> for JniBindingError {
    fn from(value: WritePdfError) -> Self {
        Self::WritePdf(value)
    }
}

impl From<XmlError> for JniBindingError {
    fn from(value: XmlError) -> Self {
        Self::Xml(value)
    }
}

impl From<RenderError> for JniBindingError {
    fn from(value: RenderError) -> Self {
        Self::Render(value)
    }
}

impl From<PixmapError> for JniBindingError {
    fn from(value: PixmapError) -> Self {
        Self::Pixmap(value)
    }
}

impl From<DeviceError> for JniBindingError {
    fn from(value: DeviceError) -> Self {
        Self::Device(value)
    }
}

impl From<ColorError> for JniBindingError {
    fn from(value: ColorError) -> Self {
        Self::Color(value)
    }
}

impl From<FontError> for JniBindingError {
    fn from(value: FontError) -> Self {
        Self::Font(value)
    }
}

impl From<CodecError> for JniBindingError {
    fn from(value: CodecError) -> Self {
        Self::Codec(value)
    }
}

impl From<ArchiveError> for JniBindingError {
    fn from(value: ArchiveError) -> Self {
        Self::Archive(value)
    }
}

impl From<StoryError> for JniBindingError {
    fn from(value: StoryError) -> Self {
        Self::Story(value)
    }
}

impl From<DomError> for JniBindingError {
    fn from(value: DomError) -> Self {
        Self::Dom(value)
    }
}

impl From<SearchError> for JniBindingError {
    fn from(value: SearchError) -> Self {
        Self::Search(value)
    }
}

impl From<OutputError> for JniBindingError {
    fn from(value: OutputError) -> Self {
        Self::Output(value)
    }
}

impl From<OptionError> for JniBindingError {
    fn from(value: OptionError) -> Self {
        Self::Option(value)
    }
}

impl From<BarcodeError> for JniBindingError {
    fn from(value: BarcodeError) -> Self {
        Self::Barcode(value)
    }
}

impl From<OcrError> for JniBindingError {
    fn from(value: OcrError) -> Self {
        Self::Ocr(value)
    }
}

impl From<serde_json::Error> for JniBindingError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<JniError> for JniBindingError {
    fn from(value: JniError) -> Self {
        Self::Jni(value)
    }
}

impl From<std::io::Error> for JniBindingError {
    fn from(value: std::io::Error) -> Self {
        Self::RuPdf(RuPdfError::Io(value))
    }
}

/// Convenience result alias for JNI binding helpers.
pub type BindingResult<T> = Result<T, JniBindingError>;

/// JNI [`ErrorPolicy`] that maps [`JniBindingError`] and Rust panics into
/// `org.rupdf.TryLaterException` or `org.rupdf.RuPdfException`, returning `T::default()`.
#[derive(Debug, Default)]
pub struct ThrowRuPdfException;

impl<T: Default> ErrorPolicy<T, JniBindingError> for ThrowRuPdfException {
    type Captures<'unowned_env_local: 'native_method, 'native_method> = ();

    fn on_error<'unowned_env_local: 'native_method, 'native_method>(
        env: &mut Env<'unowned_env_local>,
        _cap: &mut (),
        err: JniBindingError,
    ) -> jni::errors::Result<T> {
        if env.exception_check() {
            return Ok(T::default());
        }
        let message = JNIString::new(err.to_string());
        let throw_result = match err {
            JniBindingError::TryLater { .. } => {
                env.throw_new(jni_str!("org/rupdf/TryLaterException"), &message)
            }
            _ => env.throw_new(jni_str!("org/rupdf/RuPdfException"), &message),
        };
        if let Err(throw_err) = throw_result
            && !matches!(throw_err, JniError::JavaException)
            && !env.exception_check()
        {
            let _ = env.throw_new(jni_str!("java/lang/RuntimeException"), &message);
        }
        Ok(T::default())
    }

    fn on_panic<'unowned_env_local: 'native_method, 'native_method>(
        env: &mut Env<'unowned_env_local>,
        _cap: &mut (),
        payload: Box<dyn Any + Send + 'static>,
    ) -> jni::errors::Result<T> {
        if env.exception_check() {
            return Ok(T::default());
        }
        let text = format!("RuPDF native panic: {}", panic_payload_message(payload));
        let message = JNIString::new(text);
        if let Err(throw_err) = env.throw_new(jni_str!("org/rupdf/RuPdfException"), &message)
            && !matches!(throw_err, JniError::JavaException)
            && !env.exception_check()
        {
            let _ = env.throw_new(jni_str!("java/lang/RuntimeException"), &message);
        }
        Ok(T::default())
    }
}

fn panic_payload_message(payload: Box<dyn Any + Send + 'static>) -> String {
    match payload.downcast::<String>() {
        Ok(msg) => *msg,
        Err(other) => match other.downcast::<&'static str>() {
            Ok(msg) => (*msg).to_owned(),
            Err(unknown) => {
                let guard = AssertUnwindSafe(unknown);
                if let Err(drop_panic) = catch_unwind(|| drop(guard)) {
                    std::mem::forget(drop_panic);
                }
                "non-string panic payload".to_owned()
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_data_maps_to_try_later_exception() {
        let err = JniBindingError::from(SyntaxError::MissingData { start: 0, end: 512 });
        assert_eq!(err.java_exception_class(), "org/rupdf/TryLaterException");
        assert_eq!(err.missing_range(), Some(0..512));
    }

    #[test]
    fn regular_error_maps_to_rupdf_exception() {
        let err = JniBindingError::InvalidHandle {
            expected: "Document",
            handle: 42,
        };
        assert_eq!(err.java_exception_class(), "org/rupdf/RuPdfException");
        assert!(err.to_string().contains("Document"));
    }
}
