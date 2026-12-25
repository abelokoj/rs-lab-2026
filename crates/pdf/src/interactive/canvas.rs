//! Writes compact content streams.

use rupdf_codec::encode_flate;
use rupdf_core::number::format_real;
use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};
use rupdf_display::BlendMode;

use super::read;
use super::style::{Border, BorderStyle, Color};
use crate::syntax::{Dict, Edit, Name, ObjRef, Object, Stream, is_regular};

/// The compression level for appearances, which are small.
const FLATE_LEVEL: u8 = 9;

/// Objects nested deeper than this print as null.
const MAX_DEPTH: usize = 64;

/// How far control points lie from the ends of a quarter circle with radius 1.
pub(super) const QUARTER: f32 = 0.552_284_8;

/// How a path is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Paint {
    Fill,
    Stroke,
    Both,
    Nothing,
}

impl Paint {
    /// Chooses by what has a color.
    pub(super) fn of(fill: Color, stroke: Color, width: f32) -> Self {
        match (
            !fill.is_transparent(),
            !stroke.is_transparent() && width > 0.0,
        ) {
            (true, true) => Self::Both,
            (true, false) => Self::Fill,
            (false, true) => Self::Stroke,
            (false, false) => Self::Nothing,
        }
    }
}

/// A content stream under construction, with the resources it names.
#[derive(Debug, Default)]
pub(super) struct Canvas {
    out: Vec<u8>,
    fonts: Dict,
    objects: Dict,
    states: Dict,
}

impl Canvas {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn separate(&mut self) {
        if self.out.last().is_some_and(|last| is_regular(*last)) {
            self.out.push(b' ');
        }
    }

    fn number(&mut self, value: f32, decimals: i32) {
        self.separate();
        push_number(&mut self.out, value, decimals);
    }

    /// Writes an operator without numbers.
    pub(super) fn word(&mut self, operator: &str) {
        self.separate();
        self.out.extend_from_slice(operator.as_bytes());
        self.out.push(b'\n');
    }

    /// Writes an operator with coordinates.
    pub(super) fn op(&mut self, operands: &[f32], operator: &str) {
        for value in operands {
            self.number(*value, 3);
        }
        self.word(operator);
    }

    /// Writes ready-made operators.
    pub(super) fn raw(&mut self, content: &str) {
        self.separate();
        self.out.extend_from_slice(content.as_bytes());
        self.out.push(b'\n');
    }

    pub(super) fn save(&mut self) {
        self.word("q");
    }

    pub(super) fn restore(&mut self) {
        self.word("Q");
    }

    /// Writes a matrix, whose first parts need more digits than coordinates do.
    pub(super) fn matrix(&mut self, matrix: Matrix, operator: &str) {
        for part in [matrix.a, matrix.b, matrix.c, matrix.d] {
            self.number(part, 5);
        }
        self.op(&[matrix.e, matrix.f], operator);
    }

    pub(super) fn concat(&mut self, matrix: Matrix) {
        if matrix != Matrix::IDENTITY {
            self.matrix(matrix, "cm");
        }
    }

    pub(super) fn fill_color(&mut self, color: Color) {
        self.color(color, ["g", "rg", "k"]);
    }

    pub(super) fn stroke_color(&mut self, color: Color) {
        self.color(color, ["G", "RG", "K"]);
    }

    fn color(&mut self, color: Color, operators: [&str; 3]) {
        let operator = match color {
            Color::Transparent => return,
            Color::Gray(_) => operators[0],
            Color::Rgb(_) => operators[1],
            Color::Cmyk(_) => operators[2],
        };
        self.op(color.components(), operator);
    }

    /// Sets the width and dashes of a border's line.
    pub(super) fn line_style(&mut self, border: &Border) {
        self.op(&[border.width], "w");
        if border.style == BorderStyle::Dashed && !border.dash.is_empty() {
            self.out.push(b'[');
            for part in &border.dash {
                self.number(*part, 3);
            }
            self.out.extend_from_slice(b"]0 d\n");
        }
    }

