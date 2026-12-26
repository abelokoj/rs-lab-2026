//! Error types and stable process exit codes for `rupdf` and `muraster`.

use std::error::Error as StdError;
use std::process::ExitCode;
use std::{fmt, io};

use rupdf_barcode::BarcodeError;
use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::options::OptionError;
use rupdf_display::DeviceError;
use rupdf_font::FontError;
use rupdf_js::ScriptError;
use rupdf_ocr::OcrError;
use rupdf_output::OutputError;
use rupdf_pdf::content::ContentError;
use rupdf_pdf::interactive::InteractiveError;
use rupdf_pdf::protect::ProtectError;
use rupdf_pdf::syntax::SyntaxError;
use rupdf_pdf::writer::WritePdfError;
use rupdf_render::{PixmapError, RenderError};
use rupdf_stext::SearchError;

/// Process exit code for a successful command invocation (`0`).
pub const EXIT_OK: u8 = 0;
/// Process exit code for runtime, I/O, or document errors (`1`).
pub const EXIT_RUNTIME: u8 = 1;
/// Process exit code for invalid CLI arguments or usage errors (`2`).
pub const EXIT_USAGE: u8 = 2;
/// Process exit code for check, comparison, validation, or verification failures (`3`).
pub const EXIT_CHECK_FAILED: u8 = 3;

/// Convenience result alias used across CLI commands.
pub type CliResult<T> = Result<T, CliError>;

/// Categorized error returned by CLI commands and script execution.
#[derive(Debug)]
#[non_exhaustive]
pub enum CliError {
    /// Invalid command-line flags, missing required arguments, or malformed ranges.
    Usage(String),
    /// Runtime, I/O, or document-processing failure.
    Runtime(String),
    /// Check, comparison, validation, or signature verification did not pass.
    CheckFailed(String),
    /// Filesystem or stream I/O error.
    Io(io::Error),
    /// High-level `rupdf` facade error.
    RuPdf(rupdf::Error),
    /// PDF syntax, repair, or serialization error.
    Syntax(SyntaxError),
    /// PDF content interpretation or rewriting error.
    Content(ContentError),
    /// PDF interactive annotation or form error.
    Interactive(InteractiveError),
    /// PDF signing, redaction, audit, bake, trim, or recolor error.
    Protect(ProtectError),
    /// PDF writer or conformance error.
    WritePdf(WritePdfError),
    /// Non-PDF output writer error.
    Output(OutputError),
    /// Barcode encoding or decoding error.
    Barcode(BarcodeError),
    /// Optical character recognition error.
    Ocr(OcrError),
    /// `JavaScript` engine or scripting error.
    Script(ScriptError),
    /// Font or `CMap` error.
    Font(FontError),
    /// Stream filter or image codec error.
    Codec(CodecError),
    /// Color space or ICC profile error.
    Color(ColorError),
    /// Rasterizer error.
    Render(RenderError),
    /// Display-list replay or device error.
    Device(DeviceError),
    /// Text search query or regex error.
    Search(SearchError),
    /// Pixmap allocation or conversion error.
    Pixmap(PixmapError),
    /// Option string parsing error.
    Option(OptionError),
    /// JSON serialization error.
    Json(serde_json::Error),
}

impl CliError {
    /// Creates a usage error (exit code `2`).
    #[must_use]
    pub fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    /// Creates a runtime error (exit code `1`).
    #[must_use]
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }

    /// Creates a check/comparison/validation failure (exit code `3`).
    #[must_use]
    pub fn check_failed(message: impl Into<String>) -> Self {
        Self::CheckFailed(message.into())
    }

    /// Returns the numeric process exit code associated with this error.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::CheckFailed(_) => EXIT_CHECK_FAILED,
            _ => EXIT_RUNTIME,
        }
    }

    /// Converts this error into a standard [`ExitCode`].
    pub fn to_exit_code(&self) -> ExitCode {
        ExitCode::from(self.exit_code())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Runtime(msg) | Self::CheckFailed(msg) => f.write_str(msg),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::RuPdf(err) => write!(f, "{err}"),
            Self::Syntax(err) => write!(f, "PDF syntax error: {err}"),
            Self::Content(err) => write!(f, "PDF content error: {err}"),
            Self::Interactive(err) => write!(f, "PDF interactive error: {err}"),
            Self::Protect(err) => write!(f, "PDF protect error: {err}"),
            Self::WritePdf(err) => write!(f, "PDF writer error: {err}"),
            Self::Output(err) => write!(f, "output error: {err}"),
            Self::Barcode(err) => write!(f, "barcode error: {err}"),
            Self::Ocr(err) => write!(f, "OCR error: {err}"),
            Self::Script(err) => write!(f, "script error: {err}"),
            Self::Font(err) => write!(f, "font error: {err}"),
            Self::Codec(err) => write!(f, "codec error: {err}"),
            Self::Color(err) => write!(f, "color error: {err}"),
            Self::Render(err) => write!(f, "render error: {err}"),
            Self::Device(err) => write!(f, "device error: {err}"),
            Self::Search(err) => write!(f, "search error: {err}"),
            Self::Pixmap(err) => write!(f, "pixmap error: {err}"),
            Self::Option(err) => write!(f, "option error: {err}"),
            Self::Json(err) => write!(f, "JSON error: {err}"),
        }
    }
}

impl StdError for CliError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::RuPdf(err) => Some(err),
            Self::Syntax(err) => Some(err),
            Self::Content(err) => Some(err),
            Self::Interactive(err) => Some(err),
            Self::Protect(err) => Some(err),
            Self::WritePdf(err) => Some(err),
            Self::Output(err) => Some(err),
            Self::Barcode(err) => Some(err),
            Self::Ocr(err) => Some(err),
            Self::Script(err) => Some(err),
            Self::Font(err) => Some(err),
            Self::Codec(err) => Some(err),
            Self::Color(err) => Some(err),
            Self::Render(err) => Some(err),
            Self::Device(err) => Some(err),
            Self::Search(err) => Some(err),
            Self::Pixmap(err) => Some(err),
            Self::Option(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Usage(_) | Self::Runtime(_) | Self::CheckFailed(_) => None,
        }
    }
}

macro_rules! impl_from_error {
    ($from:ty => $variant:ident) => {
        impl From<$from> for CliError {
            fn from(value: $from) -> Self {
                Self::$variant(value)
            }
        }
    };
}

impl_from_error!(io::Error => Io);
impl_from_error!(rupdf::Error => RuPdf);
impl_from_error!(SyntaxError => Syntax);
impl_from_error!(ContentError => Content);
impl_from_error!(InteractiveError => Interactive);
impl_from_error!(ProtectError => Protect);
impl_from_error!(WritePdfError => WritePdf);
impl_from_error!(OutputError => Output);
impl_from_error!(BarcodeError => Barcode);
impl_from_error!(OcrError => Ocr);
impl_from_error!(ScriptError => Script);
impl_from_error!(FontError => Font);
impl_from_error!(CodecError => Codec);
impl_from_error!(ColorError => Color);
impl_from_error!(RenderError => Render);
impl_from_error!(DeviceError => Device);
impl_from_error!(SearchError => Search);
impl_from_error!(PixmapError => Pixmap);
impl_from_error!(OptionError => Option);
impl_from_error!(serde_json::Error => Json);

impl From<rupdf_core::Cancelled> for CliError {
    fn from(value: rupdf_core::Cancelled) -> Self {
        Self::Runtime(value.to_string())
    }
}
