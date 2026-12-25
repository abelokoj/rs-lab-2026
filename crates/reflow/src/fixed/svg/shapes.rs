//! The basic shapes as paths, and the rules that fit one area into another.

use rupdf_core::xml::Node;
use rupdf_core::{Matrix, Path, Point, Rect};

use super::style::{Length, Style};
use crate::fixed::geometry::{
    Scanner, ellipse, numbers, parse_path, points, rect_path, rounded_rect,
};

/// What the percentages of a length refer to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Axis {
    Across,
    Down,
    /// Neither, as for a radius.
    Both,
}

impl Axis {
    /// Returns the length that 100% stands for in a viewport.
    pub(super) fn whole(self, (width, height): (f32, f32)) -> f32 {
        match self {
            Self::Across => width,
            Self::Down => height,
            Self::Both => ((width * width + height * height) / 2.0).sqrt(),
        }
    }
}

/// Reads a position or size from the style or from an attribute, in pixels.
pub(super) fn length(
    node: Node<'_>,
    style: &Style,
    viewport: (f32, f32),
    name: &str,
    axis: Axis,
) -> Option<f32> {
    let length = style
        .geometry(name)
        .or_else(|| Length::parse(node.attr(name)?, style.font_size))?;
    Some(length.resolve(axis.whole(viewport)))
}

/// Returns whether an element is a basic shape or a path.
pub(super) fn is_shape(name: &str) -> bool {
    matches!(
        name,
        "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon"
    )
}

/// The outline of a shape element.
pub(super) struct Outline {
    pub(super) path: Path,
    /// Whether the outline ends early because of a mistake.
    pub(super) is_damaged: bool,
}

/// Returns the outline of a shape, or `None` if it has nothing to draw.
pub(super) fn outline(node: Node<'_>, style: &Style, viewport: (f32, f32)) -> Option<Outline> {
    let length = |name, axis| length(node, style, viewport, name, axis);
    let x = |name| length(name, Axis::Across).unwrap_or(0.0);
    let y = |name| length(name, Axis::Down).unwrap_or(0.0);
    let positive = |length: Option<f32>| length.filter(|length| *length > 0.0);
    let mut is_damaged = false;
    let path = match node.local_name() {
        "path" => {
            let data = parse_path(node.attr("d")?);
            is_damaged = data.is_damaged;
            data.path
        }
        "rect" => {
            let width = positive(length("width", Axis::Across))?;
            let height = positive(length("height", Axis::Down))?;
            let (left, top) = (x("x"), y("y"));
            let area = Rect::new(left, top, left + width, top + height);
            let radii = (length("rx", Axis::Across), length("ry", Axis::Down));
            match radii {
                (None, None) => rect_path(area),
                // One radius also stands for the other.
                (rx, ry) => rounded_rect(area, rx.or(ry).unwrap_or(0.0), ry.or(rx).unwrap_or(0.0)),
            }
        }
        "circle" => {
            let radius = positive(length("r", Axis::Both))?;
            ellipse(Point::new(x("cx"), y("cy")), radius, radius)
        }
        "ellipse" => {
            let radii = (length("rx", Axis::Across), length("ry", Axis::Down));
            let rx = positive(radii.0.or(radii.1))?;
            let ry = positive(radii.1.or(radii.0))?;
            ellipse(Point::new(x("cx"), y("cy")), rx, ry)
        }
        "line" => {
            let mut path = Path::new();
            path.move_to(Point::new(x("x1"), y("y1")))
                .line_to(Point::new(x("x2"), y("y2")));
            path
        }
        name @ ("polyline" | "polygon") => {
            let mut path = Path::new();
            for point in points(node.attr("points")?) {
                path.line_to(point);
            }
            if name == "polygon" {
                path.close();
            }
            path
        }
        _ => return None,
    };
    let is_finite = {
        let bounds = path.control_bounds();
        bounds.is_valid() && bounds.width().is_finite() && bounds.height().is_finite()
    };
    is_finite.then_some(Outline { path, is_damaged })
}

