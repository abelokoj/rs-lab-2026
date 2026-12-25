//! The geometries of XPS.

use std::sync::Arc;

use rupdf_core::xml::Node;
use rupdf_core::{Matrix, Path, Point};
use rupdf_display::FillRule;

use super::markup::{Place, Value, elements};
use crate::fixed::geometry::{Arc as EllipseArc, numbers, parse_path, points};

/// A path whose filled and stroked parts may differ.
#[derive(Debug, Clone, Default)]
pub(super) struct Shape {
    pub(super) fill: Arc<Path>,
    pub(super) stroke: Arc<Path>,
    pub(super) rule: FillRule,
    /// Whether part of the geometry could not be read.
    pub(super) is_damaged: bool,
}

/// Reads abbreviated geometry or a `PathGeometry` element; `None` if it is neither.
pub(super) fn shape(value: Value<'_>) -> Option<Shape> {
    match value {
        Value::Text(text) => Some(abbreviated(text)),
        Value::Element(resource) => {
            let node = resource.node()?;
            node.matches("PathGeometry")
                .then(|| path_geometry(node, &resource.place))
        }
        Value::Missing(_) => None,
    }
}

fn abbreviated(text: &str) -> Shape {
    let data = parse_path(text);
    let path = Arc::new(data.path);
    Shape {
        fill: Arc::clone(&path),
        stroke: path,
        rule: data.rule.unwrap_or(FillRule::EvenOdd),
        is_damaged: data.is_damaged,
    }
}

/// Reads a matrix from its six numbers or from a `MatrixTransform` element.
pub(super) fn matrix(value: Value<'_>) -> Option<Matrix> {
    let read = |text: &str| match *numbers(text) {
        [a, b, c, d, e, f] => Some(Matrix::new(a, b, c, d, e, f)),
        _ => None,
    };
    match value {
        Value::Text(text) => read(text),
        Value::Element(resource) => read(resource.node()?.attr("Matrix")?),
        Value::Missing(_) => None,
    }
}

fn path_geometry(node: Node<'_>, place: &Place) -> Shape {
    let mut shape = node.attr("Figures").map(abbreviated).unwrap_or_default();
    shape.rule = match node.attr("FillRule") {
        Some("NonZero") => FillRule::NonZero,
        Some(_) => FillRule::EvenOdd,
        None if node.attr("Figures").is_some() => shape.rule,
        None => FillRule::EvenOdd,
    };
    let (mut fill, mut stroke) = (Path::clone(&shape.fill), Path::clone(&shape.stroke));
    for figure in elements(node) {
        if figure.matches("PathFigure") {
            add_figure(figure, &mut fill, &mut stroke);
        }
    }
    if let Some(matrix) = place.property(node, "Transform").and_then(matrix) {
        fill = fill.transformed(matrix);
        stroke = stroke.transformed(matrix);
    }
    shape.fill = Arc::new(fill);
    shape.stroke = Arc::new(stroke);
    shape
}

fn add_figure(figure: Node<'_>, fill: &mut Path, stroke: &mut Path) {
    let Some(start) = point(figure, "StartPoint") else {
        return;
    };
    let mut outline = Path::new();
    outline.move_to(start);
    stroke.move_to(start);
    let mut is_whole = true;
    for segment in elements(figure) {
        add_segment(segment, &mut outline);
        if is_true(segment, "IsStroked", true) {
            add_segment(segment, stroke);
        } else {
            is_whole = false;
            if let Some(end) = outline.current_point() {
                stroke.move_to(end);
            }
        }
    }
    if is_true(figure, "IsClosed", false) {
        outline.close();
        if is_whole {
            stroke.close();
        } else {
            // Closing would join the ends of a line that has gaps.
            stroke.line_to(start);
        }
    }
    if is_true(figure, "IsFilled", true) {
        fill.append(&outline);
    }
}

fn add_segment(segment: Node<'_>, path: &mut Path) {
    let corners = || points(segment.attr("Points").unwrap_or_default());
    match segment.local_name() {
        "PolyLineSegment" => {
            for point in corners() {
                path.line_to(point);
            }
        }
        "PolyBezierSegment" => {
            for curve in corners().as_chunks::<3>().0 {
                path.curve_to(curve[0], curve[1], curve[2]);
            }
        }
        "PolyQuadraticBezierSegment" => {
            for curve in corners().as_chunks::<2>().0 {
                path.quad_to(curve[0], curve[1]);
            }
        }
        "ArcSegment" => {
            let (Some(end), Some(radii)) = (point(segment, "Point"), point(segment, "Size")) else {
                return;
            };
            EllipseArc {
                radii,
                rotation: number(segment, "RotationAngle").unwrap_or(0.0),
                is_large: is_true(segment, "IsLargeArc", false),
                is_clockwise: segment.attr("SweepDirection") == Some("Clockwise"),
                end,
            }
            .draw(path);
        }
        _ => {}
    }
}

/// Reads the first point of an attribute.
pub(super) fn point(node: Node<'_>, name: &str) -> Option<Point> {
    points(node.attr(name)?).first().copied()
}

/// Reads the first number of an attribute.
pub(super) fn number(node: Node<'_>, name: &str) -> Option<f32> {
    numbers(node.attr(name)?).first().copied()
}

fn is_true(node: Node<'_>, name: &str, default: bool) -> bool {
    match node.attr(name).map(str::trim) {
        Some("true" | "1") => true,
        Some("false" | "0") => false,
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::PathSegment;
    use rupdf_core::xml::Document;

    use super::*;

    #[test]
    fn figures_can_be_filled_or_stroked_in_part() {
        let markup = r#"<PathGeometry FillRule="NonZero" Transform="2,0,0,2,1,0">
            <PathFigure StartPoint="0,0" IsClosed="true">
                <PolyLineSegment Points="10,0 10,10"/>
                <PolyLineSegment Points="0,10" IsStroked="false"/>
            </PathFigure>
            <PathFigure StartPoint="5,5" IsFilled="false">
                <ArcSegment Point="7,5" Size="1,1" SweepDirection="Clockwise"/>
            </PathFigure></PathGeometry>"#;
        let place = Place {
            document: Arc::new(Document::parse(markup.as_bytes()).expect("valid XML")),
            part: Arc::from(""),
            scope: None,
        };
        let root = place.document.root().expect("a root");
        let shape = shape(Value::Element(place.element(root))).expect("a geometry");
        assert_eq!(shape.rule, FillRule::NonZero);
        assert_eq!(shape.fill.segments().len(), 5);
        assert_eq!(shape.fill.bounds().x1, 21.0);
        let moves = shape
            .stroke
            .segments()
            .iter()
            .filter(|segment| matches!(segment, PathSegment::MoveTo(_)))
            .count();
        assert_eq!(moves, 3);
        assert!((shape.stroke.bounds().y0 - 0.0).abs() < 1e-3);
        assert!(!shape.stroke.segments().contains(&PathSegment::Close));
    }
}
