//! Lines, rectangles, ellipses, polygons, and ink.

use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};
use rupdf_font::FallbackQuery;

use super::{Appearances, Look};
use crate::interactive::annotation::{Annotation, AnnotationKind, CaptionPosition};
use crate::interactive::canvas::{Canvas, Paint, arc_to, ellipse, polyline};
use crate::interactive::layout::{Paragraph, TextStyle, lay_out};
use crate::interactive::style::{Border, BorderEffect, BorderStyle, Color, LineEnding, TextAlign};
use crate::syntax::Edit;

/// Arcs in one cloudy border. Larger shapes get larger arcs.
const MAX_ARCS: f32 = 2000.0;

/// The size of captions of lines, in points.
const CAPTION_SIZE: f32 = 9.0;

/// The head of an arrow, relative to the width of its line.
const ARROW_LENGTH: f32 = 9.0;

/// The tangent of the angle between an arrow's sides and its line, 30 degrees.
const ARROW_SLOPE: f32 = 0.577_35;

/// The colors and line of a shape.
struct Strokes {
    border: Border,
    line: Color,
    fill: Color,
}

impl Strokes {
    fn of(annotation: &Annotation) -> Self {
        Self {
            border: annotation.border(),
            // The standard has no default; every reader draws black.
            line: annotation.color().unwrap_or(Color::BLACK),
            fill: annotation.interior_color().unwrap_or(Color::Transparent),
        }
    }

    fn set_up(&self, canvas: &mut Canvas) {
        canvas.stroke_color(self.line);
        canvas.fill_color(self.fill);
        canvas.line_style(&self.border);
    }

    fn paint(&self, canvas: &mut Canvas, path: &Path) {
        canvas.path(path);
        canvas.paint(Paint::of(self.fill, self.line, self.border.width));
    }

    /// Returns the bounds of a stroked path. Sharp corners stick out by up to `miter` widths.
    fn bounds(&self, path: &Path, miter: f32) -> Rect {
        let reach = self.border.width * miter;
        path.bounds().inset(-reach, -reach)
    }
}

/// Draws a rectangle or ellipse.
pub(super) fn draw_box(annotation: &Annotation, kind: AnnotationKind) -> Look {
    let strokes = Strokes::of(annotation);
    let inner = annotation.inner_rect();
    let edge = fit_inset(inner, strokes.border.width / 2.0);
    let path = if kind == AnnotationKind::Circle {
        round_path(&strokes.border, edge)
    } else {
        box_path(&strokes.border, edge)
    };
    let mut canvas = Canvas::new();
    strokes.set_up(&mut canvas);
    strokes.paint(&mut canvas, &path);
    Look {
        inner: Some(inner),
        ..Look::new(canvas, inner.enclose(strokes.bounds(&path, 0.5)))
    }
}

/// Returns the radius of the arcs, if a border is cloudy.
fn arcs_around(border: &Border, edge: Rect) -> Option<f32> {
    match border.effect {
        BorderEffect::Cloudy(intensity) if intensity > 0.0 && !edge.is_empty() => Some(
            cloud_radius(intensity, 2.0 * (edge.width() + edge.height())),
        ),
        _ => None,
    }
}

/// Returns the line around a rectangle.
pub(super) fn box_path(border: &Border, edge: Rect) -> Path {
    if let Some(radius) = arcs_around(border, edge) {
        return cloud(&around_polygon(&corners(edge), radius), radius);
    }
    let mut path = Path::new();
    path.rect(edge);
    path
}

/// Returns the line around an ellipse.
fn round_path(border: &Border, edge: Rect) -> Path {
    match arcs_around(border, edge) {
        Some(radius) => cloud(&around_ellipse(edge, radius), radius),
        None => ellipse(edge),
    }
}

/// Moves the sides of a rectangle inwards, but not past each other.
pub(super) fn fit_inset(rect: Rect, by: f32) -> Rect {
    let x = by.min(rect.width() / 2.0).max(0.0);
    let y = by.min(rect.height() / 2.0).max(0.0);
    rect.inset(x, y)
}

fn corners(rect: Rect) -> [Point; 4] {
    [
        Point::new(rect.x0, rect.y0),
        Point::new(rect.x1, rect.y0),
        Point::new(rect.x1, rect.y1),
        Point::new(rect.x0, rect.y1),
    ]
}

