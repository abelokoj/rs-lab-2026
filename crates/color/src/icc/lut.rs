//! Multidimensional tables: `lut8Type`, `lut16Type`, `lutAToBType`, `lutBToAType`.

use super::profile::invalid;
use super::reader::{bytes, curve_at, fixed_array, size_at, table_curve, u16_at, u16_slice};
use crate::curve::Curve;
use crate::error::ColorError;
use crate::math::{Axis, MAX_AXES, copy, grid_axes, mul_vec, simplex};

/// The device or connection side a table reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LutInput {
    /// Encoded XYZ, the only input the matrix of `lut8Type` and `lut16Type` applies to.
    Xyz,
    Other,
}

#[derive(Debug)]
enum Stage {
    Curves(Vec<Curve>),
    Matrix { linear: [f32; 9], offset: [f32; 3] },
    Table { axes: Vec<Axis>, values: Vec<u16> },
}

/// A chain of curves, matrices and color tables on values in `0..=1`.
#[derive(Debug)]
pub(super) struct Lut {
    stages: Vec<Stage>,
    pub(super) inputs: usize,
    pub(super) outputs: usize,
    /// Whether L*a*b* uses the 16-bit encoding of version 2 profiles.
    pub(super) legacy_lab: bool,
}

impl Lut {
    pub(super) fn parse(tag: &[u8], input: LutInput) -> Result<Self, ColorError> {
        let truncated = || invalid("truncated color table");
        let kind = bytes::<4>(tag, 0).ok_or_else(truncated)?;
        let [inputs, outputs, points] = bytes::<3>(tag, 8).ok_or_else(truncated)?.map(usize::from);
        if !(1..=MAX_AXES).contains(&inputs) || !(1..=MAX_AXES).contains(&outputs) {
            return Err(invalid("bad channel count in color table"));
        }
        let stages = match &kind {
            b"mft1" | b"mft2" => {
                let wide = kind == *b"mft2";
                parse_simple(tag, inputs, outputs, points, wide, input)?
            }
            b"mAB " => parse_staged(tag, inputs, outputs, Order::DeviceToPcs)?,
            b"mBA " => parse_staged(tag, inputs, outputs, Order::PcsToDevice)?,
            _ => return Err(invalid("unknown color table type")),
        };
        Ok(Self {
            stages,
            inputs,
            outputs,
            legacy_lab: kind == *b"mft2",
        })
    }

    /// Evaluates the chain. `input` and `output` have `inputs` and `outputs` values.
    pub(super) fn eval(&self, input: &[f32], output: &mut [f32]) {
        let mut values = [0.0_f32; MAX_AXES];
        copy(&mut values, input);
        for stage in &self.stages {
            match stage {
                Stage::Curves(curves) => {
                    for (value, curve) in values.iter_mut().zip(curves) {
                        *value = curve.eval(*value);
                    }
                }
                Stage::Matrix { linear, offset } => {
                    let product = mul_vec(linear, [values[0], values[1], values[2]]);
                    for ((value, p), o) in values.iter_mut().zip(product).zip(offset) {
                        *value = p + o;
                    }
                }
                Stage::Table {
                    axes,
                    values: table,
                } => {
                    let mut sums = [0.0_f32; MAX_AXES];
                    simplex(&values, axes, |index, weight| {
                        let corner = table.get(index..).unwrap_or_default();
                        for (sum, value) in sums.iter_mut().take(self.outputs).zip(corner) {
                            *sum += weight * f32::from(*value);
                        }
                    });
                    values = sums.map(|s| s / 65535.0);
                }
            }
        }
        copy(output, &values);
    }
}

/// Lays out a color table and checks that `values` can fill it.
fn table_layout(points: &[usize], outputs: usize) -> Result<(Vec<Axis>, usize), ColorError> {
    grid_axes(points, outputs).ok_or_else(|| invalid("bad color table size"))
}

fn read_samples(tag: &[u8], offset: usize, count: usize, wide: bool) -> Option<Vec<u16>> {
    if wide {
        return u16_slice(tag, offset, count);
    }
    let samples = tag.get(offset..offset.checked_add(count)?)?;
    Some(samples.iter().map(|v| u16::from(*v) * 257).collect())
}

/// Reads `lut8Type` or, when `wide`, `lut16Type`.
fn parse_simple(
    tag: &[u8],
    inputs: usize,
    outputs: usize,
    points: usize,
    wide: bool,
    input: LutInput,
) -> Result<Vec<Stage>, ColorError> {
    let truncated = || invalid("truncated color table");
    let mut stages = Vec::with_capacity(4);
    if input == LutInput::Xyz && inputs == 3 {
        stages.push(Stage::Matrix {
            linear: fixed_array(tag, 12).ok_or_else(truncated)?,
            offset: [0.0; 3],
        });
    }
    let (input_entries, output_entries, mut offset) = if wide {
        let first = u16_at(tag, 48).ok_or_else(truncated)?;
        let second = u16_at(tag, 50).ok_or_else(truncated)?;
        (usize::from(first), usize::from(second), 52)
    } else {
        (256, 256, 48)
    };
    if input_entries < 2 || output_entries < 2 {
        return Err(invalid("tone table with fewer than 2 entries"));
    }
    let width = if wide { 2 } else { 1 };
    let mut take = |count: usize| -> Result<Vec<u16>, ColorError> {
        let samples = read_samples(tag, offset, count, wide).ok_or_else(truncated)?;
        offset += count * width;
        Ok(samples)
    };
    let curves = |samples: Vec<u16>, entries: usize| -> Stage {
        Stage::Curves(samples.chunks_exact(entries).map(table_curve).collect())
    };
    stages.push(curves(take(input_entries * inputs)?, input_entries));
    let (axes, count) = table_layout(&vec![points; inputs], outputs)?;
    stages.push(Stage::Table {
        axes,
        values: take(count)?,
    });
    stages.push(curves(take(output_entries * outputs)?, output_entries));
    Ok(stages)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    DeviceToPcs,
    PcsToDevice,
}

