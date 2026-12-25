//! Numbers, path data, and arcs, as SVG and XPS write them.

use rupdf_core::{Path, PathSegment, Point, Rect};
use rupdf_display::FillRule;

/// Control-point distance that makes a cubic curve look like a quarter of a circle.
const QUARTER: f32 = 0.552_284_8;

/// Reads numbers and commands from an attribute value.
#[derive(Debug, Clone)]
pub(super) struct Scanner<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> Scanner<'a> {
    pub(super) const fn new(text: &'a str) -> Self {
        Self { text, position: 0 }
    }

    /// The part not read yet.
    pub(super) fn rest(&self) -> &'a str {
        self.text.get(self.position..).unwrap_or_default()
    }

    pub(super) fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.position).copied()
    }

    /// Moves past one ASCII character.
    pub(super) const fn skip_byte(&mut self) {
        self.position += 1;
    }

    fn skip_while(&mut self, accept: impl Fn(u8) -> bool) -> usize {
        let start = self.position;
        while self.peek().is_some_and(&accept) {
            self.position += 1;
        }
        self.position - start
    }

    pub(super) fn skip_space(&mut self) {
        self.skip_while(|byte| byte.is_ascii_whitespace());
    }

    /// Moves past white space with at most one comma in it.
    pub(super) fn skip_separator(&mut self) {
        self.skip_space();
        if self.peek() == Some(b',') {
            self.position += 1;
            self.skip_space();
        }
    }

    /// Reads a number, which may directly follow the one before it, as in `1.5.5-3`.
    pub(super) fn number(&mut self) -> Option<f32> {
        self.skip_separator();
        let start = self.position;
        if matches!(self.peek(), Some(b'+' | b'-')) {
            self.position += 1;
        }
        let mut digits = self.skip_while(|byte| byte.is_ascii_digit());
        if self.peek() == Some(b'.') {
            self.position += 1;
            digits += self.skip_while(|byte| byte.is_ascii_digit());
        }
        if digits == 0 {
            self.position = start;
            return None;
        }
        // `1em` is a number with a unit, not one with an exponent.
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let mantissa_end = self.position;
            self.position += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            if self.skip_while(|byte| byte.is_ascii_digit()) == 0 {
                self.position = mantissa_end;
            }
        }
        let number: f32 = self.text.get(start..self.position)?.parse().ok()?;
        number.is_finite().then_some(number)
    }

    fn point(&mut self) -> Option<Point> {
        Some(Point::new(self.number()?, self.number()?))
    }

    /// Reads a flag, which needs no separator after it.
    fn flag(&mut self) -> Option<bool> {
        self.skip_separator();
        let flag = match self.peek()? {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.position += 1;
        Some(flag)
    }
}

/// Reads numbers up to the first thing that is not one.
pub(super) fn numbers(text: &str) -> Vec<f32> {
    let mut scanner = Scanner::new(text);
    std::iter::from_fn(|| scanner.number()).collect()
}

/// Reads pairs of numbers up to the first thing that is not one.
pub(super) fn points(text: &str) -> Vec<Point> {
    let mut scanner = Scanner::new(text);
    std::iter::from_fn(|| scanner.point()).collect()
}

/// A path from path data.
#[derive(Debug, Clone, Default)]
pub(super) struct PathData {
    pub(super) path: Path,
    /// The fill rule that XPS writes in front of the first command.
    pub(super) rule: Option<FillRule>,
    /// Whether something in the text was not understood; the path then ends before it.
    pub(super) is_damaged: bool,
}

/// Reads the path data of SVG and the abbreviated geometry of XPS, which are almost the same.
pub(super) fn parse_path(text: &str) -> PathData {
    let mut scanner = Scanner::new(text);
    let mut data = PathData::default();
    scanner.skip_space();
    if scanner.peek() == Some(b'F') {
        scanner.skip_byte();
        match scanner.flag() {
            Some(is_nonzero) => {
                data.rule = Some(if is_nonzero {
                    FillRule::NonZero
                } else {
                    FillRule::EvenOdd
                });
            }
            None => data.is_damaged = true,
        }
    }
    let mut pen = Pen {
        path: &mut data.path,
        at: Point::default(),
        start: Point::default(),
        reflect: Reflect::Nothing,
    };
    let mut command = None;
    loop {
        scanner.skip_separator();
        let Some(next) = scanner.peek() else {
            break;
        };
        if next.is_ascii_alphabetic() {
            scanner.skip_byte();
            command = Some(next);
        } else {
            // Numbers without a command repeat the last one; after a move they draw lines.
            command = match command {
                Some(b'M') => Some(b'L'),
                Some(b'm') => Some(b'l'),
                Some(b'Z' | b'z') => None,
                other => other,
            };
        }
        let drawn = command.and_then(|command| pen.draw(command, &mut scanner));
        if drawn.is_none() {
            data.is_damaged = true;
            break;
        }
    }
    data
}

