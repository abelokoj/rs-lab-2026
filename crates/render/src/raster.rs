//! Turns outlines into coverage masks.
//!
//! Each edge is cut at pixel borders. Every piece adds two whole numbers to its pixel: the height
//! it covers, which also counts for all pixels to its right, and the area right of it inside the
//! pixel. Sums of whole numbers do not depend on order or on where the window starts, so tiles
//! meet exactly.

use rupdf_core::{IntRect, Path, PathSegment};
use rupdf_display::{DeviceError, FillRule};

use crate::coverage::{Coverage, CoverageBuilder};
use crate::geom::{Affine, Vec2, curve_steps, flatten_curve};

/// Steps per pixel to which edges are rounded where they cross pixel borders.
const UNIT: i32 = 1024;
/// Twice the area of a pixel, in square steps.
const FULL: i64 = 2 * (UNIT as i64) * (UNIT as i64);
/// Coordinates are clamped to this distance from the origin.
const FAR: f64 = (1 << 30) as f64;
/// Cells collected before equal ones are merged.
const MERGE_AT: usize = 1 << 20;

/// How partly covered pixels are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AntiAliasing {
    /// By the exact share of the pixel that is covered.
    #[default]
    Full,
    /// Like `Full`, rounded to this many bits, from 1 to 8.
    Bits(u8),
    /// Pixels are painted when at least half of their area is covered.
    Off,
    /// Pixels are painted when their center is inside the shape.
    CenterOfPixel,
    /// Pixels are painted when the shape touches any part of them.
    AnyPartOfPixel,
}

/// What an edge adds to one pixel.
#[derive(Debug, Clone, Copy)]
struct Cell {
    /// Row within the window times two, plus one if the pixel must be painted.
    key: u32,
    x: i32,
    cover: i32,
    area: i32,
}

impl Cell {
    const fn row(&self) -> u32 {
        self.key >> 1
    }
}

/// Collects the edges of one shape.
#[derive(Debug)]
pub(crate) struct Rasterizer {
    window: IntRect,
    mode: AntiAliasing,
    tolerance: f64,
    cells: Vec<Cell>,
    merge_at: usize,
    max_cells: usize,
    overflowed: bool,
}

impl Rasterizer {
    /// Creates a rasterizer for the pixels in `window`, using at most about `limit` bytes.
    pub(crate) fn new(window: IntRect, mode: AntiAliasing, tolerance: f64, limit: usize) -> Self {
        Self {
            window,
            mode,
            tolerance,
            cells: Vec::new(),
            merge_at: MERGE_AT,
            max_cells: (limit / size_of::<Cell>()).max(MERGE_AT),
            overflowed: false,
        }
    }

    /// Adds every subpath of `path`, closing open ones.
    pub(crate) fn path(&mut self, path: &Path, matrix: &Affine) {
        let mut start = Vec2::default();
        let mut current: Option<Vec2> = None;
        for segment in path.segments() {
            match *segment {
                PathSegment::MoveTo(point) => {
                    if let Some(from) = current {
                        self.line(from, start);
                    }
                    start = matrix.apply_point(point);
                    current = Some(start);
                }
                PathSegment::LineTo(point) => {
                    let end = matrix.apply_point(point);
                    match current {
                        Some(from) => self.line(from, end),
                        None => start = end,
                    }
                    current = Some(end);
                }
                PathSegment::CurveTo(control1, control2, end) => {
                    let [control1, control2, end] =
                        [control1, control2, end].map(|p| matrix.apply_point(p));
                    let from = current.unwrap_or_else(|| {
                        start = control1;
                        control1
                    });
                    self.curve(&[from, control1, control2, end]);
                    current = Some(end);
                }
                PathSegment::Close => {
                    if let Some(from) = current {
                        self.line(from, start);
                        current = Some(start);
                    }
                }
            }
        }
        if let Some(from) = current {
            self.line(from, start);
        }
    }

    /// Adds a closed polygon.
    pub(crate) fn polygon(&mut self, points: &[Vec2]) {
        let Some(&last) = points.last() else {
            return;
        };
        let mut from = last;
        for &to in points {
            self.line(from, to);
            from = to;
        }
    }

    fn curve(&mut self, p: &[Vec2; 4]) {
        // A curve outside the window adds only its height, which its chord has too.
        let all = |outside: &dyn Fn(&Vec2) -> bool| p.iter().all(outside);
        let (x0, y0) = (f64::from(self.window.x0), f64::from(self.window.y0));
        let (x1, y1) = (f64::from(self.window.x1), f64::from(self.window.y1));
        if all(&|p| p.x < x0) || all(&|p| p.x > x1) || all(&|p| p.y < y0) || all(&|p| p.y > y1) {
            self.line(p[0], p[3]);
            return;
        }
        let mut from = p[0];
        flatten_curve(p, curve_steps(p, self.tolerance), |to| {
            self.line(from, to);
            from = to;
        });
    }

