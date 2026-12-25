//! Bounds-checked access to the numbers in a profile.

use super::profile::invalid;
use crate::curve::{Curve, Parametric};
use crate::error::ColorError;

pub(super) fn bytes<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..offset.checked_add(N)?)?.try_into().ok()
}

pub(super) fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    bytes(data, offset).map(u16::from_be_bytes)
}

pub(super) fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    bytes(data, offset).map(u32::from_be_bytes)
}

/// Reads an offset or count.
pub(super) fn size_at(data: &[u8], offset: usize) -> Option<usize> {
    usize::try_from(u32_at(data, offset)?).ok()
}

/// Reads an `s15Fixed16Number`.
pub(super) fn fixed_at(data: &[u8], offset: usize) -> Option<f32> {
    let value = i32::from_be_bytes(bytes(data, offset)?);
    Some((f64::from(value) / 65536.0) as f32)
}

/// Reads consecutive `s15Fixed16Number`s.
pub(super) fn fixed_array<const N: usize>(data: &[u8], offset: usize) -> Option<[f32; N]> {
    let mut out = [0.0; N];
    for (i, value) in out.iter_mut().enumerate() {
        *value = fixed_at(data, offset.checked_add(4 * i)?)?;
    }
    Some(out)
}

/// Reads `count` big-endian `u16`s starting at `offset`.
pub(super) fn u16_slice(data: &[u8], offset: usize, count: usize) -> Option<Vec<u16>> {
    let end = offset.checked_add(count.checked_mul(2)?)?;
    let (samples, _) = data.get(offset..end)?.as_chunks::<2>();
    Some(samples.iter().copied().map(u16::from_be_bytes).collect())
}

/// Turns 16-bit samples into a table curve.
pub(super) fn table_curve(samples: &[u16]) -> Curve {
    Curve::Table(samples.iter().map(|v| f32::from(*v) / 65535.0).collect())
}

/// Reads a `curveType` or `parametricCurveType` at `offset`; also returns its length.
pub(super) fn curve_at(data: &[u8], offset: usize) -> Result<(Curve, usize), ColorError> {
    let truncated = || invalid("truncated tone curve");
    match &bytes::<4>(data, offset).ok_or_else(truncated)? {
        b"curv" => {
            let count = size_at(data, offset + 8).ok_or_else(truncated)?;
            let samples = u16_slice(data, offset + 12, count).ok_or_else(truncated)?;
            let curve = match samples[..] {
                [] => Curve::Identity,
                [gamma] => Curve::Gamma(f32::from(gamma) / 256.0),
                _ => table_curve(&samples),
            };
            Ok((curve, 12 + 2 * count))
        }
        b"para" => {
            let kind = u16_at(data, offset + 8).ok_or_else(truncated)?;
            let count = match kind {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return Err(invalid("unknown parametric curve")),
            };
            let mut p = [0.0_f32; 7];
            for (i, value) in p.iter_mut().take(count).enumerate() {
                *value = fixed_at(data, offset + 12 + 4 * i).ok_or_else(truncated)?;
            }
            let [g, a, b, c, d, e, f] = p;
            // Kinds 1 and 2 switch where a x + b reaches zero.
            let zero = if a == 0.0 { f32::INFINITY } else { -b / a };
            let general = match kind {
                0 => return Ok((Curve::Gamma(g), 16)),
                1 => Parametric {
                    g,
                    a,
                    b,
                    c: 0.0,
                    d: zero,
                    e: 0.0,
                    f: 0.0,
                },
                2 => Parametric {
                    g,
                    a,
                    b,
                    c: 0.0,
                    d: zero,
                    e: c,
                    f: c,
                },
                3 => Parametric {
                    g,
                    a,
                    b,
                    c,
                    d,
                    e: 0.0,
                    f: 0.0,
                },
                _ => Parametric {
                    g,
                    a,
                    b,
                    c,
                    d,
                    e,
                    f,
                },
            };
            Ok((Curve::Parametric(general), 12 + 4 * count))
        }
        _ => Err(invalid("unknown tone curve type")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_curve_form() {
        let mut gamma = b"curv\0\0\0\0\0\0\0\x01".to_vec();
        gamma.extend([2, 0]);
        let (curve, length) = curve_at(&gamma, 0).expect("gamma curve");
        assert_eq!(length, 14);
        assert!((curve.eval(0.5) - 0.25).abs() < 1e-6);

        let (curve, _) = curve_at(b"curv\0\0\0\0\0\0\0\0", 0).expect("identity curve");
        assert_eq!(curve.eval(0.3), 0.3);

        let mut table = b"curv\0\0\0\0\0\0\0\x03".to_vec();
        table.extend([0, 0, 0xff, 0xff, 0xff, 0xff]);
        let (curve, _) = curve_at(&table, 0).expect("table curve");
        assert!((curve.eval(0.25) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn refuses_curves_that_run_past_the_end() {
        assert!(curve_at(b"curv\0\0\0\0\xff\xff\xff\xff", 0).is_err());
        assert!(curve_at(b"para\0\0\0\0\0\x03\0\0\0\0", 0).is_err());
        assert!(curve_at(b"para\0\0\0\0\0\x09\0\0", 0).is_err());
        assert!(curve_at(b"", 0).is_err());
    }
}