/// The control point that a smooth curve continues from.
#[derive(Debug, Clone, Copy)]
enum Reflect {
    Nothing,
    Cubic(Point),
    Quadratic(Point),
}

struct Pen<'a> {
    path: &'a mut Path,
    at: Point,
    start: Point,
    reflect: Reflect,
}

impl Pen<'_> {
    /// Draws one command, or returns `None` if its arguments are missing or it is unknown.
    fn draw(&mut self, command: u8, scanner: &mut Scanner<'_>) -> Option<()> {
        let origin = if command.is_ascii_lowercase() {
            self.at
        } else {
            Point::default()
        };
        let offset = |point: Point| Point::new(point.x + origin.x, point.y + origin.y);
        let command = command.to_ascii_uppercase();
        if self.path.is_empty() && command != b'M' {
            return None;
        }
        let mirrored =
            |control: Point, at: Point| Point::new(2.0 * at.x - control.x, 2.0 * at.y - control.y);
        let mut reflect = Reflect::Nothing;
        match command {
            b'M' => {
                let point = offset(scanner.point()?);
                self.path.move_to(point);
                self.start = point;
                self.at = point;
            }
            b'L' => self.line(offset(scanner.point()?)),
            b'H' => {
                let x = scanner.number()? + origin.x;
                self.line(Point::new(x, self.at.y));
            }
            b'V' => {
                let y = scanner.number()? + origin.y;
                self.line(Point::new(self.at.x, y));
            }
            b'C' | b'S' => {
                let first = if command == b'C' {
                    offset(scanner.point()?)
                } else {
                    match self.reflect {
                        Reflect::Cubic(control) => mirrored(control, self.at),
                        _ => self.at,
                    }
                };
                let second = offset(scanner.point()?);
                let end = offset(scanner.point()?);
                self.path.curve_to(first, second, end);
                self.at = end;
                reflect = Reflect::Cubic(second);
            }
            b'Q' | b'T' => {
                let control = if command == b'Q' {
                    offset(scanner.point()?)
                } else {
                    match self.reflect {
                        Reflect::Quadratic(control) => mirrored(control, self.at),
                        _ => self.at,
                    }
                };
                let end = offset(scanner.point()?);
                self.path.quad_to(control, end);
                self.at = end;
                reflect = Reflect::Quadratic(control);
            }
            b'A' => {
                let arc = Arc {
                    radii: scanner.point()?,
                    rotation: scanner.number()?,
                    is_large: scanner.flag()?,
                    is_clockwise: scanner.flag()?,
                    end: offset(scanner.point()?),
                };
                arc.draw(self.path);
                self.at = arc.end;
            }
            b'Z' => {
                self.path.close();
                self.at = self.start;
            }
            _ => return None,
        }
        self.reflect = reflect;
        Some(())
    }

    fn line(&mut self, end: Point) {
        self.path.line_to(end);
        self.at = end;
    }
}

/// Part of an ellipse from the current point to `end`, where y points down.
#[derive(Debug, Clone, Copy)]
pub(super) struct Arc {
    pub(super) radii: Point,
    /// Angle of the first axis in degrees.
    pub(super) rotation: f32,
    /// Whether to take the longer way around.
    pub(super) is_large: bool,
    pub(super) is_clockwise: bool,
    pub(super) end: Point,
}

