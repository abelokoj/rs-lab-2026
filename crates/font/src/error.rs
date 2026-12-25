//! The error type of this crate.

use std::error::Error;
use std::{fmt, io};

/// Why a font, character map, or font program could not be used.
#[derive(Debug)]
#[non_exhaustive]
pub enum FontError {
    /// The data breaks its format badly enough that nothing useful can be read.
    Corrupt(&'static str),
    /// The data is valid, or may be, but uses something this crate does not handle.
    Unsupported(&'static str),
    /// A size or depth limit was reached before the data ended.
    LimitExceeded,
    /// Reading a font file failed.
    Io(io::Error),
}

impl fmt::Display for FontError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt(what) => write!(f, "damaged font data: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported font data: {what}"),
            Self::LimitExceeded => f.write_str("font data exceeds a safety limit"),
            Self::Io(_) => f.write_str("could not read the font file"),
        }
    }
}

impl Error for FontError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for FontError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
