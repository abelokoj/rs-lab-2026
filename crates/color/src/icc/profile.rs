//! Reading a profile and converting colors with it.

use std::fmt;
use std::sync::Arc;

use rupdf_codec::crypto;

use super::lut::{Lut, LutInput};
use super::reader::{bytes, curve_at, fixed_array, size_at, u16_slice, u32_at};
use crate::curve::Curve;
use crate::error::ColorError;
use crate::math::{
    D50, MAX_AXES, Xyz, clean, copy, first_three, lab_to_xyz, widen, with_buffer, xyz_to_lab,
};
use crate::model::{GrayModel, GrayScale, MatrixModel, usable_white};
use crate::params::RenderingIntent;

/// Bytes before the tag table (ICC.1, 7.2).
const HEADER: usize = 128;
/// More tags than any real profile has.
const MAX_TAGS: usize = 1024;
/// The largest encodable XYZ value, `u1Fixed15` 0xFFFF.
const XYZ_LIMIT: f32 = 65535.0 / 32768.0;
/// 16-bit version 2 L* reaches 100 at 0xFF00 rather than 0xFFFF.
const LEGACY_LAB_SCALE: f32 = 65535.0 / 65280.0;
/// Luminance of the black that version 4 perceptual tables aim at (ICC.1:2010, 6.3.3).
const PERCEPTUAL_BLACK: f32 = 0.003_473_1;

pub(super) const fn invalid(what: &'static str) -> ColorError {
    ColorError::InvalidProfile(what)
}

/// The device color space a profile describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IccSpace {
    /// One gray channel.
    Gray,
    /// Red, green and blue.
    Rgb,
    /// Cyan, magenta, yellow and black inks.
    Cmyk,
    /// Cyan, magenta and yellow inks.
    Cmy,
    /// CIE L*a*b*.
    Lab,
    /// CIE XYZ.
    Xyz,
    /// Another space with the given number of channels, such as `HSV` or seven inks.
    Other(u8),
}

impl IccSpace {
    fn from_signature(signature: [u8; 4]) -> Option<Self> {
        Some(match &signature {
            b"GRAY" => Self::Gray,
            b"RGB " => Self::Rgb,
            b"CMYK" => Self::Cmyk,
            b"CMY " => Self::Cmy,
            b"Lab " => Self::Lab,
            b"XYZ " => Self::Xyz,
            b"Luv " | b"YCbr" | b"Yxy " | b"HSV " | b"HLS " => Self::Other(3),
            [digit, b'C', b'L', b'R'] => {
                let channels = char::from(*digit).to_digit(16).filter(|n| *n > 0)?;
                Self::Other(u8::try_from(channels).ok()?)
            }
            _ => return None,
        })
    }

