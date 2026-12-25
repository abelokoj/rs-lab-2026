//! Writing small profiles, so output files can say what their colors mean.

use super::profile::profile_id;
use crate::curve::{Parametric, SRGB};
use crate::math::{D50, Mat3, adaptation, narrow, widen};
use crate::model::{D65_XY, SRGB_PRIMARIES, primaries_matrix};

/// Samples of the sRGB curve in version 2 profiles, which have no formula curves.
const SRGB_SAMPLES: u16 = 1024;
/// D50 as `s15Fixed16` numbers, exactly as ICC.1, 7.2.16 prints it.
const D50_FIXED: [u8; 12] = [0, 0, 0xF6, 0xD6, 0, 1, 0, 0, 0, 0, 0xD3, 0x2D];

/// The edition of the ICC format to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IccVersion {
    /// Version 2.4, which every reader understands.
    V2,
    /// Version 4.4, with a profile ID and exact formula curves.
    #[default]
    V4,
}

/// The relation between a device value and light.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ToneCurve {
    /// The sRGB transfer function.
    #[default]
    Srgb,
    /// A power law with this exponent.
    Gamma(f32),
}

/// The color space a new profile describes.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum ProfileModel {
    /// One gray channel.
    Gray {
        /// Its tone curve.
        curve: ToneCurve,
    },
    /// Three additive channels.
    Rgb {
        /// Linear RGB to D50 XYZ, row by row; see [`adapted_rgb_matrix`].
        matrix: [f32; 9],
        /// The tone curves of red, green and blue.
        curves: [ToneCurve; 3],
        /// Chromaticity of the white before it was adapted to D50.
        white: [f32; 2],
    },
    /// CIE L*a*b* with a D50 white.
    Lab,
}

impl ProfileModel {
    /// The sRGB color space.
    #[must_use]
    pub fn srgb() -> Self {
        Self::Rgb {
            matrix: adapted_rgb_matrix(SRGB_PRIMARIES, D65_XY).unwrap_or_default(),
            curves: [ToneCurve::Srgb; 3],
            white: D65_XY,
        }
    }
}

/// What to write into a profile.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileSpec<'a> {
    /// The format edition.
    pub version: IccVersion,
    /// The name shown to people.
    pub description: &'a str,
    /// The color space.
    pub model: ProfileModel,
}

/// Computes the matrix from linear RGB to D50 XYZ.
///
/// `primaries` are the CIE xy chromaticities of red, green and blue, and `white` is the
/// chromaticity of their sum. Returns `None` when the primaries do not span a triangle.
#[must_use]
pub fn adapted_rgb_matrix(primaries: [[f32; 2]; 3], white: [f32; 2]) -> Option<[f32; 9]> {
    primaries_matrix(primaries, white).map(|m| narrow(&m))
}

/// Writes a minimal valid ICC profile.
///
/// The same input always gives the same bytes; the creation date is fixed.
///
/// # Examples
///
/// ```
/// use rupdf_color::{ColorSpace, IccVersion, ProfileModel, ProfileSpec, write_profile};
///
/// # fn main() -> Result<(), rupdf_color::ColorError> {
/// let profile = write_profile(&ProfileSpec {
///     version: IccVersion::V4,
///     description: "sRGB",
///     model: ProfileModel::srgb(),
/// });
/// assert_eq!(ColorSpace::from_icc(&profile, 3)?.components(), 3);
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn write_profile(spec: &ProfileSpec<'_>) -> Vec<u8> {
    let version = spec.version;
    let (class, space, pcs) = match spec.model {
        ProfileModel::Gray { .. } => (b"mntr", b"GRAY", b"XYZ "),
        ProfileModel::Rgb { .. } => (b"mntr", b"RGB ", b"XYZ "),
        ProfileModel::Lab => (b"spac", b"Lab ", b"Lab "),
    };
    let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"desc", description(version, spec.description)),
        (b"cprt", text(version, "No copyright, use freely")),
        (b"wtpt", xyz(&D50)),
    ];
    match &spec.model {
        ProfileModel::Gray { curve } => tags.push((b"kTRC", tone_curve(version, *curve))),
        ProfileModel::Rgb {
            matrix: m,
            curves,
            white,
        } => {
            tags.push((b"rXYZ", xyz(&[m[0], m[3], m[6]])));
            tags.push((b"gXYZ", xyz(&[m[1], m[4], m[7]])));
            tags.push((b"bXYZ", xyz(&[m[2], m[5], m[8]])));
            for (tag, curve) in [b"rTRC", b"gTRC", b"bTRC"].into_iter().zip(curves) {
                tags.push((tag, tone_curve(version, *curve)));
            }
            if version == IccVersion::V4 {
                tags.push((b"chad", adaptation_tag(*white)));
            }
        }
        ProfileModel::Lab => {
            tags.push((b"A2B0", identity_table(version, *b"mAB ")));
            tags.push((b"B2A0", identity_table(version, *b"mBA ")));
        }
    }

    let mut out: Vec<u8> = Vec::new();
    out.extend([0; 8]);
    out.extend(match version {
        IccVersion::V2 => [2, 0x40, 0, 0],
        IccVersion::V4 => [4, 0x40, 0, 0],
    });
    for signature in [class, space, pcs] {
        out.extend(signature);
    }
    for part in [2026_u16, 1, 1, 0, 0, 0] {
        out.extend(part.to_be_bytes());
    }
    out.extend(b"acsp");
    // Platform, flags, manufacturer, model, attributes and intent are all unset.
    out.extend([0; 28]);
    out.extend(D50_FIXED);
    out.resize(128, 0);

    put_u32(&mut out, tags.len());
    let mut body: Vec<u8> = Vec::new();
    let body_start = out.len() + 12 * tags.len();
    let mut written: Vec<(usize, &[u8])> = Vec::new();
    for (name, data) in &tags {
        // Equal tags share their bytes, as the three curves of an RGB profile do.
        let offset = match written.iter().find(|(_, other)| *other == data.as_slice()) {
            Some((offset, _)) => *offset,
            None => {
                let offset = body_start + body.len();
                body.extend(data);
                body.resize(body.len().next_multiple_of(4), 0);
                written.push((offset, data.as_slice()));
                offset
            }
        };
        out.extend(*name);
        put_u32(&mut out, offset);
        put_u32(&mut out, data.len());
    }
    out.extend(body);
    let size = u32::try_from(out.len()).unwrap_or(u32::MAX).to_be_bytes();
    out[..4].copy_from_slice(&size);
    if version == IccVersion::V4 {
        let id = profile_id(&out);
        out[84..100].copy_from_slice(&id);
    }
    out
}

