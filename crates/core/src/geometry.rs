//! Points, rectangles, quadrilaterals, and affine matrices.
//!
//! Products of two `f32` are exact in `f64`, so transforms compute there and round once.

/// A 2D Cartesian point in points or device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: f32,
    /// Vertical coordinate.
    pub y: f32,
}

impl Point {
    /// Creates a new point at `(x, y)`.
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// An axis-aligned half-open bounding rectangle `[x0, x1) x [y0, y1)`.
///
/// Besides ordinary rectangles there are *empty* ones (no area, such as the bounds of a
/// horizontal line), [`Rect::INFINITE`], and *invalid* ones, whose minimum lies past their maximum
/// and which enclose nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    /// Minimum horizontal coordinate.
    pub x0: f32,
    /// Minimum vertical coordinate.
    pub y0: f32,
    /// Maximum horizontal coordinate.
    pub x1: f32,
    /// Maximum vertical coordinate.
    pub y1: f32,
}

impl Rect {
    /// The whole plane.
    pub const INFINITE: Self = Self {
        x0: f32::NEG_INFINITY,
        y0: f32::NEG_INFINITY,
        x1: f32::INFINITY,
        y1: f32::INFINITY,
    };

    /// A rectangle that encloses nothing: the starting value for [`Rect::enclose`].
    pub const INVALID: Self = Self {
        x0: f32::INFINITY,
        y0: f32::INFINITY,
        x1: f32::NEG_INFINITY,
        y1: f32::NEG_INFINITY,
    };

    /// Creates a normalized axis-aligned rectangle spanning the two corners.
    #[must_use]
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self {
            x0: x0.min(x1),
            y0: y0.min(y1),
            x1: x0.max(x1),
            y1: y0.max(y1),
        }
    }

    /// Returns the horizontal span of the rectangle.
    #[must_use]
    pub fn width(self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    /// Returns the vertical span of the rectangle.
    #[must_use]
    pub fn height(self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }

    /// Returns `true` when the rectangle has no area, is invalid, or holds a NaN.
    #[must_use]
    pub fn is_empty(self) -> bool {
        !self.has_area()
    }

    fn has_area(self) -> bool {
        self.x1 > self.x0 && self.y1 > self.y0
    }

    /// Returns `true` when no minimum lies past its maximum and no side is NaN.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.x0 <= self.x1 && self.y0 <= self.y1
    }

    /// Returns `true` for [`Rect::INFINITE`].
    #[must_use]
    pub fn is_infinite(self) -> bool {
        self == Self::INFINITE
    }

    /// Returns `true` when `point` lies inside or on the boundary of this rectangle.
    #[must_use]
    pub fn contains(self, point: Point) -> bool {
        point.x >= self.x0 && point.x <= self.x1 && point.y >= self.y0 && point.y <= self.y1
    }

    /// Returns `true` when `other` is valid and no part of it lies outside this rectangle.
    #[must_use]
    pub fn contains_rect(self, other: Self) -> bool {
        other.is_valid()
            && other.x0 >= self.x0
            && other.y0 >= self.y0
            && other.x1 <= self.x1
            && other.y1 <= self.y1
    }

    /// Returns the smallest rectangle enclosing both areas; rectangles without area are ignored.
    ///
    /// Use [`Rect::enclose`] to keep zero-width and zero-height bounds, such as those of lines.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        self.enclose(other)
    }

    /// Returns the smallest rectangle enclosing both; only invalid rectangles are ignored.
    #[must_use]
    pub fn enclose(self, other: Self) -> Self {
        if !self.is_valid() {
            return other;
        }
        if !other.is_valid() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    /// Returns the smallest rectangle enclosing this one and `point`; NaN coordinates are ignored.
    #[must_use]
    pub fn enclose_point(self, point: Point) -> Self {
        Self {
            x0: self.x0.min(point.x),
            y0: self.y0.min(point.y),
            x1: self.x1.max(point.x),
            y1: self.y1.max(point.y),
        }
    }

    /// Returns the intersection of `self` and `other`, or an empty rectangle if disjoint.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        let common = Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        };
        if common.is_empty() {
            Self::default()
        } else {
            common
        }
    }

    /// Moves the left and right sides inward by `dx`, the top and bottom by `dy`.
    ///
    /// Negative amounts grow the rectangle. A dimension that would turn inside out collapses to its
    /// middle. Invalid rectangles stay invalid.
    #[must_use]
    pub fn inset(self, dx: f32, dy: f32) -> Self {
        if !self.is_valid() {
            return Self::INVALID;
        }
        let (x0, x1) = inset_span(self.x0, self.x1, dx);
        let (y0, y1) = inset_span(self.y0, self.y1, dy);
        Self { x0, y0, x1, y1 }
    }

    /// Returns this rectangle moved by `(dx, dy)`.
    #[must_use]
    pub fn translate(self, dx: f32, dy: f32) -> Self {
        Self {
            x0: self.x0 + dx,
            y0: self.y0 + dy,
            x1: self.x1 + dx,
            y1: self.y1 + dy,
        }
    }

    /// Returns the smallest integer rectangle enclosing this one.
    ///
    /// Sides beyond the `i32` range become [`i32::MIN`] or [`i32::MAX`]. An invalid rectangle
    /// gives an empty one.
    #[must_use]
    pub fn round_out(self) -> IntRect {
        self.round_out_within(0.0)
    }

    /// Like [`Rect::round_out`], but ignores parts that stick out by `tolerance` or less.
    ///
    /// This keeps rounding noise, such as a width of 1275.0001, from adding a row of pixels.
    #[must_use]
    pub fn round_out_within(self, tolerance: f32) -> IntRect {
        if !self.is_valid() {
            return IntRect::default();
        }
        // Float-to-integer casts saturate, which is the documented behavior.
        let x0 = (self.x0 + tolerance).floor() as i32;
        let y0 = (self.y0 + tolerance).floor() as i32;
        IntRect {
            x0,
            y0,
            x1: ((self.x1 - tolerance).ceil() as i32).max(x0),
            y1: ((self.y1 - tolerance).ceil() as i32).max(y0),
        }
    }
}

