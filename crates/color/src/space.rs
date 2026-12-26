//! Color spaces.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

use rupdf_codec::crypto;

use crate::cmyk;
use crate::curve::Curve;
use crate::error::ColorError;
use crate::icc::{
    IccProfile, IccSpace, IccVersion, ProfileModel, ProfileSpec, ToneCurve, default_cmyk_profile,
    write_profile,
};
use crate::math::{
    D50, Mat3, Xyz, adaptation, clean, copy, diagonal, first_three, invert, lab_to_relative, mul,
    mul_vec, narrow, relative_to_lab, widen, with_buffer, xyz_to_lab,
};
use crate::model::{GrayModel, GrayScale, MatrixModel, usable_gamma, usable_white};
use crate::params::RenderingIntent;
use crate::solve::nearest_inputs;

/// How many color spaces may be based on each other.
pub(crate) const MAX_NESTING: usize = 8;

/// The family a [`ColorSpace`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColorSpaceKind {
    /// Device gray.
    Gray,
    /// Device RGB.
    Rgb,
    /// Device RGB with blue first, as some screens store it.
    Bgr,
    /// Device CMYK.
    Cmyk,
    /// CIE L*a*b* with its own white point.
    Lab,
    /// CIE-based gray.
    CalGray,
    /// CIE-based RGB.
    CalRgb,
    /// Defined by an ICC profile.
    Icc,
    /// A table of colors of another space.
    Indexed,
    /// One named ink.
    Separation,
    /// Several named inks.
    DeviceN,
}

/// Turns ink amounts into a color of the alternate space of a `Separation` or `DeviceN` space.
pub trait TintTransform: Send + Sync {
    /// Reads one value in `0..=1` per ink and writes one value per alternate component.
    fn eval(&self, input: &[f32], output: &mut [f32]);
}

/// The numbers that define a `Lab`, `CalGray` or `CalRGB` space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CieParameters {
    /// XYZ of the diffuse white.
    pub white: [f32; 3],
    /// XYZ of the diffuse black. Kept for writing; conversions do not use it.
    pub black: [f32; 3],
    /// One exponent per component; gray uses the first, L*a*b* none.
    pub gamma: [f32; 3],
    /// Linear RGB to XYZ in the order PDF writes it: `[XA YA ZA XB YB ZB XC YC ZC]`.
    pub matrix: [f32; 9],
    /// Lowest and highest a*, then lowest and highest b*.
    pub range: [f32; 4],
}

/// The process inks inside an `NChannel` space.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessColorants {
    /// The space the process inks belong to.
    pub space: ColorSpace,
    /// The colorant name used for each component of `space`.
    pub names: Vec<String>,
}

/// The optional attributes of a `DeviceN` space.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeviceNAttributes {
    /// Whether the subtype is `NChannel`, so inks may be handled one by one.
    pub n_channel: bool,
    /// The process inks, when some colorants are process inks.
    pub process: Option<ProcessColorants>,
    /// A `Separation` space for single inks, by colorant name.
    pub colorants: Vec<(String, ColorSpace)>,
}

/// What color values mean. Cheap to clone and safe to share between threads.
///
/// Two spaces are equal when their definitions are, except that spaces with a
/// [`TintTransform`] are only equal to their own clones.
#[derive(Clone)]
pub struct ColorSpace(Arc<Inner>);

struct Inner {
    kind: ColorSpaceKind,
    components: usize,
    id: [u8; 32],
    /// 1 for a space that is not based on another.
    depth: usize,
    data: Data,
}

enum Data {
    Gray(GrayModel, Option<CieParameters>),
    Rgb(Box<MatrixModel>, Option<CieParameters>),
    Cmyk,
    Lab {
        cie: CieParameters,
        /// White-relative values to D50 XYZ, and back.
        to_d50: Mat3,
        from_d50: Mat3,
    },
    Icc(Box<IccProfile>),
    Indexed(Palette),
    Tint(Tint),
}

struct Palette {
    base: ColorSpace,
    high: u8,
    table: Arc<[u8]>,
    /// L*a*b* of every entry, for finding the nearest one.
    lab: OnceLock<Vec<[f32; 3]>>,
}

struct Tint {
    names: Vec<String>,
    alternate: ColorSpace,
    transform: Arc<dyn TintTransform>,
    /// Tells apart transforms, whose contents cannot be compared.
    transform_id: u64,
    attributes: Option<DeviceNAttributes>,
}

/// Whether more of a component makes a color lighter or darker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Polarity {
    Additive,
    Subtractive,
}

/// Special meanings of colorant names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Marking {
    /// Ordinary colorants.
    Normal,
    /// `All`: every colorant of the device.
    Registration,
    /// Only `None`: nothing is ever painted.
    Nothing,
}

