//! Double-precision points and matrices, and curve flattening.

use std::ops::{Add, Mul, Neg, Sub};

use rupdf_core::{IntRect, Matrix, Path, PathSegment, Point, Rect};

/// Most lines one curve becomes. At the default tolerance this covers curves 800,000 pixels wide.
const MAX_CURVE_LINES: f64 = 4096.0;

/// A point or vector.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Vec2 {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

impl Vec2 {
    pub(crate) const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub(crate) fn dot(self, other: Self) -> f64 {
        self.x * other.x + self.y * other.y
    }

    /// Positive when `other` lies on the side of [`Self::turned`].
    pub(crate) fn cross(self, other: Self) -> f64 {
        self.x * other.y - self.y * other.x
    }

    pub(crate) fn length(self) -> f64 {
        self.x.hypot(self.y)
    }

    /// This vector turned by 90 degrees from the x axis toward the y axis.
    pub(crate) const fn turned(self) -> Self {
        Self::new(-self.y, self.x)
    }

    /// This vector turned by the angle with the given sine and cosine.
    pub(crate) fn rotated(self, (sin, cos): (f64, f64)) -> Self {
        Self::new(self.x * cos - self.y * sin, self.x * sin + self.y * cos)
    }
}

impl From<Point> for Vec2 {
    fn from(point: Point) -> Self {
        Self::new(f64::from(point.x), f64::from(point.y))
    }
}

impl Add for Vec2 {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self::new(self.x + other.x, self.y + other.y)
    }
}

impl Sub for Vec2 {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self::new(self.x - other.x, self.y - other.y)
    }
}

impl Mul<f64> for Vec2 {
    type Output = Self;

    fn mul(self, factor: f64) -> Self {
        Self::new(self.x * factor, self.y * factor)
    }
}

impl Neg for Vec2 {
    type Output = Self;

    fn neg(self) -> Self {
        Self::new(-self.x, -self.y)
    }
}

/// A [`Matrix`] in double precision, with the same row-vector convention.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Affine {
    pub(crate) a: f64,
    pub(crate) b: f64,
    pub(crate) c: f64,
    pub(crate) d: f64,
    pub(crate) e: f64,
    pub(crate) f: f64,
}

impl From<Matrix> for Affine {
    fn from(m: Matrix) -> Self {
        let [a, b, c, d, e, f] = [m.a, m.b, m.c, m.d, m.e, m.f].map(f64::from);
        Self { a, b, c, d, e, f }
    }
}

impl Affine {
    pub(crate) const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    pub(crate) const fn translate(v: Vec2) -> Self {
        Self {
            e: v.x,
            f: v.y,
            ..Self::IDENTITY
        }
    }

    pub(crate) const fn to_matrix(self) -> Matrix {
        Matrix::new(
            self.a as f32,
            self.b as f32,
            self.c as f32,
            self.d as f32,
            self.e as f32,
            self.f as f32,
        )
    }

    pub(crate) fn apply(&self, p: Vec2) -> Vec2 {
        Vec2::new(
            p.x * self.a + p.y * self.c + self.e,
            p.x * self.b + p.y * self.d + self.f,
        )
    }

    pub(crate) fn apply_point(&self, p: Point) -> Vec2 {
        self.apply(Vec2::from(p))
    }

    /// Transforms a direction, without the translation.
    pub(crate) fn apply_vector(&self, v: Vec2) -> Vec2 {
        Vec2::new(v.x * self.a + v.y * self.c, v.x * self.b + v.y * self.d)
    }

    /// This transform followed by `other`.
    pub(crate) fn then(&self, other: &Self) -> Self {
        let (x, y) = (
            other.apply_vector(Vec2::new(self.a, self.b)),
            other.apply_vector(Vec2::new(self.c, self.d)),
        );
        let origin = other.apply(Vec2::new(self.e, self.f));
        Self {
            a: x.x,
            b: x.y,
            c: y.x,
            d: y.y,
            e: origin.x,
            f: origin.y,
        }
    }

    pub(crate) fn determinant(&self) -> f64 {
        self.a * self.d - self.b * self.c
    }

    /// The inverse, or `None` when areas collapse or a component is not finite.
    pub(crate) fn invert(&self) -> Option<Self> {
        let det = self.determinant();
        let noise = ((self.a * self.d).abs() + (self.b * self.c).abs()) * 1e-12;
        if !det.is_finite() || det.abs() <= noise {
            return None;
        }
        let inverse = Self {
            a: self.d / det,
            b: -self.b / det,
            c: -self.c / det,
            d: self.a / det,
            e: (self.c * self.f - self.d * self.e) / det,
            f: (self.b * self.e - self.a * self.f) / det,
        };
        let sound = [
            inverse.a, inverse.b, inverse.c, inverse.d, inverse.e, inverse.f,
        ];
        sound.iter().all(|v| v.is_finite()).then_some(inverse)
    }
}

/// The smallest whole-pixel rectangle that holds the transformed `rect`, cut to `within`.
///
/// Parts that stick out by less than a thousandth of a pixel are rounding noise and do not count.
pub(crate) fn pixel_bounds(rect: Rect, matrix: Matrix, within: IntRect) -> IntRect {
    matrix
        .transform_rect(rect)
        .round_out_within(1e-3)
        .intersect(within)
}

