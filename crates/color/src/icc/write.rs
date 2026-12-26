//! Writing small profiles, so output files can say what their colors mean.

use std::sync::{Arc, LazyLock};

use super::profile::profile_id;
use crate::cmyk;
use crate::curve::{Parametric, SRGB};
use crate::math::{D50, Mat3, adaptation, clean, lab_to_xyz, narrow, widen, xyz_to_lab};
use crate::model::{D65_XY, SRGB_PRIMARIES, primaries_matrix};

/// Samples of the sRGB curve in version 2 profiles, which have no formula curves.
const SRGB_SAMPLES: u16 = 1024;
/// Grid points per ink channel in the forward (`A2B0`) table of a CMYK profile.
const CMYK_A2B_POINTS: usize = 11;
/// Grid points per `L*a*b*` axis in the inverse (`B2A0`) table of a CMYK profile.
const CMYK_B2A_POINTS: usize = 25;
/// Uniform `a*` and `b*` step (in `L*a*b*` units) across the inner nodes of [`CMYK_B2A_POINTS`].
const CMYK_AB_STEP: f32 = 7.0;
/// Grid index where `a* = 0` sits in [`CMYK_B2A_POINTS`].
const CMYK_A_ZERO_INDEX: usize = 12;
/// Grid index where `b* = 0` sits in [`CMYK_B2A_POINTS`] (shifted positive toward yellow).
const CMYK_B_ZERO_INDEX: usize = 9;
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
    /// Four subtractive channels using the built-in coated offset printing ink model.
    Cmyk,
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
        ProfileModel::Cmyk => (b"prtr", b"CMYK", b"Lab "),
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
        ProfileModel::Cmyk => {
            let (a2b, b2a) = cmyk_tables(version);
            tags.push((b"A2B0", a2b));
            tags.push((b"B2A0", b2a));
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

/// Returns the cached default coated CMYK ICC profile for `version`.
pub(crate) fn default_cmyk_profile(version: IccVersion) -> Arc<[u8]> {
    static V2: LazyLock<Arc<[u8]>> = LazyLock::new(|| {
        write_profile(&ProfileSpec {
            version: IccVersion::V2,
            description: "Coated CMYK",
            model: ProfileModel::Cmyk,
        })
        .into()
    });
    static V4: LazyLock<Arc<[u8]>> = LazyLock::new(|| {
        write_profile(&ProfileSpec {
            version: IccVersion::V4,
            description: "Coated CMYK",
            model: ProfileModel::Cmyk,
        })
        .into()
    });
    match version {
        IccVersion::V2 => Arc::clone(&V2),
        IccVersion::V4 => Arc::clone(&V4),
    }
}

/// Sampled forward (`CMYK -> Lab`) and inverse (`Lab -> CMYK`) grids for [`ProfileModel::Cmyk`].
struct CmykGrids {
    a2b_lab: Box<[[f32; 3]]>,
    b2a_cmyk: Box<[u16]>,
}

static CMYK_GRIDS: LazyLock<CmykGrids> = LazyLock::new(|| {
    let last_a2b = (CMYK_A2B_POINTS - 1) as f32;
    let total_a2b = CMYK_A2B_POINTS.pow(4);
    let mut a2b_lab = Vec::with_capacity(total_a2b);
    for ic in 0..CMYK_A2B_POINTS {
        let c = ic as f32 / last_a2b;
        for im in 0..CMYK_A2B_POINTS {
            let m = im as f32 / last_a2b;
            for iy in 0..CMYK_A2B_POINTS {
                let y = iy as f32 / last_a2b;
                for ik in 0..CMYK_A2B_POINTS {
                    let k = ik as f32 / last_a2b;
                    a2b_lab.push(xyz_to_lab(cmyk::to_xyz([c, m, y, k])));
                }
            }
        }
    }

    let last_b2a = (CMYK_B2A_POINTS - 1) as f32;
    let total_b2a = CMYK_B2A_POINTS.pow(3) * 4;
    let mut b2a_cmyk = Vec::with_capacity(total_b2a);
    let a_coords: [f32; CMYK_B2A_POINTS] =
        std::array::from_fn(|i| cmyk_b2a_axis_at(i, CMYK_A_ZERO_INDEX));
    let b_coords: [f32; CMYK_B2A_POINTS] =
        std::array::from_fn(|i| cmyk_b2a_axis_at(i, CMYK_B_ZERO_INDEX));
    for il in 0..CMYK_B2A_POINTS {
        let l = (il as f32 / last_b2a) * 100.0;
        for &a in &a_coords {
            for &b in &b_coords {
                let inks = if il == 0 && a == 0.0 && b == 0.0 {
                    [0.0, 0.0, 0.0, 1.0]
                } else if il == CMYK_B2A_POINTS - 1 && a == 0.0 && b == 0.0 {
                    [0.0, 0.0, 0.0, 0.0]
                } else {
                    cmyk::from_xyz(lab_to_xyz([l, a, b]))
                };
                for ink in inks {
                    b2a_cmyk.push((clean(ink, 0.0, 1.0) * 65535.0).round() as u16);
                }
            }
        }
    }

    CmykGrids {
        a2b_lab: a2b_lab.into_boxed_slice(),
        b2a_cmyk: b2a_cmyk.into_boxed_slice(),
    }
});

/// Coordinate along `a*` or `b*` at grid index `index`, placing `0.0` at `zero_index`.
fn cmyk_b2a_axis_at(index: usize, zero_index: usize) -> f32 {
    if index == 0 {
        -128.0
    } else if index == CMYK_B2A_POINTS - 1 {
        128.0
    } else {
        (index as isize - zero_index as isize) as f32 * CMYK_AB_STEP
    }
}

/// Maps `ab` in `-128.0..=128.0` into normalized `[0.0, 1.0]` grid position for [`cmyk_b2a_axis_at`].
fn cmyk_b2a_axis_norm(ab: f32, zero_index: usize) -> f32 {
    let last_idx = CMYK_B2A_POINTS - 1;
    let last = last_idx as f32;
    let lo_inner = cmyk_b2a_axis_at(1, zero_index);
    let hi_inner = cmyk_b2a_axis_at(last_idx - 1, zero_index);
    let grid_pos = if ab <= lo_inner {
        (ab + 128.0) / (lo_inner + 128.0)
    } else if ab >= hi_inner {
        (last - 1.0) + (ab - hi_inner) / (128.0 - hi_inner)
    } else {
        zero_index as f32 + ab / CMYK_AB_STEP
    };
    clean(grid_pos / last, 0.0, 1.0)
}

/// Builds the `A2B0` and `B2A0` LUT tags for [`ProfileModel::Cmyk`].
fn cmyk_tables(version: IccVersion) -> (Vec<u8>, Vec<u8>) {
    let grids = &*CMYK_GRIDS;
    match version {
        IccVersion::V2 => {
            // `lut16Type` (`mft2`) uses legacy 16-bit CIELAB encoding (L*=100 -> 0xFF00, a*=0 -> 0x8000).
            let mut a2b_values = Vec::with_capacity(grids.a2b_lab.len() * 3);
            for &[l, a, b] in &grids.a2b_lab {
                a2b_values.push((clean(l / 100.0, 0.0, 1.0) * 65280.0).round() as u16);
                a2b_values.push((clean((a + 128.0) / 255.0, 0.0, 1.0) * 65280.0).round() as u16);
                a2b_values.push((clean((b + 128.0) / 255.0, 0.0, 1.0) * 65280.0).round() as u16);
            }
            let identity = [0_u16, 0xFFFF];
            let a2b = mft2_table(
                4,
                3,
                CMYK_A2B_POINTS as u8,
                2,
                &identity.repeat(4),
                &a2b_values,
                &identity.repeat(3),
            );

            // With 258 input entries (257 intervals), legacy-scaled `L*` lands on `0..=256` and
            // legacy-scaled `a*`/`b*` land on `k - 128`, putting `a* = 0` at exact index 128.
            let mut b2a_in = Vec::with_capacity(258 * 3);
            for k in 0..258_usize {
                let tl = (k as f32 / 256.0).min(1.0);
                b2a_in.push((tl * 65535.0).round() as u16);
            }
            for zero_index in [CMYK_A_ZERO_INDEX, CMYK_B_ZERO_INDEX] {
                for k in 0..258_usize {
                    let ab = k as f32 - 128.0;
                    b2a_in.push((cmyk_b2a_axis_norm(ab, zero_index) * 65535.0).round() as u16);
                }
            }

            let b2a = mft2_table(
                3,
                4,
                CMYK_B2A_POINTS as u8,
                258,
                &b2a_in,
                &grids.b2a_cmyk,
                &identity.repeat(4),
            );
            (a2b, b2a)
        }
        IccVersion::V4 => {
            // `lutAToBType` (`mAB `) uses v4 16-bit CIELAB encoding (L*=100 -> 0xFFFF, a*=0 -> 0x8080).
            let mut a2b_values = Vec::with_capacity(grids.a2b_lab.len() * 3);
            for &[l, a, b] in &grids.a2b_lab {
                a2b_values.push((clean(l / 100.0, 0.0, 1.0) * 65535.0).round() as u16);
                a2b_values.push((clean((a + 128.0) / 255.0, 0.0, 1.0) * 65535.0).round() as u16);
                a2b_values.push((clean((b + 128.0) / 255.0, 0.0, 1.0) * 65535.0).round() as u16);
            }
            let mut a2b = tag_type(b"mAB ");
            a2b.extend([4, 3, 0, 0]);
            // Identity B curves at offset 32 (3 * 12 = 36 bytes), followed by CLUT at offset 68.
            for offset in [32_usize, 0, 0, 68, 0] {
                put_u32(&mut a2b, offset);
            }
            for _ in 0..3 {
                a2b.extend(tag_type(b"curv"));
                put_u32(&mut a2b, 0);
            }
            append_staged_clut(&mut a2b, &[CMYK_A2B_POINTS as u8; 4], &a2b_values);

            // `lutBToAType` (`mBA `): B curves map v4-encoded `L*a*b*` into grid coordinates.
            // With 256 curve entries (255 intervals), `(ab + 128) / 255 * 255 = ab + 128`, so
            // `ab = 0` sits at exact entry 128.
            let mut b_curves = Vec::new();
            // L* is identity (`curv` count 0 = 12 bytes).
            b_curves.extend(tag_type(b"curv"));
            put_u32(&mut b_curves, 0);
            // a* and b* each have 256 entries (12 + 512 = 524 bytes, 4-byte aligned).
            for zero_index in [CMYK_A_ZERO_INDEX, CMYK_B_ZERO_INDEX] {
                b_curves.extend(tag_type(b"curv"));
                put_u32(&mut b_curves, 256);
                for k in 0..256_usize {
                    let ab = k as f32 - 128.0;
                    let sample = (cmyk_b2a_axis_norm(ab, zero_index) * 65535.0).round() as u16;
                    b_curves.extend(sample.to_be_bytes());
                }
            }
            let clut_offset = 32 + b_curves.len();
            let mut b2a = tag_type(b"mBA ");
            b2a.extend([3, 4, 0, 0]);
            for offset in [32_usize, 0, 0, clut_offset, 0] {
                put_u32(&mut b2a, offset);
            }
            b2a.extend(b_curves);
            append_staged_clut(&mut b2a, &[CMYK_B2A_POINTS as u8; 3], &grids.b2a_cmyk);
            (a2b, b2a)
        }
    }
}

/// Encodes a 16-bit `lut16Type` (`mft2`) tag with an identity 3x3 matrix.
fn mft2_table(
    inputs: u8,
    outputs: u8,
    points: u8,
    input_entries: u16,
    input_tables: &[u16],
    clut: &[u16],
    output_tables: &[u16],
) -> Vec<u8> {
    let mut out = tag_type(b"mft2");
    out.extend([inputs, outputs, points, 0]);
    for i in 0..9 {
        put_fixed(&mut out, if i % 4 == 0 { 1.0 } else { 0.0 });
    }
    out.extend(input_entries.to_be_bytes());
    let output_entries = (output_tables.len() / usize::from(outputs)) as u16;
    out.extend(output_entries.to_be_bytes());
    for slice in [input_tables, clut, output_tables] {
        out.extend(slice.iter().flat_map(|v| v.to_be_bytes()));
    }
    out
}

/// Appends a 16-bit CLUT block to a v4 `mAB ` or `mBA ` tag.
fn append_staged_clut(out: &mut Vec<u8>, grid_points: &[u8], values: &[u16]) {
    let mut header = [0_u8; 20];
    for (slot, &p) in header.iter_mut().zip(grid_points) {
        *slot = p;
    }
    header[16] = 2;
    out.extend(header);
    out.extend(values.iter().flat_map(|v| v.to_be_bytes()));
    out.resize(out.len().next_multiple_of(4), 0);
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
                ProfileModel::Cmyk,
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

    #[test]
    fn cmyk_profile_reproduces_primaries_and_round_trips() {
        for version in [IccVersion::V2, IccVersion::V4] {
            let bytes = default_cmyk_profile(version);
            let profile = IccProfile::parse(&bytes).expect("valid CMYK ICC profile");
            assert!(profile.warnings().is_empty(), "{:?}", profile.warnings());
            assert_eq!(profile.space(), IccSpace::Cmyk);

            for inks in [
                [0.0, 0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
                [1.0, 1.0, 0.0, 0.0],
                [1.0, 0.0, 1.0, 0.0],
                [0.0, 1.0, 1.0, 0.0],
                [0.2, 0.5, 0.3, 0.1],
                [0.0, 0.0, 0.0, 0.5],
            ] {
                let expected = xyz_to_lab(cmyk::to_xyz(inks));
                let actual = xyz_to_lab(profile.to_xyz(&inks, RelativeColorimetric));
                let de = ((expected[0] - actual[0]).powi(2)
                    + (expected[1] - actual[1]).powi(2)
                    + (expected[2] - actual[2]).powi(2))
                .sqrt();
                assert!(
                    de < 0.6,
                    "v={version:?} inks={inks:?} expected={expected:?} actual={actual:?} dE={de}"
                );

                let xyz = cmyk::to_xyz(inks);
                let mut round_inks = [0.0; 4];
                assert!(profile.from_xyz(xyz, RelativeColorimetric, &mut round_inks));
                let round_lab = xyz_to_lab(profile.to_xyz(&round_inks, RelativeColorimetric));
                let rt_de = ((expected[0] - round_lab[0]).powi(2)
                    + (expected[1] - round_lab[1]).powi(2)
                    + (expected[2] - round_lab[2]).powi(2))
                .sqrt();
                let on_gamut_edge = inks[..3].contains(&1.0);
                let max_rt_de = if on_gamut_edge { 2.5 } else { 0.8 };
                assert!(
                    rt_de < max_rt_de,
                    "v={version:?} inks={inks:?} round_inks={round_inks:?} round_lab={round_lab:?} dE={rt_de}"
                );
            }
        }
    }
}