/// Appends a length or offset. Profiles written here stay far below 4 GiB.
fn put_u32(out: &mut Vec<u8>, value: usize) {
    out.extend(u32::try_from(value).unwrap_or(u32::MAX).to_be_bytes());
}

fn put_fixed(out: &mut Vec<u8>, value: f32) {
    // The cast saturates, and turns NaN into 0.
    let fixed = (f64::from(value) * 65536.0).round() as i32;
    out.extend(fixed.to_be_bytes());
}

/// Starts a tag: its type followed by four reserved bytes.
fn tag_type(name: &[u8; 4]) -> Vec<u8> {
    let mut out = name.to_vec();
    out.extend([0; 4]);
    out
}

fn xyz(value: &[f32; 3]) -> Vec<u8> {
    let mut out = tag_type(b"XYZ ");
    if *value == D50 {
        out.extend(D50_FIXED);
    } else {
        value.iter().for_each(|v| put_fixed(&mut out, *v));
    }
    out
}

fn adaptation_tag(white: [f32; 2]) -> Vec<u8> {
    let [x, y] = white.map(f64::from);
    let source = [x / y, 1.0, (1.0 - x - y) / y];
    let matrix: Mat3 = narrow(&adaptation(source, widen(&D50)));
    let mut out = tag_type(b"sf32");
    matrix.iter().for_each(|v| put_fixed(&mut out, *v));
    out
}

fn tone_curve(version: IccVersion, curve: ToneCurve) -> Vec<u8> {
    match (version, curve) {
        (IccVersion::V2, ToneCurve::Gamma(gamma)) => {
            let mut out = tag_type(b"curv");
            put_u32(&mut out, 1);
            out.extend(((gamma * 256.0).round() as u16).to_be_bytes());
            out
        }
        (IccVersion::V2, ToneCurve::Srgb) => {
            let mut out = tag_type(b"curv");
            put_u32(&mut out, usize::from(SRGB_SAMPLES));
            for i in 0..SRGB_SAMPLES {
                let y = SRGB.eval(f32::from(i) / f32::from(SRGB_SAMPLES - 1));
                out.extend(((y * 65535.0).round() as u16).to_be_bytes());
            }
            out
        }
        (IccVersion::V4, ToneCurve::Gamma(gamma)) => {
            let mut out = tag_type(b"para");
            out.extend([0; 4]);
            put_fixed(&mut out, gamma);
            out
        }
        (IccVersion::V4, ToneCurve::Srgb) => {
            let Parametric { g, a, b, c, d, .. } = SRGB;
            let mut out = tag_type(b"para");
            out.extend([0, 3, 0, 0]);
            for value in [g, a, b, c, d] {
                put_fixed(&mut out, value);
            }
            out
        }
    }
}

/// Text that is not a name: `textType` or, from version 4 on, localized Unicode.
fn text(version: IccVersion, value: &str) -> Vec<u8> {
    match version {
        IccVersion::V2 => {
            let mut out = tag_type(b"text");
            out.extend(ascii(value));
            out.push(0);
            out
        }
        IccVersion::V4 => localized(value),
    }
}

