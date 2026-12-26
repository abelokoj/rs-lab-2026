//! Error types for barcode encoding and decoding.

use std::error::Error;
use std::fmt;

use rupdf_codec::CodecError;
use rupdf_core::Cancelled;
use rupdf_render::{PixmapError, RenderError};

use crate::BarcodeFormat;

/// Why parsing a barcode format name failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseFormatError {
    input: String,
}

impl ParseFormatError {
    /// Creates an error for an unrecognized format name.
    pub(crate) fn new(input: impl Into<String>) -> Self {
        Self {
            input: input.into(),
        }
    }

    /// Returns the unrecognized format name.
    #[must_use]
    pub fn input(&self) -> &str {
        &self.input
    }
}

impl fmt::Display for ParseFormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown barcode format {:?}", self.input)
    }
}

impl Error for ParseFormatError {}

/// Errors produced when encoding, rendering, or decoding barcodes.
#[derive(Debug)]
#[non_exhaustive]
pub enum BarcodeError {
    /// The requested barcode format name was not recognized.
    UnknownFormat(String),
    /// The requested barcode symbology is recognized by name but not supported.
    Unsupported(BarcodeFormat),
    /// The input payload contains characters or structure disallowed by the symbology.
    InvalidInput {
        /// The symbology that rejected the payload.
        format: BarcodeFormat,
        /// Explanation of why the payload is invalid.
        detail: String,
    },
    /// The payload exceeds the maximum capacity of the symbology or selected parameters.
    CapacityExceeded {
        /// The symbology whose capacity was exceeded.
        format: BarcodeFormat,
        /// Explanation of the capacity constraint.
        detail: String,
    },
    /// Encoding or decoding options are invalid or inconsistent.
    InvalidOptions(String),
    /// A cooperative cancellation token was triggered.
    Cancelled,
    /// A memory or complexity limit from [`rupdf_core::Limits`] was exceeded.
    LimitExceeded(&'static str),
    /// Creating or converting a [`rupdf_render::Pixmap`] failed.
    Pixmap(PixmapError),
    /// Rendering a [`rupdf_display::DisplayList`] failed.
    Render(RenderError),
    /// Creating or inspecting an [`rupdf_codec::image::ImageData`] failed.
    Codec(CodecError),
    /// Decoding failed due to uncorrectable corruption or unsupported image properties.
    DecodeFailed(String),
}

impl BarcodeError {
    /// Constructs an [`Self::Unsupported`] error.
    pub(crate) const fn unsupported(format: BarcodeFormat) -> Self {
        Self::Unsupported(format)
    }

    /// Constructs an [`Self::InvalidInput`] error.
    pub(crate) fn invalid_input(format: BarcodeFormat, detail: impl Into<String>) -> Self {
        Self::InvalidInput {
            format,
            detail: detail.into(),
        }
    }

    /// Constructs a [`Self::CapacityExceeded`] error.
    pub(crate) fn capacity(format: BarcodeFormat, detail: impl Into<String>) -> Self {
        Self::CapacityExceeded {
            format,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for BarcodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFormat(name) => write!(f, "unknown barcode format {name:?}"),
            Self::Unsupported(format) => {
                write!(
                    f,
                    "{} ({}) barcode format is not supported",
                    format.canonical_name(),
                    format.mutool_name()
                )
            }
            Self::InvalidInput { format, detail } => {
                write!(f, "invalid {} payload: {detail}", format.canonical_name())
            }
            Self::CapacityExceeded { format, detail } => {
                write!(f, "{} capacity exceeded: {detail}", format.canonical_name())
            }
            Self::InvalidOptions(detail) => write!(f, "invalid barcode options: {detail}"),
            Self::Cancelled => f.write_str("barcode operation cancelled"),
            Self::LimitExceeded(what) => write!(f, "barcode limit exceeded: {what}"),
            Self::Pixmap(err) => write!(f, "pixmap error: {err}"),
            Self::Render(err) => write!(f, "render error: {err}"),
            Self::Codec(err) => write!(f, "image codec error: {err}"),
            Self::DecodeFailed(detail) => write!(f, "barcode decode failed: {detail}"),
        }
    }
}

impl Error for BarcodeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Pixmap(err) => Some(err),
            Self::Render(err) => Some(err),
            Self::Codec(err) => Some(err),
            Self::UnknownFormat(_)
            | Self::Unsupported(_)
            | Self::InvalidInput { .. }
            | Self::CapacityExceeded { .. }
            | Self::InvalidOptions(_)
            | Self::Cancelled
            | Self::LimitExceeded(_)
            | Self::DecodeFailed(_) => None,
        }
    }
}

impl From<Cancelled> for BarcodeError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<PixmapError> for BarcodeError {
    fn from(err: PixmapError) -> Self {
        match err {
            PixmapError::LimitExceeded => Self::LimitExceeded("bitmap memory"),
            other => Self::Pixmap(other),
        }
    }
}

impl From<RenderError> for BarcodeError {
    fn from(err: RenderError) -> Self {
        match err {
            RenderError::Cancelled => Self::Cancelled,
            RenderError::Pixmap(PixmapError::LimitExceeded) => Self::LimitExceeded("bitmap memory"),
            other => Self::Render(other),
        }
    }
}

impl From<CodecError> for BarcodeError {
    fn from(err: CodecError) -> Self {
        Self::Codec(err)
    }
}

impl From<ParseFormatError> for BarcodeError {
    fn from(err: ParseFormatError) -> Self {
        Self::UnknownFormat(err.input)
    }
}