/// Draws a polygon or polyline.
pub(super) fn draw_polygon(annotation: &Annotation, kind: AnnotationKind) -> Option<Look> {
    let mut strokes = Strokes::of(annotation);
    let mut path = annotation
        .path()
        .unwrap_or_else(|| polyline(&annotation.vertices()));
    if path.is_empty() {
        return None;
    }
    let mut canvas = Canvas::new();
    if kind == AnnotationKind::Polygon {
        if let BorderEffect::Cloudy(intensity) = strokes.border.effect
            && intensity > 0.0
        {
            let points = flatten(&path);
            let length: f32 = edges(&points).map(|(a, b)| distance(a, b)).sum();
            let radius = cloud_radius(intensity, length);
            path = cloud(&around_polygon(&points, radius), radius);
        } else {
            path.close();
        }
        strokes.set_up(&mut canvas);
        strokes.paint(&mut canvas, &path);
        let bounds = strokes.bounds(&path, 1.5);
        return Some(Look::new(canvas, bounds));
    }
    // The interior color of an open line fills its ends only.
    let ends = Ends::of(annotation, &mut path, strokes.border.width);
    let fill = std::mem::replace(&mut strokes.fill, Color::Transparent);
    strokes.set_up(&mut canvas);
    strokes.paint(&mut canvas, &path);
    let mut bounds = strokes.bounds(&path, 1.5);
    strokes.fill = fill;
    bounds = bounds.enclose(ends.draw(&mut canvas, &strokes));
    Some(Look::new(canvas, bounds))
}

/// Draws a line with its ends, leader lines, and caption.
pub(super) fn draw_line(
    appearances: &mut Appearances,
    edit: &mut Edit,
    annotation: &Annotation,
) -> Option<Look> {
    let (from, to) = annotation.line()?;
    let strokes = Strokes::of(annotation);
    let details = annotation.line_details();
    let length = distance(from, to);
    let (dx, dy) = if length > 0.0 {
        ((to.x - from.x) / length, (to.y - from.y) / length)
    } else {
        (1.0, 0.0)
    };
    // From here on, the line starts at the origin and goes along the x axis.
    let place = Matrix::new(dx, dy, -dy, dx, from.x, from.y);
    let side = if details.leader < 0.0 { -1.0 } else { 1.0 };
    let height = if details.leader == 0.0 {
        0.0
    } else {
        details.leader + side * details.leader_offset
    };
    let mut line = Path::new();
    line.move_to(Point::new(0.0, height))
        .line_to(Point::new(length, height));
    let ends = Ends::of(annotation, &mut line, strokes.border.width);

    let mut canvas = Canvas::new();
    canvas.concat(place);
    let mut open = Strokes {
        fill: Color::Transparent,
        ..strokes
    };
    open.set_up(&mut canvas);
    let mut bounds = open.bounds(&line, 0.5);
    let caption = details
        .caption
        .filter(|_| !annotation.contents().is_empty());
    let mut gap = None;
    let mut text = None;
    if let Some(position) = caption {
        let face = appearances
            .fonts
            .find("Helvetica", &FallbackQuery::default());
        let style = TextStyle::new(face, CAPTION_SIZE, open.line);
        let paragraphs = Paragraph::lines(&annotation.contents(), &style, TextAlign::Center);
        let layout = lay_out(&mut appearances.fonts, &paragraphs, None);
        let middle = length / 2.0 + details.caption_offset.0;
        let is_inline = position == CaptionPosition::Inline
            && layout.width + 8.0 < length
            && details.caption_offset.1 == 0.0;
        let above = if is_inline {
            -layout.height / 2.0
        } else {
            details.caption_offset.1 + open.border.width / 2.0 + 1.0
        };
        if is_inline {
            let half = layout.width / 2.0 + 2.0;
            gap = Some((middle - half, middle + half));
        }
        text = Some((layout, middle, height + above));
    }
    match (gap, line.segments()) {
        (Some((left, right)), &[PathSegment::MoveTo(start), PathSegment::LineTo(end)]) => {
            for (a, b) in [(start.x, left.max(start.x)), (right.min(end.x), end.x)] {
                if a < b {
                    canvas.path(&polyline(&[Point::new(a, height), Point::new(b, height)]));
                }
            }
        }
        _ => canvas.path(&line),
    }
    if details.leader != 0.0 {
        let start = side * details.leader_offset;
        let end = height + side * details.leader_extension;
        for x in [0.0, length] {
            let leader = polyline(&[Point::new(x, start), Point::new(x, end)]);
            canvas.path(&leader);
            bounds = bounds.enclose(open.bounds(&leader, 0.5));
        }
    }
    canvas.paint(Paint::Stroke);
    open.fill = annotation.interior_color().unwrap_or(Color::Transparent);
    bounds = bounds.enclose(ends.draw(&mut canvas, &open));
    if let Some((layout, middle, bottom)) = text {
        let half = layout.width / 2.0;
        canvas.save();
        if dx < 0.0 {
            // Keeps the text upright when the line runs to the left.
            let center = 2.0 * bottom + layout.height;
            let half_turn = Matrix::new(-1.0, 0.0, 0.0, -1.0, 2.0 * middle, center);
            canvas.concat(half_turn);
        }
        let top = bottom + layout.height;
        layout.draw(
            &mut canvas,
            &mut appearances.fonts,
            edit,
            middle - half,
            top,
        );
        canvas.restore();
        bounds = bounds.enclose(Rect::new(middle - half, bottom, middle + half, top));
    }
    Some(Look::new(canvas, place.transform_rect(bounds)))
}

