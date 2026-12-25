//! Outlines of stroked paths.
//!
//! A stroke is the sum of one six-sided piece per line, one piece per join, and one per cap.
//! Neighboring pieces share whole edges, which cancel out in the rasterizer. On the inside of a
//! bend, both lines end at the point where their borders cross, so nothing is counted twice.

use std::f64::consts::PI;
use std::mem;

use rupdf_core::{Path, PathSegment};
use rupdf_display::{LineCap, LineJoin, StrokeStyle};

use crate::geom::{Affine, Vec2, curve_steps, flatten_curve};
use crate::raster::Rasterizer;

/// Dashes drawn per subpath at most. Finer patterns are drawn as a solid line.
const MAX_DASHES: f64 = 1_000_000.0;
/// Lines that approximate one arc at most.
const MAX_ARC_STEPS: f64 = 1024.0;
/// Largest turn of a curve between two of its lines, in radians.
const MAX_TURN: f64 = 0.35;
/// How far two scales may differ for thin-line adjustment to apply.
const EVEN_SCALE: f64 = 0.01;

/// Settings of the renderer that change strokes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StrokeSettings {
    /// Thinnest line in pixels, for lines with a width.
    pub(crate) min_width: f64,
    /// Greatest distance between a curve and its lines, in pixels.
    pub(crate) tolerance: f64,
}

/// Adds the outline of a stroked path. It must be filled with the nonzero rule.
pub(crate) fn stroke_path(
    out: &mut Rasterizer,
    path: &Path,
    style: &StrokeStyle,
    matrix: &Affine,
    settings: StrokeSettings,
) {
    let average = matrix.determinant().abs().sqrt();
    let largest = matrix
        .apply_vector(Vec2::new(1.0, 0.0))
        .length()
        .hypot(matrix.apply_vector(Vec2::new(0.0, 1.0)).length());
    let width = f64::from(style.width).abs();
    // This also catches NaN.
    let pixels = if width * average > 0.0 {
        (width * average).max(settings.min_width)
    } else if width > 0.0 {
        settings.min_width.max(0.0)
    } else {
        1.0
    };
    let adjusted = style.adjust && is_even(matrix);
    let too_thin = width * average < pixels;
    // Thin and adjusted lines have a width in pixels, so they are built in pixel space.
    let in_pixels = too_thin || adjusted || matrix.invert().is_none();
    let (to_pixels, pre, half, dash_scale) = if in_pixels {
        let pixels = if adjusted {
            pixels.round().max(1.0)
        } else {
            pixels
        };
        let scale = if average > 0.0 { average } else { largest };
        (Affine::IDENTITY, *matrix, pixels / 2.0, scale)
    } else {
        (*matrix, Affine::IDENTITY, width / 2.0, 1.0)
    };
    if !(half > 0.0 && half.is_finite()) {
        return;
    }
    let tolerance = if in_pixels {
        settings.tolerance
    } else {
        settings.tolerance / largest
    };
    let stroker = Stroker {
        style,
        to_pixels,
        half,
        tolerance,
        // The angle at which a chord of the outer border is off by the tolerance.
        arc_step: 2.0 * (1.0 - (tolerance / half).min(1.0)).acos(),
        dashes: Dashes::new(style, dash_scale),
    };
    for mut line in subpaths(path, &pre, &stroker) {
        if adjusted {
            snap(&mut line, half);
        }
        stroker.subpath(out, line);
    }
}

/// Whether the transform keeps right angles to the axes and scales both by the same factor.
fn is_even(m: &Affine) -> bool {
    let largest = m.a.abs().max(m.b.abs()).max(m.c.abs()).max(m.d.abs());
    let small = |v: f64| v.abs() <= largest * 1e-6;
    let (x, y) = if small(m.b) && small(m.c) {
        (m.a.abs(), m.d.abs())
    } else if small(m.a) && small(m.d) {
        (m.b.abs(), m.c.abs())
    } else {
        return false;
    };
    (x - y).abs() <= largest * EVEN_SCALE
}

/// A corner of a flattened subpath.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Corner {
    point: Vec2,
    /// Whether this lies inside a curve, where joins must not show.
    smooth: bool,
}