    /// The number of channels.
    #[must_use]
    pub fn components(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb | Self::Cmy | Self::Lab | Self::Xyz => 3,
            Self::Cmyk => 4,
            Self::Other(channels) => usize::from(channels),
        }
    }

    /// The natural range of one channel.
    pub(crate) fn range(self, component: usize) -> (f32, f32) {
        match (self, component) {
            (Self::Lab, 0) => (0.0, 100.0),
            (Self::Lab, _) => (-128.0, 127.0),
            (Self::Xyz, _) => (0.0, XYZ_LIMIT),
            _ => (0.0, 1.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pcs {
    Xyz,
    Lab,
}

/// Tables for the perceptual, colorimetric and saturation intents.
type LutSet = [Option<Lut>; 3];

/// A parsed ICC profile.
pub struct IccProfile {
    data: Arc<[u8]>,
    sha256: [u8; 32],
    space: IccSpace,
    pcs: Pcs,
    version: (u8, u8),
    description: String,
    white: Xyz,
    to_pcs: LutSet,
    from_pcs: LutSet,
    matrix: Option<MatrixModel>,
    gray: Option<GrayModel>,
    warnings: Vec<String>,
}

impl fmt::Debug for IccProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IccProfile")
            .field("description", &self.description)
            .field("space", &self.space)
            .field("version", &self.version)
            .field("size", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl IccProfile {
    /// Reads a profile.
    ///
    /// Damaged tags are skipped and reported by [`Self::warnings`] as long as the
    /// profile can still turn device colors into measured ones.
    ///
    /// # Errors
    ///
    /// Returns an error when the header is damaged, when no usable color data is left,
    /// and for device link, abstract and named color profiles.
    pub fn parse(profile: &[u8]) -> Result<Self, ColorError> {
        let truncated = || invalid("truncated header");
        if bytes::<4>(profile, 36).ok_or_else(truncated)? != *b"acsp" {
            return Err(invalid("missing signature"));
        }
        match &bytes::<4>(profile, 12).ok_or_else(truncated)? {
            b"link" | b"abst" | b"nmcl" => {
                return Err(ColorError::UnsupportedProfile("not a device profile"));
            }
            _ => {}
        }
        let space = IccSpace::from_signature(bytes(profile, 16).ok_or_else(truncated)?)
            .ok_or(ColorError::UnsupportedProfile("unknown color space"))?;
        let pcs = match &bytes::<4>(profile, 20).ok_or_else(truncated)? {
            b"XYZ " => Pcs::Xyz,
            b"Lab " => Pcs::Lab,
            _ => return Err(invalid("unknown connection space")),
        };
        let [major, minor] = bytes(profile, 8).ok_or_else(truncated)?;
        let tags = Tags::read(profile).ok_or_else(truncated)?;

        let mut warnings = Vec::new();
        let device_input = match space {
            IccSpace::Xyz => LutInput::Xyz,
            _ => LutInput::Other,
        };
        let pcs_input = match pcs {
            Pcs::Xyz => LutInput::Xyz,
            Pcs::Lab => LutInput::Other,
        };
        let channels = space.components();
        let to_pcs = [b"A2B0", b"A2B1", b"A2B2"]
            .map(|tag| tags.lut(tag, device_input, (channels, 3), &mut warnings));
        let from_pcs = [b"B2A0", b"B2A1", b"B2A2"]
            .map(|tag| tags.lut(tag, pcs_input, (3, channels), &mut warnings));
        let matrix = match space {
            IccSpace::Rgb if pcs == Pcs::Xyz => tags.matrix_model(&mut warnings),
            _ => None,
        };
        let gray = match space {
            IccSpace::Gray => tags.curve(b"kTRC", &mut warnings).map(|curve| {
                let scale = match pcs {
                    Pcs::Xyz => GrayScale::Luminance,
                    Pcs::Lab => GrayScale::Lightness,
                };
                GrayModel::new(curve, scale)
            }),
            _ => None,
        };
        if to_pcs.iter().all(Option::is_none) && matrix.is_none() && gray.is_none() {
            return Err(invalid("no usable color data"));
        }

        // Version 2 display profiles state the white of the screen, but their colors
        // are already adapted to D50, so it must not be applied again.
        let is_display = profile.get(12..16) == Some(b"mntr".as_slice());
        let white = match tags.xyz(b"wtpt") {
            Some(white) if !(is_display && major < 4) => usable_white(white),
            _ => D50,
        };
        Ok(Self {
            sha256: crypto::sha256(profile),
            description: tags.description().unwrap_or_default(),
            data: Arc::from(profile),
            space,
            pcs,
            version: (major, minor >> 4),
            white,
            to_pcs,
            from_pcs,
            matrix,
            gray,
            warnings,
        })
    }

    /// The profile file itself.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// SHA-256 of the whole file, for telling profiles apart.
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// The ICC profile ID: an MD5 that ignores the flags, intent and ID fields.
    #[must_use]
    pub fn id(&self) -> [u8; 16] {
        profile_id(&self.data)
    }

    /// The device color space.
    #[must_use]
    pub fn space(&self) -> IccSpace {
        self.space
    }

    /// The number of device channels.
    #[must_use]
    pub fn components(&self) -> usize {
        self.space.components()
    }

    /// Major and minor version, such as `(4, 4)`.
    #[must_use]
    pub fn version(&self) -> (u8, u8) {
        self.version
    }

    /// The name of the profile; empty when it has none.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Problems that were worked around while reading.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The paper white, relative to a perfect reflector.
    pub(crate) fn white(&self) -> Xyz {
        self.white
    }

    /// The curves and matrix, when nothing else takes part in reading device colors.
    pub(crate) fn source_matrix(&self) -> Option<&MatrixModel> {
        let has_table = self.to_pcs.iter().any(Option::is_some);
        self.matrix.as_ref().filter(|_| !has_table)
    }

    /// The curves and matrix, when nothing else takes part in making device colors.
    pub(crate) fn target_matrix(&self) -> Option<&MatrixModel> {
        let has_table = self.from_pcs.iter().any(Option::is_some);
        self.matrix.as_ref().filter(|_| !has_table)
    }

    /// Converts device values in their natural ranges to D50 XYZ.
    pub(crate) fn to_xyz(&self, device: &[f32], intent: RenderingIntent) -> Xyz {
        if let Some(lut) = pick(&self.to_pcs, intent) {
            let mut encoded = [0.0; MAX_AXES];
            match self.space {
                IccSpace::Lab => copy(&mut encoded, &encode_lab(first_three(device), lut)),
                IccSpace::Xyz => copy(&mut encoded, &encode_xyz(first_three(device))),
                _ => copy(&mut encoded, device),
            }
            let mut out = [0.0; 3];
            lut.eval(&encoded, &mut out);
            return match self.pcs {
                Pcs::Xyz => out.map(|v| v * XYZ_LIMIT),
                Pcs::Lab => lab_to_xyz(decode_lab(out, lut)),
            };
        }
        if let Some(matrix) = &self.matrix {
            return matrix.to_xyz(first_three(device));
        }
        match &self.gray {
            Some(gray) => gray.to_xyz(first_three(device)[0]),
            None => [0.0; 3],
        }
    }

    /// Converts D50 XYZ to device values; `false` when the profile has no such direction.
    #[expect(
        clippy::wrong_self_convention,
        reason = "converts D50 XYZ into this profile's device space, pairing with to_xyz"
    )]
    pub(crate) fn from_xyz(&self, xyz: Xyz, intent: RenderingIntent, out: &mut [f32]) -> bool {
        if let Some(lut) = pick(&self.from_pcs, intent) {
            let encoded = match self.pcs {
                Pcs::Xyz => encode_xyz(xyz),
                Pcs::Lab => encode_lab(xyz_to_lab(xyz), lut),
            };
            lut.eval(&encoded, out);
            match self.space {
                IccSpace::Lab => {
                    let lab = decode_lab(first_three(out), lut);
                    copy(out, &lab);
                }
                IccSpace::Xyz => out.iter_mut().for_each(|v| *v *= XYZ_LIMIT),
                _ => {}
            }
            return true;
        }
        if let Some(rgb) = self.matrix.as_ref().and_then(|m| m.from_xyz(xyz)) {
            copy(out, &rgb);
            return true;
        }
        if let Some(gray) = &self.gray {
            copy(out, &[gray.from_xyz(xyz)]);
            return true;
        }
        false
    }

    /// Luminance of the darkest color the profile gives under `intent`.
    ///
    /// Follows ISO 18619, except that its curve fitting for unusual output tables is
    /// replaced by a round trip of black through the profile.
    pub(crate) fn black_luminance(&self, intent: RenderingIntent) -> f32 {
        let has_table =
            pick(&self.to_pcs, intent).is_some() || pick(&self.from_pcs, intent).is_some();
        let fixed = matches!(
            intent,
            RenderingIntent::Perceptual | RenderingIntent::Saturation
        );
        if has_table && fixed && self.version.0 >= 4 {
            return PERCEPTUAL_BLACK;
        }
        let xyz = with_buffer(self.components(), |device| {
            match self.space {
                IccSpace::Lab | IccSpace::Xyz => return [0.0; 3],
                IccSpace::Gray | IccSpace::Rgb => {}
                IccSpace::Cmyk | IccSpace::Cmy | IccSpace::Other(_) => {
                    // The table knows how much ink the paper can take; all inks do not.
                    if !self.from_xyz([0.0; 3], intent, device) {
                        device.fill(1.0);
                    }
                }
            }
            self.to_xyz(device, RenderingIntent::RelativeColorimetric)
        });
        let lightness = clean(xyz_to_lab(xyz)[0], 0.0, 50.0);
        lab_to_xyz([lightness, 0.0, 0.0])[1]
    }
}

/// Computes the profile ID of ICC.1, 7.2.18.
pub(super) fn profile_id(profile: &[u8]) -> [u8; 16] {
    let mut copy = profile.to_vec();
    for field in [44..48, 64..68, 84..100] {
        if let Some(bytes) = copy.get_mut(field) {
            bytes.fill(0);
        }
    }
    crypto::md5(&copy)
}

/// Chooses the table for an intent, or the closest one there is.
fn pick(luts: &LutSet, intent: RenderingIntent) -> Option<&Lut> {
    let wanted = match intent {
        RenderingIntent::Perceptual => 0,
        RenderingIntent::RelativeColorimetric | RenderingIntent::AbsoluteColorimetric => 1,
        RenderingIntent::Saturation => 2,
    };
    luts[wanted]
        .as_ref()
        .or_else(|| luts.iter().flatten().next())
}

fn encode_xyz(xyz: Xyz) -> [f32; 3] {
    xyz.map(|v| clean(v / XYZ_LIMIT, 0.0, 1.0))
}

fn encode_lab(lab: [f32; 3], lut: &Lut) -> [f32; 3] {
    let v = [
        lab[0] / 100.0,
        (lab[1] + 128.0) / 255.0,
        (lab[2] + 128.0) / 255.0,
    ];
    let scale = if lut.legacy_lab {
        LEGACY_LAB_SCALE
    } else {
        1.0
    };
    v.map(|v| clean(v / scale, 0.0, 1.0))
}

fn decode_lab(encoded: [f32; 3], lut: &Lut) -> [f32; 3] {
    let scale = if lut.legacy_lab {
        LEGACY_LAB_SCALE
    } else {
        1.0
    };
    let v = encoded.map(|v| clean(v, 0.0, 1.0) * scale);
    [v[0] * 100.0, v[1] * 255.0 - 128.0, v[2] * 255.0 - 128.0]
}

/// The tag table of a profile.
struct Tags<'data> {
    entries: Vec<([u8; 4], &'data [u8])>,
}

impl<'data> Tags<'data> {
    fn read(profile: &'data [u8]) -> Option<Self> {
        let count = size_at(profile, HEADER)?.min(MAX_TAGS);
        let table = profile.get(HEADER + 4..)?;
        let entries = table
            .as_chunks::<12>()
            .0
            .iter()
            .take(count)
            .filter_map(|entry| {
                let offset = size_at(entry, 4)?;
                let end = offset.saturating_add(size_at(entry, 8)?).min(profile.len());
                Some((bytes(entry, 0)?, profile.get(offset..end)?))
            })
            .collect();
        Some(Self { entries })
    }

    fn find(&self, tag: &[u8; 4]) -> Option<&'data [u8]> {
        self.entries
            .iter()
            .find(|(name, _)| name == tag)
            .map(|(_, data)| *data)
    }

    /// Reads a table that must have the given numbers of inputs and outputs.
    fn lut(
        &self,
        tag: &[u8; 4],
        input: LutInput,
        channels: (usize, usize),
        warnings: &mut Vec<String>,
    ) -> Option<Lut> {
        let parsed = Lut::parse(self.find(tag)?, input).and_then(|lut| {
            if (lut.inputs, lut.outputs) == channels {
                Ok(lut)
            } else {
                Err(invalid("color table has the wrong number of channels"))
            }
        });
        keep(parsed, tag, warnings)
    }

    fn curve(&self, tag: &[u8; 4], warnings: &mut Vec<String>) -> Option<Curve> {
        let parsed = curve_at(self.find(tag)?, 0).map(|(curve, _)| curve);
        keep(parsed, tag, warnings)
    }

    fn xyz(&self, tag: &[u8; 4]) -> Option<Xyz> {
        let data = self.find(tag)?;
        data.starts_with(b"XYZ ").then(|| fixed_array(data, 8))?
    }

    fn matrix_model(&self, warnings: &mut Vec<String>) -> Option<MatrixModel> {
        let [r, g, b] = [b"rXYZ", b"gXYZ", b"bXYZ"].map(|tag| self.xyz(tag));
        let (r, g, b) = (r?, g?, b?);
        let [rc, gc, bc] = [b"rTRC", b"gTRC", b"bTRC"].map(|tag| self.curve(tag, warnings));
        let curves = [rc?, gc?, bc?];
        let matrix = [r[0], g[0], b[0], r[1], g[1], b[1], r[2], g[2], b[2]];
        let model = MatrixModel::new(curves, &widen(&matrix));
        if model.inverse_matrix.is_none() {
            warnings.push("ICC profile has primaries that do not span a gamut".to_owned());
            return None;
        }
        Some(model)
    }

    fn description(&self) -> Option<String> {
        let data = self.find(b"desc")?;
        let text = match &bytes::<4>(data, 0)? {
            b"desc" => {
                let length = size_at(data, 8)?;
                let end = length.checked_add(12)?.min(data.len());
                String::from_utf8_lossy(data.get(12..end)?).into_owned()
            }
            b"mluc" => localized_text(data)?,
            b"text" => String::from_utf8_lossy(data.get(8..)?).into_owned(),
            _ => return None,
        };
        let text = text.split('\0').next().unwrap_or_default().trim();
        Some(text.to_owned())
    }
}

fn keep<T>(parsed: Result<T, ColorError>, tag: &[u8; 4], warnings: &mut Vec<String>) -> Option<T> {
    parsed
        .map_err(|error| {
            let tag = String::from_utf8_lossy(tag);
            warnings.push(format!("ignored ICC tag {tag}: {error}"));
        })
        .ok()
}

/// Reads the English text of a `multiLocalizedUnicodeType`, or its first text.
fn localized_text(data: &[u8]) -> Option<String> {
    let count = size_at(data, 8)?;
    let size = size_at(data, 12)?.max(12);
    let records = || {
        data.get(16..)
            .unwrap_or_default()
            .chunks_exact(size)
            .take(count)
    };
    let record = records()
        .find(|record| record.starts_with(b"en"))
        .or_else(|| records().next())?;
    let length = usize::try_from(u32_at(record, 4)?).ok()?;
    let units = u16_slice(data, size_at(record, 8)?, length / 2)?;
    Some(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icc::write::{IccVersion, ProfileModel, ProfileSpec, ToneCurve, write_profile};

    fn gray(version: IccVersion) -> Vec<u8> {
        write_profile(&ProfileSpec {
            version,
            description: "Test gray",
            model: ProfileModel::Gray {
                curve: ToneCurve::Gamma(2.0),
            },
        })
    }

    #[test]
    fn reads_back_a_gray_profile() {
        for version in [IccVersion::V2, IccVersion::V4] {
            let profile = IccProfile::parse(&gray(version)).expect("our own profile");
            assert_eq!(profile.space(), IccSpace::Gray);
            assert_eq!(profile.description(), "Test gray");
            assert!(profile.warnings().is_empty());
            let y = profile.to_xyz(&[0.5], RenderingIntent::Perceptual)[1];
            assert!((y - 0.25).abs() < 1e-4, "{y}");
        }
    }

    #[test]
    fn never_panics_on_damage() {
        let good = gray(IccVersion::V4);
        for length in 0..good.len() {
            let _ = IccProfile::parse(&good[..length]);
        }
        for position in 0..good.len() {
            for value in [0, 1, 0x7f, 0xff] {
                let mut bad = good.clone();
                bad[position] = value;
                if let Ok(profile) = IccProfile::parse(&bad) {
                    let mut out = [0.0; MAX_AXES];
                    let y = profile.to_xyz(&[0.5; 4], RenderingIntent::Saturation);
                    profile.from_xyz(y, RenderingIntent::Perceptual, &mut out);
                }
            }
        }
    }

    #[test]
    fn refuses_other_profile_classes() {
        let mut link = gray(IccVersion::V2);
        link[12..16].copy_from_slice(b"link");
        assert!(matches!(
            IccProfile::parse(&link),
            Err(ColorError::UnsupportedProfile(_))
        ));
        assert!(IccProfile::parse(b"not a profile").is_err());
    }

    #[test]
    fn channel_counts_of_ink_spaces() {
        assert_eq!(
            IccSpace::from_signature(*b"7CLR").map(IccSpace::components),
            Some(7)
        );
        assert_eq!(
            IccSpace::from_signature(*b"FCLR"),
            Some(IccSpace::Other(15))
        );
        assert_eq!(IccSpace::from_signature(*b"0CLR"), None);
        assert_eq!(IccSpace::from_signature(*b"GCLR"), None);
    }
}
