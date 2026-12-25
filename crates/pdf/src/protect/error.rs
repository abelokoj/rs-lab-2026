//! The error type of signatures, redaction, and whole-document edits.

use std::error::Error;
use std::fmt;

use rupdf_codec::CodecError;
use rupdf_core::Cancelled;
use rupdf_display::ImageSourceError;

use crate::content::ContentError;
use crate::resource::ResourceError;
use crate::syntax::SyntaxError;

/// An error of a caller's own code, such as a key store or a network client.
pub type ExternalError = Box<dyn Error + Send + Sync>;

/// Why a document could not be signed, redacted, or changed as a whole.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProtectError {
    /// The file could not be read, changed, or written.
    Syntax(SyntaxError),
    /// Page content could not be read or changed.
    Content(ContentError),
    /// A font, color space, or other resource could not be used.
    Resource(ResourceError),
    /// An image could not be decoded.
    Image(ImageSourceError),
    /// An image could not be encoded.
    Codec(CodecError),
    /// Data that the caller supplied is damaged or incomplete, as described.
    InvalidInput(&'static str),
    /// The password does not open the key file.
    WrongPassword,
    /// The key refused to sign.
    Signer(ExternalError),
    /// A time stamp, certificate, or revocation list could not be fetched.
    Service(ExternalError),
    /// The signature does not fit the space kept for it. Sign again with this many bytes.
    SignatureTooLarge {
        /// Bytes the signature needs.
        needed: usize,
    },
    /// An existing signature or lock forbids the change.
    Locked(&'static str),
    /// The document has no such field, page item, or file.
    NotFound(String),
    /// The file or the request uses something this library does not support.
    Unsupported(&'static str),
    /// A size or count is over its limit.
    LimitExceeded(&'static str),
    /// Removed text was found in the output, so the output was withheld.
    TextRemains(String),
    /// The caller cancelled the work.
    Cancelled,
}

impl fmt::Display for ProtectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(error) => write!(f, "cannot use the file: {error}"),
            Self::Content(error) => write!(f, "cannot change page content: {error}"),
            Self::Resource(error) => write!(f, "cannot use a resource: {error}"),
            Self::Image(error) => write!(f, "cannot decode an image: {error}"),
            Self::Codec(error) => write!(f, "cannot encode an image: {error}"),
            Self::InvalidInput(what) => write!(f, "invalid input: {what}"),
            Self::WrongPassword => f.write_str("wrong password for the key file"),
            Self::Signer(error) => write!(f, "the key did not sign: {error}"),
            Self::Service(error) => write!(f, "a signature service failed: {error}"),
            Self::SignatureTooLarge { needed } => {
                write!(f, "the signature needs {needed} bytes")
            }
            Self::Locked(what) => write!(f, "not allowed by a signature: {what}"),
            Self::NotFound(what) => write!(f, "not found: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::TextRemains(place) => write!(f, "removed text is still in the file: {place}"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl Error for ProtectError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Syntax(error) => Some(error),
            Self::Content(error) => Some(error),
            Self::Resource(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Codec(error) => Some(error),
            Self::Signer(error) | Self::Service(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<SyntaxError> for ProtectError {
    fn from(error: SyntaxError) -> Self {
        match error {
            SyntaxError::Cancelled => Self::Cancelled,
            other => Self::Syntax(other),
        }
    }
}

impl From<ContentError> for ProtectError {
    fn from(error: ContentError) -> Self {
        match error {
            ContentError::Cancelled => Self::Cancelled,
            other => Self::Content(other),
        }
    }
}

impl From<ResourceError> for ProtectError {
    fn from(error: ResourceError) -> Self {
        Self::Resource(error)
    }
}

impl From<ImageSourceError> for ProtectError {
    fn from(error: ImageSourceError) -> Self {
        match error {
            ImageSourceError::Cancelled => Self::Cancelled,
            other => Self::Image(other),
        }
    }
}

impl From<CodecError> for ProtectError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<Cancelled> for ProtectError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<ProtectError>();
};