    /// Adds one edge.
    pub(crate) fn line(&mut self, from: Vec2, to: Vec2) {
        let (from, to) = (sane(from), sane(to));
        // Shared edges of neighboring shapes must give the same numbers in either direction.
        let (top, bottom, sign) = if (from.y, from.x) <= (to.y, to.x) {
            (from, to, 1)
        } else {
            (to, from, -1)
        };
        if top.y == bottom.y {
            if self.mode == AntiAliasing::AnyPartOfPixel {
                self.touch_row(top, bottom);
            }
            return;
        }
        let (first, end) = (f64::from(self.window.y0), f64::from(self.window.y1));
        if bottom.y <= first
            || top.y >= end
            || top.x.min(bottom.x) >= f64::from(self.window.x1)
            || self.overflowed
        {
            return;
        }
        let slope = (bottom.x - top.x) / (bottom.y - top.y);
        let (low, high) = (top.x.min(bottom.x), top.x.max(bottom.x));
        // Each crossing is computed from the ends of the edge, never from the previous crossing.
        let x_at = |y: f64| {
            if y <= top.y {
                top.x
            } else if y >= bottom.y {
                bottom.x
            } else {
                (top.x + (y - top.y) * slope).clamp(low, high)
            }
        };
        if self.mode == AntiAliasing::CenterOfPixel {
            let rows = (top.y - 0.5).ceil().max(first)..(bottom.y - 0.5).ceil().min(end);
            for row in rows.start as i32..rows.end as i32 {
                let left = (x_at(f64::from(row) + 0.5) - 0.5).ceil();
                let x = left.max(f64::from(self.window.x0 - 1));
                if x < f64::from(self.window.x1) {
                    self.add(row, x as i32, sign * UNIT, sign * 2 * UNIT * UNIT, false);
                }
            }
            return;
        }
        let rows = top.y.floor().max(first) as i32..bottom.y.ceil().min(end) as i32;
        for row in rows {
            let base = f64::from(row);
            let (y0, y1) = (top.y.max(base), bottom.y.min(base + 1.0));
            let upper = Vec2::new(x_at(y0), y0 - base);
            let lower = Vec2::new(x_at(y1), y1 - base);
            self.piece(row, upper, lower, sign);
        }
    }

    /// Adds the part of an edge inside one row. `y` runs from 0 to 1 there.
    fn piece(&mut self, row: i32, upper: Vec2, lower: Vec2, sign: i32) {
        let (left, right, sign) = if upper.x <= lower.x {
            (upper, lower, sign)
        } else {
            (lower, upper, -sign)
        };
        let (start, end) = (f64::from(self.window.x0), f64::from(self.window.x1));
        let y_at = |x: f64| {
            if x >= right.x {
                steps(right.y)
            } else {
                steps(left.y + (x - left.x) * (right.y - left.y) / (right.x - left.x))
            }
        };
        let mut x = left.x;
        let mut y = steps(left.y);
        if x < start {
            let next = right.x.min(start);
            let next_y = y_at(next);
            self.add(row, self.window.x0 - 1, sign * (next_y - y), 0, false);
            if right.x <= start {
                return;
            }
            (x, y) = (next, next_y);
        }
        while x < end {
            let column = x.floor();
            let next = right.x.min(column + 1.0);
            let next_y = y_at(next);
            let (from, to) = (steps(x - column), steps(next - column));
            let cover = sign * (next_y - y);
            // A piece along the left border of a pixel does not enter it.
            let touches = from > 0 || to > 0;
            self.add(
                row,
                column as i32,
                cover,
                cover * (2 * UNIT - from - to),
                touches,
            );
            if next >= right.x {
                return;
            }
            (x, y) = (next, next_y);
        }
    }

    /// Marks the pixels that a horizontal line enters.
    fn touch_row(&mut self, left: Vec2, right: Vec2) {
        let row = left.y.floor();
        let inside = row >= f64::from(self.window.y0) && row < f64::from(self.window.y1);
        if !inside || row == left.y {
            return;
        }
        let from = left.x.floor().max(f64::from(self.window.x0)) as i32;
        let to = right.x.ceil().min(f64::from(self.window.x1)) as i32;
        for x in from..to {
            self.add(row as i32, x, 0, 0, true);
        }
    }

    fn add(&mut self, row: i32, x: i32, cover: i32, area: i32, touches: bool) {
        let touches = touches && self.mode == AntiAliasing::AnyPartOfPixel;
        if (cover == 0 && !touches) || self.overflowed {
            return;
        }
        let key = (row.abs_diff(self.window.y0) << 1) | u32::from(touches);
        let cell = Cell {
            key,
            x,
            cover,
            area,
        };
        if self.cells.last_mut().is_some_and(|last| last.merge(&cell)) {
            return;
        }
        self.cells.push(cell);
        if self.cells.len() >= self.merge_at {
            self.merge();
        }
    }