/// A flattened subpath without zero-length lines.
#[derive(Debug, Clone, Default)]
struct Line {
    corners: Vec<Corner>,
    closed: bool,
}

/// Flattens the subpaths that draw something.
fn subpaths(path: &Path, matrix: &Affine, stroker: &Stroker<'_>) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut line = Line::default();
    let mut drawn = false;
    let mut finish = |line: &mut Line, drawn: &mut bool, closed: bool| {
        let mut done = mem::take(line);
        done.closed = closed;
        if closed && done.corners.len() > 1 {
            let first = done.corners.first().map(|corner| corner.point);
            if let (Some(first), Some(last)) = (first, done.corners.last())
                && (last.point - first).length() <= stroker.negligible()
            {
                done.corners.pop();
            }
        }
        if mem::take(drawn) && !done.corners.is_empty() {
            lines.push(done);
        }
    };
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(point) => {
                finish(&mut line, &mut drawn, false);
                line.push(matrix.apply_point(point), false, 0.0);
            }
            PathSegment::LineTo(point) => {
                line.push(matrix.apply_point(point), false, stroker.negligible());
                drawn = true;
            }
            PathSegment::CurveTo(control1, control2, end) => {
                let [control1, control2, end] =
                    [control1, control2, end].map(|p| matrix.apply_point(p));
                let from = line.corners.last().map_or(control1, |corner| corner.point);
                line.push(from, false, stroker.negligible());
                let points = [from, control1, control2, end];
                let steps = stroker.curve_steps(&points);
                let mut index = 0.0;
                flatten_curve(&points, steps, |point| {
                    index += 1.0;
                    line.push(point, index < steps, stroker.negligible());
                });
                drawn = true;
            }
            PathSegment::Close => {
                let start = line.corners.first().copied();
                drawn |= start.is_some();
                finish(&mut line, &mut drawn, true);
                if let Some(start) = start {
                    line.push(start.point, false, 0.0);
                }
            }
        }
    }
    finish(&mut line, &mut drawn, false);
    lines
}

impl Line {
    fn push(&mut self, point: Vec2, smooth: bool, negligible: f64) {
        if !(point.x.is_finite() && point.y.is_finite()) {
            return;
        }
        if let Some(last) = self.corners.last_mut()
            && (point - last.point).length() <= negligible
        {
            // The corner where a curve ends must stay a corner.
            last.smooth &= smooth;
            return;
        }
        self.corners.push(Corner { point, smooth });
    }
}

/// Moves lines along the axes so that both of their borders lie between pixels.
fn snap(line: &mut Line, half: f64) {
    let is_odd = (half * 2.0).round() % 2.0 == 1.0;
    let move_to_grid = |v: f64| {
        if is_odd { v.floor() + 0.5 } else { v.round() }
    };
    let count = line.corners.len();
    let points: Vec<Corner> = line.corners.clone();
    for index in 0..count {
        let is_last = index + 1 == count;
        if is_last && !line.closed {
            break;
        }
        let next = (index + 1) % count;
        let (from, to) = (points[index], points[next]);
        if from.smooth || to.smooth {
            continue;
        }
        // A thousandth of a pixel is far below what can be seen.
        if (from.point.x - to.point.x).abs() < 1e-3 {
            let x = move_to_grid(from.point.x);
            line.corners[index].point.x = x;
            line.corners[next].point.x = x;
        }
        if (from.point.y - to.point.y).abs() < 1e-3 {
            let y = move_to_grid(from.point.y);
            line.corners[index].point.y = y;
            line.corners[next].point.y = y;
        }
    }
}

/// A usable dash pattern, starting at the phase.
#[derive(Debug, Clone)]
struct Dashes {
    lengths: Vec<f64>,
    total: f64,
    /// State at the start of each subpath.
    index: usize,
    left: f64,
    is_on: bool,
}

