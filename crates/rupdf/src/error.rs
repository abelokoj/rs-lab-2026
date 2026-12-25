//! Unified error type for the `rupdf` facade crate.

use std::error::Error as StdError;
use std::ops::Range;
use std::{fmt, io};

use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::Cancelled;
use rupdf_core::archive::ArchiveError;
use rupdf_core::options::OptionError;
use rupdf_display::{DeviceError, PageError};
use rupdf_font::FontError;
use rupdf_output::OutputError;
use rupdf_pdf::interactive::InteractiveError;
use rupdf_pdf::syntax::SyntaxError;
use rupdf_pdf::writer::WritePdfError;
use rupdf_reflow::ReflowError;
use rupdf_render::{PixmapError, RenderError};
use rupdf_stext::SearchError;

/// Error returned by high-level operations in `rupdf`.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Filesystem or stream I/O error.
    Io(io::Error),
    /// Byte signature and hint did not match any supported [`DocumentFormat`](rupdf_core::DocumentFormat).
    UnrecognizedFormat,
    /// Document is encrypted and requires a password before pages can be accessed.
    PasswordRequired,
    /// Supplied password was rejected by the document's security handler.
    WrongPassword,
    /// A PDF-specific operation was requested on a non-PDF document.
    NotPdf,
    /// Requested 0-based page index is out of range for the document.
    PageOutOfRange {
        /// Requested 0-based page index.
        index: usize,
        /// Total page count of the document.
        page_count: usize,
    },
    /// Operation stopped because its [`CancelToken`](rupdf_core::CancelToken) was cancelled.
    Cancelled,
    /// A configured memory, stream, or nesting limit was exceeded.
    LimitExceeded(&'static str),
    /// Progressive reading needs more bytes of the file before continuing.
    MissingData(Range<u64>),
    /// A caller-supplied option value or combination is invalid.
    InvalidOption(String),
    /// PDF syntax, repair, or writing error.
    Syntax(SyntaxError),
    /// Reflowable or fixed non-PDF reader error.
    Reflow(ReflowError),
    /// Page loading or interpretation error.
    Page(PageError),
    /// Page rasterization error.
    Render(RenderError),
    /// Pixmap allocation or pixel format error.
    Pixmap(PixmapError),
    /// Display list replay or drawing device error.
    Device(DeviceError),
    /// Search pattern error.
    Search(SearchError),
    /// Non-PDF output writer error.
    Output(OutputError),
    /// PDF writer or conformance error.
    WritePdf(WritePdfError),
    /// PDF annotation or form interaction error.
    Interactive(InteractiveError),
    /// Option-string syntax or value error.
    Option(OptionError),
    /// Archive container error.
    Archive(ArchiveError),
    /// Stream filter, compression, or image codec error.
    Codec(CodecError),
    /// Color space or ICC profile error.
    Color(ColorError),
    /// Font loading or shaping error.
    Font(FontError),
}

impl Error {
    /// Returns `true` when the error indicates that a password is required.
    #[must_use]
    pub const fn is_password_required(&self) -> bool {
        matches!(self, Self::PasswordRequired)
    }