fn inset_span(low: f32, high: f32, by: f32) -> (f32, f32) {
    let (new_low, new_high) = (low + by, high - by);
    if new_low <= new_high {
        (new_low, new_high)
    } else {
        let middle = low / 2.0 + high / 2.0;
        (middle, middle)
    }
}

/// A half-open rectangle of whole pixels, `[x0, x1) x [y0, y1)`.
///
/// A side equal to [`i32::MIN`] or [`i32::MAX`] counts as infinitely far away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct IntRect {
    /// First column.
    pub x0: i32,
    /// First row.
    pub y0: i32,
    /// One past the last column.
    pub x1: i32,
    /// One past the last row.
    pub y1: i32,
}

impl IntRect {
    /// The whole plane.
    pub const INFINITE: Self = Self {
        x0: i32::MIN,
        y0: i32::MIN,
        x1: i32::MAX,
        y1: i32::MAX,
    };

    /// Creates a normalized rectangle spanning the two corners.
    #[must_use]
    pub fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self {
            x0: x0.min(x1),
            y0: y0.min(y1),
            x1: x0.max(x1),
            y1: y0.max(y1),
        }
    }

    /// Returns the number of columns.
    #[must_use]
    pub const fn width(self) -> u32 {
        if self.x1 > self.x0 {
            self.x1.abs_diff(self.x0)
        } else {
            0
        }
    }

    /// Returns the number of rows.
    #[must_use]
    pub const fn height(self) -> u32 {
        if self.y1 > self.y0 {
            self.y1.abs_diff(self.y0)
        } else {
            0
        }
    }

    /// Returns `true` when the rectangle holds no pixels.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    /// Returns `true` for [`IntRect::INFINITE`].
    #[must_use]
    pub fn is_infinite(self) -> bool {
        self == Self::INFINITE
    }

    /// Returns `true` when the pixel at column `x`, row `y` belongs to this rectangle.
    #[must_use]
    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }

    /// Returns `true` when every pixel of `other` belongs to this rectangle.
    #[must_use]
    pub const fn contains_rect(self, other: Self) -> bool {
        other.is_empty()
            || (other.x0 >= self.x0
                && other.y0 >= self.y0
                && other.x1 <= self.x1
                && other.y1 <= self.y1)
    }

    /// Returns the smallest rectangle enclosing both; empty rectangles are ignored.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    /// Returns the common part, or an empty rectangle if there is none.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        let common = Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        };
        if common.is_empty() {
            Self::default()
        } else {
            common
        }
    }

    /// Returns this rectangle moved by `(dx, dy)`; infinite sides stay put, others saturate.
    #[must_use]
    pub const fn translate(self, dx: i32, dy: i32) -> Self {
        Self {
            x0: shift(self.x0, dx),
            y0: shift(self.y0, dy),
            x1: shift(self.x1, dx),
            y1: shift(self.y1, dy),
        }
    }
}