impl Dashes {
    /// Returns `None` for a solid line and for patterns that cannot be drawn.
    fn new(style: &StrokeStyle, scale: f64) -> Option<Self> {
        let lengths: Vec<f64> = style
            .dashes
            .iter()
            .map(|length| f64::from(*length) * scale)
            .collect();
        let total: f64 = lengths.iter().sum();
        let sound = total > 0.0 && total.is_finite() && lengths.iter().all(|v| *v >= 0.0);
        if !sound {
            return None;
        }
        // After an odd number of lengths, dashes and gaps trade places.
        let period = if lengths.len() % 2 == 1 {
            total * 2.0
        } else {
            total
        };
        let phase = f64::from(style.dash_phase) * scale;
        let mut left = if phase.is_finite() {
            phase.rem_euclid(period)
        } else {
            0.0
        };
        let mut index = 0;
        let mut is_on = true;
        // Bounded in case rounding leaves a tiny rest after two rounds.
        for _ in 0..lengths.len() * 2 {
            // A dash without length at the start still has caps.
            if left < lengths[index] || left == 0.0 {
                break;
            }
            left -= lengths[index];
            index = (index + 1) % lengths.len();
            is_on = !is_on;
        }
        left = (lengths[index] - left).max(0.0);
        Some(Self {
            lengths,
            total,
            index,
            left,
            is_on,
        })
    }

    fn advance(&mut self) {
        self.index = (self.index + 1) % self.lengths.len();
        self.left = self.lengths[self.index];
        self.is_on = !self.is_on;
    }
}

struct Stroker<'a> {
    style: &'a StrokeStyle,
    /// Maps the space in which the stroke is built to pixels.
    to_pixels: Affine,
    half: f64,
    tolerance: f64,
    arc_step: f64,
    dashes: Option<Dashes>,
}

