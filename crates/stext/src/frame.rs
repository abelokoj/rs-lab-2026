//! Coordinates along and across a line of text.

use rupdf_core::{Point, Quad, Rect};

/// Axes of a line of text: `u` grows along the line, `v` toward the next line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Frame {
    /// Unit vector in which `u` grows, in page space.
    pub(crate) along: Point,
}

/// An area in the axes of a [`Frame`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Extent {
    pub(crate) u0: f32,
    pub(crate) u1: f32,
    pub(crate) v0: f32,
    pub(crate) v1: f32,
}

impl Extent {
    pub(crate) const INVALID: Self = Self {
        u0: f32::INFINITY,
        u1: f32::NEG_INFINITY,
        v0: f32::INFINITY,
        v1: f32::NEG_INFINITY,
    };

    pub(crate) fn enclose(self, other: Self) -> Self {
        Self {
            u0: self.u0.min(other.u0),
            u1: self.u1.max(other.u1),
            v0: self.v0.min(other.v0),
            v1: self.v1.max(other.v1),
        }
    }
}

impl Frame {
    pub(crate) const HORIZONTAL: Self = Self {
        along: Point::new(1.0, 0.0),
    };

    /// Creates the axes of text that advances along `vector`; without a direction, to the right.
    pub(crate) fn new(vector: Point) -> Self {
        let length = vector.x.hypot(vector.y);
        if length.is_finite() && length > 0.0 {
            Self {
                along: Point::new(vector.x / length, vector.y / length),
            }
        } else {
            Self::HORIZONTAL
        }
    }

    pub(crate) fn u(self, point: Point) -> f32 {
        point.x * self.along.x + point.y * self.along.y
    }

    pub(crate) fn v(self, point: Point) -> f32 {
        point.y * self.along.x - point.x * self.along.y
    }

    /// Returns the point in page space with these coordinates.
    pub(crate) fn point(self, u: f32, v: f32) -> Point {
        Point::new(
            u * self.along.x - v * self.along.y,
            u * self.along.y + v * self.along.x,
        )
    }

    /// Returns `true` when both advance in the same direction, give or take an angle.
    pub(crate) fn is_parallel(self, other: Self, max_sine: f32) -> bool {
        let (a, b) = (self.along, other.along);
        a.x * b.x + a.y * b.y > 0.0 && (a.x * b.y - a.y * b.x).abs() <= max_sine
    }

    pub(crate) fn extent(self, quad: Quad) -> Extent {
        [quad.ul, quad.ur, quad.ll, quad.lr]
            .into_iter()
            .fold(Extent::INVALID, |extent, corner| {
                let (u, v) = (self.u(corner), self.v(corner));
                extent.enclose(Extent {
                    u0: u,
                    u1: u,
                    v0: v,
                    v1: v,
                })
            })
    }

    /// Returns the quad of an area, turned the way its characters stand.
    pub(crate) fn quad(self, extent: Extent, is_vertical: bool) -> Quad {
        let Extent { u0, u1, v0, v1 } = extent;
        if is_vertical {
            // Lines of vertical text follow each other to the left.
            Quad {
                ul: self.point(u0, v1),
                ur: self.point(u0, v0),
                ll: self.point(u1, v1),
                lr: self.point(u1, v0),
            }
        } else {
            Quad {
                ul: self.point(u0, v0),
                ur: self.point(u1, v0),
                ll: self.point(u0, v1),
                lr: self.point(u1, v1),
            }
        }
    }
}

/// Returns `true` when two areas share at least a point.
pub(crate) fn touches(a: Rect, b: Rect) -> bool {
    a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1
}

/// Returns the common part of two areas, keeping lines and points; invalid if they are apart.
pub(crate) fn overlap(a: Rect, b: Rect) -> Rect {
    if !touches(a, b) {
        return Rect::INVALID;
    }
    Rect {
        x0: a.x0.max(b.x0),
        y0: a.y0.max(b.y0),
        x1: a.x1.min(b.x1),
        y1: a.y1.min(b.y1),
    }
}

/// Returns the length that two intervals share, negative if they are apart.
pub(crate) fn shared(a: (f32, f32), b: (f32, f32)) -> f32 {
    a.1.min(b.1) - a.0.max(b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_line_has_a_larger_v() {
        let across = |x, y, next: Point| Frame::new(Point::new(x, y)).v(next);
        assert!(across(1.0, 0.0, Point::new(0.0, 10.0)) > 0.0);
        assert!(across(0.0, 1.0, Point::new(-10.0, 0.0)) > 0.0);
        assert!(across(0.0, -1.0, Point::new(10.0, 0.0)) > 0.0);
    }

    #[test]
    fn points_and_quads_round_trip() {
        let frame = Frame::new(Point::new(3.0, 4.0));
        let point = Point::new(7.0, -2.0);
        let back = frame.point(frame.u(point), frame.v(point));
        assert!((back.x - point.x).abs() < 1e-4 && (back.y - point.y).abs() < 1e-4);
        let rect = Quad::from_rect(Rect::new(1.0, 2.0, 5.0, 9.0));
        assert_eq!(
            Frame::HORIZONTAL.quad(Frame::HORIZONTAL.extent(rect), false),
            rect
        );
        let down = Frame::new(Point::new(0.0, 1.0));
        assert_eq!(down.quad(down.extent(rect), true), rect);
    }
}