static GRAY: LazyLock<ColorSpace> = LazyLock::new(|| {
    let data = Data::Gray(GrayModel::srgb(), None);
    ColorSpace::new(ColorSpaceKind::Gray, 1, &[], data)
});
static RGB: LazyLock<ColorSpace> = LazyLock::new(|| {
    let data = Data::Rgb(Box::new(MatrixModel::srgb()), None);
    ColorSpace::new(ColorSpaceKind::Rgb, 3, &[], data)
});
static BGR: LazyLock<ColorSpace> = LazyLock::new(|| {
    let data = Data::Rgb(Box::new(MatrixModel::srgb()), None);
    ColorSpace::new(ColorSpaceKind::Bgr, 3, &[], data)
});
static CMYK: LazyLock<ColorSpace> =
    LazyLock::new(|| ColorSpace::new(ColorSpaceKind::Cmyk, 4, &[], Data::Cmyk));

/// Makes the next number for a tint transform.
fn next_transform_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn float_bytes(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

impl ColorSpace {
    /// Builds a space whose identity is the digest of its kind and `parts`.
    fn new(kind: ColorSpaceKind, components: usize, parts: &[&[u8]], data: Data) -> Self {
        let mut key = format!("{kind:?}").into_bytes();
        for part in parts {
            key.extend((part.len() as u64).to_le_bytes());
            key.extend(*part);
        }
        let depth = match &data {
            Data::Indexed(palette) => palette.base.0.depth.saturating_add(1),
            Data::Tint(tint) => {
                let attributes = tint.attributes.iter();
                let nested = attributes.flat_map(|a| a.colorants.iter().map(|(_, space)| space));
                nested
                    .chain([&tint.alternate])
                    .map(|space| space.0.depth)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1)
            }
            _ => 1,
        };
        Self(Arc::new(Inner {
            kind,
            components,
            id: crypto::sha256(&key),
            depth,
            data,
        }))
    }

    /// Device gray, shown with the sRGB tone curve.
    #[must_use]
    pub fn device_gray() -> Self {
        GRAY.clone()
    }

    /// Device RGB, shown as sRGB.
    #[must_use]
    pub fn device_rgb() -> Self {
        RGB.clone()
    }

    /// Device RGB with its components in the order blue, green, red.
    #[must_use]
    pub fn device_bgr() -> Self {
        BGR.clone()
    }

    /// Device CMYK, shown with a built-in model of offset printing inks.
    #[must_use]
    pub fn device_cmyk() -> Self {
        CMYK.clone()
    }

    /// CIE L*a*b* relative to `white`.
    ///
    /// `range` holds the lowest and highest a*, then b*. A white that is not positive
    /// becomes D50, and a damaged range becomes -100 to 100.
    #[must_use]
    pub fn lab(white: [f32; 3], black: [f32; 3], range: [f32; 4]) -> Self {
        let white = usable_white(white);
        let pair = |lo: f32, hi: f32| -> [f32; 2] {
            if lo.is_finite() && hi.is_finite() && lo < hi {
                [lo, hi]
            } else {
                [-100.0, 100.0]
            }
        };
        let [a, b] = [pair(range[0], range[1]), pair(range[2], range[3])];
        let cie = CieParameters {
            white,
            black,
            gamma: [1.0; 3],
            matrix: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            range: [a[0], a[1], b[0], b[1]],
        };
        let to_d50 = mul(&white_to_d50(white), &diagonal(widen(&white)));
        let from_d50 = invert(&to_d50).unwrap_or_else(|| diagonal([1.0; 3]));
        let parts: [&[u8]; 2] = [&float_bytes(&white), &float_bytes(&cie.range)];
        Self::new(
            ColorSpaceKind::Lab,
            3,
            &parts,
            Data::Lab {
                cie,
                to_d50: narrow(&to_d50),
                from_d50: narrow(&from_d50),
            },
        )
    }

    /// CIE-based gray: luminance is the component raised to `gamma`.
    ///
    /// A white that is not positive becomes D50, and such a gamma becomes 1.
    #[must_use]
    pub fn cal_gray(white: [f32; 3], black: [f32; 3], gamma: f32) -> Self {
        let (white, gamma) = (usable_white(white), usable_gamma(gamma));
        let cie = CieParameters {
            white,
            black,
            gamma: [gamma; 3],
            matrix: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            range: [0.0; 4],
        };
        let model = GrayModel::new(Curve::Gamma(gamma), GrayScale::Luminance);
        let parts: [&[u8]; 2] = [&float_bytes(&white), &gamma.to_le_bytes()];
        Self::new(
            ColorSpaceKind::CalGray,
            1,
            &parts,
            Data::Gray(model, Some(cie)),
        )
    }

    /// CIE-based RGB: each component is raised to its gamma, then `matrix` gives XYZ.
    ///
    /// `matrix` is in PDF order, `[XA YA ZA XB YB ZB XC YC ZC]`. A white that is not
    /// positive becomes D50, such a gamma becomes 1, and a matrix that is not finite
    /// becomes the identity.
    #[must_use]
    pub fn cal_rgb(white: [f32; 3], black: [f32; 3], gamma: [f32; 3], matrix: [f32; 9]) -> Self {
        let (white, gamma) = (usable_white(white), gamma.map(usable_gamma));
        let matrix = if matrix.iter().all(|v| v.is_finite()) {
            matrix
        } else {
            [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        };
        let cie = CieParameters {
            white,
            black,
            gamma,
            matrix,
            range: [0.0; 4],
        };
        let rows: [f32; 9] = std::array::from_fn(|i| matrix[i % 3 * 3 + i / 3]);
        let adapted = mul(&white_to_d50(white), &widen(&rows));
        let model = MatrixModel::new(gamma.map(Curve::Gamma), &adapted);
        let parts: [&[u8]; 3] = [
            &float_bytes(&white),
            &float_bytes(&gamma),
            &float_bytes(&matrix),
        ];
        Self::new(
            ColorSpaceKind::CalRgb,
            3,
            &parts,
            Data::Rgb(Box::new(model), Some(cie)),
        )
    }

    /// The space described by an ICC profile, which must have `components` channels.
    ///
    /// # Errors
    ///
    /// Returns an error when the profile cannot be used or has another number of
    /// channels. [`Self::from_icc_or_device`] replaces such profiles instead.
    pub fn from_icc(profile: &[u8], components: usize) -> Result<Self, ColorError> {
        let profile = IccProfile::parse(profile)?;
        let found = profile.components();
        if found != components {
            return Err(ColorError::ComponentMismatch {
                expected: components,
                found,
            });
        }
        let digest = profile.sha256();
        Ok(Self::new(
            ColorSpaceKind::Icc,
            components,
            &[&digest],
            Data::Icc(Box::new(profile)),
        ))
    }

    /// As [`Self::from_icc`], but replaces an unusable profile by a device space.
    ///
    /// Returns the space and any warnings. One component gives gray, 3 RGB and 4 CMYK.
    ///
    /// # Errors
    ///
    /// Returns the profile's error when no device space has that many components.
    pub fn from_icc_or_device(
        profile: &[u8],
        components: usize,
    ) -> Result<(Self, Vec<String>), ColorError> {
        let error = match Self::from_icc(profile, components) {
            Ok(space) => {
                let warnings = space
                    .icc_profile()
                    .map(|p| p.warnings().to_vec())
                    .unwrap_or_default();
                return Ok((space, warnings));
            }
            Err(error) => error,
        };
        let space = match components {
            1 => Self::device_gray(),
            3 => Self::device_rgb(),
            4 => Self::device_cmyk(),
            _ => return Err(error),
        };
        let warning = format!("{error}; using device color with {components} components");
        Ok((space, vec![warning]))
    }

    /// A table of colors of `base`, for the indexes `0..=high`.
    ///
    /// `table` holds one byte per component of `base` for each entry; missing bytes
    /// count as 0.
    #[must_use]
    pub fn indexed(base: Self, high: u8, table: impl Into<Arc<[u8]>>) -> Self {
        let table: Arc<[u8]> = table.into();
        let id = base.0.id;
        let palette = Palette {
            base,
            high,
            table: Arc::clone(&table),
            lab: OnceLock::new(),
        };
        let parts: [&[u8]; 3] = [&id, &[high], &table];
        Self::new(ColorSpaceKind::Indexed, 1, &parts, Data::Indexed(palette))
    }

    /// One named ink, or several when `names` holds more than one.
    ///
    /// `tint` converts ink amounts to `alternate`, for devices without these inks. No
    /// names at all means the single colorant `None`.
    #[must_use]
    pub fn separation(names: Vec<String>, alternate: Self, tint: Arc<dyn TintTransform>) -> Self {
        Self::tinted(names, alternate, tint, next_transform_id(), None)
    }

    /// As [`Self::separation`], with the attributes of a `DeviceN` space.
    #[must_use]
    pub fn device_n(
        names: Vec<String>,
        alternate: Self,
        tint: Arc<dyn TintTransform>,
        attributes: DeviceNAttributes,
    ) -> Self {
        Self::tinted(
            names,
            alternate,
            tint,
            next_transform_id(),
            Some(attributes),
        )
    }

    fn tinted(
        mut names: Vec<String>,
        alternate: Self,
        transform: Arc<dyn TintTransform>,
        transform_id: u64,
        attributes: Option<DeviceNAttributes>,
    ) -> Self {
        if names.is_empty() {
            names.push("None".to_owned());
        }
        let kind = if names.len() == 1 && attributes.is_none() {
            ColorSpaceKind::Separation
        } else {
            ColorSpaceKind::DeviceN
        };
        // Names and attributes always travel with the same transform.
        let id = alternate.0.id;
        let parts: [&[u8]; 2] = [&transform_id.to_le_bytes(), &id];
        let components = names.len();
        let tint = Tint {
            names,
            alternate,
            transform,
            transform_id,
            attributes,
        };
        Self::new(kind, components, &parts, Data::Tint(tint))
    }

    /// The family of this space.
    #[must_use]
    pub fn kind(&self) -> ColorSpaceKind {
        self.0.kind
    }

    /// The number of components of a color.
    #[must_use]
    pub fn components(&self) -> usize {
        self.0.components
    }

    /// The color PDF selects when this space becomes current.
    #[must_use]
    pub fn default_color(&self) -> Vec<f32> {
        match self.0.kind {
            ColorSpaceKind::Cmyk => vec![0.0, 0.0, 0.0, 1.0],
            ColorSpaceKind::Separation | ColorSpaceKind::DeviceN => vec![1.0; self.components()],
            _ => (0..self.components())
                .map(|c| {
                    let (lo, hi) = self.component_range(c);
                    clean(0.0, lo, hi)
                })
                .collect(),
        }
    }

    /// Lowest and highest value of a component; sample 0 and the largest sample map to these.
    ///
    /// Indexes run from 0 to 255 regardless of the size of the table.
    #[must_use]
    pub fn component_range(&self, component: usize) -> (f32, f32) {
        match &self.0.data {
            Data::Lab { cie, .. } => match component {
                0 => (0.0, 100.0),
                1 => (cie.range[0], cie.range[1]),
                _ => (cie.range[2], cie.range[3]),
            },
            Data::Icc(profile) => profile.space().range(component),
            Data::Indexed(_) => (0.0, 255.0),
            _ => (0.0, 1.0),
        }
    }

    /// The space this one is based on: the base of a table or the alternate of named inks.
    #[must_use]
    pub fn base(&self) -> Option<&Self> {
        match &self.0.data {
            Data::Indexed(palette) => Some(&palette.base),
            Data::Tint(tint) => Some(&tint.alternate),
            _ => None,
        }
    }

    /// The ink names of a `Separation` or `DeviceN` space; empty for others.
    #[must_use]
    pub fn colorants(&self) -> &[String] {
        match &self.0.data {
            Data::Tint(tint) => &tint.names,
            _ => &[],
        }
    }

    /// The attributes given to [`Self::device_n`].
    #[must_use]
    pub fn attributes(&self) -> Option<&DeviceNAttributes> {
        match &self.0.data {
            Data::Tint(tint) => tint.attributes.as_ref(),
            _ => None,
        }
    }

    /// The highest index and the bytes of a color table.
    #[must_use]
    pub fn palette(&self) -> Option<(u8, &[u8])> {
        match &self.0.data {
            Data::Indexed(palette) => Some((palette.high, &palette.table)),
            _ => None,
        }
    }

    /// The profile of an ICC space.
    #[must_use]
    pub fn icc_profile(&self) -> Option<&IccProfile> {
        match &self.0.data {
            Data::Icc(profile) => Some(profile),
            _ => None,
        }
    }

    /// The definition of a `Lab`, `CalGray` or `CalRGB` space.
    #[must_use]
    pub fn cie_parameters(&self) -> Option<&CieParameters> {
        match &self.0.data {
            Data::Lab { cie, .. } => Some(cie),
            Data::Gray(_, cie) | Data::Rgb(_, cie) => cie.as_ref(),
            _ => None,
        }
    }

    /// Whether colors are amounts of cyan, magenta, yellow and black ink.
    #[must_use]
    pub fn is_cmyk(&self) -> bool {
        match &self.0.data {
            Data::Cmyk => true,
            Data::Icc(profile) => profile.space() == IccSpace::Cmyk,
            _ => false,
        }
    }

    /// An ICC profile for this space, to embed in an output file.
    ///
    /// An ICC space returns its own profile. Gray, RGB, CMYK, `CalGray`, `CalRGB` and
    /// `Lab` spaces get a new one; the profile of a `Lab` space is always relative to
    /// D50. Other spaces have none.
    #[must_use]
    pub fn to_icc(&self, version: IccVersion) -> Option<Vec<u8>> {
        let (description, model) = match (&self.0.data, self.0.kind) {
            (Data::Icc(profile), _) => return Some(profile.data().to_vec()),
            (Data::Cmyk, _) => return Some(default_cmyk_profile(version).to_vec()),
            (Data::Gray(_, None), _) => (
                "Gray with sRGB tone curve",
                ProfileModel::Gray {
                    curve: ToneCurve::Srgb,
                },
            ),
            (Data::Gray(_, Some(cie)), _) => (
                "Calibrated gray",
                ProfileModel::Gray {
                    curve: ToneCurve::Gamma(cie.gamma[0]),
                },
            ),
            (Data::Rgb(_, None), ColorSpaceKind::Rgb) => ("sRGB", ProfileModel::srgb()),
            (Data::Rgb(model, Some(cie)), _) => {
                let sum: f32 = cie.white.iter().sum();
                (
                    "Calibrated RGB",
                    ProfileModel::Rgb {
                        matrix: model.matrix,
                        curves: cie.gamma.map(ToneCurve::Gamma),
                        white: [cie.white[0] / sum, cie.white[1] / sum],
                    },
                )
            }
            (Data::Lab { .. }, _) => ("Lab D50", ProfileModel::Lab),
            _ => return None,
        };
        Some(write_profile(&ProfileSpec {
            version,
            description,
            model,
        }))
    }

    /// Digest that is equal for equal spaces.
    pub(crate) fn id(&self) -> [u8; 32] {
        self.0.id
    }

    pub(crate) fn depth(&self) -> usize {
        self.0.depth
    }

    /// Rough memory use in bytes.
    pub(crate) fn cost(&self) -> usize {
        let own = match &self.0.data {
            // 8-bit tables are widened and curves become floats.
            Data::Icc(profile) => profile.data().len().saturating_mul(4),
            Data::Indexed(palette) => palette.table.len(),
            _ => 0,
        };
        let base = self.base().map_or(0, Self::cost);
        own.saturating_add(base).saturating_add(1024)
    }

    /// Paper white for the absolute intent, relative to a perfect reflector.
    pub(crate) fn media_white(&self) -> Xyz {
        match (&self.0.data, self.base()) {
            (Data::Icc(profile), _) => profile.white(),
            (_, Some(base)) => base.media_white(),
            _ => D50,
        }
    }

    /// Luminance of the darkest color, for black-point compensation.
    pub(crate) fn black_luminance(&self, intent: RenderingIntent) -> f32 {
        match (&self.0.data, self.base()) {
            (Data::Icc(profile), _) => profile.black_luminance(intent),
            (_, Some(base)) => base.black_luminance(intent),
            _ => 0.0,
        }
    }

    pub(crate) fn polarity(&self) -> Option<Polarity> {
        match &self.0.data {
            Data::Gray(..) | Data::Rgb(..) => Some(Polarity::Additive),
            Data::Cmyk | Data::Tint(_) => Some(Polarity::Subtractive),
            Data::Icc(profile) => match profile.space() {
                IccSpace::Gray | IccSpace::Rgb => Some(Polarity::Additive),
                IccSpace::Cmyk | IccSpace::Cmy => Some(Polarity::Subtractive),
                _ => None,
            },
            Data::Lab { .. } | Data::Indexed(_) => None,
        }
    }

    pub(crate) fn marking(&self) -> Marking {
        let names = self.colorants();
        if names.is_empty() {
            Marking::Normal
        } else if names.iter().all(|name| name == "None") {
            Marking::Nothing
        } else if names.len() == 1 && names[0] == "All" {
            Marking::Registration
        } else {
            Marking::Normal
        }
    }

    /// The curves and matrix that alone turn device values into XYZ.
    pub(crate) fn source_matrix(&self) -> Option<&MatrixModel> {
        match &self.0.data {
            Data::Rgb(model, _) => Some(model),
            Data::Icc(profile) => profile.source_matrix(),
            _ => None,
        }
    }

    /// The curves and matrix that alone turn XYZ into device values.
    pub(crate) fn target_matrix(&self) -> Option<&MatrixModel> {
        match &self.0.data {
            Data::Rgb(model, _) => Some(model),
            Data::Icc(profile) => profile.target_matrix(),
            _ => None,
        }
    }

    /// Clamps `input` into `out`; missing values count as 0.
    pub(crate) fn clean_input(&self, input: &[f32], out: &mut [f32]) {
        for (component, value) in out.iter_mut().enumerate() {
            let (lo, hi) = self.component_range(component);
            *value = clean(input.get(component).copied().unwrap_or(0.0), lo, hi);
        }
    }

    /// Writes the base color of table entry `index`; does nothing for other spaces.
    pub(crate) fn palette_entry(&self, index: f32, out: &mut [f32]) {
        let Data::Indexed(palette) = &self.0.data else {
            return;
        };
        let index = clean(index, 0.0, f32::from(palette.high)).round() as usize;
        let start = index * palette.base.components();
        for (component, value) in out.iter_mut().enumerate() {
            let byte = palette.table.get(start + component).copied().unwrap_or(0);
            let (lo, hi) = palette.base.component_range(component);
            *value = lo + (hi - lo) * f32::from(byte) / 255.0;
        }
    }

    /// Runs the tint transform; the result is clamped to the alternate space.
    pub(crate) fn eval_tint(&self, input: &[f32], out: &mut [f32]) {
        if let Data::Tint(tint) = &self.0.data {
            tint.transform.eval(input, out);
            for (component, value) in out.iter_mut().enumerate() {
                let (lo, hi) = tint.alternate.component_range(component);
                *value = clean(*value, lo, hi);
            }
        }
    }

    /// Converts clean values to D50 XYZ, relative to the paper white.
    pub(crate) fn to_xyz(&self, color: &[f32], intent: RenderingIntent) -> Xyz {
        match &self.0.data {
            Data::Gray(model, _) => model.to_xyz(first_three(color)[0]),
            Data::Rgb(model, _) => {
                let mut rgb = first_three(color);
                if self.0.kind == ColorSpaceKind::Bgr {
                    rgb.reverse();
                }
                model.to_xyz(rgb)
            }
            Data::Cmyk => {
                let mut inks = [0.0; 4];
                copy(&mut inks, color);
                cmyk::to_xyz(inks)
            }
            Data::Lab { to_d50, .. } => mul_vec(to_d50, lab_to_relative(first_three(color))),
            Data::Icc(profile) => profile.to_xyz(color, intent),
            Data::Indexed(palette) => with_buffer(palette.base.components(), |entry| {
                self.palette_entry(first_three(color)[0], entry);
                palette.base.to_xyz(entry, intent)
            }),
            Data::Tint(tint) => with_buffer(tint.alternate.components(), |alternate| {
                self.eval_tint(color, alternate);
                tint.alternate.to_xyz(alternate, intent)
            }),
        }
    }

    /// Converts D50 XYZ to the nearest color of this space.
    #[expect(
        clippy::wrong_self_convention,
        reason = "converts D50 XYZ into this color space, pairing with to_xyz"
    )]
    pub(crate) fn from_xyz(&self, xyz: Xyz, intent: RenderingIntent, out: &mut [f32]) {
        let direct = match &self.0.data {
            Data::Gray(model, _) => {
                copy(out, &[model.from_xyz(xyz)]);
                true
            }
            Data::Rgb(model, _) => match model.from_xyz(xyz) {
                Some(mut rgb) => {
                    if self.0.kind == ColorSpaceKind::Bgr {
                        rgb.reverse();
                    }
                    copy(out, &rgb);
                    true
                }
                None => false,
            },
            Data::Cmyk => {
                copy(out, &cmyk::from_xyz(xyz));
                true
            }
            Data::Lab { from_d50, .. } => {
                copy(out, &relative_to_lab(mul_vec(from_d50, xyz)));
                true
            }
            Data::Icc(profile) => profile.from_xyz(xyz, intent, out),
            Data::Indexed(palette) => {
                copy(out, &[self.nearest_entry(palette, xyz)]);
                true
            }
            Data::Tint(_) => false,
        };
        if !direct {
            nearest_inputs(xyz, out, |unit| {
                with_buffer(unit.len(), |color| {
                    for (component, (value, unit)) in color.iter_mut().zip(unit).enumerate() {
                        let (lo, hi) = self.component_range(component);
                        *value = lo + (hi - lo) * unit;
                    }
                    self.to_xyz(color, intent)
                })
            });
            for (component, value) in out.iter_mut().enumerate() {
                let (lo, hi) = self.component_range(component);
                *value = lo + (hi - lo) * *value;
            }
        }
        for (component, value) in out.iter_mut().enumerate() {
            let (lo, hi) = self.component_range(component);
            *value = clean(*value, lo, hi);
        }
    }

    fn nearest_entry(&self, palette: &Palette, xyz: Xyz) -> f32 {
        let entries = palette.lab.get_or_init(|| {
            (0..=palette.high)
                .map(|i| {
                    xyz_to_lab(self.to_xyz(&[f32::from(i)], RenderingIntent::RelativeColorimetric))
                })
                .collect()
        });
        let goal = xyz_to_lab(xyz);
        let distance =
            |lab: &[f32; 3]| -> f32 { lab.iter().zip(goal).map(|(a, b)| (a - b) * (a - b)).sum() };
        let nearest = entries
            .iter()
            .enumerate()
            .min_by(|a, b| distance(a.1).total_cmp(&distance(b.1)));
        nearest.map_or(0.0, |(index, _)| index as f32)
    }
}