impl Stroker<'_> {
    /// Lines shorter than this are left out.
    fn negligible(&self) -> f64 {
        self.tolerance * 1e-3
    }

    fn curve_steps(&self, points: &[Vec2; 4]) -> f64 {
        let sides = [
            points[1] - points[0],
            points[2] - points[1],
            points[3] - points[2],
        ];
        let turn = |a: Vec2, b: Vec2| a.cross(b).atan2(a.dot(b)).abs();
        let turns = turn(sides[0], sides[1]) + turn(sides[1], sides[2]);
        curve_steps(points, self.tolerance)
            .max((turns / self.arc_step.clamp(0.01, MAX_TURN)).ceil())
    }

    fn subpath(&self, out: &mut Rasterizer, line: Line) {
        let start = line.corners.first().map_or(Vec2::default(), |c| c.point);
        if line.corners.len() < 2 {
            self.dot(
                out,
                start,
                Vec2::new(1.0, 0.0),
                self.style.start_cap,
                self.style.end_cap,
            );
            return;
        }
        let Some(dashes) = &self.dashes else {
            self.line(out, &line, self.style.start_cap, self.style.end_cap);
            return;
        };
        let mut length = 0.0;
        for pair in line.corners.windows(2) {
            length += (pair[1].point - pair[0].point).length();
        }
        if length / dashes.total * dashes.lengths.len() as f64 > MAX_DASHES {
            self.line(out, &line, self.style.start_cap, self.style.end_cap);
        } else {
            self.dashed(out, &line, dashes.clone());
        }
    }

    fn dashed(&self, out: &mut Rasterizer, line: &Line, mut dashes: Dashes) {
        let (start_cap, end_cap) = if line.closed {
            (self.style.dash_cap, self.style.dash_cap)
        } else {
            (self.style.start_cap, self.style.end_cap)
        };
        let mut corners = line.corners.clone();
        if line.closed {
            corners.extend(line.corners.first());
        }
        let mut current = Line::default();
        // On a closed subpath, the first dash waits to be joined to the last one.
        let mut first: Option<(Line, Vec2)> = None;
        let mut is_first = dashes.is_on;
        let mut cap = if is_first {
            start_cap
        } else {
            self.style.dash_cap
        };
        if dashes.is_on {
            current.corners.extend(corners.first());
        }
        let mut direction = Vec2::new(1.0, 0.0);
        for pair in corners.windows(2) {
            let (from, to) = (pair[0].point, pair[1].point);
            let length = (to - from).length();
            direction = (to - from) * length.recip();
            let mut position = 0.0;
            while length - position > dashes.left {
                position += dashes.left;
                let point = from + direction * position;
                if dashes.is_on {
                    current.push(point, false, self.negligible());
                    let dash = mem::take(&mut current);
                    if is_first && line.closed {
                        first = Some((dash, direction));
                    } else {
                        self.dash(out, &dash, direction, cap, self.style.dash_cap);
                    }
                    is_first = false;
                    cap = self.style.dash_cap;
                } else {
                    current.push(point, false, 0.0);
                }
                dashes.advance();
            }
            dashes.left -= length - position;
            if dashes.is_on {
                current.push(to, pair[1].smooth, self.negligible());
            }
        }
        if dashes.is_on {
            if is_first && line.closed {
                // One dash covers the whole outline.
                self.line(out, line, start_cap, end_cap);
                return;
            }
            if let Some((first, _)) = first.take() {
                for corner in &first.corners {
                    current.push(corner.point, corner.smooth, self.negligible());
                }
            }
            self.dash(out, &current, direction, cap, end_cap);
        }
        if let Some((first, direction)) = first {
            self.dash(out, &first, direction, start_cap, self.style.dash_cap);
        }
    }

    fn dash(
        &self,
        out: &mut Rasterizer,
        dash: &Line,
        direction: Vec2,
        start_cap: LineCap,
        end_cap: LineCap,
    ) {
        match dash.corners.as_slice() {
            [] => {}
            [only] => self.dot(out, only.point, direction, start_cap, end_cap),
            _ => self.line(out, dash, start_cap, end_cap),
        }
    }

    /// Draws a subpath without length: only its caps.
    fn dot(
        &self,
        out: &mut Rasterizer,
        point: Vec2,
        direction: Vec2,
        start_cap: LineCap,
        end_cap: LineCap,
    ) {
        self.cap(out, point, -direction, start_cap);
        self.cap(out, point, direction, end_cap);
    }

    /// Draws a line with at least two corners.
    fn line(&self, out: &mut Rasterizer, line: &Line, start_cap: LineCap, end_cap: LineCap) {
        let corners = &line.corners;
        let count = corners.len();
        let sides = if line.closed && count > 2 {
            count
        } else {
            count - 1
        };
        let mut pieces: Vec<Piece> = (0..sides)
            .map(|i| Piece::new(corners[i].point, corners[(i + 1) % count].point, self.half))
            .collect();
        for next in 1..=sides {
            let corner = corners[next % count];
            if next < sides {
                let (before, after) = pieces.split_at_mut(next);
                self.join(out, &mut before[next - 1], &mut after[0], corner.smooth);
            } else if sides == count {
                // The last side of a closed line joins the first one.
                let (first, rest) = pieces.split_at_mut(1);
                if let Some(last) = rest.last_mut() {
                    self.join(out, last, &mut first[0], corner.smooth);
                }
            }
        }
        if let (Some(first), Some(last)) = (pieces.first().copied(), pieces.last().copied()) {
            if line.closed && sides < count {
                // A closed line with two corners runs there and back.
                self.join_back(out, &first);
            } else if !line.closed {
                self.cap(out, first.start, -first.direction, start_cap);
                self.cap(out, last.end, last.direction, end_cap);
            }
        }
        for piece in &pieces {
            self.emit(
                out,
                &[
                    piece.start,
                    piece.start_left,
                    piece.end_left,
                    piece.end,
                    piece.end_right,
                    piece.start_right,
                ],
            );
        }
    }

    /// Draws the two turning points of a line that runs back over itself.
    fn join_back(&self, out: &mut Rasterizer, piece: &Piece) {
        let mut there = *piece;
        let mut back = Piece::new(piece.end, piece.start, self.half);
        self.join(out, &mut there, &mut back, false);
        let mut there = *piece;
        self.join(out, &mut back, &mut there, false);
    }

    /// Draws the join after `before` and cuts both pieces where their inner borders cross.
    fn join(&self, out: &mut Rasterizer, before: &mut Piece, after: &mut Piece, smooth: bool) {
        let (cross, dot) = (
            before.direction.cross(after.direction),
            before.direction.dot(after.direction),
        );
        if cross.abs() < 1e-12 && dot > 0.0 {
            return;
        }
        let center = before.end;
        let turns_left = cross >= 0.0;
        // Distance from the corner to where the inner borders cross, along either line.
        let cut = self.half * cross.abs() / (1.0 + dot);
        if dot > -0.999 && cut <= before.length.min(after.length) / 2.0 {
            if turns_left {
                let inner = before.end_left - before.direction * cut;
                before.end_left = inner;
                after.start_left = inner;
            } else {
                let inner = before.end_right - before.direction * cut;
                before.end_right = inner;
                after.start_right = inner;
            }
        }
        let side = if turns_left { -1.0 } else { 1.0 };
        let normals = [
            before.direction.turned() * side,
            after.direction.turned() * side,
        ];
        let ends = normals.map(|normal| center + normal * self.half);
        let mut outline = vec![center, ends[0]];
        let join = if smooth {
            LineJoin::Round
        } else {
            self.style.join
        };
        let limit = f64::from(self.style.miter_limit).max(1.0);
        // Cosine and sine of half the turn.
        let half_cos = ((1.0 + dot) / 2.0).max(0.0).sqrt();
        let half_sin = ((1.0 - dot) / 2.0).max(0.0).sqrt();
        let within_limit = half_cos * limit >= 1.0;
        match join {
            LineJoin::Round => {
                let turn = cross.abs().atan2(dot) * -side;
                self.arc(&mut outline, center, normals[0], turn);
            }
            LineJoin::Miter | LineJoin::MiterClip if within_limit => {
                outline.push(center + (normals[0] + normals[1]) * (self.half / (1.0 + dot)));
            }
            LineJoin::MiterClip => {
                let reach = limit * self.half - self.half * half_cos;
                if reach > 0.0 {
                    let along = reach / half_sin;
                    outline.push(ends[0] + before.direction * along);
                    outline.push(ends[1] - after.direction * along);
                }
            }
            LineJoin::Miter | LineJoin::Bevel => {}
        }
        outline.push(ends[1]);
        if turns_left {
            outline.reverse();
        }
        self.emit(out, &outline);
    }

    /// Adds the points between the ends of an arc that starts at `normal` and turns by `turn`.
    fn arc(&self, outline: &mut Vec<Vec2>, center: Vec2, normal: Vec2, turn: f64) {
        let steps = (turn.abs() / self.arc_step.max(1e-6))
            .ceil()
            .clamp(1.0, MAX_ARC_STEPS) as u32;
        for i in 1..steps {
            let angle = turn * f64::from(i) / f64::from(steps);
            outline.push(center + normal.rotated(angle.sin_cos()) * self.half);
        }
    }

    /// Draws a cap at `point`, facing `direction`.
    fn cap(&self, out: &mut Rasterizer, point: Vec2, direction: Vec2, cap: LineCap) {
        let normal = direction.turned();
        let (left, right) = (point + normal * self.half, point - normal * self.half);
        let forward = direction * self.half;
        let mut outline = vec![point, left];
        match cap {
            LineCap::Butt => return,
            LineCap::Round => self.arc(&mut outline, point, normal, -PI),
            LineCap::Square => outline.extend([left + forward, right + forward]),
            LineCap::Triangle => outline.push(point + forward),
        }
        outline.push(right);
        self.emit(out, &outline);
    }

    fn emit(&self, out: &mut Rasterizer, points: &[Vec2]) {
        let Some(last) = points.last() else {
            return;
        };
        let mut from = self.to_pixels.apply(*last);
        for point in points {
            let to = self.to_pixels.apply(*point);
            out.line(from, to);
            from = to;
        }
    }
}

