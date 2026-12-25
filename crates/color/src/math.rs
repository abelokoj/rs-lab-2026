//! Matrices, CIE formulas, and buffers shared by the crate.

/// CIE XYZ with the white at [`D50`].
pub(crate) type Xyz = [f32; 3];

/// A 3 x 3 matrix, row by row, applied to column vectors.
pub(crate) type Mat3 = [f32; 9];

/// The white of the ICC connection space (ICC.1, 7.2.16).
pub(crate) const D50: Xyz = [0.9642, 1.0, 0.8249];

/// CIE 1976 L* switches from a cube root to a line at this ratio, (6/29)^3.
const LAB_EPSILON: f32 = 216.0 / 24389.0;
/// Slope of that line times 116, (29/3)^3.
const LAB_KAPPA: f32 = 24389.0 / 27.0;

/// Linear Bradford cone response matrix (ICC.1 annex E).
const BRADFORD: [f64; 9] = [
    0.8951, 0.2664, -0.1614, -0.7502, 1.7135, 0.0367, 0.0389, -0.0685, 1.0296,
];

/// Clamps to `lo..=hi`; NaN becomes `lo`.
pub(crate) fn clean(value: f32, lo: f32, hi: f32) -> f32 {
    if value.is_nan() {
        lo
    } else {
        value.max(lo).min(hi)
    }
}

/// Copies as many values as both slices hold.
pub(crate) fn copy(out: &mut [f32], values: &[f32]) {
    for (o, v) in out.iter_mut().zip(values) {
        *o = *v;
    }
}

/// Reads the first three values, using 0 for missing ones.
pub(crate) fn first_three(values: &[f32]) -> [f32; 3] {
    let mut out = [0.0; 3];
    copy(&mut out, values);
    out
}

/// Runs `f` with a zeroed buffer, on the stack for up to 32 values.
pub(crate) fn with_buffer<R>(len: usize, f: impl FnOnce(&mut [f32]) -> R) -> R {
    let mut stack = [0.0_f32; 32];
    match stack.get_mut(..len) {
        Some(buffer) => f(buffer),
        None => f(&mut vec![0.0; len]),
    }
}

pub(crate) fn mul_vec(m: &Mat3, v: [f32; 3]) -> [f32; 3] {
    [
        m[0] * v[0] + m[1] * v[1] + m[2] * v[2],
        m[3] * v[0] + m[4] * v[1] + m[5] * v[2],
        m[6] * v[0] + m[7] * v[1] + m[8] * v[2],
    ]
}

pub(crate) fn mul(a: &[f64; 9], b: &[f64; 9]) -> [f64; 9] {
    std::array::from_fn(|i| {
        let (row, col) = (i / 3 * 3, i % 3);
        a[row] * b[col] + a[row + 1] * b[col + 3] + a[row + 2] * b[col + 6]
    })
}

pub(crate) fn diagonal(v: [f64; 3]) -> [f64; 9] {
    [v[0], 0.0, 0.0, 0.0, v[1], 0.0, 0.0, 0.0, v[2]]
}

/// Inverts `m`, or returns `None` when it is singular or not finite.
pub(crate) fn invert(m: &[f64; 9]) -> Option<[f64; 9]> {
    let cofactors = [
        m[4] * m[8] - m[5] * m[7],
        m[2] * m[7] - m[1] * m[8],
        m[1] * m[5] - m[2] * m[4],
        m[5] * m[6] - m[3] * m[8],
        m[0] * m[8] - m[2] * m[6],
        m[2] * m[3] - m[0] * m[5],
        m[3] * m[7] - m[4] * m[6],
        m[1] * m[6] - m[0] * m[7],
        m[0] * m[4] - m[1] * m[3],
    ];
    let determinant = m[0] * cofactors[0] + m[1] * cofactors[3] + m[2] * cofactors[6];
    let inverse = cofactors.map(|c| c / determinant);
    (determinant.abs() > 1e-18 && inverse.iter().all(|v| v.is_finite())).then_some(inverse)
}

pub(crate) fn widen<const N: usize>(m: &[f32; N]) -> [f64; N] {
    m.map(f64::from)
}

pub(crate) fn narrow<const N: usize>(m: &[f64; N]) -> [f32; N] {
    m.map(|v| v as f32)
}

/// Bradford adaptation from the white `from` to the white `to`.
pub(crate) fn adaptation(from: [f64; 3], to: [f64; 3]) -> [f64; 9] {
    let cone = |white: [f64; 3]| -> [f64; 3] {
        std::array::from_fn(|i| {
            BRADFORD[3 * i] * white[0]
                + BRADFORD[3 * i + 1] * white[1]
                + BRADFORD[3 * i + 2] * white[2]
        })
    };
    let (source, target) = (cone(from), cone(to));
    let scale = std::array::from_fn(|i| target[i] / source[i]);
    let identity = diagonal([1.0; 3]);
    let Some(back) = invert(&BRADFORD) else {
        return identity;
    };
    let result = mul(&back, &mul(&diagonal(scale), &BRADFORD));
    if result.iter().all(|v| v.is_finite()) {
        result
    } else {
        identity
    }
}

/// XYZ divided by its white, from L*a*b*.
pub(crate) fn lab_to_relative(lab: [f32; 3]) -> [f32; 3] {
    let fy = (lab[0] + 16.0) / 116.0;
    [fy + lab[1] / 500.0, fy, fy - lab[2] / 200.0].map(|f| {
        let cube = f * f * f;
        if cube > LAB_EPSILON {
            cube
        } else {
            (116.0 * f - 16.0) / LAB_KAPPA
        }
    })
}