    /// Returns `true` when the operation was stopped by a [`CancelToken`](rupdf_core::CancelToken).
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// Returns the missing byte range when progressive loading needs more input.
    #[must_use]
    pub fn missing_data(&self) -> Option<Range<u64>> {
        match self {
            Self::MissingData(range) => Some(range.clone()),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::UnrecognizedFormat => f.write_str("unrecognized document format"),
            Self::PasswordRequired => f.write_str("document requires a password"),
            Self::WrongPassword => f.write_str("wrong password"),
            Self::NotPdf => f.write_str("operation requires a PDF document"),
            Self::PageOutOfRange { index, page_count } => {
                write!(
                    f,
                    "page index {index} out of range for {page_count} page(s)"
                )
            }
            Self::Cancelled => f.write_str("operation cancelled"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::MissingData(range) => {
                write!(f, "bytes {}..{} are missing", range.start, range.end)
            }
            Self::InvalidOption(msg) => write!(f, "invalid option: {msg}"),
            Self::Syntax(err) => write!(f, "PDF syntax error: {err}"),
            Self::Reflow(err) => write!(f, "document reader error: {err}"),
            Self::Page(err) => write!(f, "page error: {err}"),
            Self::Render(err) => write!(f, "render error: {err}"),
            Self::Pixmap(err) => write!(f, "pixmap error: {err}"),
            Self::Device(err) => write!(f, "device error: {err}"),
            Self::Search(err) => write!(f, "search error: {err}"),
            Self::Output(err) => write!(f, "output error: {err}"),
            Self::WritePdf(err) => write!(f, "PDF write error: {err}"),
            Self::Interactive(err) => write!(f, "interactive PDF error: {err}"),
            Self::Option(err) => write!(f, "option error: {err}"),
            Self::Archive(err) => write!(f, "archive error: {err}"),
            Self::Codec(err) => write!(f, "codec error: {err}"),
            Self::Color(err) => write!(f, "color error: {err}"),
            Self::Font(err) => write!(f, "font error: {err}"),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Syntax(err) => Some(err),
            Self::Reflow(err) => Some(err),
            Self::Page(err) => Some(err),
            Self::Render(err) => Some(err),
            Self::Pixmap(err) => Some(err),
            Self::Device(err) => Some(err),
            Self::Search(err) => Some(err),
            Self::Output(err) => Some(err),
            Self::WritePdf(err) => Some(err),
            Self::Interactive(err) => Some(err),
            Self::Option(err) => Some(err),
            Self::Archive(err) => Some(err),
            Self::Codec(err) => Some(err),
            Self::Color(err) => Some(err),
            Self::Font(err) => Some(err),
            Self::UnrecognizedFormat
            | Self::PasswordRequired
            | Self::WrongPassword
            | Self::NotPdf
            | Self::PageOutOfRange { .. }
            | Self::Cancelled
            | Self::LimitExceeded(_)
            | Self::MissingData(_)
            | Self::InvalidOption(_) => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<Cancelled> for Error {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<SyntaxError> for Error {
    fn from(value: SyntaxError) -> Self {
        match value {
            SyntaxError::PasswordRequired => Self::PasswordRequired,
            SyntaxError::WrongPassword => Self::WrongPassword,
            SyntaxError::Cancelled => Self::Cancelled,
            SyntaxError::LimitExceeded(what) => Self::LimitExceeded(what),
            SyntaxError::MissingData { start, end } => Self::MissingData(start as u64..end as u64),
            SyntaxError::PageOutOfRange { index, count } => Self::PageOutOfRange {
                index,
                page_count: count,
            },
            other => Self::Syntax(other),
        }
    }
}

impl From<ReflowError> for Error {
    fn from(value: ReflowError) -> Self {
        match value {
            ReflowError::Cancelled => Self::Cancelled,
            ReflowError::LimitExceeded(what) => Self::LimitExceeded(what),
            other => Self::Reflow(other),
        }
    }
}

impl From<PageError> for Error {
    fn from(value: PageError) -> Self {
        match value {
            PageError::Cancelled => Self::Cancelled,
            PageError::LimitExceeded(what) => Self::LimitExceeded(what),
            PageError::MissingData(range) => Self::MissingData(range),
            other => Self::Page(other),
        }
    }
}

impl From<RenderError> for Error {
    fn from(value: RenderError) -> Self {
        match value {
            RenderError::Cancelled => Self::Cancelled,
            RenderError::Pixmap(err) => Self::Pixmap(err),
            RenderError::Device(err) => err.into(),
            other => Self::Render(other),
        }
    }
}

impl From<PixmapError> for Error {
    fn from(value: PixmapError) -> Self {
        Self::Pixmap(value)
    }
}

impl From<DeviceError> for Error {
    fn from(value: DeviceError) -> Self {
        match value {
            DeviceError::Cancelled => Self::Cancelled,
            DeviceError::Io(err) => Self::Io(err),
            DeviceError::LimitExceeded(what) => Self::LimitExceeded(what),
            other => Self::Device(other),
        }
    }
}

impl From<SearchError> for Error {
    fn from(value: SearchError) -> Self {
        Self::Search(value)
    }
}

impl From<OutputError> for Error {
    fn from(value: OutputError) -> Self {
        match value {
            OutputError::Cancelled => Self::Cancelled,
            OutputError::Io(err) => Self::Io(err),
            OutputError::LimitExceeded(what) => Self::LimitExceeded(what),
            OutputError::Option(err) => Self::Option(err),
            other => Self::Output(other),
        }
    }
}

impl From<WritePdfError> for Error {
    fn from(value: WritePdfError) -> Self {
        match value {
            WritePdfError::Cancelled => Self::Cancelled,
            WritePdfError::Io(err) => Self::Io(err),
            WritePdfError::LimitExceeded(what) => Self::LimitExceeded(what),
            WritePdfError::Syntax(err) => err.into(),
            WritePdfError::Page(err) => err.into(),
            other => Self::WritePdf(other),
        }
    }
}

impl From<InteractiveError> for Error {
    fn from(value: InteractiveError) -> Self {
        Self::Interactive(value)
    }
}

impl From<OptionError> for Error {
    fn from(value: OptionError) -> Self {
        Self::Option(value)
    }
}

impl From<ArchiveError> for Error {
    fn from(value: ArchiveError) -> Self {
        Self::Archive(value)
    }
}

impl From<CodecError> for Error {
    fn from(value: CodecError) -> Self {
        Self::Codec(value)
    }
}

impl From<ColorError> for Error {
    fn from(value: ColorError) -> Self {
        Self::Color(value)
    }
}

impl From<FontError> for Error {
    fn from(value: FontError) -> Self {
        Self::Font(value)
    }
}
