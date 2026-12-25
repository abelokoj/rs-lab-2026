//! The error type of this crate.

use std::error::Error;
use std::{fmt, io};

use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::Cancelled;
use rupdf_core::options::OptionError;
use rupdf_display::DeviceError;
use rupdf_render::{PixmapError, RenderError};

/// Why a file could not be written.
#[derive(Debug)]
#[non_exhaustive]
pub enum OutputError {
    /// The caller cancelled the work.
    Cancelled,
    /// Writing failed.
    Io(io::Error),
    /// An option has a wrong value.
    Option(OptionError),
    /// No output format has this name or file name extension.
    UnknownFormat(String),
    /// The format cannot hold what it was given, or another crate writes it.
    Unsupported(&'static str),
    /// The format holds one page per file, but there is only one stream for all pages.
    OnePagePerFile,
    /// A size limit was reached.
    LimitExceeded(&'static str),
    /// The page could not be drawn.
    Render(RenderError),
    /// The page could not be read.
    Device(DeviceError),
    /// A picture could not be encoded.
    Codec(CodecError),
}

impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("writing was cancelled"),
            Self::Io(error) => write!(f, "cannot write output: {error}"),
            Self::Option(error) => write!(f, "{error}"),
            Self::UnknownFormat(name) => write!(f, "unknown output format {name:?}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::OnePagePerFile => f.write_str(
                "the format holds one page per file; give a file name such as page-%d.png",
            ),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::Render(error) => write!(f, "{error}"),
            Self::Device(error) => write!(f, "{error}"),
            Self::Codec(error) => write!(f, "cannot encode a picture: {error}"),
        }
    }
}

impl Error for OutputError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Codec(error) => Some(error),
            Self::Render(error) => error.source(),
            Self::Device(error) => error.source(),
            Self::Option(error) => error.source(),
            Self::Cancelled
            | Self::UnknownFormat(_)
            | Self::Unsupported(_)
            | Self::OnePagePerFile
            | Self::LimitExceeded(_) => None,
        }
    }
}

impl From<io::Error> for OutputError {
    fn from(error: io::Error) -> Self {
        // Encoders that write to streams report refused pictures this way.
        let refused = error.get_ref().and_then(|e| e.downcast_ref::<CodecError>());
        match refused.cloned() {
            Some(error) => Self::Codec(error),
            None => Self::Io(error),
        }
    }
}

impl From<OptionError> for OutputError {
    fn from(error: OptionError) -> Self {
        Self::Option(error)
    }
}

impl From<CodecError> for OutputError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<PixmapError> for OutputError {
    fn from(error: PixmapError) -> Self {
        Self::Render(RenderError::Pixmap(error))
    }
}

impl From<ColorError> for OutputError {
    fn from(error: ColorError) -> Self {
        PixmapError::Color(error).into()
    }
}

impl From<Cancelled> for OutputError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<RenderError> for OutputError {
    fn from(error: RenderError) -> Self {
        match error {
            RenderError::Cancelled => Self::Cancelled,
            RenderError::Device(error) => error.into(),
            other => Self::Render(other),
        }
    }
}

impl From<DeviceError> for OutputError {
    fn from(error: DeviceError) -> Self {
        match error {
            DeviceError::Cancelled => Self::Cancelled,
            DeviceError::Io(error) => Self::Io(error),
            DeviceError::LimitExceeded(what) => Self::LimitExceeded(what),
            other => Self::Device(other),
        }
    }
}

impl From<OutputError> for DeviceError {
    fn from(error: OutputError) -> Self {
        match error {
            OutputError::Cancelled => Self::Cancelled,
            OutputError::Io(error) => Self::Io(error),
            OutputError::LimitExceeded(what) => Self::LimitExceeded(what),
            OutputError::Device(error) => error,
            other => Self::Other(Box::new(other)),
        }
    }
}

/// Reports an option value that is not one of the known words.
pub(crate) fn invalid(name: &str, value: impl Into<String>, expected: &'static str) -> OutputError {
    OutputError::Option(OptionError::InvalidValue {
        name: name.to_owned(),
        value: value.into(),
        expected,
    })
}