impl Arc {
    /// Adds the arc to a path, following appendix F.6 of SVG 1.1.
    pub(super) fn draw(self, path: &mut Path) {
        let start = path.current_point().unwrap_or(self.end);
        if start == self.end {
            return;
        }
        let (mut rx, mut ry) = (f64::from(self.radii.x).abs(), f64::from(self.radii.y).abs());
        if rx == 0.0 || ry == 0.0 {
            path.line_to(self.end);
            return;
        }
        let (x0, y0) = (f64::from(start.x), f64::from(start.y));
        let (x1, y1) = (f64::from(self.end.x), f64::from(self.end.y));
        let (sin, cos) = f64::from(self.rotation).to_radians().sin_cos();
        // The start, seen from the middle of the chord, in the axes of the ellipse.
        let (dx, dy) = ((x0 - x1) / 2.0, (y0 - y1) / 2.0);
        let (px, py) = (cos * dx + sin * dy, cos * dy - sin * dx);
        let excess = (px / rx).powi(2) + (py / ry).powi(2);
        if excess > 1.0 {
            rx *= excess.sqrt();
            ry *= excess.sqrt();
        }
        let across = (rx * py).powi(2) + (ry * px).powi(2);
        let mut factor = (((rx * ry).powi(2) - across).max(0.0) / across).sqrt();
        if self.is_large == self.is_clockwise {
            factor = -factor;
        }
        let (cx, cy) = (factor * rx * py / ry, -factor * ry * px / rx);
        let from = ((py - cy) / ry).atan2((px - cx) / rx);
        let to = ((-py - cy) / ry).atan2((-px - cx) / rx);
        let turn = std::f64::consts::TAU;
        let mut sweep = to - from;
        if self.is_clockwise && sweep < 0.0 {
            sweep += turn;
        } else if !self.is_clockwise && sweep > 0.0 {
            sweep -= turn;
        }
        if !sweep.is_finite() {
            path.line_to(self.end);
            return;
        }
        let place = |x: f64, y: f64| {
            let (x, y) = (cx + rx * x, cy + ry * y);
            Point::new(
                (cos * x - sin * y + f64::midpoint(x0, x1)) as f32,
                (sin * x + cos * y + f64::midpoint(y0, y1)) as f32,
            )
        };
        // The sweep is at most one turn, so there are one to four pieces.
        let pieces = (sweep.abs() / std::f64::consts::FRAC_PI_2 - 1e-6)
            .ceil()
            .max(1.0);
        let step = sweep / pieces;
        let reach = 4.0 / 3.0 * (step / 4.0).tan();
        for piece in 0..pieces as u32 {
            let (sin0, cos0) = (from + step * f64::from(piece)).sin_cos();
            let (sin1, cos1) = (from + step * f64::from(piece + 1)).sin_cos();
            let is_last = piece + 1 == pieces as u32;
            path.curve_to(
                place(cos0 - reach * sin0, sin0 + reach * cos0),
                place(cos1 + reach * sin1, sin1 - reach * cos1),
                if is_last { self.end } else { place(cos1, sin1) },
            );
        }
    }
}

/// Returns an ellipse that starts at its right end and runs clockwise.
pub(super) fn ellipse(center: Point, rx: f32, ry: f32) -> Path {
    let place = |x: f32, y: f32| Point::new(center.x + x * rx, center.y + y * ry);
    let mut path = Path::new();
    path.move_to(place(1.0, 0.0))
        .curve_to(place(1.0, QUARTER), place(QUARTER, 1.0), place(0.0, 1.0))
        .curve_to(place(-QUARTER, 1.0), place(-1.0, QUARTER), place(-1.0, 0.0))
        .curve_to(
            place(-1.0, -QUARTER),
            place(-QUARTER, -1.0),
            place(0.0, -1.0),
        )
        .curve_to(place(QUARTER, -1.0), place(1.0, -QUARTER), place(1.0, 0.0))
        .close();
    path
}

/// Returns a rectangle with elliptical corners, which shrink if they do not fit.
pub(super) fn rounded_rect(area: Rect, rx: f32, ry: f32) -> Path {
    let (rx, ry) = (rx.min(area.width() / 2.0), ry.min(area.height() / 2.0));
    let mut path = Path::new();
    if rx <= 0.0 || ry <= 0.0 {
        path.rect(area);
        return path;
    }
    let Rect { x0, y0, x1, y1 } = area;
    let (kx, ky) = (rx * (1.0 - QUARTER), ry * (1.0 - QUARTER));
    let point = Point::new;
    path.move_to(point(x0 + rx, y0))
        .line_to(point(x1 - rx, y0))
        .curve_to(point(x1 - kx, y0), point(x1, y0 + ky), point(x1, y0 + ry))
        .line_to(point(x1, y1 - ry))
        .curve_to(point(x1, y1 - ky), point(x1 - kx, y1), point(x1 - rx, y1))
        .line_to(point(x0 + rx, y1))
        .curve_to(point(x0 + kx, y1), point(x0, y1 - ky), point(x0, y1 - ry))
        .line_to(point(x0, y0 + ry))
        .curve_to(point(x0, y0 + ky), point(x0 + kx, y0), point(x0 + rx, y0))
        .close();
    path
}

