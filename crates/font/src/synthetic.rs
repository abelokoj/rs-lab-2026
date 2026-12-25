//! Artificial bold and slanted styles, made by moving the points of an outline.

use rupdf_core::{Matrix, Path, PathSegment, Point};

/// Artificial styles for a family that lacks the real ones.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SyntheticStyle {
    /// How much thicker strokes become, in em; zero for no change.
    pub embolden: f32,
    /// How far the outline leans right per unit of height; zero for upright.
    pub slant: f32,
}

impl SyntheticStyle {
    /// A stroke growth that makes regular text look bold.
    pub const BOLD_STRENGTH: f32 = 1.0 / 24.0;
    /// The slant of a typical italic, 12 degrees.
    pub const ITALIC_SLANT: f32 = 0.212_556_56;

    pub(crate) fn apply(self, path: Path) -> Path {
        let path = if self.embolden == 0.0 {
            path
        } else {
            embolden(&path, self.embolden / 2.0)
        };
        if self.slant == 0.0 {
            path
        } else {
            path.transformed(Matrix::shear(self.slant, 0.0))
        }
    }
}

/// Moves every edge of the outline outward by `distance`; counters shrink accordingly.
///
/// The control polygon of a curve moves like a polygon of straight edges, which keeps smooth joins
/// smooth and matches the true offset curve closely at the small distances used here.
fn embolden(path: &Path, distance: f32) -> Path {
    let contours: Vec<(&[PathSegment], Vec<Point>)> = path
        .segments()
        .chunk_by(|_, next| !matches!(next, PathSegment::MoveTo(_)))
        .map(|segments| (segments, points_of(segments)))
        .collect();
    // Outer contours enclose more than their counters, so the sum has the sign of the outer ones.
    let area: f64 = contours.iter().map(|(_, points)| signed_area(points)).sum();
    let distance = if area < 0.0 { -distance } else { distance };
    let mut result = Path::new();
    for (segments, points) in contours {
        let mut moved = offset(&points, distance).into_iter();
        let mut next = || moved.next().unwrap_or_default();
        for segment in segments {
            result.push(match segment {
                PathSegment::MoveTo(_) => PathSegment::MoveTo(next()),
                PathSegment::LineTo(_) => PathSegment::LineTo(next()),
                PathSegment::CurveTo(..) => PathSegment::CurveTo(next(), next(), next()),
                PathSegment::Close => PathSegment::Close,
            });
        }
    }
    result
}

fn points_of(segments: &[PathSegment]) -> Vec<Point> {
    let mut points = Vec::with_capacity(segments.len());
    for segment in segments {
        match *segment {
            PathSegment::MoveTo(point) | PathSegment::LineTo(point) => points.push(point),
            PathSegment::CurveTo(a, b, c) => points.extend([a, b, c]),
            PathSegment::Close => {}
        }
    }
    points
}

/// Returns twice the area inside a polygon, positive if it runs counterclockwise.
fn signed_area(points: &[Point]) -> f64 {
    let next = points.iter().cycle().skip(1);
    points
        .iter()
        .zip(next)
        .map(|(a, b)| f64::from(a.x) * f64::from(b.y) - f64::from(b.x) * f64::from(a.y))
        .sum()
}

/// Moves the edges of a counterclockwise polygon outward by `distance` and returns its corners.
fn offset(points: &[Point], distance: f32) -> Vec<Point> {
    // Points that coincide with their neighbor have no direction; they move along with it.
    let mut corners: Vec<Point> = Vec::with_capacity(points.len());
    let mut corner_of = Vec::with_capacity(points.len());
    for &point in points {
        if corners.last() != Some(&point) {
            corners.push(point);
        }
        corner_of.push(corners.len() - 1);
    }
    while corners.len() > 1 && corners.first() == corners.last() {
        corners.pop();
    }
    let count = corners.len();
    if count < 2 {
        return points.to_vec();
    }
    let normals: Vec<Point> = (0..count)
        .map(|index| outward_normal(corners[index], corners[(index + 1) % count]))
        .collect();
    let moved: Vec<Point> = (0..count)
        .map(|index| {
            let shift = corner_shift(normals[(index + count - 1) % count], normals[index]);
            let corner = corners[index];
            Point::new(corner.x + shift.x * distance, corner.y + shift.y * distance)
        })
        .collect();
    corner_of
        .into_iter()
        .map(|index| moved[index % count])
        .collect()
}

fn outward_normal(from: Point, to: Point) -> Point {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let length = dx.hypot(dy);
    if length > 0.0 {
        Point::new(dy / length, -dx / length)
    } else {
        Point::default()
    }
}

/// Returns how far a corner moves when both of its edges move by one along their normals.
fn corner_shift(before: Point, after: Point) -> Point {
    /// Sharp corners reach at most this far, or thin serifs would grow spikes.
    const MITER_LIMIT: f32 = 2.0;
    let sum = Point::new(before.x + after.x, before.y + after.y);
    let length = sum.x.hypot(sum.y);
    if length < 1e-3 {
        // The outline turns back on itself.
        return before;
    }
    // Half the length of the sum is the cosine of half the turn.
    let reach = (2.0 / length).min(MITER_LIMIT);
    Point::new(sum.x / length * reach, sum.y / length * reach)
}

#[cfg(test)]
mod tests {
    use rupdf_core::Rect;

    use super::*;

    fn polygon(points: &[(f32, f32)]) -> Path {
        let mut path = Path::new();
        for (index, &(x, y)) in points.iter().enumerate() {
            let point = Point::new(x, y);
            if index == 0 {
                path.move_to(point);
            } else {
                path.line_to(point);
            }
        }
        path.close();
        path
    }

    #[test]
    fn square_grows_evenly_in_either_direction() {
        let bold = SyntheticStyle {
            embolden: 0.2,
            slant: 0.0,
        };
        let mut square = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        for _ in 0..2 {
            let bounds = bold.apply(polygon(&square)).bounds();
            for (got, want) in [
                (bounds.x0, -0.1),
                (bounds.y0, -0.1),
                (bounds.x1, 1.1),
                (bounds.y1, 1.1),
            ] {
                assert!((got - want).abs() < 1e-5, "{bounds:?}");
            }
            square.reverse();
        }
    }

    #[test]
    fn counters_shrink() {
        let mut path = polygon(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]);
        path.append(&polygon(&[(0.3, 0.3), (0.3, 0.7), (0.7, 0.7), (0.7, 0.3)]));
        let bold = SyntheticStyle {
            embolden: 0.2,
            slant: 0.0,
        };
        let mut counter = Path::new();
        for segment in &bold.apply(path).segments()[5..] {
            counter.push(*segment);
        }
        let bounds = counter.bounds();
        assert!((bounds.x0 - 0.4).abs() < 1e-5 && (bounds.x1 - 0.6).abs() < 1e-5);
    }

    #[test]
    fn repeated_points_stay_together() {
        let path = polygon(&[(0.0, 0.0), (0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)]);
        let bold = SyntheticStyle {
            embolden: 0.1,
            slant: 0.0,
        };
        let points = points_of(bold.apply(path).segments());
        assert_eq!(points[0], points[1]);
        assert_eq!(points[0], points[4]);
        let single = polygon(&[(2.0, 2.0)]);
        assert_eq!(bold.apply(single.clone()), single);
    }

    #[test]
    fn slant_leans_right() {
        let italic = SyntheticStyle {
            embolden: 0.0,
            slant: 0.5,
        };
        let bounds = italic
            .apply(polygon(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]))
            .bounds();
        assert_eq!(bounds, Rect::new(0.0, 0.0, 1.5, 1.0));
    }
}
