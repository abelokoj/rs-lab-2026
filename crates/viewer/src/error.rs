//! Error types returned by `rupdf-viewer`.

use std::error::Error as StdError;
use std::ops::Range;
use std::{fmt, io};

use rupdf_core::Cancelled;
use rupdf_pdf::interactive::InteractiveError;
use rupdf_pdf::protect::ProtectError;
use rupdf_pdf::syntax::SyntaxError;

/// Error returned by viewer operations.
#[derive(Debug)]
#[non_exhaustive]
pub enum ViewerError {
    /// Invalid command-line arguments.
    Cli(String),
    /// Underlying `rupdf` document, rendering, search, or text extraction error.
    Document(rupdf::Error),
    /// PDF syntax or editing error.
    Syntax(SyntaxError),
    /// PDF annotation, form, or form-script error.
    Interactive(InteractiveError),
    /// Digital signature, redaction, or document protection error.
    Protect(ProtectError),
    /// Invalid or malformed keymap configuration.
    Keymap(String),
    /// HTTP/HTTPS network, redirect, timeout, or range error.
    Http(String),
    /// Filesystem or stream I/O error.
    Io(io::Error),
    /// Operating system clipboard error.
    Clipboard(String),
    /// Windowing, GPU presentation, or platform integration error.
    Platform(String),
    /// Operation cannot proceed in the current viewer state.
    InvalidState(String),
    /// Operation stopped because its cancellation token was triggered.
    Cancelled,
    /// Progressive loading requires additional byte ranges before continuing.
    MissingData(Range<u64>),
}

impl fmt::Display for ViewerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cli(msg) => write!(f, "invalid command-line argument: {msg}"),
            Self::Document(err) => write!(f, "document error: {err}"),
            Self::Syntax(err) => write!(f, "PDF syntax error: {err}"),
            Self::Interactive(err) => write!(f, "interactive PDF error: {err}"),
            Self::Protect(err) => write!(f, "document protection error: {err}"),
            Self::Keymap(msg) => write!(f, "keymap error: {msg}"),
            Self::Http(msg) => write!(f, "HTTP error: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Clipboard(msg) => write!(f, "clipboard error: {msg}"),
            Self::Platform(msg) => write!(f, "platform error: {msg}"),
            Self::InvalidState(msg) => write!(f, "invalid viewer state: {msg}"),
            Self::Cancelled => f.write_str("operation cancelled"),
            Self::MissingData(range) => {
                write!(
                    f,
                    "bytes {}..{} are not yet available",
                    range.start, range.end
                )
            }
        }
    }
}

impl StdError for ViewerError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Document(err) => Some(err),
            Self::Syntax(err) => Some(err),
            Self::Interactive(err) => Some(err),
            Self::Protect(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Cli(_)
            | Self::Keymap(_)
            | Self::Http(_)
            | Self::Clipboard(_)
            | Self::Platform(_)
            | Self::InvalidState(_)
            | Self::Cancelled
            | Self::MissingData(_) => None,
        }
    }
}

impl From<rupdf::Error> for ViewerError {
    fn from(value: rupdf::Error) -> Self {
        match value {
            rupdf::Error::Cancelled => Self::Cancelled,
            rupdf::Error::MissingData(range) => Self::MissingData(range),
            other => Self::Document(other),
        }
    }
}

impl From<SyntaxError> for ViewerError {
    fn from(value: SyntaxError) -> Self {
        match value {
            SyntaxError::Cancelled => Self::Cancelled,
            SyntaxError::MissingData { start, end } => Self::MissingData(start as u64..end as u64),
            other => Self::Syntax(other),
        }
    }
}

impl From<InteractiveError> for ViewerError {
    fn from(value: InteractiveError) -> Self {
        Self::Interactive(value)
    }
}

impl From<ProtectError> for ViewerError {
    fn from(value: ProtectError) -> Self {
        Self::Protect(value)
    }
}

impl From<io::Error> for ViewerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<Cancelled> for ViewerError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}
