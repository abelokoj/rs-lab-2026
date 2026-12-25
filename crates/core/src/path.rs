//! Vector paths.

use crate::{Matrix, Point, Rect};

/// One drawing step of a [`Path`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathSegment {
    /// Starts a new subpath.
    MoveTo(Point),
    /// Draws a straight line.
    LineTo(Point),
    /// Draws a cubic Bezier curve: two control points, then the end point.
    CurveTo(Point, Point, Point),
    /// Closes the current subpath.
    Close,
}

/// A sequence of lines and cubic Bezier curves.
///
/// Drawing on after [`PathSegment::Close`] continues from the start of the closed subpath.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Path {
    segments: Vec<PathSegment>,
    /// Where the current subpath began; kept so that finding the current point takes no search.
    start: Option<Point>,
}

impl Path {
    /// Creates an empty path.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            segments: Vec::new(),
            start: None,
        }
    }

    /// Appends a segment.
    pub fn push(&mut self, segment: PathSegment) {
        if let PathSegment::MoveTo(point) = segment {
            self.start = Some(point);
        }
        self.segments.push(segment);
    }

    /// Starts a new subpath at `point`.
    pub fn move_to(&mut self, point: Point) -> &mut Self {
        self.push(PathSegment::MoveTo(point));
        self
    }

    /// Draws a straight line to `point`. On an empty path this only moves there.
    pub fn line_to(&mut self, point: Point) -> &mut Self {
        if self.is_empty() {
            return self.move_to(point);
        }
        self.push(PathSegment::LineTo(point));
        self
    }

    /// Draws a cubic Bezier curve to `end`. On an empty path it starts at `control1`.
    pub fn curve_to(&mut self, control1: Point, control2: Point, end: Point) -> &mut Self {
        if self.is_empty() {
            self.move_to(control1);
        }
        self.push(PathSegment::CurveTo(control1, control2, end));
        self
    }

    /// Draws a quadratic Bezier curve to `end`, stored as the identical cubic curve.
    ///
    /// On an empty path it starts at `control`.
    pub fn quad_to(&mut self, control: Point, end: Point) -> &mut Self {
        let from = self.current_point().unwrap_or(control);
        let toward_control = |p: Point| {
            Point::new(
                p.x + (control.x - p.x) * (2.0 / 3.0),
                p.y + (control.y - p.y) * (2.0 / 3.0),
            )
        };
        if self.is_empty() {
            self.move_to(from);
        }
        self.push(PathSegment::CurveTo(
            toward_control(from),
            toward_control(end),
            end,
        ));
        self
    }

    /// Closes the current subpath. Does nothing on an empty path.
    pub fn close(&mut self) -> &mut Self {
        if !self.is_empty() {
            self.push(PathSegment::Close);
        }
        self
    }

    /// Adds `rect` as a closed subpath: top edge first, from the corner `(x0, y0)`.
    pub fn rect(&mut self, rect: Rect) -> &mut Self {
        self.move_to(Point::new(rect.x0, rect.y0))
            .line_to(Point::new(rect.x1, rect.y0))
            .line_to(Point::new(rect.x1, rect.y1))
            .line_to(Point::new(rect.x0, rect.y1))
            .close()
    }

    /// Adds every segment of `other` to the end of this path.
    pub fn append(&mut self, other: &Self) -> &mut Self {
        self.segments.extend_from_slice(&other.segments);
        self.start = other.start.or(self.start);
        self
    }

    /// Returns the segments in drawing order.
    #[must_use]
    pub fn segments(&self) -> &[PathSegment] {
        &self.segments
    }

    /// Returns `true` when the path has no segments.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// Returns the point where the next line or curve would begin.
    #[must_use]
    pub fn current_point(&self) -> Option<Point> {
        match *self.segments.last()? {
            PathSegment::MoveTo(point)
            | PathSegment::LineTo(point)
            | PathSegment::CurveTo(_, _, point) => Some(point),
            PathSegment::Close => self.start,
        }
    }

    /// Returns the exact bounds of the lines and curves, without any stroke width.
    ///
    /// Moves that draw nothing do not count. A path that draws nothing gives [`Rect::INVALID`]; use
    /// [`Rect::enclose`] to combine bounds, because those of a straight line have no area.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        self.bounds_by(|bounds, from, control1, control2, end| {
            let (x0, x1) = curve_range(from.x, control1.x, control2.x, end.x);
            let (y0, y1) = curve_range(from.y, control1.y, control2.y, end.y);
            bounds
                .enclose_point(Point::new(x0, y0))
                .enclose_point(Point::new(x1, y1))
        })
    }

    /// Returns bounds that include every control point: faster than [`Path::bounds`], never smaller.
    #[must_use]
    pub fn control_bounds(&self) -> Rect {
        self.bounds_by(|bounds, _, control1, control2, end| {
            bounds
                .enclose_point(control1)
                .enclose_point(control2)
                .enclose_point(end)
        })
    }

    fn bounds_by(&self, add_curve: impl Fn(Rect, Point, Point, Point, Point) -> Rect) -> Rect {
        let mut bounds = Rect::INVALID;
        let mut start = None;
        let mut current: Option<Point> = None;
        for segment in &self.segments {
            if !matches!(segment, PathSegment::MoveTo(_))
                && let Some(from) = current
            {
                bounds = bounds.enclose_point(from);
            }
            match *segment {
                PathSegment::MoveTo(point) => {
                    start = Some(point);
                    current = start;
                }
                PathSegment::LineTo(point) => {
                    bounds = bounds.enclose_point(point);
                    current = Some(point);
                }
                PathSegment::CurveTo(control1, control2, end) => {
                    let from = current.unwrap_or(control1);
                    bounds = add_curve(bounds, from, control1, control2, end);
                    current = Some(end);
                }
                PathSegment::Close => current = start,
            }
        }
        bounds
    }

    /// Returns this path with every point mapped through `matrix`.
    #[must_use]
    pub fn transformed(&self, matrix: Matrix) -> Self {
        let map = |p| matrix.transform_point(p);
        Self {
            segments: self
                .segments
                .iter()
                .map(|segment| match *segment {
                    PathSegment::MoveTo(p) => PathSegment::MoveTo(map(p)),
                    PathSegment::LineTo(p) => PathSegment::LineTo(map(p)),
                    PathSegment::CurveTo(a, b, c) => PathSegment::CurveTo(map(a), map(b), map(c)),
                    PathSegment::Close => PathSegment::Close,
                })
                .collect(),
            start: self.start.map(map),
        }
    }
}