fn white_to_d50(white: [f32; 3]) -> [f64; 9] {
    adaptation(widen(&white), widen(&D50))
}

impl PartialEq for ColorSpace {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl Eq for ColorSpace {}

impl Hash for ColorSpace {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.id.hash(state);
    }
}

impl fmt::Debug for ColorSpace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("ColorSpace");
        out.field("kind", &self.0.kind)
            .field("components", &self.0.components);
        if let Some(profile) = self.icc_profile() {
            out.field("profile", profile);
        }
        if !self.colorants().is_empty() {
            out.field("colorants", &self.colorants());
        }
        if let Some(base) = self.base() {
            out.field("base", &base.kind());
        }
        out.finish_non_exhaustive()
    }
}

/// The spaces that stand in for the device spaces of a page.
///
/// Holds `DefaultGray`, `DefaultRGB`, `DefaultCMYK` and the output intent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DefaultColorSpaces {
    /// Replaces device gray.
    pub gray: Option<ColorSpace>,
    /// Replaces device RGB.
    pub rgb: Option<ColorSpace>,
    /// Replaces device CMYK.
    pub cmyk: Option<ColorSpace>,
    /// Replaces the device space with as many components, unless a default above does.
    pub output_intent: Option<ColorSpace>,
}

impl DefaultColorSpaces {
    /// Replaces device spaces, also inside color tables and alternate spaces.
    ///
    /// A replacement with the wrong number of components is ignored.
    #[must_use]
    pub fn resolve(&self, space: &ColorSpace) -> ColorSpace {
        // Nothing can be replaced below this depth, because converters refuse it anyway.
        if space.depth() > MAX_NESTING {
            return space.clone();
        }
        let default = match space.kind() {
            ColorSpaceKind::Gray => &self.gray,
            ColorSpaceKind::Rgb => &self.rgb,
            ColorSpaceKind::Cmyk => &self.cmyk,
            _ => return self.resolve_base(space),
        };
        [default, &self.output_intent]
            .into_iter()
            .flatten()
            .find(|replacement| replacement.components() == space.components())
            .unwrap_or(space)
            .clone()
    }

