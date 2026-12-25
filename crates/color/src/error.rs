//! The error type of this crate.

use std::error::Error;
use std::fmt;

/// Why a color space or converter could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColorError {
    /// The ICC profile is damaged.
    InvalidProfile(&'static str),
    /// The ICC profile is of a kind that cannot describe page colors.
    UnsupportedProfile(&'static str),
    /// The profile has a different number of components than its user says.
    ComponentMismatch {
        /// The number the caller asked for.
        expected: usize,
        /// The number the profile has.
        found: usize,
    },
    /// Color spaces are based on each other too many levels deep.
    NestingTooDeep,
    /// Spot colors cannot be mixed into this process color space.
    UnsupportedProcessSpace,
}

impl fmt::Display for ColorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProfile(what) => write!(f, "invalid ICC profile: {what}"),
            Self::UnsupportedProfile(what) => write!(f, "unsupported ICC profile: {what}"),
            Self::ComponentMismatch { expected, found } => {
                write!(f, "ICC profile has {found} components, expected {expected}")
            }
            Self::NestingTooDeep => f.write_str("color spaces are nested too deeply"),
            Self::UnsupportedProcessSpace => {
                f.write_str("process color space is not gray, RGB or CMYK")
            }
        }
    }
}

impl Error for ColorError {}