/// The smallest and largest value a one-dimensional cubic Bezier curve reaches.
fn curve_range(p0: f32, p1: f32, p2: f32, p3: f32) -> (f32, f32) {
    let (low, high) = (p0.min(p3), p0.max(p3));
    if p1 >= low && p1 <= high && p2 >= low && p2 <= high {
        return (low, high);
    }
    let [p0, p1, p2, p3] = [p0, p1, p2, p3].map(f64::from);
    // One third of the derivative, written as a*t^2 + b*t + c.
    let (d0, d1, d2) = (p1 - p0, p2 - p1, p3 - p2);
    let (a, b, c) = (d0 - 2.0 * d1 + d2, 2.0 * (d1 - d0), d0);
    let discriminant = b * b - 4.0 * a * c;
    if discriminant < 0.0 {
        return (low, high);
    }
    // This form avoids cancellation. Division by zero gives values that the range test rejects.
    let q = -0.5 * (b + discriminant.sqrt().copysign(b));
    [q / a, c / q]
        .into_iter()
        .filter(|&t| t > 0.0 && t < 1.0)
        .map(|t| {
            let s = 1.0 - t;
            let value =
                s * s * s * p0 + 3.0 * s * s * t * p1 + 3.0 * s * t * t * p2 + t * t * t * p3;
            value as f32
        })
        .fold((low, high), |(low, high), value| {
            (low.min(value), high.max(value))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn p(x: f32, y: f32) -> Point {
        Point::new(x, y)
    }

    #[test]
    fn empty_and_move_only_paths_have_no_bounds() {
        let mut path = Path::new();
        assert!(path.is_empty() && path.current_point().is_none());
        path.close();
        assert!(path.is_empty());
        path.move_to(p(5.0, 5.0));
        assert_eq!(path.bounds(), Rect::INVALID);
        path.close();
        assert_eq!(path.bounds(), Rect::new(5.0, 5.0, 5.0, 5.0));
    }

    #[test]
    fn bounds_ignore_trailing_moves() {
        let mut path = Path::new();
        path.rect(Rect::new(1.0, 2.0, 3.0, 4.0))
            .move_to(p(900.0, 900.0));
        assert_eq!(path.bounds(), Rect::new(1.0, 2.0, 3.0, 4.0));
        assert_eq!(path.control_bounds(), path.bounds());
        assert_eq!(path.segments().len(), 6);
    }

    #[test]
    fn curve_bounds_are_tight() {
        let mut path = Path::new();
        path.move_to(p(0.0, 0.0))
            .curve_to(p(0.0, 4.0), p(3.0, 4.0), p(3.0, 0.0));
        assert_eq!(path.bounds(), Rect::new(0.0, 0.0, 3.0, 3.0));
        assert_eq!(path.control_bounds(), Rect::new(0.0, 0.0, 3.0, 4.0));
    }

    #[test]
    fn curve_bounds_contain_sampled_points() {
        let curves = [
            [0.0_f32, 10.0, -10.0, 0.0],
            [0.0, 5.0, 5.0, 5.0],
            [1.0, -3.0, 9.0, 2.0],
            [0.0, 3.0, 3.0, 0.0],
            [2.0, 2.0, 2.0, 2.0],
        ];
        for [a, b, c, d] in curves {
            let (low, high) = curve_range(a, b, c, d);
            for step in 0..=100_u8 {
                let t = f32::from(step) / 100.0;
                let s = 1.0 - t;
                let v = s * s * s * a + 3.0 * s * s * t * b + 3.0 * s * t * t * c + t * t * t * d;
                assert!(
                    v >= low - 1e-5 && v <= high + 1e-5,
                    "{v} not in {low}..{high}"
                );
            }
        }
    }

    #[test]
    fn quadratic_curves_become_cubic() {
        let mut path = Path::new();
        path.move_to(p(0.0, 0.0)).quad_to(p(3.0, 3.0), p(6.0, 0.0));
        assert_eq!(
            path.segments()[1],
            PathSegment::CurveTo(p(2.0, 2.0), p(4.0, 2.0), p(6.0, 0.0))
        );
    }

    #[test]
    fn current_point_returns_to_the_start_after_close() {
        let mut path = Path::new();
        path.move_to(p(1.0, 1.0)).line_to(p(5.0, 1.0)).close();
        assert_eq!(path.current_point(), Some(p(1.0, 1.0)));
        let mut other = Path::new();
        other.move_to(p(7.0, 7.0)).line_to(p(8.0, 8.0)).close();
        path.append(&other);
        assert_eq!(path.current_point(), Some(p(7.0, 7.0)));
        let moved = path.transformed(Matrix::translate(1.0, 0.0));
        assert_eq!(moved.current_point(), Some(p(8.0, 7.0)));
    }
}