/// The part of a stroke along one line.
#[derive(Debug, Clone, Copy)]
struct Piece {
    start: Vec2,
    end: Vec2,
    direction: Vec2,
    length: f64,
    start_left: Vec2,
    start_right: Vec2,
    end_left: Vec2,
    end_right: Vec2,
}

impl Piece {
    fn new(start: Vec2, end: Vec2, half: f64) -> Self {
        let length = (end - start).length();
        let direction = if length > 0.0 {
            (end - start) * length.recip()
        } else {
            Vec2::new(1.0, 0.0)
        };
        let offset = direction.turned() * half;
        Self {
            start,
            end,
            direction,
            length,
            start_left: start + offset,
            start_right: start - offset,
            end_left: end + offset,
            end_right: end - offset,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::{IntRect, Matrix, Point, Rect};
    use rupdf_display::FillRule;

    use super::*;
    use crate::coverage::tests::pixels;
    use crate::raster::AntiAliasing;

    const SETTINGS: StrokeSettings = StrokeSettings {
        min_width: 0.0,
        tolerance: 0.05,
    };

    fn draw(path: &Path, style: &StrokeStyle, matrix: Matrix, window: IntRect) -> Vec<u8> {
        let mut out = Rasterizer::new(window, AntiAliasing::Full, 0.05, usize::MAX);
        stroke_path(&mut out, path, style, &Affine::from(matrix), SETTINGS);
        pixels(&out.finish(FillRule::NonZero).expect("small path"), window)
    }

    /// Covered area in pixels.
    fn area(path: &Path, style: &StrokeStyle) -> f64 {
        let sum: u64 = draw(
            path,
            style,
            Matrix::IDENTITY,
            IntRect::new(-50, -50, 150, 150),
        )
        .into_iter()
        .map(u64::from)
        .sum();
        sum as f64 / 255.0
    }

    fn polyline(points: &[(f32, f32)]) -> Path {
        let mut path = Path::new();
        for (x, y) in points {
            path.line_to(Point::new(*x, *y));
        }
        path
    }

    fn capped(width: f32, cap: LineCap) -> StrokeStyle {
        StrokeStyle {
            width,
            start_cap: cap,
            dash_cap: cap,
            end_cap: cap,
            ..StrokeStyle::default()
        }
    }

    #[test]
    fn a_line_covers_its_width() {
        let path = polyline(&[(1.0, 1.0), (4.0, 1.0)]);
        assert_eq!(
            draw(
                &path,
                &capped(1.0, LineCap::Butt),
                Matrix::IDENTITY,
                IntRect::new(0, 0, 5, 2)
            ),
            [0, 128, 128, 128, 0, 0, 128, 128, 128, 0]
        );
    }

    #[test]
    fn caps_add_their_area() {
        let path = polyline(&[(20.0, 50.0), (60.0, 50.0)]);
        for (cap, extra) in [
            (LineCap::Butt, 0.0),
            (LineCap::Round, PI * 25.0),
            (LineCap::Square, 100.0),
            (LineCap::Triangle, 50.0),
        ] {
            let got = area(&path, &capped(10.0, cap));
            assert!((got - 400.0 - extra).abs() < 1.5, "{cap:?}: {got}");
        }
    }

    #[test]
    fn joins_add_their_area() {
        // A right angle: the square corner is 5 by 5, the bevel half of it.
        let path = polyline(&[(20.0, 60.0), (60.0, 60.0), (60.0, 20.0)]);
        let base = 2.0 * 400.0 - 25.0;
        for (join, extra) in [
            (LineJoin::Miter, 25.0),
            (LineJoin::Bevel, 12.5),
            (LineJoin::Round, PI * 25.0 / 4.0),
            (LineJoin::MiterClip, 25.0),
        ] {
            let style = StrokeStyle {
                width: 10.0,
                join,
                ..StrokeStyle::default()
            };
            let got = area(&path, &style);
            assert!((got - base - extra).abs() < 1.5, "{join:?}: {got}");
        }
        let cut = StrokeStyle {
            width: 10.0,
            join: LineJoin::Miter,
            miter_limit: 1.2,
            ..StrokeStyle::default()
        };
        assert!((area(&path, &cut) - base - 12.5).abs() < 1.5);
        let clipped = StrokeStyle {
            join: LineJoin::MiterClip,
            ..cut
        };
        let got = area(&path, &clipped) - base;
        assert!(got > 13.0 && got < 24.5, "{got}");
    }

    #[test]
    fn a_closed_square_has_four_joins() {
        let mut path = Path::new();
        path.rect(Rect::new(10.0, 10.0, 50.0, 50.0));
        let style = StrokeStyle {
            width: 4.0,
            ..StrokeStyle::default()
        };
        assert!((area(&path, &style) - (44.0 * 44.0 - 36.0 * 36.0)).abs() < 0.5);
    }

    #[test]
    fn points_draw_their_caps_only() {
        let mut path = Path::new();
        path.move_to(Point::new(30.0, 30.0))
            .line_to(Point::new(30.0, 30.0));
        assert!((area(&path, &capped(10.0, LineCap::Round)) - PI * 25.0).abs() < 1.5);
        assert!((area(&path, &capped(10.0, LineCap::Square)) - 100.0).abs() < 0.5);
        assert!(area(&path, &capped(10.0, LineCap::Butt)).abs() < 1e-9);
        let mut only_move = Path::new();
        only_move.move_to(Point::new(30.0, 30.0));
        assert!(area(&only_move, &capped(10.0, LineCap::Round)).abs() < 1e-9);
    }

    #[test]
    fn dashes_start_at_the_phase() {
        let path = polyline(&[(0.0, 0.5), (8.0, 0.5)]);
        let style = StrokeStyle {
            dashes: Arc::new([2.0, 1.0]),
            dash_phase: 1.0,
            ..StrokeStyle::default()
        };
        assert_eq!(
            draw(&path, &style, Matrix::IDENTITY, IntRect::new(0, 0, 8, 1)),
            [255, 0, 255, 255, 0, 255, 255, 0]
        );
        let dots = StrokeStyle {
            dashes: Arc::new([0.0, 4.0]),
            ..capped(1.0, LineCap::Square)
        };
        assert_eq!(
            draw(
                &polyline(&[(0.5, 0.5), (7.5, 0.5)]),
                &dots,
                Matrix::IDENTITY,
                IntRect::new(0, 0, 8, 1)
            ),
            [255, 0, 0, 0, 255, 0, 0, 0]
        );
    }

    #[test]
    fn dashes_join_across_the_start_of_a_closed_path() {
        let mut path = Path::new();
        path.rect(Rect::new(10.0, 10.0, 50.0, 50.0));
        let style = StrokeStyle {
            width: 2.0,
            dashes: Arc::new([10.0, 20.0]),
            dash_phase: 5.0,
            ..StrokeStyle::default()
        };
        // Half a dash and five whole ones fit on the outline of 160 units.
        assert!((area(&path, &style) - 2.0 * 55.0).abs() < 2.5);
    }

    #[test]
    fn hairlines_are_one_pixel_and_scales_can_differ() {
        let path = polyline(&[(0.0, 0.5), (4.0, 0.5)]);
        let hairline = capped(0.0, LineCap::Butt);
        assert_eq!(
            draw(&path, &hairline, Matrix::IDENTITY, IntRect::new(0, 0, 4, 1)),
            [255; 4]
        );
        // Tripling y makes a horizontal line three times as thick.
        assert_eq!(
            draw(
                &path,
                &capped(1.0, LineCap::Butt),
                Matrix::scale(1.0, 3.0),
                IntRect::new(0, 0, 1, 4)
            ),
            [255, 255, 255, 0]
        );
    }

    #[test]
    fn adjusted_lines_fill_whole_pixels() {
        let style = StrokeStyle {
            width: 1.2,
            adjust: true,
            ..StrokeStyle::default()
        };
        let path = polyline(&[(0.0, 1.2), (3.0, 1.2)]);
        assert_eq!(
            draw(&path, &style, Matrix::IDENTITY, IntRect::new(0, 0, 3, 3)),
            [0, 0, 0, 255, 255, 255, 0, 0, 0]
        );
    }

    #[test]
    fn broken_input_is_ignored() {
        let style = StrokeStyle {
            width: f32::NAN,
            dashes: Arc::new([f32::NAN, 1.0]),
            dash_phase: f32::INFINITY,
            miter_limit: f32::NAN,
            ..StrokeStyle::default()
        };
        let path = polyline(&[
            (0.0, 0.0),
            (f32::INFINITY, 1.0),
            (2.0, f32::NAN),
            (5.0, 5.0),
        ]);
        let window = IntRect::new(0, 0, 8, 8);
        assert_eq!(
            draw(&path, &style, Matrix::scale(0.0, 1.0), window).len(),
            64
        );
        assert_eq!(draw(&path, &style, Matrix::IDENTITY, window).len(), 64);
    }
}
