//! Tone curves and their inverses.

use crate::math::clean;

/// Entries used when a curve must be sampled before it can be inverted.
const INVERSE_SAMPLES: usize = 4096;

/// `(a x + b)^g + e` from `d` up, and `c x + f` below it (ICC.1, 10.18).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Parametric {
    pub(crate) g: f32,
    pub(crate) a: f32,
    pub(crate) b: f32,
    pub(crate) c: f32,
    pub(crate) d: f32,
    pub(crate) e: f32,
    pub(crate) f: f32,
}

/// The sRGB transfer function (IEC 61966-2-1).
pub(crate) const SRGB: Parametric = Parametric {
    g: 2.4,
    a: 1.0 / 1.055,
    b: 0.055 / 1.055,
    c: 1.0 / 12.92,
    d: 0.04045,
    e: 0.0,
    f: 0.0,
};

impl Parametric {
    fn power(&self, x: f32) -> f32 {
        (self.a * x + self.b).max(0.0).powf(self.g) + self.e
    }

    pub(crate) fn eval(&self, x: f32) -> f32 {
        let y = if x >= self.d {
            self.power(x)
        } else {
            self.c * x + self.f
        };
        clean(y, 0.0, 1.0)
    }

    /// Whether [`Self::solve`] is valid.
    fn is_invertible(&self) -> bool {
        self.g > 0.0 && self.a > 0.0 && self.c >= 0.0 && self.d.is_finite()
    }

    /// The `x` for which [`Self::eval`] gives `y`.
    pub(crate) fn solve(&self, y: f32) -> f32 {
        let x = if y >= self.power(self.d) {
            ((y - self.e).max(0.0).powf(1.0 / self.g) - self.b) / self.a
        } else if self.c > 0.0 {
            ((y - self.f) / self.c).min(self.d)
        } else {
            self.d
        };
        clean(x, 0.0, 1.0)
    }
}

/// A tone curve from `0..=1` to `0..=1`.
#[derive(Debug, Clone)]
pub(crate) enum Curve {
    Identity,
    Gamma(f32),
    Parametric(Parametric),
    /// At least two evenly spaced samples.
    Table(Box<[f32]>),
}

impl Curve {
    pub(crate) fn eval(&self, x: f32) -> f32 {
        let x = clean(x, 0.0, 1.0);
        match self {
            Self::Identity => x,
            Self::Gamma(g) => clean(x.powf(*g), 0.0, 1.0),
            Self::Parametric(p) => p.eval(x),
            Self::Table(values) => {
                let position = x * values.len().saturating_sub(1) as f32;
                let index = position as usize;
                let low = values.get(index).copied().unwrap_or(0.0);
                let high = values.get(index + 1).copied().unwrap_or(low);
                low + (high - low) * (position - index as f32)
            }
        }
    }

    pub(crate) fn inverse(&self) -> InverseCurve {
        match self {
            Self::Identity => InverseCurve::Identity,
            Self::Gamma(g) if *g > 0.0 => InverseCurve::Power(1.0 / g),
            Self::Parametric(p) if p.is_invertible() => InverseCurve::Parametric(*p),
            Self::Table(values) => InverseCurve::from_samples(values.to_vec()),
            Self::Gamma(_) | Self::Parametric(_) => {
                let last = (INVERSE_SAMPLES - 1) as f32;
                InverseCurve::from_samples(
                    (0..INVERSE_SAMPLES)
                        .map(|i| self.eval(i as f32 / last))
                        .collect(),
                )
            }
        }
    }
}

/// The inverse of a [`Curve`].
#[derive(Debug, Clone)]
pub(crate) enum InverseCurve {
    Identity,
    Power(f32),
    Parametric(Parametric),
    /// Rising samples of the forward curve, read backward when it falls.
    Table {
        values: Box<[f32]>,
        falling: bool,
    },
}

impl InverseCurve {
    fn from_samples(mut values: Vec<f32>) -> Self {
        let falling = values.first() > values.last();
        if falling {
            values.reverse();
        }
        // Real profiles have small dips from rounding; a search needs rising values.
        let mut highest = 0.0_f32;
        for value in &mut values {
            highest = highest.max(*value);
            *value = highest;
        }
        Self::Table {
            values: values.into_boxed_slice(),
            falling,
        }
    }

    pub(crate) fn eval(&self, y: f32) -> f32 {
        let y = clean(y, 0.0, 1.0);
        match self {
            Self::Identity => y,
            Self::Power(p) => clean(y.powf(*p), 0.0, 1.0),
            Self::Parametric(p) => p.solve(y),
            Self::Table { values, falling } => {
                let x = search(values, y);
                if *falling { 1.0 - x } else { x }
            }
        }
    }
}

/// Finds where rising `values` reach `y`, as a fraction of their length.
fn search(values: &[f32], y: f32) -> f32 {
    if values.last().is_none_or(|last| y >= *last) {
        return 1.0;
    }
    let above = values.partition_point(|v| *v < y);
    let Some(below) = above.checked_sub(1) else {
        return 0.0;
    };
    let low = values.get(below).copied().unwrap_or(0.0);
    let high = values.get(above).copied().unwrap_or(1.0);
    let fraction = (y - low) / (high - low);
    clean(
        (below as f32 + fraction) / (values.len() - 1) as f32,
        0.0,
        1.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_round_trip(curve: &Curve, tolerance: f32) {
        let inverse = curve.inverse();
        for i in 0..=100 {
            let x = i as f32 / 100.0;
            let back = inverse.eval(curve.eval(x));
            assert!((back - x).abs() <= tolerance, "{x} came back as {back}");
        }
    }

    #[test]
    fn srgb_known_values() {
        assert!((SRGB.eval(0.5) - 0.214_041).abs() < 1e-5);
        assert!((SRGB.solve(0.184_187) - 0.466_3).abs() < 1e-3);
        assert!((SRGB.eval(0.04) - 0.04 / 12.92).abs() < 1e-7);
    }

    #[test]
    fn every_kind_of_curve_inverts() {
        assert_round_trip(&Curve::Identity, 0.0);
        assert_round_trip(&Curve::Gamma(2.2), 1e-4);
        assert_round_trip(&Curve::Parametric(SRGB), 1e-4);
        let samples = (0..256).map(|i| (i as f32 / 255.0).powi(2)).collect();
        assert_round_trip(&Curve::Table(samples), 1e-3);
        let falling = (0..256).map(|i| 1.0 - i as f32 / 255.0).collect();
        assert_round_trip(&Curve::Table(falling), 1e-3);
    }

    #[test]
    fn odd_curves_stay_in_range() {
        let odd = Parametric {
            g: -1.0,
            a: 0.0,
            b: f32::NAN,
            ..SRGB
        };
        let curve = Curve::Parametric(odd);
        let inverse = curve.inverse();
        for x in [f32::NAN, -1.0, 0.0, 0.5, 2.0] {
            assert!((0.0..=1.0).contains(&curve.eval(x)));
            assert!((0.0..=1.0).contains(&inverse.eval(x)));
        }
    }

    #[test]
    fn flat_ends_invert_to_black_and_white() {
        let curve = Curve::Table(vec![0.0, 0.0, 0.5, 1.0, 1.0].into_boxed_slice());
        assert_eq!(curve.inverse().eval(0.0), 0.0);
        assert_eq!(curve.inverse().eval(1.0), 1.0);
    }
}
