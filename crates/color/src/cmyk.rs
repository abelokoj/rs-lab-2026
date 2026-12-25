//! Built-in device CMYK, used when no CMYK profile is supplied.
//!
//! Overlapping halftone dots are modeled with the Neugebauer equations: each of the
//! eight overprints of cyan, magenta and yellow covers the share of paper that random
//! dots would give it. Averaging square roots (Yule-Nielsen with n = 2) stands in for
//! dot gain. Black scales the result with the sRGB curve, so a black-only color equals
//! the device gray with the same darkness, and gray survives a trip through CMYK.

use std::sync::LazyLock;

use crate::curve::SRGB;
use crate::math::{Xyz, lab_to_xyz, mul_vec};
use crate::model::MatrixModel;
use crate::solve::{nearest_inputs, refine_inputs};

/// L*a*b* of the solid overprints relative to paper; bit 0 is cyan, 1 magenta, 2 yellow.
///
/// Rounded values typical of offset printing on coated paper, chosen for this model.
const OVERPRINTS: [[f32; 3]; 8] = [
    [100.0, 0.0, 0.0],
    [57.0, -37.0, -50.0],
    [50.0, 75.0, -4.0],
    [25.0, 20.0, -48.0],
    [92.0, -6.0, 94.0],
    [52.0, -67.0, 27.0],
    [49.0, 69.0, 49.0],
    [22.0, 0.0, 0.0],
];

/// Square roots of the XYZ values of [`OVERPRINTS`].
static ROOTS: LazyLock<[[f32; 3]; 8]> =
    LazyLock::new(|| OVERPRINTS.map(|lab| lab_to_xyz(lab).map(f32::sqrt)));

static SRGB_MODEL: LazyLock<MatrixModel> = LazyLock::new(MatrixModel::srgb);

fn mix_inks(cmy: [f32; 3]) -> Xyz {
    let mut sum = [0.0_f32; 3];
    for (index, root) in ROOTS.iter().enumerate() {
        let mut weight = 1.0;
        for (bit, ink) in cmy.iter().enumerate() {
            weight *= if (index >> bit) & 1 == 1 {
                *ink
            } else {
                1.0 - ink
            };
        }
        for (s, r) in sum.iter_mut().zip(root) {
            *s += weight * r;
        }
    }
    sum.map(|s| s * s)
}

/// Converts ink amounts in `0..=1` to D50 XYZ.
pub(crate) fn to_xyz(cmyk: [f32; 4]) -> Xyz {
    let [c, m, y, k] = cmyk;
    let light = SRGB.eval(1.0 - k);
    mix_inks([c, m, y]).map(|v| v * light)
}

/// Converts D50 XYZ to ink amounts, printing the gray part of a color with black ink.
pub(crate) fn from_xyz(xyz: Xyz) -> [f32; 4] {
    let brightest = SRGB_MODEL.inverse_matrix.map_or(xyz[1], |inverse| {
        let linear = mul_vec(&inverse, xyz);
        linear[0].max(linear[1]).max(linear[2])
    });
    if brightest.is_nan() || brightest <= 1e-6 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let light = brightest.min(1.0);
    let mut cmy = [0.0; 3];
    nearest_inputs(xyz.map(|v| v / light), &mut cmy, |v| {
        mix_inks([v[0], v[1], v[2]])
    });
    let mut inks = [cmy[0], cmy[1], cmy[2], 1.0 - SRGB.solve(light)];
    // Colored inks also absorb a little of the light they should pass, so the first guess
    // can be too dark. Trading some black ink for color corrects that.
    refine_inputs(xyz, &mut inks, |v| to_xyz([v[0], v[1], v[2], v[3]]));
    inks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::{D50, xyz_to_lab};

    #[test]
    fn paper_is_white_and_black_ink_is_black() {
        let paper = to_xyz([0.0; 4]);
        for (a, b) in paper.iter().zip(D50) {
            assert!((a - b).abs() < 1e-5);
        }
        assert_eq!(to_xyz([0.0, 0.0, 0.0, 1.0]), [0.0; 3]);
    }

    #[test]
    fn solid_inks_have_their_listed_colors() {
        let lab = xyz_to_lab(to_xyz([0.0, 1.0, 1.0, 0.0]));
        for (a, b) in lab.iter().zip(OVERPRINTS[6]) {
            assert!((a - b).abs() < 0.05, "{lab:?}");
        }
    }

    #[test]
    fn grays_use_black_ink_only() {
        for level in [0.0, 0.1, 0.5, 0.9, 1.0] {
            let xyz = D50.map(|w| w * SRGB.eval(level));
            let cmyk = from_xyz(xyz);
            assert!(cmyk[..3].iter().all(|v| *v < 0.01), "{cmyk:?}");
            assert!((cmyk[3] - (1.0 - level)).abs() < 1e-3, "{cmyk:?}");
        }
    }

    #[test]
    fn more_ink_is_never_lighter() {
        for ink in 0..4 {
            let mut last = f32::MAX;
            for step in 0..=20 {
                let mut cmyk = [0.1; 4];
                cmyk[ink] = step as f32 / 20.0;
                let y = to_xyz(cmyk)[1];
                assert!(y <= last, "ink {ink} at step {step}");
                last = y;
            }
        }
    }
}