    fn resolve_base(&self, space: &ColorSpace) -> ColorSpace {
        let Some(base) = space.base() else {
            return space.clone();
        };
        let resolved = self.resolve(base);
        if resolved == *base {
            return space.clone();
        }
        match &space.0.data {
            Data::Indexed(palette) => {
                ColorSpace::indexed(resolved, palette.high, Arc::clone(&palette.table))
            }
            Data::Tint(tint) => ColorSpace::tinted(
                tint.names.clone(),
                resolved,
                Arc::clone(&tint.transform),
                tint.transform_id,
                tint.attributes.clone(),
            ),
            _ => space.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Halve;

    impl TintTransform for Halve {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            output.fill(1.0 - input[0] / 2.0);
        }
    }

    #[test]
    fn equality_follows_the_definition() {
        let white = [0.9505, 1.0, 1.089];
        let a = ColorSpace::cal_gray(white, [0.0; 3], 2.2);
        assert_eq!(a, ColorSpace::cal_gray(white, [0.0; 3], 2.2));
        assert_ne!(a, ColorSpace::cal_gray(white, [0.0; 3], 1.8));
        assert_ne!(ColorSpace::device_rgb(), ColorSpace::device_bgr());

        let make = || {
            let names = vec!["Gold".to_owned()];
            ColorSpace::separation(names, ColorSpace::device_rgb(), Arc::new(Halve))
        };
        let spot = make();
        assert_eq!(spot, spot.clone());
        assert_ne!(spot, make());
    }

    #[test]
    fn default_colors() {
        assert_eq!(
            ColorSpace::device_cmyk().default_color(),
            [0.0, 0.0, 0.0, 1.0]
        );
        let lab = ColorSpace::lab(D50, [0.0; 3], [10.0, 20.0, -20.0, -10.0]);
        assert_eq!(lab.default_color(), [0.0, 10.0, -10.0]);
        let names = vec!["A".to_owned(), "B".to_owned()];
        let spots = ColorSpace::separation(names, ColorSpace::device_rgb(), Arc::new(Halve));
        assert_eq!(spots.default_color(), [1.0, 1.0]);
        assert_eq!(spots.kind(), ColorSpaceKind::DeviceN);
    }

    #[test]
    fn damaged_numbers_are_replaced() {
        let lab = ColorSpace::lab([f32::NAN; 3], [0.0; 3], [5.0, -5.0, f32::INFINITY, 0.0]);
        assert_eq!(lab.component_range(1), (-100.0, 100.0));
        let rgb = ColorSpace::cal_rgb([0.0; 3], [0.0; 3], [f32::NAN; 3], [f32::NAN; 9]);
        let xyz = rgb.to_xyz(&[1.0; 3], RenderingIntent::Perceptual);
        assert!(xyz.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn broken_profile_becomes_a_device_space() {
        let (space, warnings) = ColorSpace::from_icc_or_device(b"junk", 4).expect("fallback");
        assert_eq!(space, ColorSpace::device_cmyk());
        assert_eq!(warnings.len(), 1);
        assert!(ColorSpace::from_icc_or_device(b"junk", 5).is_err());
    }

    #[test]
    fn defaults_reach_into_other_spaces() {
        let gray = ColorSpace::cal_gray(D50, [0.0; 3], 2.2);
        let defaults = DefaultColorSpaces {
            gray: Some(gray.clone()),
            rgb: Some(gray.clone()),
            ..DefaultColorSpaces::default()
        };
        assert_eq!(defaults.resolve(&ColorSpace::device_gray()), gray);
        // Wrong number of components.
        let rgb = ColorSpace::device_rgb();
        assert_eq!(defaults.resolve(&rgb), rgb);

        let table = ColorSpace::indexed(ColorSpace::device_gray(), 1, vec![0, 255]);
        assert_eq!(defaults.resolve(&table).base(), Some(&gray));

        let names = vec!["Gold".to_owned()];
        let alternate = ColorSpace::device_gray();
        let spot = ColorSpace::separation(names, alternate, Arc::new(Halve));
        let first = defaults.resolve(&spot);
        assert_eq!(first.base(), Some(&gray));
        assert_eq!(first, defaults.resolve(&spot));
    }

    #[test]
    fn nearest_palette_entry() {
        let table = vec![0, 0, 0, 255, 0, 0, 255, 255, 255];
        let space = ColorSpace::indexed(ColorSpace::device_rgb(), 2, table);
        let mut out = [0.0];
        let pink = ColorSpace::device_rgb().to_xyz(&[0.9, 0.1, 0.1], RenderingIntent::Perceptual);
        space.from_xyz(pink, RenderingIntent::Perceptual, &mut out);
        assert_eq!(out, [1.0]);
    }

    #[test]
    fn spaces_write_their_own_profiles() {
        let white = [0.9505, 1.0, 1.089];
        let matrix = [
            0.4124, 0.2126, 0.0193, 0.3576, 0.7152, 0.1192, 0.1805, 0.0722, 0.9505,
        ];
        let space = ColorSpace::cal_rgb(white, [0.0; 3], [2.2; 3], matrix);
        for version in [IccVersion::V2, IccVersion::V4] {
            let profile = space.to_icc(version).expect("RGB can be described");
            let copy = ColorSpace::from_icc(&profile, 3).expect("our own profile");
            let color = [0.2, 0.6, 0.9];
            let a = space.to_xyz(&color, RenderingIntent::RelativeColorimetric);
            let b = copy.to_xyz(&color, RenderingIntent::RelativeColorimetric);
            for (a, b) in a.iter().zip(b) {
                assert!((a - b).abs() < 2e-3, "{a} and {b}");
            }
        }
        for version in [IccVersion::V2, IccVersion::V4] {
            let cmyk = ColorSpace::device_cmyk();
            let profile = cmyk.to_icc(version).expect("CMYK has a default profile");
            let parsed = IccProfile::parse(&profile).expect("valid CMYK profile");
            assert_eq!(parsed.space(), IccSpace::Cmyk);
            assert!(parsed.warnings().is_empty());
            let copy = ColorSpace::from_icc(&profile, 4).expect("4-component CMYK profile");
            for inks in [
                [0.0, 0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ] {
                let a = xyz_to_lab(cmyk.to_xyz(&inks, RenderingIntent::RelativeColorimetric));
                let b = xyz_to_lab(copy.to_xyz(&inks, RenderingIntent::RelativeColorimetric));
                let de =
                    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
                assert!(
                    de < 0.2,
                    "v={version:?} inks={inks:?} {a:?} vs {b:?} (dE={de})"
                );
            }
        }
        assert!(
            ColorSpace::device_bgr()
                .to_icc(IccVersion::default())
                .is_none()
        );
    }
}
