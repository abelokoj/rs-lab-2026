//! The error type of resource loading.

use std::error::Error;
use std::fmt;

use rupdf_codec::CodecError;
use rupdf_color::ColorError;

/// Why a resource could not be used at all.
///
/// Damage that leaves something usable is a warning in the [`Diagnostics`] of the file instead.
///
/// [`Diagnostics`]: rupdf_core::Diagnostics
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResourceError {
    /// The resource, or a part it cannot do without, is not there.
    Missing(&'static str),
    /// The resource contradicts the PDF standard.
    Invalid(&'static str),
    /// The resource is of a kind that is not supported.
    Unsupported(&'static str),
    /// No color space has this name.
    UnknownColorSpace(String),
    /// The color space is `Pattern` without an underlying space, so it has no components.
    PatternSpace,
    /// Resources refer to each other in a circle, or too many levels deep.
    TooDeep,
    /// A size or count is over its limit.
    LimitExceeded(&'static str),
    /// Compressed data could not be decoded.
    Codec(CodecError),
    /// The definition of a color space could not be used.
    Color(ColorError),
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(what) => write!(f, "missing {what}"),
            Self::Invalid(what) => write!(f, "invalid {what}"),
            Self::Unsupported(what) => write!(f, "unsupported {what}"),
            Self::UnknownColorSpace(name) => write!(f, "unknown color space {name}"),
            Self::PatternSpace => f.write_str("a pattern color space has no colors of its own"),
            Self::TooDeep => f.write_str("resources refer to each other too many levels deep"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::Codec(error) => write!(f, "cannot decode the data of a resource: {error}"),
            Self::Color(error) => write!(f, "cannot use a color space: {error}"),
        }
    }
}

impl Error for ResourceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Codec(error) => Some(error),
            Self::Color(error) => Some(error),
            _ => None,
        }
    }
}

impl From<CodecError> for ResourceError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<ColorError> for ResourceError {
    fn from(error: ColorError) -> Self {
        Self::Color(error)
    }
}