/// Reads `lutAToBType` or `lutBToAType`, whose parts are found through offsets.
fn parse_staged(
    tag: &[u8],
    inputs: usize,
    outputs: usize,
    order: Order,
) -> Result<Vec<Stage>, ColorError> {
    let truncated = || invalid("truncated color table");
    let (device, pcs) = match order {
        Order::DeviceToPcs => (inputs, outputs),
        Order::PcsToDevice => (outputs, inputs),
    };
    if pcs != 3 {
        return Err(invalid("connection space without 3 channels"));
    }
    let curves = |field: usize, count: usize| -> Result<Option<Stage>, ColorError> {
        let mut offset = size_at(tag, field).ok_or_else(truncated)?;
        if offset == 0 {
            return Ok(None);
        }
        let mut curves = Vec::with_capacity(count);
        for _ in 0..count {
            // Offsets come from 32-bit fields, so this only matters on 32-bit targets.
            if offset > tag.len() {
                return Err(truncated());
            }
            let (curve, length) = curve_at(tag, offset)?;
            curves.push(curve);
            offset += length.next_multiple_of(4);
        }
        Ok(Some(Stage::Curves(curves)))
    };
    let b = curves(12, pcs)?;
    let matrix = match size_at(tag, 16).ok_or_else(truncated)? {
        0 => None,
        offset => {
            let numbers: [f32; 12] = fixed_array(tag, offset).ok_or_else(truncated)?;
            let (linear, shift) = numbers.split_at(9);
            let mut matrix = ([0.0; 9], [0.0; 3]);
            copy(&mut matrix.0, linear);
            copy(&mut matrix.1, shift);
            Some(Stage::Matrix {
                linear: matrix.0,
                offset: matrix.1,
            })
        }
    };
    let m = curves(20, pcs)?;
    let table = match size_at(tag, 24).ok_or_else(truncated)? {
        0 => None,
        offset => Some(parse_table(tag, offset, inputs, outputs)?),
    };
    let a = curves(28, device)?;
    if table.is_none() && inputs != outputs {
        return Err(invalid("color table missing between unequal channels"));
    }
    let stages = match order {
        Order::DeviceToPcs => [a, table, m, matrix, b],
        Order::PcsToDevice => [b, matrix, m, table, a],
    };
    Ok(stages.into_iter().flatten().collect())
}

fn parse_table(
    tag: &[u8],
    offset: usize,
    inputs: usize,
    outputs: usize,
) -> Result<Stage, ColorError> {
    let truncated = || invalid("truncated color table");
    let header: [u8; 20] = bytes(tag, offset).ok_or_else(truncated)?;
    let points: Vec<usize> = header
        .iter()
        .take(inputs)
        .map(|p| usize::from(*p))
        .collect();
    let wide = match header[16] {
        1 => false,
        2 => true,
        _ => return Err(invalid("bad color table precision")),
    };
    let (axes, count) = table_layout(&points, outputs)?;
    let values = read_samples(tag, offset + 20, count, wide).ok_or_else(truncated)?;
    Ok(Stage::Table { axes, values })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `lut8Type` with identity curves whose table inverts one channel into three.
    fn inverting_lut8() -> Vec<u8> {
        let mut tag = b"mft1\0\0\0\0\x01\x03\x02\0".to_vec();
        tag.extend([0; 36]);
        tag.extend(0..=255_u8);
        tag.extend([255, 255, 255, 0, 0, 0]);
        for _ in 0..3 {
            tag.extend(0..=255_u8);
        }
        tag
    }

    #[test]
    fn evaluates_lut8() {
        let lut = Lut::parse(&inverting_lut8(), LutInput::Other).expect("valid table");
        let mut out = [0.0; 3];
        lut.eval(&[0.25], &mut out);
        assert!(out.iter().all(|v| (v - 0.75).abs() < 1e-3), "{out:?}");
        assert!(!lut.legacy_lab);
    }

    #[test]
    fn refuses_every_truncation() {
        let tag = inverting_lut8();
        for length in 0..tag.len() {
            assert!(
                Lut::parse(&tag[..length], LutInput::Other).is_err(),
                "accepted {length} of {} bytes",
                tag.len()
            );
        }
    }

    #[test]
    fn refuses_a_table_too_large_to_exist() {
        let mut tag = b"mft2\0\0\0\0\x0f\x0f\xff\0".to_vec();
        tag.extend([0; 36]);
        tag.extend([0, 2, 0, 2]);
        tag.extend([0; 200]);
        assert!(Lut::parse(&tag, LutInput::Other).is_err());
    }

    #[test]
    fn evaluates_a_staged_table_in_order() {
        // Matrix that doubles each channel and adds 0.25, then identity B curves.
        let mut tag = b"mAB \0\0\0\0\x03\x03\0\0".to_vec();
        for field in [80_u32, 32, 0, 0, 0] {
            tag.extend(field.to_be_bytes());
        }
        for number in [
            2.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 2.0, 0.25, 0.25, 0.25,
        ] {
            tag.extend(((number * 65536.0) as i32).to_be_bytes());
        }
        for _ in 0..3 {
            tag.extend(b"curv\0\0\0\0\0\0\0\0");
        }
        let lut = Lut::parse(&tag, LutInput::Other).expect("valid table");
        let mut out = [0.0; 3];
        lut.eval(&[0.0, 0.25, 0.5], &mut out);
        assert_eq!(out, [0.25, 0.75, 1.0]);
    }
}