const fn shift(side: i32, by: i32) -> i32 {
    match side {
        i32::MIN | i32::MAX => side,
        _ => side.saturating_add(by),
    }
}

impl From<IntRect> for Rect {
    fn from(rect: IntRect) -> Self {
        let side = |value: i32| match value {
            i32::MIN => f32::NEG_INFINITY,
            i32::MAX => f32::INFINITY,
            _ => value as f32,
        };
        Self {
            x0: side(rect.x0),
            y0: side(rect.y0),
            x1: side(rect.x1),
            y1: side(rect.y1),
        }
    }
}

/// An oriented four-corner quadrilateral used for rotated text selection and highlight regions.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Quad {
    /// Upper-left corner.
    pub ul: Point,
    /// Upper-right corner.
    pub ur: Point,
    /// Lower-left corner.
    pub ll: Point,
    /// Lower-right corner.
    pub lr: Point,
}

impl Quad {
    /// The whole plane.
    pub const INFINITE: Self = Self::from_rect(Rect::INFINITE);

    /// A quadrilateral that encloses nothing.
    pub const INVALID: Self = Self::from_rect(Rect::INVALID);

    /// Builds an axis-aligned quadrilateral from a [`Rect`].
    #[must_use]
    pub const fn from_rect(rect: Rect) -> Self {
        Self {
            ul: Point::new(rect.x0, rect.y0),
            ur: Point::new(rect.x1, rect.y0),
            ll: Point::new(rect.x0, rect.y1),
            lr: Point::new(rect.x1, rect.y1),
        }
    }

    /// Computes the tight axis-aligned bounding [`Rect`] enclosing all four corners.
    #[must_use]
    pub fn bounds(self) -> Rect {
        if self == Self::INVALID {
            return Rect::INVALID;
        }
        self.outline()
            .into_iter()
            .fold(Rect::INVALID, Rect::enclose_point)
    }

    /// Returns `true` for [`Quad::INFINITE`].
    #[must_use]
    pub fn is_infinite(self) -> bool {
        self == Self::INFINITE
    }

