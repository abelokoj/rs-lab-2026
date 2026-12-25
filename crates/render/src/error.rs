//! The error types of this crate.

use std::error::Error;
use std::fmt;

use rupdf_color::ColorError;
use rupdf_core::Cancelled;
use rupdf_display::DeviceError;

/// Why a [`Pixmap`](crate::Pixmap) could not be made or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PixmapError {
    /// The area has no pixels, or lies too far from the origin.
    InvalidArea,
    /// The samples would take more memory than the caller allows.
    LimitExceeded,
    /// There are more than 64 colorants, or none.
    TooManyColorants,
    /// The operation does not work in this color space.
    UnsupportedSpace,
    /// The samples given do not fit the size of the pixmap.
    WrongSampleCount,
    /// Two pixmaps differ in size, color space, or depth.
    FormatMismatch,
    /// A color conversion could not be set up.
    Color(ColorError),
}

impl fmt::Display for PixmapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArea => f.write_str("pixmap area is empty or out of range"),
            Self::LimitExceeded => f.write_str("pixmap exceeds the memory limit"),
            Self::TooManyColorants => f.write_str("pixmap needs 1 to 64 colorants"),
            Self::UnsupportedSpace => f.write_str("operation does not support this color space"),
            Self::WrongSampleCount => f.write_str("sample count does not match the pixmap size"),
            Self::FormatMismatch => f.write_str("pixmaps have different formats"),
            Self::Color(error) => write!(f, "cannot convert colors: {error}"),
        }
    }
}

impl Error for PixmapError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Color(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ColorError> for PixmapError {
    fn from(error: ColorError) -> Self {
        Self::Color(error)
    }
}

/// Why a page could not be rendered.
#[derive(Debug)]
#[non_exhaustive]
pub enum RenderError {
    /// The caller cancelled the work.
    Cancelled,
    /// The output pixmap could not be made.
    Pixmap(PixmapError),
    /// Drawing stopped, or the receiver of finished bands failed.
    Device(DeviceError),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("rendering was cancelled"),
            Self::Pixmap(error) => write!(f, "cannot create the output: {error}"),
            Self::Device(error) => write!(f, "cannot draw the page: {error}"),
        }
    }
}

impl Error for RenderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::Pixmap(error) => Some(error),
            Self::Device(error) => Some(error),
        }
    }
}

impl From<PixmapError> for RenderError {
    fn from(error: PixmapError) -> Self {
        Self::Pixmap(error)
    }
}

impl From<DeviceError> for RenderError {
    fn from(error: DeviceError) -> Self {
        match error {
            DeviceError::Cancelled => Self::Cancelled,
            other => Self::Device(other),
        }
    }
}

impl From<Cancelled> for RenderError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// Reports a failed pixmap from inside a device.
pub(crate) fn device_error(error: PixmapError) -> DeviceError {
    match error {
        PixmapError::LimitExceeded => DeviceError::LimitExceeded("bitmap memory"),
        other => DeviceError::Other(Box::new(other)),
    }
}
