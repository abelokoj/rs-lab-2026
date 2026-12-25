//! ICC color management, color spaces, and separations.
//!
//! A [`ColorSpace`] says what color values mean. A [`Converter`] turns values of
//! one space into another through CIE XYZ relative to a D50 white. Device gray and
//! RGB follow the sRGB formulas, and device CMYK uses a built-in ink model, so no
//! profile files are needed; [`DefaultColorSpaces`] replaces any of them.
//!
//! # Examples
//!
//! ```
//! use rupdf_color::{ColorParams, ColorSpace, Converter};
//!
//! # fn main() -> Result<(), rupdf_color::ColorError> {
//! let converter = Converter::new(
//!     &ColorSpace::device_cmyk(),
//!     &ColorSpace::device_rgb(),
//!     ColorParams::default(),
//! )?;
//! let mut rgb = [0.0; 3];
//! converter.convert(&[0.0, 0.0, 0.0, 0.0], &mut rgb);
//! assert!(rgb.iter().all(|v| *v > 0.999));
//! # Ok(())
//! # }
//! ```

mod cmyk;
mod convert;
mod curve;
mod error;
mod icc;
mod math;
mod model;
mod overprint;
mod params;
mod separation;
mod solve;
mod space;

pub use convert::{Converter, ConverterCache, ExtraChannels};
pub use error::ColorError;
pub use icc::{
    IccProfile, IccSpace, IccVersion, ProfileModel, ProfileSpec, ToneCurve, adapted_rgb_matrix,
    write_profile,
};
pub use overprint::{ComponentMask, Destination, PaintSource, overprint_mask};
pub use params::{BlackPoint, ColorParams, Overprint, RenderingIntent};
pub use separation::{
    Separation, SeparationBehavior, SeparationConverter, Separations, SpotFlattener,
};
pub use space::{
    CieParameters, ColorSpace, ColorSpaceKind, DefaultColorSpaces, DeviceNAttributes,
    ProcessColorants, TintTransform,
};

const _: () = {
    const fn assert_shareable<T: Send + Sync + 'static>() {}
    assert_shareable::<ColorSpace>();
    assert_shareable::<ColorSpaceKind>();
    assert_shareable::<CieParameters>();
    assert_shareable::<DefaultColorSpaces>();
    assert_shareable::<DeviceNAttributes>();
    assert_shareable::<ProcessColorants>();
    assert_shareable::<IccSpace>();
    assert_shareable::<Converter>();
    assert_shareable::<ConverterCache>();
    assert_shareable::<ExtraChannels>();
    assert_shareable::<ColorError>();
    assert_shareable::<ColorParams>();
    assert_shareable::<RenderingIntent>();
    assert_shareable::<BlackPoint>();
    assert_shareable::<Overprint>();
    assert_shareable::<IccProfile>();
    assert_shareable::<IccVersion>();
    assert_shareable::<ProfileModel>();
    assert_shareable::<ProfileSpec<'static>>();
    assert_shareable::<ToneCurve>();
    assert_shareable::<ComponentMask>();
    assert_shareable::<Destination<'static>>();
    assert_shareable::<PaintSource>();
    assert_shareable::<Separation>();
    assert_shareable::<SeparationBehavior>();
    assert_shareable::<SeparationConverter>();
    assert_shareable::<Separations>();
    assert_shareable::<SpotFlattener>();
};
