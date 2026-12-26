//! ICC profiles: reading, evaluating and writing (ICC.1:2022, versions 2 and 4).

mod lut;
mod profile;
mod reader;
mod write;

pub use profile::{IccProfile, IccSpace};
pub(crate) use write::default_cmyk_profile;
pub use write::{
    IccVersion, ProfileModel, ProfileSpec, ToneCurve, adapted_rgb_matrix, write_profile,
};