    /// Returns `true` when this is not [`Quad::INVALID`] and no coordinate is NaN.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self != Self::INVALID && !self.outline().iter().any(|p| p.x.is_nan() || p.y.is_nan())
    }

    /// Returns `true` when the quadrilateral encloses no area.
    #[must_use]
    pub fn is_empty(self) -> bool {
        if self.is_infinite() {
            return false;
        }
        if !self.is_valid() {
            return true;
        }
        // The diagonals' cross product is twice the signed area.
        cross(self.ul, self.lr, self.ur, self.ll) == 0.0
    }

    /// Returns `true` when `point` lies inside or on the edge of this convex quadrilateral.
    #[must_use]
    pub fn contains(self, point: Point) -> bool {
        if self.is_infinite() {
            return true;
        }
        if !self.bounds().contains(point) {
            return false;
        }
        let corners = self.outline();
        let mut left = false;
        let mut right = false;
        for (index, from) in corners.iter().enumerate() {
            let to = corners[(index + 1) % corners.len()];
            let side = cross(*from, to, *from, point);
            left |= side > 0.0;
            right |= side < 0.0;
        }
        !(left && right)
    }

    /// Returns `true` when all corners of `other` lie inside or on the edge of this one.
    #[must_use]
    pub fn contains_quad(self, other: Self) -> bool {
        other.is_valid() && other.outline().into_iter().all(|p| self.contains(p))
    }

    /// Returns this quadrilateral moved by `(dx, dy)`.
    #[must_use]
    pub fn translate(self, dx: f32, dy: f32) -> Self {
        let shift = |p: Point| Point::new(p.x + dx, p.y + dy);
        Self {
            ul: shift(self.ul),
            ur: shift(self.ur),
            ll: shift(self.ll),
            lr: shift(self.lr),
        }
    }

    /// The corners in drawing order around the edge.
    const fn outline(self) -> [Point; 4] {
        [self.ul, self.ur, self.lr, self.ll]
    }
}

/// Cross product of the vectors `a0 -> a1` and `b0 -> b1`.
fn cross(a0: Point, a1: Point, b0: Point, b1: Point) -> f64 {
    let delta = |from: f32, to: f32| f64::from(to) - f64::from(from);
    delta(a0.x, a1.x) * delta(b0.y, b1.y) - delta(a0.y, a1.y) * delta(b0.x, b1.x)
}

/// A 2D affine transformation matrix `[a b 0; c d 0; e f 1]` following PDF/`PostScript` row-vector convention.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matrix {
    /// Horizontal scale component.
    pub a: f32,
    /// Vertical shear component.
    pub b: f32,
    /// Horizontal shear component.
    pub c: f32,
    /// Vertical scale component.
    pub d: f32,
    /// Horizontal translation component.
    pub e: f32,
    /// Vertical translation component.
    pub f: f32,
}

impl Default for Matrix {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Matrix {
    /// The identity affine transformation.
    pub const IDENTITY: Self = Self::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);

    /// Creates a matrix from its six components, in PDF order.
    #[must_use]
    pub const fn new(a: f32, b: f32, c: f32, d: f32, e: f32, f: f32) -> Self {
        Self { a, b, c, d, e, f }
    }

    /// Creates a scaling matrix with factors `(sx, sy)`.
    #[must_use]
    pub const fn scale(sx: f32, sy: f32) -> Self {
        Self::new(sx, 0.0, 0.0, sy, 0.0, 0.0)
    }

