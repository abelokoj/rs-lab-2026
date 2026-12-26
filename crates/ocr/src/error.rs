//! Error types for OCR preprocessing, model loading, neural inference, and output generation.

use std::error::Error;
use std::path::PathBuf;
use std::{fmt, io};

use rupdf_core::Cancelled;
use rupdf_core::options::OptionError;
use rupdf_display::{DeviceError, PageError};
use rupdf_output::OutputError;
use rupdf_pdf::writer::WritePdfError;
use rupdf_render::{PixmapError, RenderError};

/// Why an OCR operation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum OcrError {
    /// No installed OCR model weights were found for the requested language in any search location.
    ModelNotInstalled {
        /// Canonical language specification that was requested (for example `"eng"` or `"chi_sim"`).
        language: String,
        /// Directories and sources that were searched locally.
        search_paths: Vec<PathBuf>,
    },
    /// Required `.rten` OCR model files were not found in the specified directory.
    ModelNotFound {
        /// Directory that was searched for `.rten` model files.
        directory: PathBuf,
        /// Expected model filenames that were missing.
        expected_files: Vec<String>,
    },
    /// A model file's SHA-256 digest did not match the manifest.
    ChecksumMismatch {
        /// Logical path or file name of the verified asset.
        path: String,
        /// Expected lowercase hexadecimal SHA-256 digest.
        expected: String,
        /// Computed lowercase hexadecimal SHA-256 digest.
        actual: String,
    },
    /// A model manifest or `Safetensors` weight file is corrupt or unsupported.
    InvalidModelFormat(String),
    /// A language specification string could not be parsed.
    InvalidLanguage(String),
    /// An OCR option string or parameter value is invalid.
    InvalidOptions(String),
    /// An input pixmap, image, or bounding rectangle is invalid or empty.
    InvalidInput(&'static str),
    /// Two neural tensors had incompatible shapes or invalid dimensions.
    TensorShape(String),
    /// An operation would exceed a configured memory, size, or iteration limit.
    LimitExceeded(&'static str),
    /// The caller cancelled the operation through [`rupdf_core::CancelToken`].
    Cancelled,
    /// Reading model files or writing OCR output failed.
    Io(io::Error),
    /// Converting or allocating a [`rupdf_render::Pixmap`] failed.
    Pixmap(PixmapError),
    /// Rendering a page for OCR failed.
    Render(RenderError),
    /// Emitting or replaying display events failed.
    Device(DeviceError),
    /// Reading a page from a [`rupdf_display::PagedDocument`] failed.
    Page(PageError),
    /// Writing a non-PDF output format failed.
    Output(OutputError),
    /// Writing a searchable OCR PDF failed.
    WritePdf(WritePdfError),
}

impl fmt::Display for OcrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelNotInstalled {
                language,
                search_paths,
            } => {
                if search_paths.is_empty() {
                    write!(
                        f,
                        "OCR model for language {language:?} is not installed (no local model directories configured)"
                    )
                } else {
                    let paths: Vec<String> = search_paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect();
                    write!(
                        f,
                        "OCR model for language {language:?} is not installed; searched: {}",
                        paths.join(", ")
                    )
                }
            }
            Self::ModelNotFound {
                directory,
                expected_files,
            } => write!(
                f,
                "OCR model files not found in {}: expected {}",
                directory.display(),
                expected_files.join(", ")
            ),
            Self::ChecksumMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "SHA-256 checksum mismatch for {path:?}: expected {expected}, got {actual}"
            ),
            Self::InvalidModelFormat(detail) => write!(f, "invalid OCR model format: {detail}"),
            Self::InvalidLanguage(spec) => write!(f, "invalid OCR language specification: {spec}"),
            Self::InvalidOptions(detail) => write!(f, "invalid OCR options: {detail}"),
            Self::InvalidInput(detail) => write!(f, "invalid OCR input: {detail}"),
            Self::TensorShape(detail) => write!(f, "incompatible neural tensor shape: {detail}"),
            Self::LimitExceeded(what) => write!(f, "OCR limit exceeded: {what}"),
            Self::Cancelled => f.write_str("OCR operation was cancelled"),
            Self::Io(err) => write!(f, "OCR I/O error: {err}"),
            Self::Pixmap(err) => write!(f, "OCR pixmap error: {err}"),
            Self::Render(err) => write!(f, "OCR page rendering error: {err}"),
            Self::Device(err) => write!(f, "OCR display device error: {err}"),
            Self::Page(err) => write!(f, "OCR document page error: {err}"),
            Self::Output(err) => write!(f, "OCR output writer error: {err}"),
            Self::WritePdf(err) => write!(f, "OCR PDF writer error: {err}"),
        }
    }
}

impl Error for OcrError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Pixmap(err) => Some(err),
            Self::Render(err) => Some(err),
            Self::Device(err) => Some(err),
            Self::Page(err) => Some(err),
            Self::Output(err) => Some(err),
            Self::WritePdf(err) => Some(err),
            Self::ModelNotInstalled { .. }
            | Self::ModelNotFound { .. }
            | Self::ChecksumMismatch { .. }
            | Self::InvalidModelFormat(_)
            | Self::InvalidLanguage(_)
            | Self::InvalidOptions(_)
            | Self::InvalidInput(_)
            | Self::TensorShape(_)
            | Self::LimitExceeded(_)
            | Self::Cancelled => None,
        }
    }
}

impl From<Cancelled> for OcrError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<io::Error> for OcrError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<PixmapError> for OcrError {
    fn from(error: PixmapError) -> Self {
        match error {
            PixmapError::LimitExceeded => Self::LimitExceeded("pixmap memory"),
            other => Self::Pixmap(other),
        }
    }
}

impl From<RenderError> for OcrError {
    fn from(error: RenderError) -> Self {
        match error {
            RenderError::Cancelled => Self::Cancelled,
            RenderError::Pixmap(PixmapError::LimitExceeded) => Self::LimitExceeded("bitmap memory"),
            other => Self::Render(other),
        }
    }
}

impl From<DeviceError> for OcrError {
    fn from(error: DeviceError) -> Self {
        match error {
            DeviceError::Cancelled => Self::Cancelled,
            DeviceError::LimitExceeded(what) => Self::LimitExceeded(what),
            other => Self::Device(other),
        }
    }
}

impl From<PageError> for OcrError {
    fn from(error: PageError) -> Self {
        match error {
            PageError::Cancelled => Self::Cancelled,
            PageError::LimitExceeded(what) => Self::LimitExceeded(what),
            other => Self::Page(other),
        }
    }
}

impl From<OutputError> for OcrError {
    fn from(error: OutputError) -> Self {
        match error {
            OutputError::Cancelled => Self::Cancelled,
            OutputError::LimitExceeded(what) => Self::LimitExceeded(what),
            other => Self::Output(other),
        }
    }
}

impl From<WritePdfError> for OcrError {
    fn from(error: WritePdfError) -> Self {
        match error {
            WritePdfError::Cancelled => Self::Cancelled,
            WritePdfError::LimitExceeded(what) => Self::LimitExceeded(what),
            other => Self::WritePdf(other),
        }
    }
}

impl From<OptionError> for OcrError {
    fn from(error: OptionError) -> Self {
        Self::InvalidOptions(error.to_string())
    }
}

impl From<OcrError> for DeviceError {
    fn from(error: OcrError) -> Self {
        match error {
            OcrError::Cancelled => Self::Cancelled,
            OcrError::LimitExceeded(what) => Self::LimitExceeded(what),
            OcrError::Io(io_err) => Self::Io(io_err),
            other => Self::Other(Box::new(other)),
        }
    }
}
