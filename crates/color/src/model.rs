//! Gray and three-channel spaces described by tone curves and a matrix.

use crate::curve::{Curve, InverseCurve, SRGB};
use crate::math::{
    D50, Mat3, Xyz, adaptation, clean, diagonal, invert, lab_to_xyz, mul, mul_vec, narrow, widen,
    xyz_to_lab,
};

/// What the output of a gray curve measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrayScale {
    Luminance,
    /// L*, divided by 100.
    Lightness,
}

/// One tone curve along the neutral axis.
#[derive(Debug)]
pub(crate) struct GrayModel {
    curve: Curve,
    inverse: InverseCurve,
    scale: GrayScale,
}

impl GrayModel {
    pub(crate) fn new(curve: Curve, scale: GrayScale) -> Self {
        Self {
            inverse: curve.inverse(),
            curve,
            scale,
        }
    }

    pub(crate) fn srgb() -> Self {
        Self::new(Curve::Parametric(SRGB), GrayScale::Luminance)
    }

    pub(crate) fn to_xyz(&self, value: f32) -> Xyz {
        let level = self.curve.eval(value);
        match self.scale {
            GrayScale::Luminance => D50.map(|w| w * level),
            GrayScale::Lightness => lab_to_xyz([level * 100.0, 0.0, 0.0]),
        }
    }

    #[expect(
        clippy::wrong_self_convention,
        reason = "converts D50 XYZ using this gray model, pairing with to_xyz"
    )]
    pub(crate) fn from_xyz(&self, xyz: Xyz) -> f32 {
        self.inverse.eval(match self.scale {
            GrayScale::Luminance => xyz[1],
            GrayScale::Lightness => xyz_to_lab(xyz)[0] / 100.0,
        })
    }
}

/// Three tone curves followed by a matrix to XYZ.
#[derive(Debug)]
pub(crate) struct MatrixModel {
    pub(crate) curves: [Curve; 3],
    pub(crate) inverses: [InverseCurve; 3],
    pub(crate) matrix: Mat3,
    /// `None` when the primaries are degenerate.
    pub(crate) inverse_matrix: Option<Mat3>,
}

impl MatrixModel {
    /// `matrix` turns linear channel values into D50 XYZ.
    pub(crate) fn new(curves: [Curve; 3], matrix: &[f64; 9]) -> Self {
        let inverses = std::array::from_fn(|i| curves[i].inverse());
        Self {
            curves,
            inverses,
            matrix: narrow(matrix),
            inverse_matrix: invert(matrix).map(|m| narrow(&m)),
        }
    }

    pub(crate) fn srgb() -> Self {
        let matrix =
            primaries_matrix(SRGB_PRIMARIES, D65_XY).unwrap_or_else(|| diagonal(widen(&D50)));
        Self::new([const { Curve::Parametric(SRGB) }; 3], &matrix)
    }

    pub(crate) fn to_xyz(&self, rgb: [f32; 3]) -> Xyz {
        mul_vec(
            &self.matrix,
            std::array::from_fn(|i| self.curves[i].eval(rgb[i])),
        )
    }

    #[expect(
        clippy::wrong_self_convention,
        reason = "converts D50 XYZ using this matrix model, pairing with to_xyz"
    )]
    pub(crate) fn from_xyz(&self, xyz: Xyz) -> Option<[f32; 3]> {
        let linear = mul_vec(self.inverse_matrix.as_ref()?, xyz);
        Some(std::array::from_fn(|i| self.inverses[i].eval(linear[i])))
    }
}

/// Chromaticities of the sRGB red, green and blue (IEC 61966-2-1).
pub(crate) const SRGB_PRIMARIES: [[f32; 2]; 3] = [[0.64, 0.33], [0.30, 0.60], [0.15, 0.06]];

/// Chromaticity of daylight at 6500 K.
pub(crate) const D65_XY: [f32; 2] = [0.3127, 0.3290];

fn chromaticity_to_xyz(xy: [f32; 2]) -> [f64; 3] {
    let [x, y] = xy.map(f64::from);
    [x / y, 1.0, (1.0 - x - y) / y]
}

/// Linear RGB to D50 XYZ for the given primaries and white.
///
/// Returns `None` when the primaries do not span a triangle.
pub(crate) fn primaries_matrix(primaries: [[f32; 2]; 3], white: [f32; 2]) -> Option<[f64; 9]> {
    let [r, g, b] = primaries.map(chromaticity_to_xyz);
    let white = chromaticity_to_xyz(white);
    let columns = [r[0], g[0], b[0], r[1], g[1], b[1], r[2], g[2], b[2]];
    let inverse = invert(&columns)?;
    let scale: [f64; 3] = std::array::from_fn(|i| {
        inverse[3 * i] * white[0] + inverse[3 * i + 1] * white[1] + inverse[3 * i + 2] * white[2]
    });
    let matrix = mul(
        &adaptation(white, widen(&D50)),
        &mul(&columns, &diagonal(scale)),
    );
    matrix.iter().all(|v| v.is_finite()).then_some(matrix)
}

/// `white` if it can be a white point, otherwise D50.
pub(crate) fn usable_white(white: [f32; 3]) -> [f32; 3] {
    if white.iter().all(|v| v.is_finite() && *v > 0.0) {
        white
    } else {
        D50
    }
}

/// A gamma usable as an exponent; anything else becomes 1.
pub(crate) fn usable_gamma(gamma: f32) -> f32 {
    if gamma.is_finite() && gamma > 0.0 {
        clean(gamma, 0.01, 100.0)
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_matrix_matches_the_published_one() {
        let model = MatrixModel::srgb();
        let published = [
            0.4361, 0.3851, 0.1431, 0.2225, 0.7169, 0.0606, 0.0139, 0.0971, 0.7142,
        ];
        for (a, b) in model.matrix.iter().zip(published) {
            assert!((a - b).abs() < 5e-4, "{:?}", model.matrix);
        }
    }

    #[test]
    fn white_maps_to_d50_and_back() {
        let model = MatrixModel::srgb();
        let white = model.to_xyz([1.0; 3]);
        for (a, b) in white.iter().zip(D50) {
            assert!((a - b).abs() < 1e-5);
        }
        let back = model.from_xyz(white).expect("sRGB matrix is regular");
        assert!(back.iter().all(|v| (v - 1.0).abs() < 1e-5));
    }

    #[test]
    fn degenerate_primaries_are_refused() {
        assert!(primaries_matrix([[0.3, 0.3]; 3], D65_XY).is_none());
        assert!(primaries_matrix([[0.3, 0.0]; 3], D65_XY).is_none());
    }
}