    /// Creates a translation matrix with offsets `(tx, ty)`.
    #[must_use]
    pub const fn translate(tx: f32, ty: f32) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, tx, ty)
    }

    /// Creates a rotation that turns the x axis toward the y axis by `degrees`.
    ///
    /// That is counterclockwise where y points up and clockwise where y points down. Multiples of
    /// 90 degrees are exact.
    #[must_use]
    pub fn rotate(degrees: f32) -> Self {
        let turn = degrees.rem_euclid(360.0);
        let (sin, cos) = if turn == 0.0 || turn == 360.0 {
            (0.0, 1.0)
        } else if turn == 90.0 {
            (1.0, 0.0)
        } else if turn == 180.0 {
            (0.0, -1.0)
        } else if turn == 270.0 {
            (-1.0, 0.0)
        } else {
            let (sin, cos) = f64::from(turn).to_radians().sin_cos();
            (sin as f32, cos as f32)
        };
        Self::new(cos, sin, -sin, cos, 0.0, 0.0)
    }

    /// Creates a shear: x grows by `sx * y`, and y grows by `sy * x`.
    #[must_use]
    pub const fn shear(sx: f32, sy: f32) -> Self {
        Self::new(1.0, sy, sx, 1.0, 0.0, 0.0)
    }

    /// Concatenates `self` followed by `other` (`p * self * other`).
    #[must_use]
    pub fn concat(self, other: Self) -> Self {
        let row = |x: f32, y: f32, m: f32, n: f32, offset: f32| {
            (f64::from(x) * f64::from(m) + f64::from(y) * f64::from(n) + f64::from(offset)) as f32
        };
        Self {
            a: row(self.a, self.b, other.a, other.c, 0.0),
            b: row(self.a, self.b, other.b, other.d, 0.0),
            c: row(self.c, self.d, other.a, other.c, 0.0),
            d: row(self.c, self.d, other.b, other.d, 0.0),
            e: row(self.e, self.f, other.a, other.c, other.e),
            f: row(self.e, self.f, other.b, other.d, other.f),
        }
    }

    /// Returns the determinant: the signed factor by which areas grow.
    #[must_use]
    pub fn determinant(self) -> f64 {
        f64::from(self.a) * f64::from(self.d) - f64::from(self.b) * f64::from(self.c)
    }

    /// Returns the inverse matrix when `self` is non-singular.
    ///
    /// Singularity is judged relative to the size of the components, so tiny scales invert. `None`
    /// also covers components that are not finite and inverses too large for `f32`.
    #[must_use]
    pub fn invert(self) -> Option<Self> {
        let [a, b, c, d, e, f] = [self.a, self.b, self.c, self.d, self.e, self.f].map(f64::from);
        let det = a * d - b * c;
        let rounding_noise = ((a * d).abs() + (b * c).abs()) * f64::from(f32::EPSILON);
        if det == 0.0 || det.abs() <= rounding_noise {
            return None;
        }
        let inverse = Self {
            a: (d / det) as f32,
            b: (-b / det) as f32,
            c: (-c / det) as f32,
            d: (a / det) as f32,
            e: ((c * f - d * e) / det) as f32,
            f: ((b * e - a * f) / det) as f32,
        };
        inverse.is_finite().then_some(inverse)
    }

    /// Returns `true` when no component is infinite or NaN.
    #[must_use]
    pub fn is_finite(self) -> bool {
        [self.a, self.b, self.c, self.d, self.e, self.f]
            .iter()
            .all(|value| value.is_finite())
    }

    /// Returns the average scale: the square root of the factor by which areas grow.
    #[must_use]
    pub fn expansion(self) -> f32 {
        self.determinant().abs().sqrt() as f32
    }

    /// Returns the largest factor by which any length can grow.
    #[must_use]
    pub fn max_expansion(self) -> f32 {
        // The larger singular value of the 2 x 2 part.
        let [a, b, c, d] = [self.a, self.b, self.c, self.d].map(f64::from);
        let (first, second) = (a * a + b * b, c * c + d * d);
        let spread = ((first - second) / 2.0).hypot(a * c + b * d);
        (f64::midpoint(first, second) + spread).sqrt() as f32
    }

    /// Returns `true` when axis-aligned rectangles stay axis-aligned.
    ///
    /// Components below one millionth of the largest count as zero.
    #[must_use]
    pub fn is_rectilinear(self) -> bool {
        let [a, b, c, d] = [self.a, self.b, self.c, self.d].map(f32::abs);
        let negligible = a.max(b).max(c).max(d) * 1e-6;
        (b <= negligible && c <= negligible) || (a <= negligible && d <= negligible)
    }

    /// Applies this affine matrix to `point`.
    #[must_use]
    pub fn transform_point(self, point: Point) -> Point {
        let (x, y) = (f64::from(point.x), f64::from(point.y));
        // The order of additions matches `transform_rect`, so its result always contains the point.
        Point {
            x: (x * f64::from(self.a) + y * f64::from(self.c) + f64::from(self.e)) as f32,
            y: (x * f64::from(self.b) + y * f64::from(self.d) + f64::from(self.f)) as f32,
        }
    }

    /// Applies this matrix to a direction or distance, leaving out the translation.
    #[must_use]
    pub fn transform_vector(self, vector: Point) -> Point {
        Self {
            e: 0.0,
            f: 0.0,
            ..self
        }
        .transform_point(vector)
    }

    /// Applies this affine matrix to `quad`; infinite and invalid ones stay as they are.
    #[must_use]
    pub fn transform_quad(self, quad: Quad) -> Quad {
        if quad.is_infinite() || quad == Quad::INVALID {
            return quad;
        }
        Quad {
            ul: self.transform_point(quad.ul),
            ur: self.transform_point(quad.ur),
            ll: self.transform_point(quad.ll),
            lr: self.transform_point(quad.lr),
        }
    }

    /// Transforms `rect` and returns its enclosing axis-aligned bounding box.
    ///
    /// The result contains the transform of every point of `rect`. Infinite sides are allowed, and
    /// [`Rect::INFINITE`] stays infinite. An invalid rectangle gives [`Rect::INVALID`].
    #[must_use]
    pub fn transform_rect(self, rect: Rect) -> Rect {
        if !rect.is_valid() {
            return Rect::INVALID;
        }
        if rect.is_infinite() {
            return rect;
        }
        let (x_from_x, x_from_y) = (
            span(self.a, rect.x0, rect.x1),
            span(self.c, rect.y0, rect.y1),
        );
        let (y_from_x, y_from_y) = (
            span(self.b, rect.x0, rect.x1),
            span(self.d, rect.y0, rect.y1),
        );
        let (e, f) = (f64::from(self.e), f64::from(self.f));
        Rect {
            x0: (x_from_x.0 + x_from_y.0 + e) as f32,
            y0: (y_from_x.0 + y_from_y.0 + f) as f32,
            x1: (x_from_x.1 + x_from_y.1 + e) as f32,
            y1: (y_from_x.1 + y_from_y.1 + f) as f32,
        }
    }
}

