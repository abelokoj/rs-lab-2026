//! The error type of the syntax layer.

use std::error::Error;
use std::fmt;
use std::io;
use std::ops::Range;

/// Why a file could not be opened, read, edited, or written.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyntaxError {
    /// The data has neither a `%PDF-` header nor any PDF objects.
    NotPdf,
    /// The file is damaged beyond repair.
    Damaged(&'static str),
    /// A partly loaded file needs these bytes before it can go on.
    MissingData {
        /// Offset of the first byte wanted.
        start: usize,
        /// Offset just past the last byte wanted.
        end: usize,
    },
    /// The file is encrypted and does not open with an empty password.
    PasswordRequired,
    /// The password given is neither the user password nor the owner password.
    WrongPassword,
    /// The file uses a security handler or cipher that is not supported.
    UnsupportedEncryption(String),
    /// A cipher or the system's random number source failed.
    Encryption(String),
    /// A size or count is over its limit.
    LimitExceeded(&'static str),
    /// The caller cancelled the work.
    Cancelled,
    /// Two options, or an option and the file, do not fit together.
    InvalidOption(&'static str),
    /// A page index is past the last page.
    PageOutOfRange {
        /// The index asked for, counted from 0.
        index: usize,
        /// The number of pages.
        count: usize,
    },
    /// The object is not of the kind this operation needs.
    WrongObject(&'static str),
    /// The history moved on after this edit began, so the edit no longer applies.
    StaleEdit,
    /// A saved history does not belong to this file, or is damaged.
    InvalidHistory(&'static str),
    /// Writing to disk failed.
    Io {
        /// The kind of failure.
        kind: io::ErrorKind,
        /// The system's message.
        message: String,
    },
}

impl SyntaxError {
    pub(crate) fn missing(range: Range<usize>) -> Self {
        Self::MissingData {
            start: range.start,
            end: range.end,
        }
    }
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPdf => f.write_str("not a PDF file"),
            Self::Damaged(what) => write!(f, "file is damaged: {what}"),
            Self::MissingData { start, end } => write!(f, "bytes {start}..{end} are needed"),
            Self::PasswordRequired => f.write_str("a password is required"),
            Self::WrongPassword => f.write_str("wrong password"),
            Self::UnsupportedEncryption(what) => write!(f, "unsupported encryption: {what}"),
            Self::Encryption(what) => write!(f, "encryption failed: {what}"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::InvalidOption(what) => write!(f, "invalid option: {what}"),
            Self::PageOutOfRange { index, count } => {
                write!(f, "page index {index} is out of range for {count} pages")
            }
            Self::WrongObject(what) => write!(f, "unexpected object: {what}"),
            Self::StaleEdit => f.write_str("the document changed after this edit began"),
            Self::InvalidHistory(what) => write!(f, "invalid history: {what}"),
            Self::Io { message, .. } => write!(f, "file system error: {message}"),
        }
    }
}

impl Error for SyntaxError {}

impl From<io::Error> for SyntaxError {
    fn from(error: io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}