    pub(super) fn path(&mut self, path: &Path) {
        for segment in path.segments() {
            match *segment {
                PathSegment::MoveTo(p) => self.op(&[p.x, p.y], "m"),
                PathSegment::LineTo(p) => self.op(&[p.x, p.y], "l"),
                PathSegment::CurveTo(a, b, c) => {
                    self.op(&[a.x, a.y, b.x, b.y, c.x, c.y], "c");
                }
                PathSegment::Close => self.word("h"),
            }
        }
    }

    pub(super) fn rect(&mut self, rect: Rect) {
        self.op(&[rect.x0, rect.y0, rect.width(), rect.height()], "re");
    }

    pub(super) fn paint(&mut self, paint: Paint) {
        self.word(match paint {
            Paint::Fill => "f",
            Paint::Stroke => "S",
            Paint::Both => "B",
            Paint::Nothing => "n",
        });
    }

    /// Limits what follows to a rectangle.
    pub(super) fn clip(&mut self, rect: Rect) {
        self.rect(rect);
        self.raw("W n");
    }

    pub(super) fn font(&mut self, name: &str, font: &Object, size: f32) {
        self.fonts.set(name, font.clone());
        self.name(name);
        self.op(&[size], "Tf");
    }

    fn name(&mut self, name: &str) {
        write_object(&mut self.out, &Object::Name(Name::new(name)));
    }

    /// Writes an object as an operand.
    pub(super) fn operand(&mut self, object: &Object) {
        self.separate();
        write_object(&mut self.out, object);
    }

    pub(super) fn draw(&mut self, name: &str, object: impl Into<Object>) {
        self.objects.set(name, object.into());
        self.name(name);
        self.word("Do");
    }

    /// Turns the content into a form.
    ///
    /// With an opacity or blend mode, the content becomes a group inside the form, so that shapes
    /// that overlap each other are not mixed twice.
    pub(super) fn into_form(
        self,
        edit: &mut Edit,
        bbox: Rect,
        matrix: Matrix,
        opacity: f32,
        blend: BlendMode,
    ) -> ObjRef {
        let inner = self.into_stream(bbox, matrix);
        let id = edit.add(inner);
        let bbox = matrix.transform_rect(bbox);
        layered(edit, id, bbox, Matrix::IDENTITY, opacity, blend)
    }

    /// Turns the content into the stream of a form.
    pub(super) fn into_stream(self, bbox: Rect, matrix: Matrix) -> Stream {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Form"));
        dict.set("BBox", read::rect_array(bbox));
        if matrix != Matrix::IDENTITY {
            let parts = [matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f];
            dict.set("Matrix", read::array(parts));
        }
        let mut resources = Dict::new();
        for (key, entries) in [
            ("Font", self.fonts),
            ("XObject", self.objects),
            ("ExtGState", self.states),
        ] {
            if !entries.is_empty() {
                resources.set(key, entries);
            }
        }
        dict.set("Resources", resources);
        let packed = encode_flate(&self.out, FLATE_LEVEL);
        // The filter entry takes about 20 bytes itself.
        if packed.len() + 20 < self.out.len() {
            dict.set("Filter", Object::name("FlateDecode"));
            Stream::new(dict, packed)
        } else {
            Stream::new(dict, self.out)
        }
    }
}

/// The names in the form that [`layered`] makes. [`unwrap_layer`] looks for them.
const LAYER: &str = "Look";
const LAYER_STATE: &str = "Mix";

/// Draws a form turned, with an opacity and blend mode. If nothing changes, returns the form itself.
///
/// `bbox` is what the form covers, after its own matrix.
pub(super) fn layered(
    edit: &mut Edit,
    form: ObjRef,
    bbox: Rect,
    turn: Matrix,
    opacity: f32,
    blend: BlendMode,
) -> ObjRef {
    if opacity >= 1.0 && blend == BlendMode::Normal && turn == Matrix::IDENTITY {
        return form;
    }
    let mut group = Dict::new();
    group.set("S", Object::name("Transparency"));
    // The object was just added, or was found to be a form.
    let updated = edit.update_dict(form, |dict| {
        dict.set("Group", group);
    });
    if updated.is_err() {
        return form;
    }
    let mut state = Dict::new();
    if opacity < 1.0 {
        state.set("ca", read::num(opacity.max(0.0)));
        state.set("CA", read::num(opacity.max(0.0)));
    }
    if blend != BlendMode::Normal {
        state.set("BM", Object::name(blend.name()));
    }
    let mut outer = Canvas::new();
    outer.states.set(LAYER_STATE, state);
    outer.name(LAYER_STATE);
    outer.word("gs");
    outer.concat(turn);
    outer.draw(LAYER, form);
    let outer = outer.into_stream(turn.transform_rect(bbox), Matrix::IDENTITY);
    edit.add(outer)
}

