//! Why a document could not be opened.

use std::error::Error;
use std::fmt;

use rupdf_codec::CodecError;
use rupdf_core::Cancelled;
use rupdf_core::archive::ArchiveError;
use rupdf_display::PageError;

/// The error of every reader in this crate.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReflowError {
    /// The data is too damaged to show anything.
    Corrupt(&'static str),
    /// The document needs something this library does not support.
    Unsupported(&'static str),
    /// The document is protected by copy protection or encryption.
    Encrypted,
    /// A size or nesting limit was reached.
    LimitExceeded(&'static str),
    /// The caller cancelled the work.
    Cancelled,
    /// The container of the document cannot be read.
    Archive(ArchiveError),
    /// An image cannot be decoded.
    Codec(CodecError),
}

impl fmt::Display for ReflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt(what) => write!(f, "damaged document: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Encrypted => f.write_str("the document is protected"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::Cancelled => f.write_str("opening was cancelled"),
            Self::Archive(error) => write!(f, "cannot read archive: {error}"),
            Self::Codec(error) => write!(f, "cannot decode image: {error}"),
        }
    }
}

impl Error for ReflowError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Archive(error) => Some(error),
            Self::Codec(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ArchiveError> for ReflowError {
    fn from(error: ArchiveError) -> Self {
        Self::Archive(error)
    }
}

impl From<CodecError> for ReflowError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<Cancelled> for ReflowError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<ReflowError> for PageError {
    fn from(error: ReflowError) -> Self {
        match error {
            ReflowError::Cancelled => Self::Cancelled,
            ReflowError::LimitExceeded(what) => Self::LimitExceeded(what),
            error => Self::Document(Box::new(error)),
        }
    }
}