/// Draws strokes of ink as smooth curves through their points.
pub(super) fn draw_ink(annotation: &Annotation) -> Option<Look> {
    let strokes = Strokes::of(annotation);
    let width = strokes.border.width;
    let mut canvas = Canvas::new();
    canvas.stroke_color(strokes.line);
    canvas.fill_color(strokes.line);
    canvas.line_style(&strokes.border);
    canvas.raw("1 J 1 j");
    let mut bounds = Rect::INVALID;
    let mut dots = Path::new();
    let paths: Vec<Path> = match annotation.path() {
        Some(path) => vec![path],
        None => {
            let ink = annotation.ink();
            let strokes = ink.iter().filter_map(|points| {
                if let [dot] = points.as_slice() {
                    let half = width / 2.0;
                    let area = Rect::new(dot.x - half, dot.y - half, dot.x + half, dot.y + half);
                    dots.append(&ellipse(area));
                    return None;
                }
                Some(smooth(points))
            });
            strokes.collect()
        }
    };
    for path in &paths {
        canvas.path(path);
        bounds = bounds.enclose(strokes.bounds(path, 0.5));
    }
    if !paths.is_empty() {
        canvas.paint(Paint::Stroke);
    }
    if !dots.is_empty() {
        canvas.path(&dots);
        canvas.paint(Paint::Fill);
        bounds = bounds.enclose(dots.bounds());
    }
    bounds.is_valid().then(|| Look::new(canvas, bounds))
}

/// Joins points with a Catmull-Rom spline, which passes through all of them.
fn smooth(points: &[Point]) -> Path {
    if points.len() < 3 {
        return polyline(points);
    }
    let at = |index: usize| points.get(index).copied();
    let mut path = Path::new();
    for (index, pair) in points.windows(2).enumerate() {
        let (start, end) = (pair[0], pair[1]);
        if index == 0 {
            path.move_to(start);
        }
        let before = index.checked_sub(1).and_then(at).unwrap_or(start);
        let after = at(index + 2).unwrap_or(end);
        path.curve_to(
            Point::new(
                start.x + (end.x - before.x) / 6.0,
                start.y + (end.y - before.y) / 6.0,
            ),
            Point::new(
                end.x - (after.x - start.x) / 6.0,
                end.y - (after.y - start.y) / 6.0,
            ),
            end,
        );
    }
    path
}

/// The shapes at the ends of a line.
struct Ends {
    /// Each path, and whether it has an inside.
    shapes: Vec<(Path, bool)>,
}

impl Ends {
    /// Makes the ends of a path, and shortens the path where they would show it inside.
    fn of(annotation: &Annotation, path: &mut Path, width: f32) -> Self {
        let endings = annotation.line_endings();
        Self::new(endings, path, width)
    }