/// L*a*b* from XYZ divided by its white.
pub(crate) fn relative_to_lab(relative: [f32; 3]) -> [f32; 3] {
    let [fx, fy, fz] = relative.map(|t| {
        if t > LAB_EPSILON {
            t.cbrt()
        } else {
            (LAB_KAPPA * t + 16.0) / 116.0
        }
    });
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

pub(crate) fn lab_to_xyz(lab: [f32; 3]) -> Xyz {
    let r = lab_to_relative(lab);
    [r[0] * D50[0], r[1] * D50[1], r[2] * D50[2]]
}

pub(crate) fn xyz_to_lab(xyz: Xyz) -> [f32; 3] {
    relative_to_lab([xyz[0] / D50[0], xyz[1] / D50[1], xyz[2] / D50[2]])
}

/// One axis of an interpolation grid.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Axis {
    /// Grid points along the axis, at least 1.
    pub(crate) points: usize,
    /// Distance between neighboring points in the table.
    pub(crate) stride: usize,
}

/// The most axes a grid may have (ICC allows 15 colorants).
pub(crate) const MAX_AXES: usize = 16;

/// Lays out a grid whose last axis changes fastest, `outputs` values per point.
///
/// Returns the axes and the total number of values, or `None` when a size is zero,
/// there are too many axes, or the total overflows.
pub(crate) fn grid_axes(points: &[usize], outputs: usize) -> Option<(Vec<Axis>, usize)> {
    if points.is_empty() || points.len() > MAX_AXES || outputs == 0 {
        return None;
    }
    let mut stride = outputs;
    let mut axes = Vec::with_capacity(points.len());
    for &count in points.iter().rev() {
        if count == 0 {
            return None;
        }
        axes.push(Axis {
            points: count,
            stride,
        });
        stride = stride.checked_mul(count)?;
    }
    axes.reverse();
    Some((axes, stride))
}

/// Visits the corners of the simplex around `input` with their weights.
///
/// The cell is cut along the diagonal from its lowest to its highest corner, which
/// for three axes is tetrahedral interpolation. `input` is in `0..=1`.
pub(crate) fn simplex(input: &[f32], axes: &[Axis], mut visit: impl FnMut(usize, f32)) {
    let mut steps = [(0.0_f32, 0_usize); MAX_AXES];
    let mut index = 0;
    let mut used = 0;
    for ((step, axis), value) in steps.iter_mut().zip(axes).zip(input) {
        let position = clean(*value, 0.0, 1.0) * (axis.points - 1) as f32;
        let cell = (position as usize).min(axis.points.saturating_sub(2));
        index += cell * axis.stride;
        *step = (position - cell as f32, axis.stride);
        used += 1;
    }
    let steps = &mut steps[..used];
    steps.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let mut previous = 1.0;
    for &(fraction, stride) in steps.iter() {
        if previous > fraction {
            visit(index, previous - fraction);
        }
        if fraction <= 0.0 {
            return;
        }
        index += stride;
        previous = fraction;
    }
    visit(index, previous);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: &[f32], b: &[f32], tolerance: f32) {
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b) {
            assert!((x - y).abs() <= tolerance, "{a:?} is not close to {b:?}");
        }
    }

    #[test]
    fn lab_of_white_and_mid_gray() {
        close(&xyz_to_lab(D50), &[100.0, 0.0, 0.0], 1e-3);
        let gray = [D50[0] * 0.184_187, 0.184_187, D50[2] * 0.184_187];
        close(&xyz_to_lab(gray), &[50.0, 0.0, 0.0], 1e-2);
    }

    #[test]
    fn lab_round_trips_including_dark_colors() {
        for lab in [[50.0, 40.0, -60.0], [3.0, 1.0, -2.0], [92.0, -80.0, 70.0]] {
            close(&xyz_to_lab(lab_to_xyz(lab)), &lab, 1e-2);
        }
    }

    #[test]
    fn inverse_times_matrix_is_identity() {
        let inverse = invert(&BRADFORD).expect("Bradford matrix is regular");
        let product = narrow(&mul(&inverse, &BRADFORD));
        close(&product, &narrow(&diagonal([1.0; 3])), 1e-6);
        assert!(invert(&[1.0; 9]).is_none());
    }

    #[test]
    fn adaptation_moves_white_to_white() {
        let m = narrow(&adaptation([0.9505, 1.0, 1.089], widen(&D50)));
        close(&mul_vec(&m, [0.9505, 1.0, 1.089]), &D50, 1e-5);
    }

    #[test]
    fn simplex_weights_sum_to_one_and_reproduce_planes() {
        let (axes, total) = grid_axes(&[3, 4, 5], 1).expect("small grid");
        assert_eq!(total, 60);
        for input in [[0.0, 0.0, 0.0], [1.0, 1.0, 1.0], [0.3, 0.9, 0.55]] {
            let (mut sum, mut plane) = (0.0, 0.0);
            simplex(&input, &axes, |index, weight| {
                assert!(index < total);
                let (a, b, c) = (index / 20, index / 5 % 4, index % 5);
                sum += weight;
                plane += weight * (a as f32 / 2.0 + b as f32 / 3.0 + c as f32 / 4.0);
            });
            close(&[sum, plane], &[1.0, input.iter().sum()], 1e-5);
        }
    }

    #[test]
    fn clean_handles_nan_and_infinity() {
        assert_eq!(clean(f32::NAN, 0.0, 1.0), 0.0);
        assert_eq!(clean(f32::INFINITY, 0.0, 1.0), 1.0);
        assert_eq!(clean(-3.0, 0.0, 1.0), 0.0);
    }
}