/// Reads a `viewBox`; an area without size counts as none.
pub(super) fn view_box(node: Node<'_>) -> Option<Rect> {
    match *numbers(node.attr("viewBox")?) {
        [x, y, width, height] if width > 0.0 && height > 0.0 => {
            Some(Rect::new(x, y, x + width, y + height))
        }
        _ => None,
    }
}

/// How an area of one shape is placed in one of another shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Fit {
    /// Both directions are scaled on their own.
    Stretch,
    /// The shape is kept.
    Keep {
        /// Position of the area in the space that is left or missing, from 0 to 1.
        align: (f32, f32),
        /// Whether to cover all of the space instead of showing all of the area.
        covers: bool,
    },
}

impl Default for Fit {
    fn default() -> Self {
        Self::Keep {
            align: (0.5, 0.5),
            covers: false,
        }
    }
}

impl Fit {
    /// Reads `preserveAspectRatio`.
    pub(super) fn read(node: Node<'_>) -> Self {
        let mut words = node
            .attr("preserveAspectRatio")
            .unwrap_or_default()
            .split_whitespace()
            .filter(|word| *word != "defer");
        let align = match words.next() {
            Some("none") => return Self::Stretch,
            Some(word) => {
                let part = |minimum: &str, maximum: &str| {
                    if word.contains(minimum) {
                        0.0
                    } else if word.contains(maximum) {
                        1.0
                    } else {
                        0.5
                    }
                };
                (part("xMin", "xMax"), part("YMin", "YMax"))
            }
            None => (0.5, 0.5),
        };
        Self::Keep {
            align,
            covers: words.next() == Some("slice"),
        }
    }

    /// Returns the matrix that places `from` in `to`.
    pub(super) fn matrix(self, from: Rect, to: Rect) -> Matrix {
        let (sx, sy) = (to.width() / from.width(), to.height() / from.height());
        let (sx, sy, align) = match self {
            Self::Stretch => (sx, sy, (0.0, 0.0)),
            Self::Keep { align, covers } => {
                let scale = if covers { sx.max(sy) } else { sx.min(sy) };
                (scale, scale, align)
            }
        };
        let left = to.x0 + (to.width() - from.width() * sx) * align.0;
        let top = to.y0 + (to.height() - from.height() * sy) * align.1;
        Matrix::new(sx, 0.0, 0.0, sy, left - from.x0 * sx, top - from.y0 * sy)
    }
}

/// Direction in which a line leaves or reaches a point, if it has any length there.
fn direction(from: Point, to: Point) -> Option<Point> {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let length = dx.hypot(dy);
    (length > 0.0 && length.is_finite()).then(|| Point::new(dx / length, dy / length))
}

/// A corner or end of a path, where a marker can be drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Vertex {
    pub(super) at: Point,
    /// Direction in degrees; halfway between the two lines that meet here.
    pub(super) angle: f32,
}