    /// Sorts the cells and joins those of the same pixel.
    fn merge(&mut self) {
        self.cells.sort_unstable_by_key(|cell| (cell.row(), cell.x));
        self.cells.dedup_by(|next, kept| kept.merge(next));
        self.merge_at = self.cells.len().saturating_mul(2).max(MERGE_AT);
        self.overflowed = self.cells.len() > self.max_cells;
    }

    /// Returns the pixels inside the edges added so far.
    pub(crate) fn finish(mut self, rule: FillRule) -> Result<Coverage, DeviceError> {
        self.merge();
        if self.overflowed {
            return Err(DeviceError::LimitExceeded("path complexity"));
        }
        let Some(first) = self.cells.first().map(Cell::row) else {
            return Ok(Coverage::default());
        };
        let shade = Shade {
            rule,
            mode: self.mode,
        };
        // Rows fit `i32` because the window does.
        let mut builder = CoverageBuilder::new(self.window.y0 + first as i32);
        let mut previous = first;
        for row in self.cells.chunk_by(|a, b| a.row() == b.row()) {
            for _ in previous..row[0].row() {
                builder.end_row();
            }
            previous = row[0].row();
            let mut height = 0_i64;
            let mut x = self.window.x0;
            // Cells of one pixel can still be separate when their sums do not fit 32 bits.
            for pixel in row.chunk_by(|a, b| a.x == b.x) {
                let column = pixel[0].x;
                if column >= x {
                    builder.uniform(x, column, shade.value(height * i64::from(2 * UNIT)));
                    let area: i64 = pixel.iter().map(|cell| i64::from(cell.area)).sum();
                    let value = if pixel.iter().any(|cell| cell.key & 1 == 1) {
                        255
                    } else {
                        shade.value(height * i64::from(2 * UNIT) + area)
                    };
                    builder.value(column, value);
                    x = column + 1;
                }
                height += pixel.iter().map(|cell| i64::from(cell.cover)).sum::<i64>();
            }
            let rest = shade.value(height * i64::from(2 * UNIT));
            builder.uniform(x, self.window.x1, rest);
        }
        builder.end_row();
        Ok(builder.finish())
    }
}

impl Cell {
    /// Adds `other` if it belongs to the same pixel and the sums fit.
    fn merge(&mut self, other: &Self) -> bool {
        if self.x != other.x || self.row() != other.row() {
            return false;
        }
        let (Some(cover), Some(area)) = (
            self.cover.checked_add(other.cover),
            self.area.checked_add(other.area),
        ) else {
            return false;
        };
        self.cover = cover;
        self.area = area;
        self.key |= other.key;
        true
    }
}

/// Turns signed area into coverage.
struct Shade {
    rule: FillRule,
    mode: AntiAliasing,
}

impl Shade {
    fn value(&self, area: i64) -> u8 {
        let inside = match self.rule {
            FillRule::NonZero => area.abs().min(FULL),
            FillRule::EvenOdd => {
                let rest = area.abs() % (2 * FULL);
                rest.min(2 * FULL - rest)
            }
        };
        let level = |levels: i64| (inside * levels + FULL / 2) / FULL;
        let painted = match self.mode {
            AntiAliasing::Full => return level(255) as u8,
            AntiAliasing::Bits(bits) => {
                let levels = (1 << bits.clamp(1, 8)) - 1;
                return (level(levels) * 255 / levels) as u8;
            }
            AntiAliasing::Off | AntiAliasing::CenterOfPixel => inside * 2 >= FULL,
            AntiAliasing::AnyPartOfPixel => inside > 0,
        };
        if painted { 255 } else { 0 }
    }
}

/// Rounds a position inside a pixel, from 0 to 1.
fn steps(position: f64) -> i32 {
    (position * f64::from(UNIT)).round() as i32
}

/// Replaces NaN and pulls in far points, so that later sums and casts are exact.
fn sane(point: Vec2) -> Vec2 {
    let fix = |v: f64| {
        if v.is_nan() { 0.0 } else { v.clamp(-FAR, FAR) }
    };
    Vec2::new(fix(point.x), fix(point.y))
}

#[cfg(test)]
mod tests {
    use rupdf_core::{Matrix, Point, Rect};

    use super::*;
    use crate::coverage::tests::pixels;

