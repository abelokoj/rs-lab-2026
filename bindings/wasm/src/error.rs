//! Error types for `rupdf-wasm` and conversion to JavaScript `Error` objects.

#![forbid(unsafe_code)]

use std::error::Error as StdError;
use std::ops::Range;
use std::{fmt, io};

use rupdf::Error as RuPdfError;
use rupdf_barcode::BarcodeError;
use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::archive::ArchiveError;
use rupdf_core::options::OptionError;
use rupdf_display::DeviceError;
use rupdf_font::FontError;
use rupdf_ocr::OcrError;
use rupdf_output::OutputError;
use rupdf_pdf::interactive::InteractiveError;
use rupdf_pdf::protect::ProtectError;
use rupdf_pdf::syntax::SyntaxError;
use rupdf_pdf::writer::WritePdfError;
use rupdf_reflow::html::{DomError, StoryError};
use rupdf_render::{PixmapError, RenderError};
use rupdf_stext::SearchError;

/// Unified error type returned by all pure-Rust inner methods in `rupdf-wasm`.
#[derive(Debug)]
pub enum WasmError {
    /// Progressive loading requires bytes in `[start, end)` before retrying.
    TryLater {
        /// Inclusive start byte offset.
        start: u64,
        /// Exclusive end byte offset.
        end: u64,
    },
    /// Invalid caller argument or closed resource state.
    InvalidArgument(String),
    /// Facade error from `rupdf`.
    RuPdf(RuPdfError),
    /// PDF syntax, editing, or writing error.
    Syntax(SyntaxError),
    /// PDF interactive annotation or form error.
    Interactive(InteractiveError),
    /// PDF protection, signature, redaction, or XFDF error.
    Protect(ProtectError),
    /// PDF programmatic builder or OCR writer error.
    WritePdf(WritePdfError),
    /// Rendering error.
    Render(RenderError),
    /// Pixmap creation or format conversion error.
    Pixmap(PixmapError),
    /// Display device error.
    Device(DeviceError),
    /// Color space or profile error.
    Color(ColorError),
    /// Font loading error.
    Font(FontError),
    /// Image or compression codec error.
    Codec(CodecError),
    /// Archive container error.
    Archive(ArchiveError),
    /// HTML story layout error.
    Story(StoryError),
    /// HTML story DOM error.
    Dom(DomError),
    /// Text search error.
    Search(SearchError),
    /// Document writer error.
    Output(OutputError),
    /// Writer/text option parsing error.
    Option(OptionError),
    /// Barcode encode/decode error.
    Barcode(BarcodeError),
    /// OCR recognition error.
    Ocr(OcrError),
    /// JSON serialization error.
    Json(serde_json::Error),
}

impl WasmError {
    /// Returns the missing byte range if this is a progressive-loading [`Self::TryLater`] error.
    #[must_use]
    pub const fn missing_range(&self) -> Option<Range<u64>> {
        match self {
            Self::TryLater { start, end } => Some(*start..*end),
            _ => None,
        }
    }
}

impl fmt::Display for WasmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TryLater { start, end } => {
                write!(f, "TRY_LATER:{start}:{end}: bytes {start}..{end} required")
            }
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::RuPdf(err) => err.fmt(f),
            Self::Syntax(err) => err.fmt(f),
            Self::Interactive(err) => err.fmt(f),
            Self::Protect(err) => err.fmt(f),
            Self::WritePdf(err) => err.fmt(f),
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
        }
    }
}

impl StdError for WasmError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::RuPdf(err) => Some(err),
            Self::Syntax(err) => Some(err),
            Self::Interactive(err) => Some(err),
            Self::Protect(err) => Some(err),
            Self::WritePdf(err) => Some(err),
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
            Self::TryLater { .. } | Self::InvalidArgument(_) => None,
        }
    }
}

impl From<io::Error> for WasmError {
    fn from(value: io::Error) -> Self {
        Self::RuPdf(RuPdfError::Io(value))
    }
}

impl From<RuPdfError> for WasmError {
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

impl From<SyntaxError> for WasmError {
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

impl From<InteractiveError> for WasmError {
    fn from(value: InteractiveError) -> Self {
        Self::Interactive(value)
    }
}

impl From<ProtectError> for WasmError {
    fn from(value: ProtectError) -> Self {
        Self::Protect(value)
    }
}

impl From<WritePdfError> for WasmError {
    fn from(value: WritePdfError) -> Self {
        Self::WritePdf(value)
    }
}

impl From<RenderError> for WasmError {
    fn from(value: RenderError) -> Self {
        Self::Render(value)
    }
}

impl From<PixmapError> for WasmError {
    fn from(value: PixmapError) -> Self {
        Self::Pixmap(value)
    }
}

impl From<DeviceError> for WasmError {
    fn from(value: DeviceError) -> Self {
        Self::Device(value)
    }
}

impl From<ColorError> for WasmError {
    fn from(value: ColorError) -> Self {
        Self::Color(value)
    }
}

impl From<FontError> for WasmError {
    fn from(value: FontError) -> Self {
        Self::Font(value)
    }
}

impl From<CodecError> for WasmError {
    fn from(value: CodecError) -> Self {
        Self::Codec(value)
    }
}

impl From<ArchiveError> for WasmError {
    fn from(value: ArchiveError) -> Self {
        Self::Archive(value)
    }
}

impl From<StoryError> for WasmError {
    fn from(value: StoryError) -> Self {
        Self::Story(value)
    }
}

impl From<DomError> for WasmError {
    fn from(value: DomError) -> Self {
        Self::Dom(value)
    }
}

impl From<SearchError> for WasmError {
    fn from(value: SearchError) -> Self {
        Self::Search(value)
    }
}

impl From<OutputError> for WasmError {
    fn from(value: OutputError) -> Self {
        Self::Output(value)
    }
}

impl From<OptionError> for WasmError {
    fn from(value: OptionError) -> Self {
        Self::Option(value)
    }
}

impl From<BarcodeError> for WasmError {
    fn from(value: BarcodeError) -> Self {
        Self::Barcode(value)
    }
}

impl From<OcrError> for WasmError {
    fn from(value: OcrError) -> Self {
        Self::Ocr(value)
    }
}

impl From<serde_json::Error> for WasmError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Result alias for pure-Rust inner WASM binding methods.
pub type WasmResult<T> = Result<T, WasmError>;

/// Converts a [`WasmError`] into a [`wasm_bindgen::JsError`] for JS boundary propagation.
#[must_use]
pub fn to_js_error(err: WasmError) -> wasm_bindgen::JsError {
    wasm_bindgen::JsError::new(&err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_data_formats_structured_try_later_marker() {
        let err = WasmError::from(SyntaxError::MissingData {
            start: 1024,
            end: 4096,
        });
        assert_eq!(err.missing_range(), Some(1024..4096));
        assert!(err.to_string().starts_with("TRY_LATER:1024:4096:"));
    }
}