/// Lists the corners and ends of a path.
pub(super) fn vertices(path: &Path) -> Vec<Vertex> {
    use rupdf_core::PathSegment::{Close, CurveTo, LineTo, MoveTo};
    /// A point with the directions of the lines before and after it.
    struct Corner {
        at: Point,
        before: Option<Point>,
        after: Option<Point>,
    }
    let mut corners: Vec<Corner> = Vec::new();
    // The first corner of the current subpath.
    let mut first = 0;
    for segment in path.segments() {
        let from = corners.last().map_or(Point::default(), |corner| corner.at);
        let start = corners.get(first).map_or(from, |corner| corner.at);
        let (leaving, reaching, to) = match *segment {
            MoveTo(at) => {
                first = corners.len();
                corners.push(Corner {
                    at,
                    before: None,
                    after: None,
                });
                continue;
            }
            LineTo(to) => (direction(from, to), direction(from, to), to),
            Close => (direction(from, start), direction(from, start), start),
            CurveTo(a, b, to) => (
                direction(from, a)
                    .or_else(|| direction(from, b))
                    .or_else(|| direction(from, to)),
                direction(b, to)
                    .or_else(|| direction(a, to))
                    .or_else(|| direction(from, to)),
                to,
            ),
        };
        if let Some(corner) = corners.last_mut() {
            corner.after = leaving;
        }
        let mut corner = Corner {
            at: to,
            before: reaching,
            after: None,
        };
        if *segment == Close {
            // The ends of a closed line are one corner.
            if let Some(start) = corners.get_mut(first) {
                start.before = reaching;
                corner.after = start.after;
            }
        }
        corners.push(corner);
    }
    corners
        .into_iter()
        .map(|corner| {
            let sum = match (corner.before, corner.after) {
                (Some(a), Some(b)) => Point::new(a.x + b.x, a.y + b.y),
                (one, other) => one.or(other).unwrap_or(Point::new(1.0, 0.0)),
            };
            Vertex {
                at: corner.at,
                angle: sum.y.atan2(sum.x).to_degrees(),
            }
        })
        .collect()
}

/// Reads an angle in degrees; `None` if there is something else.
pub(super) fn angle(text: &str) -> Option<f32> {
    let mut scanner = Scanner::new(text);
    let number = scanner.number()?;
    match scanner.rest().trim() {
        "" | "deg" => Some(number),
        "grad" => Some(number * 0.9),
        "rad" => Some(number.to_degrees()),
        "turn" => Some(number * 360.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::xml::Document;

    use super::*;

    fn bounds(markup: &str) -> Option<Rect> {
        let document = Document::parse(markup.as_bytes()).expect("valid XML");
        let node = document.root().expect("a root");
        outline(node, &Style::default(), (200.0, 100.0)).map(|outline| outline.path.bounds())
    }

    #[test]
    fn shapes_have_their_size() {
        let area = Rect::new(10.0, 5.0, 30.0, 25.0);
        assert_eq!(
            bounds("<rect x='5%' y='5%' width='20' height='20'/>"),
            Some(area)
        );
        assert_eq!(bounds("<circle cx='20' cy='15px' r='10'/>"), Some(area));
        assert_eq!(bounds("<ellipse cx='20' cy='15' rx='10'/>"), Some(area));
        assert_eq!(bounds("<polygon points='10,5 30,5 30,25 10'/>"), Some(area));
        assert_eq!(bounds("<rect width='20'/>"), None);
        assert_eq!(bounds("<circle r='-1'/>"), None);
        assert_eq!(bounds("<path d=''/>"), None);
    }

    #[test]
    fn areas_are_fitted() {
        let from = Rect::new(0.0, 0.0, 10.0, 10.0);
        let to = Rect::new(0.0, 0.0, 40.0, 20.0);
        let fit = |align, covers| Fit::Keep { align, covers }.matrix(from, to);
        assert_eq!(
            fit((0.5, 0.5), false),
            Matrix::new(2.0, 0.0, 0.0, 2.0, 10.0, 0.0)
        );
        assert_eq!(
            fit((0.0, 1.0), true),
            Matrix::new(4.0, 0.0, 0.0, 4.0, 0.0, -20.0)
        );
        assert_eq!(Fit::Stretch.matrix(from, to), Matrix::scale(4.0, 2.0));
    }

    #[test]
    fn corners_point_halfway() {
        let angles = |data| {
            vertices(&parse_path(data).path)
                .iter()
                .map(|vertex| vertex.angle.round())
                .collect::<Vec<f32>>()
        };
        assert_eq!(angles("M0 0H10V10"), [0.0, 45.0, 90.0]);
        assert_eq!(angles("M0 0H10V10H0Z"), [-45.0, 45.0, 135.0, -135.0, -45.0]);
        assert_eq!(angles("M0 0C0 0 10 0 10 10"), [0.0, 90.0]);
    }
}