    fn draw(path: &Path, window: IntRect, mode: AntiAliasing, rule: FillRule) -> Vec<u8> {
        let mut rasterizer = Rasterizer::new(window, mode, 0.05, usize::MAX);
        rasterizer.path(path, &Affine::IDENTITY);
        pixels(&rasterizer.finish(rule).expect("small path"), window)
    }

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Path {
        let mut path = Path::new();
        path.rect(Rect::new(x0, y0, x1, y1));
        path
    }

    fn blob() -> Path {
        let p = Point::new;
        let mut path = Path::new();
        path.move_to(p(3.3, 1.1))
            .curve_to(p(20.0, -4.0), p(25.0, 30.0), p(12.7, 17.2))
            .line_to(p(-5.0, 9.5))
            .curve_to(p(0.0, 30.0), p(18.0, 2.0), p(8.0, 25.0))
            .close();
        path
    }

    const FULL_AA: AntiAliasing = AntiAliasing::Full;

    #[test]
    fn coverage_is_the_exact_area() {
        let window = IntRect::new(0, 0, 4, 3);
        assert_eq!(
            draw(
                &rect(0.5, 0.5, 3.25, 2.0),
                window,
                FULL_AA,
                FillRule::NonZero
            ),
            [64, 128, 128, 32, 128, 255, 255, 64, 0, 0, 0, 0]
        );
        let mut triangle = Path::new();
        triangle
            .move_to(Point::new(0.0, 0.0))
            .line_to(Point::new(2.0, 2.0))
            .line_to(Point::new(0.0, 2.0));
        assert_eq!(
            draw(
                &triangle,
                IntRect::new(0, 0, 2, 2),
                FULL_AA,
                FillRule::NonZero
            ),
            [128, 0, 255, 128]
        );
    }

    #[test]
    fn rules_differ_where_shapes_overlap() {
        let mut path = rect(0.0, 0.0, 3.0, 1.0);
        path.append(&rect(1.0, 0.0, 2.0, 1.0));
        let window = IntRect::new(0, 0, 3, 1);
        assert_eq!(draw(&path, window, FULL_AA, FillRule::NonZero), [255; 3]);
        assert_eq!(
            draw(&path, window, FULL_AA, FillRule::EvenOdd),
            [255, 0, 255]
        );
    }

    #[test]
    fn modes_choose_pixels() {
        let path = rect(0.6, 0.0, 2.3, 1.0);
        let window = IntRect::new(0, 0, 4, 1);
        let run = |mode| draw(&path, window, mode, FillRule::NonZero);
        assert_eq!(run(AntiAliasing::Off), [0, 255, 0, 0]);
        assert_eq!(run(AntiAliasing::CenterOfPixel), [0, 255, 0, 0]);
        assert_eq!(run(AntiAliasing::AnyPartOfPixel), [255, 255, 255, 0]);
        assert_eq!(run(AntiAliasing::Bits(1)), [0, 255, 0, 0]);
        let aligned = rect(1.0, 0.0, 3.0, 1.0);
        assert_eq!(
            draw(
                &aligned,
                window,
                AntiAliasing::AnyPartOfPixel,
                FillRule::NonZero
            ),
            [0, 255, 255, 0]
        );
    }

    #[test]
    fn every_window_gives_the_same_pixels() {
        let whole = IntRect::new(-8, -6, 28, 34);
        for mode in [
            AntiAliasing::Full,
            AntiAliasing::CenterOfPixel,
            AntiAliasing::AnyPartOfPixel,
        ] {
            for rule in [FillRule::NonZero, FillRule::EvenOdd] {
                let expected = draw(&blob(), whole, mode, rule);
                for y in (whole.y0..whole.y1).step_by(7) {
                    for x in (whole.x0..whole.x1).step_by(5) {
                        let part = IntRect::new(x, y, x + 5, y + 7).intersect(whole);
                        let got = draw(&blob(), part, mode, rule);
                        for (i, value) in got.iter().enumerate() {
                            let (px, py) = (i % part.width() as usize, i / part.width() as usize);
                            let index = (y.abs_diff(whole.y0) as usize + py)
                                * whole.width() as usize
                                + x.abs_diff(whole.x0) as usize
                                + px;
                            assert_eq!(*value, expected[index], "{mode:?} {rule:?} {part:?} {i}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn huge_and_broken_coordinates_do_not_overflow() {
        let mut path = rect(-1e30, -1e30, 1e30, 1e30);
        path.move_to(Point::new(f32::NAN, f32::INFINITY))
            .line_to(Point::new(f32::NEG_INFINITY, 3.0));
        let window = IntRect::new(0, 0, 2, 2);
        let mut rasterizer = Rasterizer::new(window, FULL_AA, 0.05, 1024);
        rasterizer.path(&path, &Affine::from(Matrix::scale(1e8, -1e8)));
        let coverage = rasterizer.finish(FillRule::NonZero).expect("few cells");
        assert_eq!(pixels(&coverage, window), [255; 4]);
    }
}