/// Returns the form that [`layered`] put inside `form`, if it was made by it.
pub(super) fn unwrap_layer(edit: &Edit, form: ObjRef) -> Option<ObjRef> {
    let file = edit.file();
    let object = file.object(form);
    let resources = read::dict(file, object.as_dict()?, "Resources");
    read::dict(file, &resources, "ExtGState").get(LAYER_STATE)?;
    read::reference(&read::dict(file, &resources, "XObject"), LAYER)
}

/// Appends a number with at most `decimals` decimals and no zero before the point.
fn push_number(out: &mut Vec<u8>, value: f32, decimals: i32) {
    let scale = 10_f64.powi(decimals);
    let value = f64::from(value).clamp(-1e7, 1e7);
    let text = format_real((value * scale).round() / scale);
    match text.strip_prefix("-0.") {
        Some(rest) => {
            out.extend_from_slice(b"-.");
            out.extend_from_slice(rest.as_bytes());
        }
        None => out.extend_from_slice(match text.strip_prefix("0.") {
            Some(_) => text.get(1..).unwrap_or(&text).as_bytes(),
            None => text.as_bytes(),
        }),
    }
}

/// Appends an object in PDF syntax. Streams print as their dictionaries.
pub(super) fn write_object(out: &mut Vec<u8>, object: &Object) {
    write_nested(out, object, 0);
}

fn write_nested(out: &mut Vec<u8>, object: &Object, depth: usize) {
    let mut word = |text: &str| {
        if out.last().is_some_and(|last| is_regular(*last)) {
            out.push(b' ');
        }
        out.extend_from_slice(text.as_bytes());
    };
    match object {
        Object::Null => word("null"),
        Object::Bool(value) => word(if *value { "true" } else { "false" }),
        Object::Int(value) => word(&value.to_string()),
        Object::Real(value) => word(&format_real(value.value())),
        Object::Reference(id) => word(&id.to_string()),
        Object::Name(name) => write_name(out, name),
        Object::String(text) => write_string(out, text.as_bytes()),
        _ if depth == MAX_DEPTH => word("null"),
        Object::Array(items) => {
            out.push(b'[');
            for item in items.iter() {
                write_nested(out, item, depth + 1);
            }
            out.push(b']');
        }
        Object::Dict(_) | Object::Stream(_) => {
            out.extend_from_slice(b"<<");
            for (name, value) in object.as_dict().iter().flat_map(|dict| dict.iter()) {
                write_name(out, name);
                write_nested(out, value, depth + 1);
            }
            out.extend_from_slice(b">>");
        }
    }
}

fn write_name(out: &mut Vec<u8>, name: &Name) {
    out.push(b'/');
    for &byte in name.as_bytes() {
        if byte.is_ascii_graphic() && byte != b'#' && is_regular(byte) {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("#{byte:02X}").as_bytes());
        }
    }
}

fn write_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'(');
    for &byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            // A bare carriage return would read back as a line feed.
            b'\r' => out.extend_from_slice(b"\\r"),
            _ => out.push(byte),
        }
    }
    out.push(b')');
}

/// Makes a closed ellipse inside `rect`, counterclockwise from the right.
pub(super) fn ellipse(rect: Rect) -> Path {
    let (cx, cy) = (rect.x0.midpoint(rect.x1), rect.y0.midpoint(rect.y1));
    let (rx, ry) = (rect.width() / 2.0, rect.height() / 2.0);
    let at = |x: f32, y: f32| Point::new(cx + rx * x, cy + ry * y);
    let k = QUARTER;
    let mut path = Path::new();
    path.move_to(at(1.0, 0.0))
        .curve_to(at(1.0, k), at(k, 1.0), at(0.0, 1.0))
        .curve_to(at(-k, 1.0), at(-1.0, k), at(-1.0, 0.0))
        .curve_to(at(-1.0, -k), at(-k, -1.0), at(0.0, -1.0))
        .curve_to(at(k, -1.0), at(1.0, -k), at(1.0, 0.0))
        .close();
    path
}

