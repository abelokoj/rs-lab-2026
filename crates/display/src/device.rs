//! The interface between producers and consumers of drawing events.

use std::error::Error;
use std::{fmt, io};

use rupdf_core::Cancelled;

use crate::Event;

/// Receives the drawing events of one page.
///
/// Events arrive in painting order and are balanced: every event that opens something is followed
/// by the one that closes it, as [`DisplayList`](crate::DisplayList) guarantees. Producers that
/// read untrusted input should record into a [`DisplayListBuilder`](crate::DisplayListBuilder),
/// which repairs unbalanced input.
pub trait Device {
    /// Handles one event. Unknown events should be ignored.
    ///
    /// # Errors
    ///
    /// Returns [`DeviceError`] when no further events should be sent.
    fn event(&mut self, event: &Event) -> Result<(), DeviceError>;

    /// Handles the end of the page.
    ///
    /// # Errors
    ///
    /// Returns [`DeviceError`] when the page could not be completed.
    fn finish(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}

impl<D: Device + ?Sized> Device for &mut D {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        (**self).event(event)
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        (**self).finish()
    }
}

impl<D: Device + ?Sized> Device for Box<D> {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        (**self).event(event)
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        (**self).finish()
    }
}

/// Why a [`Device`] stopped.
#[derive(Debug)]
#[non_exhaustive]
pub enum DeviceError {
    /// The caller cancelled the work.
    Cancelled,
    /// A size limit was reached.
    LimitExceeded(&'static str),
    /// The device cannot represent something that must not be dropped.
    Unsupported(&'static str),
    /// Writing the output failed.
    Io(io::Error),
    /// Any other failure of the device.
    Other(Box<dyn Error + Send + Sync>),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("drawing was cancelled"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Io(error) => write!(f, "cannot write output: {error}"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl Error for DeviceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Other(error) => error.source(),
            Self::Cancelled | Self::LimitExceeded(_) | Self::Unsupported(_) => None,
        }
    }
}

impl From<io::Error> for DeviceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<Cancelled> for DeviceError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// Sends every event to two devices.
#[derive(Debug, Clone, Default)]
pub struct TeeDevice<A, B> {
    /// Receives each event first.
    pub first: A,
    /// Receives each event second.
    pub second: B,
}

impl<A: Device, B: Device> Device for TeeDevice<A, B> {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        self.first.event(event)?;
        self.second.event(event)
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        self.first.finish()?;
        self.second.finish()
    }
}