/// The corners of `rect` after `matrix`, in drawing order.
pub(crate) fn corners(rect: Rect, matrix: &Affine) -> [Vec2; 4] {
    [
        Point::new(rect.x0, rect.y0),
        Point::new(rect.x1, rect.y0),
        Point::new(rect.x1, rect.y1),
        Point::new(rect.x0, rect.y1),
    ]
    .map(|p| matrix.apply_point(p))
}

/// The number of equal parameter steps that keep lines within `tolerance` of a cubic curve.
pub(crate) fn curve_steps(p: &[Vec2; 4], tolerance: f64) -> f64 {
    let bend = |a: Vec2, b: Vec2, c: Vec2| (a - b * 2.0 + c).length();
    let bend = bend(p[0], p[1], p[2]).max(bend(p[1], p[2], p[3]));
    // The second derivative is at most 6 * bend, and a chord is off by its size * step^2 / 8.
    let steps = (0.75 * bend / tolerance).sqrt().ceil();
    clamped(steps, 1.0, MAX_CURVE_LINES)
}

/// Limits a number to a range; NaN becomes `low`.
pub(crate) fn clamped(value: f64, low: f64, high: f64) -> f64 {
    if value.is_nan() {
        low
    } else {
        value.clamp(low, high)
    }
}

/// The point of a cubic curve at parameter `t`.
pub(crate) fn curve_point(p: &[Vec2; 4], t: f64) -> Vec2 {
    let s = 1.0 - t;
    p[0] * (s * s * s) + p[1] * (3.0 * s * s * t) + p[2] * (3.0 * s * t * t) + p[3] * (t * t * t)
}

/// Calls `line` with the end of each line of the flattened curve; the last is exactly `p[3]`.
pub(crate) fn flatten_curve(p: &[Vec2; 4], steps: f64, mut line: impl FnMut(Vec2)) {
    let count = steps as u32;
    for i in 1..count {
        line(curve_point(p, f64::from(i) / f64::from(count)));
    }
    line(p[3]);
}

/// Returns the rectangle a path draws, when it is a single one with sides along the axes.
pub(crate) fn path_rect(path: &Path) -> Option<Rect> {
    let mut points = [Point::default(); 5];
    let mut count = 0;
    for (index, segment) in path.segments().iter().enumerate() {
        let point = match *segment {
            PathSegment::MoveTo(p) if index == 0 => p,
            PathSegment::LineTo(p) if index > 0 => p,
            PathSegment::Close if index + 1 == path.segments().len() => break,
            _ => return None,
        };
        *points.get_mut(count)? = point;
        count += 1;
    }
    if (count == 5 && points[4] != points[0]) || count < 4 {
        return None;
    }
    let [a, b, c, d, _] = points;
    let across = a.y == b.y && b.x == c.x && c.y == d.y && d.x == a.x;
    let down = a.x == b.x && b.y == c.y && c.x == d.x && d.y == a.y;
    (across || down).then(|| Rect::new(a.x, a.y, c.x, c.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_undoes_a_transform() {
        let m = Affine::from(Matrix::new(2.0, 1.0, -1.0, 3.0, 5.0, 7.0));
        let back = m.then(&m.invert().expect("determinant is 7"));
        for (got, want) in [back.a, back.b, back.c, back.d, back.e, back.f]
            .into_iter()
            .zip([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
        {
            assert!((got - want).abs() < 1e-12, "{back:?}");
        }
        assert!(Affine::from(Matrix::scale(1.0, 0.0)).invert().is_none());
    }

    #[test]
    fn flattened_curves_stay_within_the_tolerance() {
        let p = [(0.0, 0.0), (0.0, 80.0), (90.0, 80.0), (90.0, 0.0)].map(|(x, y)| Vec2::new(x, y));
        let steps = curve_steps(&p, 0.05);
        let mut last = p[0];
        let mut index = 0.0;
        flatten_curve(&p, steps, |end| {
            let middle = curve_point(&p, (index + 0.5) / steps);
            let chord = end - last;
            let distance = (chord.cross(middle - last) / chord.length()).abs();
            assert!(distance <= 0.05, "{distance}");
            last = end;
            index += 1.0;
        });
        assert_eq!(last, p[3]);
    }

    #[test]
    fn rectangles_are_recognized() {
        let rect = Rect::new(1.0, 2.0, 5.0, 9.0);
        let mut path = Path::new();
        path.rect(rect);
        assert_eq!(path_rect(&path), Some(rect));
        path.line_to(Point::new(0.0, 0.0));
        assert_eq!(path_rect(&path), None);
        let mut slanted = Path::new();
        slanted
            .move_to(Point::new(0.0, 0.0))
            .line_to(Point::new(4.0, 1.0))
            .line_to(Point::new(4.0, 5.0))
            .line_to(Point::new(0.0, 4.0))
            .close();
        assert_eq!(path_rect(&slanted), None);
    }
}