    fn new(endings: (LineEnding, LineEnding), path: &mut Path, width: f32) -> Self {
        let mut shapes = Vec::new();
        let mut segments = path.segments().to_vec();
        for (kind, is_start) in [(endings.0, true), (endings.1, false)] {
            let Some((end, towards)) = end_of(&segments, is_start) else {
                continue;
            };
            let length = distance(end, towards);
            let (dx, dy) = if length > 0.0 {
                ((end.x - towards.x) / length, (end.y - towards.y) / length)
            } else {
                (1.0, 0.0)
            };
            let Some((shape, has_inside, trim)) = ending(kind, width) else {
                continue;
            };
            let place = Matrix::new(dx, dy, -dy, dx, end.x, end.y);
            shapes.push((shape.transformed(place), has_inside));
            let trim = trim.min(length);
            let moved = Point::new(end.x - dx * trim, end.y - dy * trim);
            let target = if is_start {
                segments.first_mut()
            } else {
                segments.last_mut()
            };
            if let Some(
                PathSegment::MoveTo(point)
                | PathSegment::LineTo(point)
                | PathSegment::CurveTo(_, _, point),
            ) = target
            {
                *point = moved;
            }
        }
        let mut trimmed = Path::new();
        for segment in segments {
            trimmed.push(segment);
        }
        *path = trimmed;
        Self { shapes }
    }

    /// Draws the ends and returns their bounds.
    fn draw(&self, canvas: &mut Canvas, strokes: &Strokes) -> Rect {
        let mut bounds = Rect::INVALID;
        if self.shapes.is_empty() {
            return bounds;
        }
        // Dashes would make the ends unreadable.
        if strokes.border.style == BorderStyle::Dashed {
            canvas.raw("[]0 d");
        }
        canvas.fill_color(strokes.fill);
        for (path, has_inside) in &self.shapes {
            canvas.path(path);
            canvas.paint(if *has_inside {
                Paint::of(strokes.fill, strokes.line, strokes.border.width)
            } else {
                Paint::Stroke
            });
            bounds = bounds.enclose(strokes.bounds(path, 1.5));
        }
        bounds
    }
}

/// Returns an end of a path, and the point that the path comes from there.
fn end_of(segments: &[PathSegment], is_start: bool) -> Option<(Point, Point)> {
    let end_point = |segment: &PathSegment| match *segment {
        PathSegment::MoveTo(p) | PathSegment::LineTo(p) | PathSegment::CurveTo(_, _, p) => Some(p),
        PathSegment::Close => None,
    };
    if is_start {
        let start = end_point(segments.first()?)?;
        let next = match segments.get(1)? {
            PathSegment::CurveTo(control, ..) => *control,
            other => end_point(other)?,
        };
        return Some((start, next));
    }
    let end = end_point(segments.last()?)?;
    let before = match segments.last()? {
        PathSegment::CurveTo(_, control, _) => *control,
        _ => end_point(segments.get(segments.len().checked_sub(2)?)?)?,
    };
    Some((end, before))
}

/// Makes the end of a line that comes from the left and ends at the origin.
///
/// Returns the shape, whether it has an inside, and by how much the line gets shorter.
fn ending(kind: LineEnding, width: f32) -> Option<(Path, bool, f32)> {
    let width = width.max(1.0);
    let radius = width * 3.0;
    let length = width * ARROW_LENGTH;
    let half = length * ARROW_SLOPE;
    let p = Point::new;
    let mut path = Path::new();
    Some(match kind {
        LineEnding::None => return None,
        LineEnding::Square => {
            path.rect(Rect::new(-radius, -radius, radius, radius));
            (path, true, radius)
        }
        LineEnding::Circle => (
            ellipse(Rect::new(-radius, -radius, radius, radius)),
            true,
            radius,
        ),
        LineEnding::Diamond => {
            let radius = radius * 1.3;
            path = polyline(&[
                p(radius, 0.0),
                p(0.0, radius),
                p(-radius, 0.0),
                p(0.0, -radius),
            ]);
            path.close();
            (path, true, radius)
        }
        LineEnding::OpenArrow => (
            polyline(&[p(-length, half), p(0.0, 0.0), p(-length, -half)]),
            false,
            0.0,
        ),
        LineEnding::ClosedArrow => {
            path = polyline(&[p(-length, half), p(0.0, 0.0), p(-length, -half)]);
            path.close();
            (path, true, length)
        }
        LineEnding::Butt => (polyline(&[p(0.0, radius), p(0.0, -radius)]), false, 0.0),
        LineEnding::ReversedOpenArrow => (
            polyline(&[p(length, half), p(0.0, 0.0), p(length, -half)]),
            false,
            0.0,
        ),
        LineEnding::ReversedClosedArrow => {
            path = polyline(&[p(length, half), p(0.0, 0.0), p(length, -half)]);
            path.close();
            (path, true, 0.0)
        }
        LineEnding::Slash => {
            let (x, y) = (radius * 0.5, radius * 0.866);
            (polyline(&[p(x, y), p(-x, -y)]), false, 0.0)
        }
    })
}