/// Returns a closed rectangle as a path.
pub(super) fn rect_path(area: Rect) -> Path {
    let mut path = Path::new();
    path.rect(area);
    path
}

/// Turns every curve into short lines; each subpath becomes one list of points.
pub(super) fn flatten(path: &Path) -> Vec<Vec<Point>> {
    /// Lines per curve; enough for text that follows a curve.
    const LINES: u16 = 32;
    let mut lines: Vec<Vec<Point>> = Vec::new();
    let mut start = Point::default();
    let mut at = Point::default();
    for segment in path.segments() {
        if let PathSegment::MoveTo(point) = *segment {
            start = point;
            at = point;
            lines.push(vec![point]);
            continue;
        }
        if lines.is_empty() {
            lines.push(vec![at]);
        }
        let Some(line) = lines.last_mut() else {
            continue;
        };
        match *segment {
            PathSegment::MoveTo(_) => {}
            PathSegment::LineTo(point) => {
                line.push(point);
                at = point;
            }
            PathSegment::CurveTo(a, b, end) => {
                line.extend((1..=LINES).map(|step| {
                    let t = f32::from(step) / f32::from(LINES);
                    let s = 1.0 - t;
                    let mix = |p0: f32, p1: f32, p2: f32, p3: f32| {
                        s * s * s * p0
                            + 3.0 * s * s * t * p1
                            + 3.0 * s * t * t * p2
                            + t * t * t * p3
                    };
                    Point::new(mix(at.x, a.x, b.x, end.x), mix(at.y, a.y, b.y, end.y))
                }));
                at = end;
            }
            PathSegment::Close => {
                line.push(start);
                at = start;
                // What follows without a move starts at the same point.
                lines.push(vec![start]);
            }
        }
    }
    lines.retain(|line| line.len() > 1);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_may_touch_each_other() {
        assert_eq!(numbers("1.5.5-3e1,+2 , 4em"), [1.5, 0.5, -30.0, 2.0, 4.0]);
        assert_eq!(numbers("1,,2"), [1.0]);
        assert!(numbers("").is_empty());
        assert_eq!(points("1 2 3"), [Point::new(1.0, 2.0)]);
    }

    #[test]
    fn relative_and_smooth_commands_continue_the_path() {
        let data = parse_path("m1 1 2 0v2hz");
        assert!(data.is_damaged);
        assert_eq!(data.path.segments().len(), 3);
        let data = parse_path("M0 0C0 1 1 1 1 0s1-1 1 0T3 0z");
        assert!(!data.is_damaged);
        assert_eq!(
            data.path.segments()[2],
            PathSegment::CurveTo(
                Point::new(1.0, -1.0),
                Point::new(2.0, -1.0),
                Point::new(2.0, 0.0)
            )
        );
        assert_eq!(data.path.current_point(), Some(Point::default()));
    }

    #[test]
    fn the_xps_fill_rule_is_read() {
        let data = parse_path("F1 M 0,0 L 10,0 10,10 Z");
        assert_eq!(data.rule, Some(FillRule::NonZero));
        assert_eq!(data.path.segments().len(), 4);
        assert_eq!(parse_path("F0M0,0").rule, Some(FillRule::EvenOdd));
    }

    #[test]
    fn arcs_follow_the_ellipse() {
        let data = parse_path("M0 10A10 10 0 0 1 10 0");
        assert_eq!(data.path.current_point(), Some(Point::new(10.0, 0.0)));
        let line = &flatten(&data.path)[0];
        for point in line {
            let distance = (point.x - 10.0).hypot(point.y - 10.0);
            assert!((distance - 10.0).abs() < 0.02, "{point:?}");
        }
        // Flags need no separators, and the long way around is three quarters of a circle.
        let long = parse_path("M0 10a10 10 0 1110 10").path;
        assert!((long.bounds().height() - 20.0).abs() < 0.02, "{long:?}");
    }

    #[test]
    fn corners_never_overlap() {
        let area = Rect::new(0.0, 0.0, 10.0, 4.0);
        assert_eq!(rounded_rect(area, 50.0, 50.0).bounds(), area);
        assert_eq!(rounded_rect(area, 0.0, 1.0).segments().len(), 5);
        let circle = ellipse(Point::new(5.0, 5.0), 5.0, 5.0).bounds();
        assert_eq!(circle, Rect::new(0.0, 0.0, 10.0, 10.0));
    }
}