/// The interval `[low, high]` multiplied by `factor`; a zero factor wins over an infinite side.
fn span(factor: f32, low: f32, high: f32) -> (f64, f64) {
    if factor == 0.0 {
        return (0.0, 0.0);
    }
    let from = f64::from(factor) * f64::from(low);
    let to = f64::from(factor) * f64::from(high);
    if from <= to { (from, to) } else { (to, from) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(got: Point, want: Point) {
        assert!(
            (got.x - want.x).abs() < 1e-4 && (got.y - want.y).abs() < 1e-4,
            "got {got:?}, want {want:?}"
        );
    }

    #[test]
    fn matrix_concat_and_invert_round_trip() {
        let m = Matrix::scale(2.0, 4.0).concat(Matrix::translate(10.0, -6.0));
        let inv = m.invert().expect("non-singular matrix must invert");
        let p = Point::new(3.5, -2.0);
        assert_close(inv.transform_point(m.transform_point(p)), p);
    }

    #[test]
    fn tiny_scales_invert_but_singular_matrices_do_not() {
        for scale in [1e-3_f32, 1e-5, 1e-12, 1e-30] {
            let inverse = Matrix::scale(scale, scale).invert().expect("invertible");
            assert!((inverse.a * scale - 1.0).abs() < 1e-5, "scale {scale}");
        }
        assert_eq!(Matrix::scale(0.0, 1.0).invert(), None);
        assert_eq!(Matrix::new(0.1, 0.2, 0.3, 0.6, 0.0, 0.0).invert(), None);
        assert_eq!(Matrix::scale(f32::NAN, 1.0).invert(), None);
        assert_eq!(Matrix::scale(f32::INFINITY, 1.0).invert(), None);
        assert_eq!(Matrix::scale(1e-45, 1e-45).invert(), None);
    }

    #[test]
    fn right_angle_rotations_are_exact() {
        let p = Point::new(3.0, 5.0);
        assert_eq!(
            Matrix::rotate(90.0).transform_point(p),
            Point::new(-5.0, 3.0)
        );
        assert_eq!(
            Matrix::rotate(-90.0).transform_point(p),
            Point::new(5.0, -3.0)
        );
        assert_eq!(
            Matrix::rotate(540.0).transform_point(p),
            Point::new(-3.0, -5.0)
        );
        assert!(Matrix::rotate(270.0).is_rectilinear());
        assert!(!Matrix::rotate(45.0).is_rectilinear());
        assert_close(
            Matrix::rotate(30.0)
                .concat(Matrix::rotate(-30.0))
                .transform_point(p),
            p,
        );
    }

    #[test]
    fn expansion_measures_area_and_length() {
        let m = Matrix::scale(2.0, 8.0).concat(Matrix::rotate(30.0));
        assert!((m.expansion() - 4.0).abs() < 1e-4);
        assert!((m.max_expansion() - 8.0).abs() < 1e-4);
        assert!(Matrix::shear(1.0, 0.0).max_expansion() > 1.6);
        assert_eq!(
            Matrix::shear(2.0, 0.0).transform_point(Point::new(1.0, 3.0)),
            Point::new(7.0, 3.0)
        );
    }

    #[test]
    fn vectors_ignore_translation() {
        let m = Matrix::scale(2.0, 3.0).concat(Matrix::translate(100.0, 100.0));
        assert_eq!(
            m.transform_vector(Point::new(1.0, 1.0)),
            Point::new(2.0, 3.0)
        );
    }

    #[test]
    fn rect_union_and_intersection_behave_consistently() {
        let a = Rect::new(0.0, 0.0, 10.0, 20.0);
        let b = Rect::new(5.0, 10.0, 15.0, 30.0);
        assert_eq!(a.union(b), Rect::new(0.0, 0.0, 15.0, 30.0));
        assert_eq!(a.intersect(b), Rect::new(5.0, 10.0, 10.0, 20.0));
        assert_eq!(a.intersect(Rect::INFINITE), a);
        assert_eq!(a.union(Rect::INVALID), a);
        assert!(a.intersect(Rect::new(50.0, 50.0, 60.0, 60.0)).is_empty());
    }

    #[test]
    fn enclose_keeps_lines_and_union_drops_them() {
        let area = Rect::new(0.0, 0.0, 10.0, 10.0);
        let line = Rect::new(0.0, 50.0, 100.0, 50.0);
        assert_eq!(area.union(line), area);
        assert_eq!(area.enclose(line), Rect::new(0.0, 0.0, 100.0, 50.0));
        assert_eq!(Rect::INVALID.enclose(line), line);
    }

    #[test]
    fn special_rects_classify_correctly() {
        assert!(Rect::INFINITE.is_infinite() && Rect::INFINITE.is_valid());
        assert!(!Rect::INFINITE.is_empty());
        assert!(!Rect::INVALID.is_valid() && Rect::INVALID.is_empty());
        assert_eq!(Rect::INVALID.width(), 0.0);
        let nan = Rect {
            x0: f32::NAN,
            ..Rect::default()
        };
        assert!(nan.is_empty() && !nan.is_valid());
        assert!(Rect::INFINITE.contains_rect(Rect::new(0.0, 0.0, 1.0, 1.0)));
        assert!(!Rect::INFINITE.contains_rect(Rect::INVALID));
    }

    #[test]
    fn inset_collapses_instead_of_turning_inside_out() {
        let r = Rect::new(0.0, 0.0, 10.0, 4.0);
        assert_eq!(r.inset(1.0, 1.0), Rect::new(1.0, 1.0, 9.0, 3.0));
        assert_eq!(r.inset(1.0, 3.0), Rect::new(1.0, 2.0, 9.0, 2.0));
        assert_eq!(r.inset(-1.0, -1.0), Rect::new(-1.0, -1.0, 11.0, 5.0));
        assert_eq!(Rect::INFINITE.inset(5.0, 5.0), Rect::INFINITE);
        assert_eq!(Rect::INVALID.inset(-5.0, -5.0), Rect::INVALID);
    }

    #[test]
    fn rounding_out_saturates() {
        assert_eq!(
            Rect::new(0.2, -0.2, 9.1, 9.0).round_out(),
            IntRect::new(0, -1, 10, 9)
        );
        assert_eq!(
            Rect::new(0.0, 0.0, 1275.0001, 10.0).round_out_within(0.001),
            IntRect::new(0, 0, 1275, 10)
        );
        assert_eq!(Rect::INFINITE.round_out(), IntRect::INFINITE);
        assert_eq!(Rect::from(IntRect::INFINITE), Rect::INFINITE);
        assert!(Rect::INVALID.round_out().is_empty());
        assert_eq!(IntRect::INFINITE.width(), u32::MAX);
        assert_eq!(IntRect::INFINITE.translate(5, 5), IntRect::INFINITE);
    }

    #[test]
    fn int_rects_combine() {
        let a = IntRect::new(0, 0, 10, 10);
        let b = IntRect::new(5, 5, 20, 8);
        assert_eq!(a.intersect(b), IntRect::new(5, 5, 10, 8));
        assert_eq!(a.union(b), IntRect::new(0, 0, 20, 10));
        assert!(a.contains(9, 9) && !a.contains(10, 9));
        assert!(a.contains_rect(IntRect::new(1, 1, 10, 10)) && !a.contains_rect(b));
    }

    #[test]
    fn transformed_rects_contain_their_transformed_points() {
        let rect = Rect::new(-3.3, 1.7, 1234.567, 98.765);
        for step in 0..360_u16 {
            let m = Matrix::rotate(f32::from(step) + 0.1)
                .concat(Matrix::shear(0.3, -0.2))
                .concat(Matrix::translate(0.7, -1234.5));
            let bounds = m.transform_rect(rect);
            for corner in Quad::from_rect(rect).outline() {
                assert!(bounds.contains(m.transform_point(corner)), "step {step}");
            }
        }
    }

    #[test]
    fn unbounded_rects_transform_without_nan() {
        let m = Matrix::rotate(33.0);
        assert_eq!(m.transform_rect(Rect::INFINITE), Rect::INFINITE);
        assert_eq!(m.transform_rect(Rect::INVALID), Rect::INVALID);
        let strip = Rect {
            x0: 1.0,
            x1: 2.0,
            ..Rect::INFINITE
        };
        let moved = Matrix::translate(1.0, 1.0).transform_rect(strip);
        assert_eq!((moved.x0, moved.x1), (2.0, 3.0));
        assert_eq!((moved.y0, moved.y1), (f32::NEG_INFINITY, f32::INFINITY));
    }

    #[test]
    fn quads_test_containment_when_rotated() {
        let square = Quad::from_rect(Rect::new(-1.0, -1.0, 1.0, 1.0));
        let diamond = Matrix::rotate(45.0).transform_quad(square);
        assert!(diamond.contains(Point::new(0.0, 1.3)));
        assert!(!diamond.contains(Point::new(0.9, 0.9)));
        assert!(!diamond.is_empty());
        assert!(square.contains_quad(Quad::from_rect(Rect::new(0.0, 0.0, 1.0, 1.0))));
        assert!(!diamond.contains_quad(square));
        let line = Quad::from_rect(Rect::new(0.0, 0.0, 5.0, 0.0));
        assert!(line.is_empty() && !line.contains(Point::new(9.0, 0.0)));
        assert!(Quad::INFINITE.contains(Point::new(1e30, 0.0)));
        assert!(Quad::INVALID.is_empty());
        assert_eq!(Quad::INVALID.bounds(), Rect::INVALID);
        assert_eq!(
            square.translate(1.0, 1.0).bounds(),
            Rect::new(0.0, 0.0, 2.0, 2.0)
        );
    }
}