/// Draws a callout line from a text box, and returns its bounds.
pub(super) fn draw_callout(
    canvas: &mut Canvas,
    annotation: &Annotation,
    border: &Border,
    color: Color,
) -> Rect {
    let mut path = polyline(&annotation.callout());
    if path.is_empty() {
        return Rect::INVALID;
    }
    let (ending, _) = annotation.line_endings();
    let ends = Ends::new((ending, LineEnding::None), &mut path, border.width);
    let strokes = Strokes {
        border: border.clone(),
        line: color,
        fill: annotation.interior_color().unwrap_or(Color::Transparent),
    };
    canvas.stroke_color(color);
    canvas.line_style(border);
    canvas.path(&path);
    canvas.paint(Paint::Stroke);
    let ends = ends.draw(canvas, &strokes);
    strokes.bounds(&path, 1.5).enclose(ends)
}

fn distance(a: Point, b: Point) -> f32 {
    (b.x - a.x).hypot(b.y - a.y)
}

/// The sides of a closed polygon.
fn edges(points: &[Point]) -> impl Iterator<Item = (Point, Point)> {
    let ends = points.iter().cycle().skip(1);
    points.iter().copied().zip(ends.copied())
}

/// Turns a path into points; a curve becomes eight lines.
fn flatten(path: &Path) -> Vec<Point> {
    const STEPS: u8 = 8;
    let mut points: Vec<Point> = Vec::new();
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(p) | PathSegment::LineTo(p) => points.push(p),
            PathSegment::CurveTo(a, b, end) => {
                let start = points.last().copied().unwrap_or(a);
                for step in 1..=STEPS {
                    let t = f32::from(step) / f32::from(STEPS);
                    let s = 1.0 - t;
                    let mix = |p0: f32, p1: f32, p2: f32, p3: f32| {
                        s * s * s * p0
                            + 3.0 * s * s * t * p1
                            + 3.0 * s * t * t * p2
                            + t * t * t * p3
                    };
                    let x = mix(start.x, a.x, b.x, end.x);
                    points.push(Point::new(x, mix(start.y, a.y, b.y, end.y)));
                }
            }
            PathSegment::Close => {}
        }
    }
    points
}

/// Chooses the radius of the arcs of a cloudy border.
fn cloud_radius(intensity: f32, length: f32) -> f32 {
    (4.0 * intensity).max(length / MAX_ARCS).max(0.5)
}

/// How far the centers of arcs are apart, relative to their radius.
const CLOUD_STEP: f32 = 1.5;

/// Places the centers of arcs on the sides of a polygon, with one at each corner.
fn around_polygon(points: &[Point], radius: f32) -> Vec<Point> {
    let mut centers = Vec::new();
    for (a, b) in edges(points) {
        let length = distance(a, b);
        let steps = (length / (radius * CLOUD_STEP)).round().max(1.0);
        if length <= 0.0 || steps > MAX_ARCS {
            continue;
        }
        for step in 0..steps as usize {
            let t = step as f32 / steps;
            centers.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
        }
    }
    centers
}