/// Makes a rectangle with round corners.
pub(super) fn rounded(rect: Rect, radius: f32) -> Path {
    let r = radius
        .min(rect.width() / 2.0)
        .min(rect.height() / 2.0)
        .max(0.0);
    let k = r * (1.0 - QUARTER);
    let Rect { x0, y0, x1, y1 } = rect;
    let p = Point::new;
    let mut path = Path::new();
    path.move_to(p(x0 + r, y0))
        .line_to(p(x1 - r, y0))
        .curve_to(p(x1 - k, y0), p(x1, y0 + k), p(x1, y0 + r))
        .line_to(p(x1, y1 - r))
        .curve_to(p(x1, y1 - k), p(x1 - k, y1), p(x1 - r, y1))
        .line_to(p(x0 + r, y1))
        .curve_to(p(x0 + k, y1), p(x0, y1 - k), p(x0, y1 - r))
        .line_to(p(x0, y0 + r))
        .curve_to(p(x0, y0 + k), p(x0 + k, y0), p(x0 + r, y0))
        .close();
    path
}

/// Appends an arc that starts at the current point.
///
/// Angles are in radians and grow counterclockwise.
pub(super) fn arc_to(path: &mut Path, center: Point, radius: f32, start: f32, sweep: f32) {
    let steps = (sweep.abs() / std::f32::consts::FRAC_PI_2)
        .ceil()
        .clamp(1.0, 8.0);
    let step = sweep / steps;
    let reach = radius * 4.0 / 3.0 * (step / 4.0).tan();
    let mut angle = start;
    for _ in 0..steps as usize {
        let (sin0, cos0) = angle.sin_cos();
        angle += step;
        let (sin1, cos1) = angle.sin_cos();
        let end = Point::new(center.x + radius * cos1, center.y + radius * sin1);
        path.curve_to(
            Point::new(
                center.x + radius * cos0 - reach * sin0,
                center.y + radius * sin0 + reach * cos0,
            ),
            Point::new(end.x + reach * sin1, end.y - reach * cos1),
            end,
        );
    }
}

/// Joins points with straight lines.
pub(super) fn polyline(points: &[Point]) -> Path {
    let mut path = Path::new();
    for point in points {
        path.line_to(*point);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::File;

    #[test]
    fn writes_short_numbers() {
        let mut canvas = Canvas::new();
        canvas.op(&[0.5, -0.25, 1.000_04, 12.0], "re");
        canvas.fill_color(Color::Rgb([1.0, 0.0, 0.501]));
        assert_eq!(canvas.out, b".5 -.25 1 12 re\n1 0 .501 rg\n");
    }

    #[test]
    fn writes_objects() {
        let mut dict = Dict::new();
        dict.set(
            "A b",
            vec![Object::Int(1), Object::from(-0.5), Object::Null],
        );
        dict.set("S", read::text_object("a(\\"));
        dict.set("R", ObjRef::new(3, 0));
        let mut out = Vec::new();
        write_object(&mut out, &dict.into());
        assert_eq!(out, b"<</A#20b[1 -0.5 null]/S(a\\(\\\\)/R 3 0 R>>");
    }

    #[test]
    fn opacity_puts_a_group_inside_the_form() {
        let mut edit = Edit::new(&File::empty());
        let bbox = Rect::new(0.0, 0.0, 9.0, 9.0);
        let mut canvas = Canvas::new();
        canvas.rect(bbox);
        canvas.paint(Paint::Fill);
        let id = canvas.into_form(&mut edit, bbox, Matrix::IDENTITY, 0.5, BlendMode::Normal);
        let inner = unwrap_layer(&edit, id).expect("a layer");
        let inner = edit.file().object(inner);
        assert!(inner.as_dict().expect("a form").contains_key("Group"));
    }
}