fn description(version: IccVersion, value: &str) -> Vec<u8> {
    if version == IccVersion::V4 {
        return localized(value);
    }
    let mut out = tag_type(b"desc");
    let ascii: Vec<u8> = ascii(value).collect();
    put_u32(&mut out, ascii.len() + 1);
    out.extend(ascii);
    out.push(0);
    // Unicode name with its language code, then an empty Macintosh name of fixed size.
    let units: Vec<u16> = value.encode_utf16().chain([0]).collect();
    out.extend([0; 4]);
    put_u32(&mut out, units.len());
    out.extend(units.iter().flat_map(|u| u.to_be_bytes()));
    out.extend([0; 2 + 1 + 67]);
    out
}

fn ascii(value: &str) -> impl Iterator<Item = u8> {
    value
        .chars()
        .map(|c| u8::try_from(c).ok().filter(u8::is_ascii).unwrap_or(b'?'))
}

fn localized(value: &str) -> Vec<u8> {
    let units: Vec<u16> = value.encode_utf16().collect();
    let mut out = tag_type(b"mluc");
    put_u32(&mut out, 1);
    put_u32(&mut out, 12);
    out.extend(b"enUS");
    put_u32(&mut out, units.len() * 2);
    put_u32(&mut out, 28);
    out.extend(units.iter().flat_map(|u| u.to_be_bytes()));
    out
}

/// A color table that passes three channels through.
fn identity_table(version: IccVersion, staged: [u8; 4]) -> Vec<u8> {
    match version {
        IccVersion::V2 => {
            let mut out = tag_type(b"mft2");
            out.extend([3, 3, 2, 0]);
            for i in 0..9 {
                put_fixed(&mut out, if i % 4 == 0 { 1.0 } else { 0.0 });
            }
            let line = [0_u16, 0xFFFF];
            let mut samples = vec![2_u16, 2];
            samples.extend(line.repeat(3));
            for corner in 0..8 {
                samples.extend(
                    [corner & 4, corner & 2, corner & 1].map(
                        |bit| {
                            if bit == 0 { 0 } else { 0xFFFF_u16 }
                        },
                    ),
                );
            }
            samples.extend(line.repeat(3));
            out.extend(samples.iter().flat_map(|v| v.to_be_bytes()));
            out
        }
        IccVersion::V4 => {
            let mut out = tag_type(&staged);
            out.extend([3, 3, 0, 0]);
            // Only the B curves are present, right after the five offsets.
            for offset in [32, 0, 0, 0, 0] {
                put_u32(&mut out, offset);
            }
            for _ in 0..3 {
                out.extend(tag_type(b"curv"));
                put_u32(&mut out, 0);
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icc::profile::{IccProfile, IccSpace};
    use crate::params::RenderingIntent::RelativeColorimetric;

    fn written(version: IccVersion, model: ProfileModel) -> (Vec<u8>, IccProfile) {
        let bytes = write_profile(&ProfileSpec {
            version,
            description: "Größe",
            model,
        });
        let profile = IccProfile::parse(&bytes).expect("our own profile");
        assert!(profile.warnings().is_empty(), "{:?}", profile.warnings());
        (bytes, profile)
    }

    #[test]
    fn headers_are_consistent() {
        for version in [IccVersion::V2, IccVersion::V4] {
            for model in [
                ProfileModel::srgb(),
                ProfileModel::Lab,
                ProfileModel::Gray {
                    curve: ToneCurve::Srgb,
                },
            ] {
                let (bytes, profile) = written(version, model);
                let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                assert_eq!(size as usize, bytes.len());
                assert_eq!(&bytes[36..40], b"acsp");
                assert_eq!(&bytes[68..80], &D50_FIXED);
                if version == IccVersion::V4 {
                    assert_eq!(profile.id(), bytes[84..100]);
                    assert_eq!(profile.description(), "Größe");
                    assert_eq!(profile.version(), (4, 4));
                } else {
                    assert_eq!(profile.description(), "Gr??e");
                    assert_eq!(profile.version(), (2, 4));
                }
            }
        }
    }

    #[test]
    fn srgb_profile_knows_its_white_and_red() {
        for version in [IccVersion::V2, IccVersion::V4] {
            let (_, profile) = written(version, ProfileModel::srgb());
            let white = profile.to_xyz(&[1.0; 3], RelativeColorimetric);
            for (a, b) in white.iter().zip(D50) {
                assert!((a - b).abs() < 1e-3, "{white:?}");
            }
            let red = profile.to_xyz(&[1.0, 0.0, 0.0], RelativeColorimetric);
            assert!((red[1] - 0.2225).abs() < 1e-3, "{red:?}");
        }
    }

    #[test]
    fn lab_profile_passes_lab_through() {
        for version in [IccVersion::V2, IccVersion::V4] {
            let (_, profile) = written(version, ProfileModel::Lab);
            assert_eq!(profile.space(), IccSpace::Lab);
            let lab = [60.0, 30.0, -40.0];
            let xyz = profile.to_xyz(&lab, RelativeColorimetric);
            let mut back = [0.0; 3];
            assert!(profile.from_xyz(xyz, RelativeColorimetric, &mut back));
            for (a, b) in back.iter().zip(lab) {
                assert!((a - b).abs() < 0.05, "{back:?}");
            }
        }
    }
}
