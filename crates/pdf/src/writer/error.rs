//! The error type of the writer.

use std::error::Error;
use std::{fmt, io};

use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::Cancelled;
use rupdf_display::{DeviceError, ImageSourceError, PageError};
use rupdf_font::FontError;

use super::conformance::ConformanceReport;
use crate::syntax::SyntaxError;

/// Why a PDF could not be written.
#[derive(Debug)]
#[non_exhaustive]
pub enum WritePdfError {
    /// The output does not take more data.
    Io(io::Error),
    /// The file being changed is damaged, or an edit is not possible.
    Syntax(SyntaxError),
    /// The document being converted cannot be read.
    Page(PageError),
    /// The caller cancelled the work.
    Cancelled,
    /// A size or count is over its limit.
    LimitExceeded(&'static str),
    /// Two options do not fit together.
    InvalidOption(&'static str),
    /// Data given to the writer is not what it should be.
    InvalidInput(&'static str),
    /// A font could not be read or subsetted.
    Font(FontError),
    /// An image or stream could not be encoded or decoded.
    Codec(CodecError),
    /// A color space or ICC profile could not be processed.
    Color(ColorError),
    /// An image source failed to produce samples.
    Image(ImageSourceError),
    /// A requested feature is not supported.
    Unsupported(&'static str),
    /// The requested PDF/A or PDF/UA conformance level could not be satisfied.
    Conformance(ConformanceReport),
}

impl fmt::Display for WritePdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot write the PDF: {error}"),
            Self::Syntax(error) => write!(f, "cannot change the PDF: {error}"),
            Self::Page(error) => write!(f, "cannot convert the document: {error}"),
            Self::Cancelled => f.write_str("writing the PDF was cancelled"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::InvalidOption(what) => write!(f, "invalid option: {what}"),
            Self::InvalidInput(what) => write!(f, "invalid input: {what}"),
            Self::Font(error) => write!(f, "cannot embed font: {error}"),
            Self::Codec(error) => write!(f, "cannot encode stream or image: {error}"),
            Self::Color(error) => write!(f, "cannot write color space: {error}"),
            Self::Image(error) => write!(f, "cannot read image: {error}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Conformance(report) => write!(f, "conformance check failed: {report}"),
        }
    }
}

impl Error for WritePdfError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Syntax(error) => Some(error),
            Self::Page(error) => Some(error),
            Self::Font(error) => Some(error),
            Self::Codec(error) => Some(error),
            Self::Color(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Cancelled
            | Self::LimitExceeded(_)
            | Self::InvalidOption(_)
            | Self::InvalidInput(_)
            | Self::Unsupported(_)
            | Self::Conformance(_) => None,
        }
    }
}

impl From<io::Error> for WritePdfError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<SyntaxError> for WritePdfError {
    fn from(error: SyntaxError) -> Self {
        Self::Syntax(error)
    }
}

impl From<PageError> for WritePdfError {
    fn from(error: PageError) -> Self {
        match error {
            PageError::Cancelled => Self::Cancelled,
            error => Self::Page(error),
        }
    }
}

impl From<Cancelled> for WritePdfError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<FontError> for WritePdfError {
    fn from(error: FontError) -> Self {
        Self::Font(error)
    }
}

impl From<CodecError> for WritePdfError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<ColorError> for WritePdfError {
    fn from(error: ColorError) -> Self {
        Self::Color(error)
    }
}

impl From<ImageSourceError> for WritePdfError {
    fn from(error: ImageSourceError) -> Self {
        match error {
            ImageSourceError::Cancelled => Self::Cancelled,
            error => Self::Image(error),
        }
    }
}

impl From<WritePdfError> for DeviceError {
    fn from(error: WritePdfError) -> Self {
        match error {
            WritePdfError::Cancelled => Self::Cancelled,
            WritePdfError::LimitExceeded(what) => Self::LimitExceeded(what),
            WritePdfError::Unsupported(what) => Self::Unsupported(what),
            WritePdfError::Io(io_error) => Self::Io(io_error),
            other => Self::Other(Box::new(other)),
        }
    }
}

impl From<DeviceError> for WritePdfError {
    fn from(error: DeviceError) -> Self {
        match error {
            DeviceError::Cancelled => Self::Cancelled,
            DeviceError::LimitExceeded(what) => Self::LimitExceeded(what),
            DeviceError::Unsupported(what) => Self::Unsupported(what),
            DeviceError::Io(io_error) => Self::Io(io_error),
            DeviceError::Other(other) => match other.downcast::<Self>() {
                Ok(write_error) => *write_error,
                Err(other) => Self::Io(io::Error::other(other)),
            },
            _ => Self::Unsupported("unknown device error"),
        }
    }
}
