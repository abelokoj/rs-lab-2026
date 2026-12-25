//! The error type of content rewriting.

use std::error::Error;
use std::fmt;

use rupdf_core::Cancelled;
use rupdf_display::{ImageSourceError, PageError};

use crate::resource::ResourceError;
use crate::syntax::SyntaxError;

/// Why page content could not be read or changed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ContentError {
    /// The file could not be read or changed.
    Syntax(SyntaxError),
    /// A font, color space, or other resource could not be used.
    Resource(ResourceError),
    /// An image could not be decoded.
    Image(ImageSourceError),
    /// The caller cancelled the work.
    Cancelled,
    /// A size or count is over its limit.
    LimitExceeded(&'static str),
    /// The change would alter how the page looks, for the reason given.
    Unsupported(&'static str),
}

impl fmt::Display for ContentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(error) => write!(f, "cannot use the file: {error}"),
            Self::Resource(error) => write!(f, "cannot use a resource: {error}"),
            Self::Image(error) => write!(f, "cannot decode an image: {error}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
        }
    }
}

impl Error for ContentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Syntax(error) => Some(error),
            Self::Resource(error) => Some(error),
            Self::Image(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SyntaxError> for ContentError {
    fn from(error: SyntaxError) -> Self {
        match error {
            SyntaxError::Cancelled => Self::Cancelled,
            other => Self::Syntax(other),
        }
    }
}

impl From<ResourceError> for ContentError {
    fn from(error: ResourceError) -> Self {
        Self::Resource(error)
    }
}

impl From<ImageSourceError> for ContentError {
    fn from(error: ImageSourceError) -> Self {
        match error {
            ImageSourceError::Cancelled => Self::Cancelled,
            other => Self::Image(other),
        }
    }
}

impl From<Cancelled> for ContentError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// Turns an error of the file into one that every document format can report.
pub(super) fn page_error(error: SyntaxError) -> PageError {
    match error {
        SyntaxError::Cancelled => PageError::Cancelled,
        SyntaxError::MissingData { start, end } => {
            // Widening casts on every platform.
            PageError::MissingData(start as u64..end as u64)
        }
        SyntaxError::PageOutOfRange { index, .. } => PageError::NoSuchPage(index),
        SyntaxError::LimitExceeded(what) => PageError::LimitExceeded(what),
        other => PageError::Document(Box::new(other)),
    }
}