/// Places the centers of arcs evenly on an ellipse.
fn around_ellipse(rect: Rect, radius: f32) -> Vec<Point> {
    const SAMPLES: u16 = 512;
    let (cx, cy) = (rect.x0.midpoint(rect.x1), rect.y0.midpoint(rect.y1));
    let at = |sample: u16| {
        let angle = f32::from(sample) / f32::from(SAMPLES) * std::f32::consts::TAU;
        let (sin, cos) = angle.sin_cos();
        Point::new(
            cx + rect.width() / 2.0 * cos,
            cy + rect.height() / 2.0 * sin,
        )
    };
    let sides: Vec<(Point, f32)> = (0..SAMPLES)
        .map(|sample| (at(sample), distance(at(sample), at(sample + 1))))
        .collect();
    let total: f32 = sides.iter().map(|(_, length)| length).sum();
    let count = (total / (radius * CLOUD_STEP)).round().max(3.0);
    let step = total / count;
    let mut centers = Vec::new();
    let mut walked = 0.0;
    for (point, length) in sides {
        if walked >= step * centers.len() as f32 && (centers.len() as f32) < count {
            centers.push(point);
        }
        walked += length;
    }
    centers
}

/// Draws the outer arcs of circles around these centers.
fn cloud(centers: &[Point], radius: f32) -> Path {
    let doubled: f32 = edges(centers).map(|(a, b)| a.x * b.y - b.x * a.y).sum();
    let mut centers = centers.to_vec();
    if doubled < 0.0 {
        centers.reverse();
    }
    // Going counterclockwise, the outside is on the right.
    let meet = |a: Point, b: Point| {
        let length = distance(a, b).max(1e-6);
        let height = (radius * radius - length * length / 4.0).max(0.0).sqrt();
        Point::new(
            a.x.midpoint(b.x) + (b.y - a.y) / length * height,
            a.y.midpoint(b.y) - (b.x - a.x) / length * height,
        )
    };
    let mut path = Path::new();
    let Some(last) = centers.last() else {
        return path;
    };
    let mut start = meet(*last, centers[0]);
    path.move_to(start);
    for (center, next) in edges(&centers) {
        let end = meet(center, next);
        let from = (start.y - center.y).atan2(start.x - center.x);
        let to = (end.y - center.y).atan2(end.x - center.x);
        let sweep = (to - from).rem_euclid(std::f32::consts::TAU);
        // In a tight inner corner the arc would go backwards all the way around.
        if sweep < 1.8 * std::f32::consts::PI {
            arc_to(&mut path, center, radius, from, sweep);
        }
        start = end;
    }
    path.close();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clouds_stay_near_their_shape() {
        let rect = Rect::new(0.0, 0.0, 100.0, 50.0);
        for centers in [
            around_polygon(&corners(rect), 8.0),
            around_ellipse(rect, 8.0),
        ] {
            let bounds = cloud(&centers, 8.0).bounds();
            assert!(rect.inset(-8.1, -8.1).contains_rect(bounds), "{bounds:?}");
            assert!(bounds.contains_rect(rect.inset(-4.0, -4.0)), "{bounds:?}");
        }
        // The other direction gives the same cloud.
        let mut turned = corners(rect);
        turned.reverse();
        let bounds = cloud(&around_polygon(&turned, 8.0), 8.0).bounds();
        assert!(bounds.contains_rect(rect.inset(-4.0, -4.0)));
    }

    #[test]
    fn closed_ends_shorten_the_line() {
        let mut path = polyline(&[Point::new(0.0, 0.0), Point::new(100.0, 0.0)]);
        let ends = (LineEnding::Butt, LineEnding::ClosedArrow);
        let ends = Ends::new(ends, &mut path, 1.0);
        assert_eq!(path.bounds(), Rect::new(0.0, 0.0, 91.0, 0.0));
        assert_eq!(ends.shapes.len(), 2);
        assert!((ends.shapes[1].0.bounds().x1 - 100.0).abs() < 0.001);
    }

    #[test]
    fn ink_passes_through_its_points() {
        let points = [(0.0, 0.0), (10.0, 5.0), (20.0, 0.0)].map(|(x, y)| Point::new(x, y));
        let path = smooth(&points);
        let ends: Vec<Point> = path
            .segments()
            .iter()
            .filter_map(|segment| match segment {
                PathSegment::MoveTo(p) | PathSegment::CurveTo(_, _, p) => Some(*p),
                _ => None,
            })
            .collect();
        assert_eq!(ends, points);
    }
}
