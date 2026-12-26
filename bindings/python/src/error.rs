//! Python exception hierarchy and Rust-to-Python error conversions.

use std::io;

use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyIOError, PyIndexError, PyValueError};
use pyo3::prelude::*;
use rupdf_barcode::BarcodeError;
use rupdf_codec::CodecError;
use rupdf_color::ColorError;
use rupdf_core::archive::ArchiveError;
use rupdf_display::DeviceError;
use rupdf_font::FontError;
use rupdf_ocr::OcrError;
use rupdf_output::OutputError;
use rupdf_pdf::interactive::InteractiveError;
use rupdf_pdf::protect::ProtectError;
use rupdf_pdf::syntax::SyntaxError;
use rupdf_pdf::writer::WritePdfError;
use rupdf_reflow::html::StoryError;
use rupdf_render::{PixmapError, RenderError};

create_exception!(
    _rupdf,
    RuPdfError,
    PyException,
    "Base exception raised by RuPDF operations."
);
create_exception!(
    _rupdf,
    PasswordRequiredError,
    RuPdfError,
    "Raised when an encrypted document requires a password."
);
create_exception!(
    _rupdf,
    WrongPasswordError,
    RuPdfError,
    "Raised when a supplied password is rejected."
);
create_exception!(
    _rupdf,
    CancelledError,
    RuPdfError,
    "Raised when an operation is cancelled via a CancelToken."
);
create_exception!(
    _rupdf,
    LimitExceededError,
    RuPdfError,
    "Raised when a configured memory, bitmap, or nesting limit is exceeded."
);
create_exception!(
    _rupdf,
    UnsupportedFormatError,
    RuPdfError,
    "Raised when a document or media format is unrecognized or unsupported."
);

/// Registers all RuPDF exception classes onto `m`.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("RuPdfError", py.get_type::<RuPdfError>())?;
    m.add(
        "PasswordRequiredError",
        py.get_type::<PasswordRequiredError>(),
    )?;
    m.add("WrongPasswordError", py.get_type::<WrongPasswordError>())?;
    m.add("CancelledError", py.get_type::<CancelledError>())?;
    m.add("LimitExceededError", py.get_type::<LimitExceededError>())?;
    m.add(
        "UnsupportedFormatError",
        py.get_type::<UnsupportedFormatError>(),
    )?;
    Ok(())
}

/// Converts a high-level [`rupdf::Error`] into the most specific Python exception.
pub fn map_rupdf_err(err: rupdf::Error) -> PyErr {
    match err {
        rupdf::Error::Io(io_err) => PyIOError::new_err(io_err.to_string()),
        rupdf::Error::UnrecognizedFormat => UnsupportedFormatError::new_err(err.to_string()),
        rupdf::Error::PasswordRequired => PasswordRequiredError::new_err(err.to_string()),
        rupdf::Error::WrongPassword => WrongPasswordError::new_err(err.to_string()),
        rupdf::Error::Cancelled => CancelledError::new_err(err.to_string()),
        rupdf::Error::LimitExceeded(_) => LimitExceededError::new_err(err.to_string()),
        rupdf::Error::PageOutOfRange { .. } => PyIndexError::new_err(err.to_string()),
        rupdf::Error::InvalidOption(_) | rupdf::Error::Option(_) => {
            PyValueError::new_err(err.to_string())
        }
        other => RuPdfError::new_err(other.to_string()),
    }
}

/// Converts a [`SyntaxError`] into a Python exception.
pub fn map_syntax_err(err: SyntaxError) -> PyErr {
    map_rupdf_err(rupdf::Error::from(err))
}

/// Converts an [`InteractiveError`] into a Python exception.
pub fn map_interactive_err(err: InteractiveError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts a [`ProtectError`] into a Python exception.
pub fn map_protect_err(err: ProtectError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts a [`StoryError`] into a Python exception.
pub fn map_story_err(err: StoryError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts a [`BarcodeError`] into a Python exception.
pub fn map_barcode_err(err: BarcodeError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts an [`OcrError`] into a Python exception.
pub fn map_ocr_err(err: OcrError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts a [`PixmapError`] into a Python exception.
pub fn map_pixmap_err(err: PixmapError) -> PyErr {
    match err {
        PixmapError::LimitExceeded => LimitExceededError::new_err(err.to_string()),
        other => RuPdfError::new_err(other.to_string()),
    }
}

/// Converts a [`RenderError`] into a Python exception.
pub fn map_render_err(err: RenderError) -> PyErr {
    map_rupdf_err(rupdf::Error::from(err))
}

/// Converts a [`ColorError`] into a Python exception.
pub fn map_color_err(err: ColorError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts a [`CodecError`] into a Python exception.
pub fn map_codec_err(err: CodecError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts an [`ArchiveError`] into a Python exception.
pub fn map_archive_err(err: ArchiveError) -> PyErr {
    match err {
        ArchiveError::UnknownFormat | ArchiveError::Unsupported { .. } => {
            UnsupportedFormatError::new_err(err.to_string())
        }
        ArchiveError::TooLarge { .. } => LimitExceededError::new_err(err.to_string()),
        ArchiveError::Io { source, .. } => PyIOError::new_err(source.to_string()),
        other => RuPdfError::new_err(other.to_string()),
    }
}

/// Converts a [`FontError`] into a Python exception.
pub fn map_font_err(err: FontError) -> PyErr {
    RuPdfError::new_err(err.to_string())
}

/// Converts an [`OutputError`] into a Python exception.
pub fn map_output_err(err: OutputError) -> PyErr {
    map_rupdf_err(rupdf::Error::from(err))
}

/// Converts a [`WritePdfError`] into a Python exception.
pub fn map_write_pdf_err(err: WritePdfError) -> PyErr {
    map_rupdf_err(rupdf::Error::from(err))
}

/// Converts a [`DeviceError`] into a Python exception.
pub fn map_device_err(err: DeviceError) -> PyErr {
    map_rupdf_err(rupdf::Error::from(err))
}

/// Converts a [`std::io::Error`] into a Python `OSError`.
pub fn map_io_err(err: io::Error) -> PyErr {
    PyIOError::new_err(err.to_string())
}
