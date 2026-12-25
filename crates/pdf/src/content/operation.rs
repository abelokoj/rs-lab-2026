//! The operators of content streams as typed values (ISO 32000-2, Annex A).

use std::collections::VecDeque;
use std::sync::Arc;

use rupdf_core::number::{format_real, format_real_f32};
use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{FillRule, LineCap, LineJoin};

use crate::syntax::{
    ContentItem, ContentParser, Dict, Name, Object, PdfString, Stream, is_regular,
};

/// Every operator of PDF 2.0.
const OPERATORS: [&[u8]; 73] = [
    b"b", b"B", b"b*", b"B*", b"BDC", b"BI", b"BMC", b"BT", b"BX", b"c", b"cm", b"CS", b"cs", b"d",
    b"d0", b"d1", b"Do", b"DP", b"EI", b"EMC", b"ET", b"EX", b"f", b"F", b"f*", b"G", b"g", b"gs",
    b"h", b"i", b"ID", b"j", b"J", b"K", b"k", b"l", b"m", b"M", b"MP", b"n", b"q", b"Q", b"re",
    b"RG", b"rg", b"ri", b"s", b"S", b"SC", b"sc", b"SCN", b"scn", b"sh", b"T*", b"Tc", b"Td",
    b"TD", b"Tf", b"Tj", b"TJ", b"TL", b"Tm", b"Tr", b"Ts", b"Tw", b"Tz", b"v", b"w", b"W", b"W*",
    b"y", b"'", b"\"",
];

/// The longest operator.
const MAX_OPERATOR: usize = 3;

/// Operators that may be run together into one word before it counts as unknown.
const MAX_JOINED: usize = 8;

/// Color components kept; no color space may have more.
const MAX_COMPONENTS: usize = 32;

/// Nested arrays and dictionaries written into a content stream.
const MAX_WRITE_DEPTH: usize = 64;

/// Whether an operator is about filling or about stroking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaintTarget {
    /// Filling, also of glyphs and stencil images: the lower-case operators.
    Fill,
    /// Stroking: the upper-case operators.
    Stroke,
}

/// What a path is used for once it is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathPainting {
    /// `n`: nothing, except perhaps clipping.
    Discard,
    /// `S`
    Stroke,
    /// `s`
    CloseStroke,
    /// `f`, `F`, or `f*`
    Fill(FillRule),
    /// `B` or `B*`
    FillStroke(FillRule),
    /// `b` or `b*`
    CloseFillStroke(FillRule),
}

impl PathPainting {
    /// Returns whether the last subpath is closed first.
    #[must_use]
    pub const fn closes(self) -> bool {
        matches!(self, Self::CloseStroke | Self::CloseFillStroke(_))
    }

    /// Returns how the path is filled, if it is.
    #[must_use]
    pub const fn fill(self) -> Option<FillRule> {
        match self {
            Self::Fill(rule) | Self::FillStroke(rule) | Self::CloseFillStroke(rule) => Some(rule),
            Self::Discard | Self::Stroke | Self::CloseStroke => None,
        }
    }

    /// Returns whether the path is stroked.
    #[must_use]
    pub const fn strokes(self) -> bool {
        !matches!(self, Self::Discard | Self::Fill(_))
    }
}

/// How glyphs are painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GlyphPainting {
    /// Filled.
    #[default]
    Fill,
    /// Outlined.
    Stroke,
    /// Filled, then outlined.
    FillStroke,
    /// Not at all.
    Invisible,
}

/// The text rendering mode, 0 to 7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TextMode {
    /// How glyphs are painted.
    pub painting: GlyphPainting,
    /// Whether glyphs are added to the clipping path.
    pub clips: bool,
}

impl TextMode {
    /// Returns the mode with this number, if there is one.
    #[must_use]
    pub const fn from_number(number: i64) -> Option<Self> {
        let painting = match number & 3 {
            0 => GlyphPainting::Fill,
            1 => GlyphPainting::Stroke,
            2 => GlyphPainting::FillStroke,
            _ => GlyphPainting::Invisible,
        };
        match number {
            0..=7 => Some(Self {
                painting,
                clips: number >= 4,
            }),
            _ => None,
        }
    }

    /// Returns the number of the mode.
    #[must_use]
    pub const fn number(self) -> u8 {
        let painting = match self.painting {
            GlyphPainting::Fill => 0,
            GlyphPainting::Stroke => 1,
            GlyphPainting::FillStroke => 2,
            GlyphPainting::Invisible => 3,
        };
        if self.clips { painting + 4 } else { painting }
    }

    /// Returns whether glyphs are filled.
    #[must_use]
    pub const fn fills(self) -> bool {
        matches!(
            self.painting,
            GlyphPainting::Fill | GlyphPainting::FillStroke
        )
    }

    /// Returns whether glyphs are outlined.
    #[must_use]
    pub const fn strokes(self) -> bool {
        matches!(
            self.painting,
            GlyphPainting::Stroke | GlyphPainting::FillStroke
        )
    }
}

/// One element of the array that `TJ` shows.
#[derive(Debug, Clone, PartialEq)]
pub enum TextItem {
    /// Character codes to show.
    Text(PdfString),
    /// Distance to move back, in thousandths of the font size.
    Adjust(f32),
}

/// The property list of marked content.
#[derive(Debug, Clone, PartialEq)]
pub enum Properties {
    /// A name in the `Properties` resources.
    Named(Name),
    /// A dictionary in the content stream itself.
    Inline(Arc<Dict>),
}

/// One operator with its operands.
#[derive(Debug, Clone, PartialEq)]
pub enum Operation {
    /// `q`
    Save,
    /// `Q`
    Restore,
    /// `cm`
    Concat(Matrix),
    /// `w`
    LineWidth(f32),
    /// `J`
    LineCap(LineCap),
    /// `j`
    LineJoin(LineJoin),
    /// `M`
    MiterLimit(f32),
    /// `d`
    Dash {
        /// Lengths of dashes and gaps in turn.
        lengths: Arc<[f32]>,
        /// Distance into the pattern at which lines start.
        phase: f32,
    },
    /// `ri`
    RenderingIntent(Name),
    /// `i`
    Flatness(f32),
    /// `gs`
    ExtGState(Name),
    /// `m`
    MoveTo(Point),
    /// `l`
    LineTo(Point),
    /// `c`
    CurveTo(Point, Point, Point),
    /// `v`: the first control point is the current point.
    CurveFromCurrent(Point, Point),
    /// `y`: the second control point is the end point.
    CurveToFinal(Point, Point),
    /// `h`
    ClosePath,
    /// `re`; width and height may be negative.
    Rectangle {
        /// The first corner.
        origin: Point,
        /// The width.
        width: f32,
        /// The height.
        height: f32,
    },
    /// `S s f F f* B B* b b* n`
    PaintPath(PathPainting),
    /// `W` and `W*`
    Clip(FillRule),
    /// `BT`
    BeginText,
    /// `ET`
    EndText,
    /// `Tc`
    CharSpacing(f32),
    /// `Tw`
    WordSpacing(f32),
    /// `Tz`, in percent.
    HorizontalScale(f32),
    /// `TL`
    Leading(f32),
    /// `Tf`
    Font {
        /// Name in the `Font` resources.
        name: Name,
        /// Font size.
        size: f32,
    },
    /// `Tr`
    TextMode(TextMode),
    /// `Ts`
    Rise(f32),
    /// `Td`
    MoveText(Point),
    /// `TD`: also sets the leading.
    MoveTextSetLeading(Point),
    /// `Tm`
    TextMatrix(Matrix),
    /// `T*`
    NextLine,
    /// `Tj`
    ShowText(PdfString),
    /// `TJ`
    ShowAdjusted(Arc<[TextItem]>),
    /// `'`
    NextLineShow(PdfString),
    /// `"`
    NextLineShowSpaced {
        /// The new word spacing.
        word_spacing: f32,
        /// The new character spacing.
        char_spacing: f32,
        /// Character codes to show.
        text: PdfString,
    },
    /// `d0`: the glyph has its own colors.
    GlyphWidth(Point),
    /// `d1`: the glyph is only a shape.
    GlyphShape {
        /// Distance to the next glyph.
        advance: Point,
        /// Area of the glyph.
        bbox: Rect,
    },
    /// `CS` and `cs`
    ColorSpace(PaintTarget, Name),
    /// `SC`, `SCN`, `sc`, and `scn`
    Color {
        /// Which color changes.
        target: PaintTarget,
        /// One value for each component of the color space.
        components: Arc<[f32]>,
        /// The pattern, when the current space is a pattern space.
        pattern: Option<Name>,
    },
    /// `G` and `g`
    Gray(PaintTarget, f32),
    /// `RG` and `rg`
    Rgb(PaintTarget, [f32; 3]),
    /// `K` and `k`
    Cmyk(PaintTarget, [f32; 4]),
    /// `sh`
    Shading(Name),
    /// `BI`, `ID`, and `EI`. Keys, filters, and color spaces are not abbreviated.
    InlineImage(Arc<Stream>),
    /// `Do`
    XObject(Name),
    /// `MP` and `DP`
    MarkPoint {
        /// The role of the point.
        tag: Name,
        /// More about it.
        properties: Option<Properties>,
    },
    /// `BMC` and `BDC`
    BeginMarked {
        /// The role of the content.
        tag: Name,
        /// More about it.
        properties: Option<Properties>,
    },
    /// `EMC`
    EndMarked,
    /// `BX`
    BeginCompatibility,
    /// `EX`
    EndCompatibility,
    /// An unknown operator, or a known one without the operands it needs. It has no effect.
    Other {
        /// The operator.
        operator: Name,
        /// Its operands.
        operands: Vec<Object>,
    },
}

/// Reads a number, keeping it finite.
pub(super) fn real(object: &Object) -> Option<f32> {
    let value = object.as_f64()?;
    let limited = value.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32;
    (!limited.is_nan()).then_some(limited)
}

/// Returns the `N` numbers nearest to the operator.
fn numbers<const N: usize>(operands: &[Object]) -> Option<[f32; N]> {
    let mut found = operands.iter().rev().filter_map(real);
    let mut out = [0.0; N];
    for slot in out.iter_mut().rev() {
        *slot = found.next()?;
    }
    Some(out)
}

fn number(operands: &[Object]) -> Option<f32> {
    numbers::<1>(operands).map(|[value]| value)
}

fn point(operands: &[Object]) -> Option<Point> {
    numbers::<2>(operands).map(|[x, y]| Point::new(x, y))
}

fn matrix(operands: &[Object]) -> Option<Matrix> {
    numbers::<6>(operands).map(|[a, b, c, d, e, f]| Matrix::new(a, b, c, d, e, f))
}

fn name(operands: &[Object]) -> Option<Name> {
    operands.iter().rev().find_map(Object::as_name).cloned()
}

fn string(operands: &[Object]) -> Option<PdfString> {
    operands.iter().rev().find_map(Object::as_string).cloned()
}

fn text_items(operands: &[Object]) -> Option<Arc<[TextItem]>> {
    let items = operands.iter().rev().find_map(Object::as_array)?;
    Some(
        items
            .iter()
            .filter_map(|item| match item {
                Object::String(text) => Some(TextItem::Text(text.clone())),
                other => real(other).map(TextItem::Adjust),
            })
            .collect(),
    )
}

/// Reads the tag and properties of marked content. Damaged ones stay, to keep pairs whole.
fn marked(operands: &[Object], has_properties: bool) -> (Name, Option<Properties>) {
    let tag = operands.first().and_then(Object::as_name).cloned();
    let properties = match operands.last() {
        Some(Object::Name(name)) if has_properties && operands.len() > 1 => {
            Some(Properties::Named(name.clone()))
        }
        Some(Object::Dict(dict)) if has_properties => Some(Properties::Inline(Arc::clone(dict))),
        _ => None,
    };
    (tag.unwrap_or_else(|| Name::new("")), properties)
}

fn color(target: PaintTarget, operands: &[Object], may_be_pattern: bool) -> Option<Operation> {
    let components: Arc<[f32]> = operands
        .iter()
        .filter_map(real)
        .take(MAX_COMPONENTS)
        .collect();
    let pattern = if may_be_pattern { name(operands) } else { None };
    (pattern.is_some() || !components.is_empty()).then_some(Operation::Color {
        target,
        components,
        pattern,
    })
}

/// Builds a known operation, or returns `None` if it is unknown or lacks an operand.
pub(super) fn read_operation(operator: &[u8], operands: &[Object]) -> Option<Operation> {
    use FillRule::{EvenOdd, NonZero};
    use PaintTarget::{Fill, Stroke};
    Some(match operator {
        b"q" => Operation::Save,
        b"Q" => Operation::Restore,
        b"cm" => Operation::Concat(matrix(operands)?),
        b"w" => Operation::LineWidth(number(operands)?),
        b"J" => Operation::LineCap(match number(operands)? as i32 {
            0 => LineCap::Butt,
            1 => LineCap::Round,
            2 => LineCap::Square,
            _ => return None,
        }),
        b"j" => Operation::LineJoin(match number(operands)? as i32 {
            0 => LineJoin::Miter,
            1 => LineJoin::Round,
            2 => LineJoin::Bevel,
            _ => return None,
        }),
        b"M" => Operation::MiterLimit(number(operands)?),
        b"d" => Operation::Dash {
            lengths: operands
                .iter()
                .rev()
                .find_map(Object::as_array)?
                .iter()
                .filter_map(real)
                .collect(),
            phase: number(operands).unwrap_or(0.0),
        },
        b"ri" => Operation::RenderingIntent(name(operands)?),
        b"i" => Operation::Flatness(number(operands)?),
        b"gs" => Operation::ExtGState(name(operands)?),
        b"m" => Operation::MoveTo(point(operands)?),
        b"l" => Operation::LineTo(point(operands)?),
        b"c" => {
            let [x1, y1, x2, y2, x3, y3] = numbers(operands)?;
            Operation::CurveTo(Point::new(x1, y1), Point::new(x2, y2), Point::new(x3, y3))
        }
        b"v" => {
            let [x2, y2, x3, y3] = numbers(operands)?;
            Operation::CurveFromCurrent(Point::new(x2, y2), Point::new(x3, y3))
        }
        b"y" => {
            let [x1, y1, x3, y3] = numbers(operands)?;
            Operation::CurveToFinal(Point::new(x1, y1), Point::new(x3, y3))
        }
        b"h" => Operation::ClosePath,
        b"re" => {
            let [x, y, width, height] = numbers(operands)?;
            Operation::Rectangle {
                origin: Point::new(x, y),
                width,
                height,
            }
        }
        b"S" => Operation::PaintPath(PathPainting::Stroke),
        b"s" => Operation::PaintPath(PathPainting::CloseStroke),
        b"f" | b"F" => Operation::PaintPath(PathPainting::Fill(NonZero)),
        b"f*" => Operation::PaintPath(PathPainting::Fill(EvenOdd)),
        b"B" => Operation::PaintPath(PathPainting::FillStroke(NonZero)),
        b"B*" => Operation::PaintPath(PathPainting::FillStroke(EvenOdd)),
        b"b" => Operation::PaintPath(PathPainting::CloseFillStroke(NonZero)),
        b"b*" => Operation::PaintPath(PathPainting::CloseFillStroke(EvenOdd)),
        b"n" => Operation::PaintPath(PathPainting::Discard),
        b"W" => Operation::Clip(NonZero),
        b"W*" => Operation::Clip(EvenOdd),
        b"BT" => Operation::BeginText,
        b"ET" => Operation::EndText,
        b"Tc" => Operation::CharSpacing(number(operands)?),
        b"Tw" => Operation::WordSpacing(number(operands)?),
        b"Tz" => Operation::HorizontalScale(number(operands)?),
        b"TL" => Operation::Leading(number(operands)?),
        b"Tf" => Operation::Font {
            name: name(operands)?,
            size: number(operands)?,
        },
        b"Tr" => Operation::TextMode(TextMode::from_number(number(operands)? as i64)?),
        b"Ts" => Operation::Rise(number(operands)?),
        b"Td" => Operation::MoveText(point(operands)?),
        b"TD" => Operation::MoveTextSetLeading(point(operands)?),
        b"Tm" => Operation::TextMatrix(matrix(operands)?),
        b"T*" => Operation::NextLine,
        // Some writers mix these two up.
        b"Tj" => match string(operands) {
            Some(text) => Operation::ShowText(text),
            None => Operation::ShowAdjusted(text_items(operands)?),
        },
        b"TJ" => match text_items(operands) {
            Some(items) => Operation::ShowAdjusted(items),
            None => Operation::ShowText(string(operands)?),
        },
        b"'" => Operation::NextLineShow(string(operands)?),
        b"\"" => {
            let [word_spacing, char_spacing] = numbers(operands)?;
            Operation::NextLineShowSpaced {
                word_spacing,
                char_spacing,
                text: string(operands)?,
            }
        }
        b"d0" => Operation::GlyphWidth(point(operands)?),
        b"d1" => {
            let [x, y, x0, y0, x1, y1] = numbers(operands)?;
            Operation::GlyphShape {
                advance: Point::new(x, y),
                bbox: Rect::new(x0, y0, x1, y1),
            }
        }
        b"CS" => Operation::ColorSpace(Stroke, name(operands)?),
        b"cs" => Operation::ColorSpace(Fill, name(operands)?),
        b"SC" => color(Stroke, operands, false)?,
        b"sc" => color(Fill, operands, false)?,
        b"SCN" => color(Stroke, operands, true)?,
        b"scn" => color(Fill, operands, true)?,
        b"G" => Operation::Gray(Stroke, number(operands)?),
        b"g" => Operation::Gray(Fill, number(operands)?),
        b"RG" => Operation::Rgb(Stroke, numbers(operands)?),
        b"rg" => Operation::Rgb(Fill, numbers(operands)?),
        b"K" => Operation::Cmyk(Stroke, numbers(operands)?),
        b"k" => Operation::Cmyk(Fill, numbers(operands)?),
        b"sh" => Operation::Shading(name(operands)?),
        b"Do" => Operation::XObject(name(operands)?),
        b"MP" | b"DP" => {
            let (tag, properties) = marked(operands, operator == b"DP");
            Operation::MarkPoint { tag, properties }
        }
        b"BMC" | b"BDC" => {
            let (tag, properties) = marked(operands, operator == b"BDC");
            Operation::BeginMarked { tag, properties }
        }
        b"EMC" => Operation::EndMarked,
        b"BX" => Operation::BeginCompatibility,
        b"EX" => Operation::EndCompatibility,
        _ => return None,
    })
}

/// Splits a word such as `Qq`, written without the space between its operators.
fn split_joined(word: &[u8]) -> Option<Vec<&[u8]>> {
    let mut parts = Vec::new();
    let mut rest = word;
    while !rest.is_empty() {
        let length = (1..=MAX_OPERATOR.min(rest.len()))
            .rev()
            .find(|length| OPERATORS.contains(&&rest[..*length]))?;
        let (part, after) = rest.split_at(length);
        // Only the first one can have operands.
        if parts.len() == MAX_JOINED || (!parts.is_empty() && read_operation(part, &[]).is_none()) {
            return None;
        }
        parts.push(part);
        rest = after;
    }
    Some(parts)
}

/// Iterates over the operations of a decoded content stream.
///
/// Nothing is an error: what makes no sense comes out as [`Operation::Other`].
///
/// # Examples
///
/// ```
/// use rupdf_pdf::content::{Operation, OperationParser};
///
/// let operations: Vec<Operation> = OperationParser::new(b"q 2 w Q", 64).collect();
/// assert_eq!(
///     operations,
///     [Operation::Save, Operation::LineWidth(2.0), Operation::Restore]
/// );
/// ```
#[derive(Debug, Clone)]
pub struct OperationParser<'a> {
    items: ContentParser<'a>,
    /// Operations that were run together with the last one returned.
    pending: VecDeque<Operation>,
}

impl<'a> OperationParser<'a> {
    /// Starts reading; operands nested deeper than `max_depth` read as null.
    #[must_use]
    pub const fn new(data: &'a [u8], max_depth: usize) -> Self {
        Self {
            items: ContentParser::new(data, max_depth),
            pending: VecDeque::new(),
        }
    }

    fn operation(&mut self, operator: &[u8], operands: Vec<Object>) -> Operation {
        if let Some(operation) = read_operation(operator, &operands) {
            return operation;
        }
        if !OPERATORS.contains(&operator)
            && let Some(parts) = split_joined(operator)
            && let Some((first, others)) = parts.split_first()
            && let Some(operation) = read_operation(first, &operands)
        {
            let others = others.iter().filter_map(|part| read_operation(part, &[]));
            self.pending.extend(others);
            return operation;
        }
        Operation::Other {
            operator: Name::new(operator),
            operands,
        }
    }
}

impl Iterator for OperationParser<'_> {
    type Item = Operation;

    fn next(&mut self) -> Option<Operation> {
        if let Some(operation) = self.pending.pop_front() {
            return Some(operation);
        }
        Some(match self.items.next()? {
            ContentItem::InlineImage { dict, data } => {
                Operation::InlineImage(Arc::new(Stream::new(dict, data)))
            }
            ContentItem::Operation { operands, operator } => self.operation(operator, operands),
        })
    }
}

/// Writes operations as a content stream, one on each line.
///
/// # Examples
///
/// ```
/// use rupdf_pdf::content::{Operation, write_operations};
///
/// assert_eq!(write_operations(&[Operation::LineWidth(0.5)]), b"0.5 w\n");
/// ```
#[must_use]
pub fn write_operations<'o>(operations: impl IntoIterator<Item = &'o Operation>) -> Vec<u8> {
    let mut out = Vec::new();
    for operation in operations {
        operation.write(&mut out);
    }
    out
}

fn put_numbers(out: &mut Vec<u8>, numbers: impl IntoIterator<Item = f32>) {
    for number in numbers {
        out.extend_from_slice(format_real_f32(number).as_bytes());
        out.push(b' ');
    }
}

fn put_points<const N: usize>(out: &mut Vec<u8>, points: [Point; N]) {
    put_numbers(out, points.into_iter().flat_map(|point| [point.x, point.y]));
}

fn put_matrix(out: &mut Vec<u8>, m: Matrix) {
    put_numbers(out, [m.a, m.b, m.c, m.d, m.e, m.f]);
}

fn put_name(out: &mut Vec<u8>, name: &Name) {
    out.push(b'/');
    for &byte in name.as_bytes() {
        if byte.is_ascii_graphic() && is_regular(byte) && byte != b'#' {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("#{byte:02X}").as_bytes());
        }
    }
    out.push(b' ');
}

fn put_string(out: &mut Vec<u8>, string: &PdfString) {
    if string.is_hex() {
        out.push(b'<');
        for byte in string.as_bytes() {
            out.extend_from_slice(format!("{byte:02X}").as_bytes());
        }
        out.extend_from_slice(b"> ");
        return;
    }
    out.push(b'(');
    for &byte in string.as_bytes() {
        match byte {
            b'(' | b')' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            // A bare carriage return would read back as a line feed.
            b'\r' => out.extend_from_slice(b"\\r"),
            _ => out.push(byte),
        }
    }
    out.extend_from_slice(b") ");
}

fn put_dict(out: &mut Vec<u8>, dict: &Dict, depth: usize) {
    out.extend_from_slice(b"<< ");
    for (key, value) in dict.iter() {
        put_name(out, key);
        put_object(out, value, depth + 1);
    }
    out.extend_from_slice(b">> ");
}

/// Writes an object followed by a space. Content streams cannot hold references.
fn put_object(out: &mut Vec<u8>, object: &Object, depth: usize) {
    match object {
        Object::Bool(value) => out.extend_from_slice(format!("{value} ").as_bytes()),
        Object::Int(value) => out.extend_from_slice(format!("{value} ").as_bytes()),
        Object::Real(real) => {
            let text = match real.text() {
                Some(text) => text.to_owned(),
                None => format_real(real.value()),
            };
            out.extend_from_slice(text.as_bytes());
            out.push(b' ');
        }
        Object::String(string) => put_string(out, string),
        Object::Name(name) => put_name(out, name),
        Object::Array(items) if depth < MAX_WRITE_DEPTH => {
            out.push(b'[');
            for item in items.iter() {
                put_object(out, item, depth + 1);
            }
            out.extend_from_slice(b"] ");
        }
        Object::Dict(dict) if depth < MAX_WRITE_DEPTH => put_dict(out, dict, depth),
        Object::Null
        | Object::Array(_)
        | Object::Dict(_)
        | Object::Stream(_)
        | Object::Reference(_) => out.extend_from_slice(b"null "),
    }
}

/// Picks the operator for a target.
const fn by_target(target: PaintTarget, fill: &'static str, stroke: &'static str) -> &'static str {
    match target {
        PaintTarget::Fill => fill,
        PaintTarget::Stroke => stroke,
    }
}

fn put_marked(
    out: &mut Vec<u8>,
    tag: &Name,
    properties: Option<&Properties>,
    (plain, with_properties): (&'static str, &'static str),
) -> &'static str {
    put_name(out, tag);
    match properties {
        None => return plain,
        Some(Properties::Named(name)) => put_name(out, name),
        Some(Properties::Inline(dict)) => put_dict(out, dict, 0),
    }
    with_properties
}

impl Operation {
    /// Appends the operation to a content stream.
    pub fn write(&self, out: &mut Vec<u8>) {
        let operator = self.write_operands(out);
        out.extend_from_slice(operator.as_bytes());
        out.push(b'\n');
    }

    /// Appends the operands and returns the operator.
    fn write_operands(&self, out: &mut Vec<u8>) -> &'static str {
        match self {
            Self::Save => "q",
            Self::Restore => "Q",
            Self::Concat(matrix) => {
                put_matrix(out, *matrix);
                "cm"
            }
            Self::LineWidth(width) => {
                put_numbers(out, [*width]);
                "w"
            }
            Self::LineCap(cap) => {
                out.extend_from_slice(match cap {
                    LineCap::Butt => b"0 ",
                    LineCap::Round => b"1 ",
                    LineCap::Square | LineCap::Triangle => b"2 ",
                });
                "J"
            }
            Self::LineJoin(join) => {
                out.extend_from_slice(match join {
                    LineJoin::Miter | LineJoin::MiterClip => b"0 ",
                    LineJoin::Round => b"1 ",
                    LineJoin::Bevel => b"2 ",
                });
                "j"
            }
            Self::MiterLimit(limit) => {
                put_numbers(out, [*limit]);
                "M"
            }
            Self::Dash { lengths, phase } => {
                out.push(b'[');
                put_numbers(out, lengths.iter().copied());
                out.extend_from_slice(b"] ");
                put_numbers(out, [*phase]);
                "d"
            }
            Self::RenderingIntent(name) => {
                put_name(out, name);
                "ri"
            }
            Self::Flatness(flatness) => {
                put_numbers(out, [*flatness]);
                "i"
            }
            Self::ExtGState(name) => {
                put_name(out, name);
                "gs"
            }
            Self::MoveTo(point) => {
                put_points(out, [*point]);
                "m"
            }
            Self::LineTo(point) => {
                put_points(out, [*point]);
                "l"
            }
            Self::CurveTo(first, second, end) => {
                put_points(out, [*first, *second, *end]);
                "c"
            }
            Self::CurveFromCurrent(second, end) => {
                put_points(out, [*second, *end]);
                "v"
            }
            Self::CurveToFinal(first, end) => {
                put_points(out, [*first, *end]);
                "y"
            }
            Self::ClosePath => "h",
            Self::Rectangle {
                origin,
                width,
                height,
            } => {
                put_numbers(out, [origin.x, origin.y, *width, *height]);
                "re"
            }
            Self::PaintPath(painting) => match painting {
                PathPainting::Discard => "n",
                PathPainting::Stroke => "S",
                PathPainting::CloseStroke => "s",
                PathPainting::Fill(FillRule::NonZero) => "f",
                PathPainting::Fill(FillRule::EvenOdd) => "f*",
                PathPainting::FillStroke(FillRule::NonZero) => "B",
                PathPainting::FillStroke(FillRule::EvenOdd) => "B*",
                PathPainting::CloseFillStroke(FillRule::NonZero) => "b",
                PathPainting::CloseFillStroke(FillRule::EvenOdd) => "b*",
            },
            Self::Clip(FillRule::NonZero) => "W",
            Self::Clip(FillRule::EvenOdd) => "W*",
            _ => self.write_text_operands(out),
        }
    }

    /// Appends the operands of text, color, object, and marked content operators.
    fn write_text_operands(&self, out: &mut Vec<u8>) -> &'static str {
        match self {
            Self::BeginText => "BT",
            Self::EndText => "ET",
            Self::CharSpacing(value) => {
                put_numbers(out, [*value]);
                "Tc"
            }
            Self::WordSpacing(value) => {
                put_numbers(out, [*value]);
                "Tw"
            }
            Self::HorizontalScale(value) => {
                put_numbers(out, [*value]);
                "Tz"
            }
            Self::Leading(value) => {
                put_numbers(out, [*value]);
                "TL"
            }
            Self::Font { name, size } => {
                put_name(out, name);
                put_numbers(out, [*size]);
                "Tf"
            }
            Self::TextMode(mode) => {
                put_numbers(out, [f32::from(mode.number())]);
                "Tr"
            }
            Self::Rise(value) => {
                put_numbers(out, [*value]);
                "Ts"
            }
            Self::MoveText(by) => {
                put_points(out, [*by]);
                "Td"
            }
            Self::MoveTextSetLeading(by) => {
                put_points(out, [*by]);
                "TD"
            }
            Self::TextMatrix(matrix) => {
                put_matrix(out, *matrix);
                "Tm"
            }
            Self::NextLine => "T*",
            Self::ShowText(text) => {
                put_string(out, text);
                "Tj"
            }
            Self::ShowAdjusted(items) => {
                out.push(b'[');
                for item in items.iter() {
                    match item {
                        TextItem::Text(text) => put_string(out, text),
                        TextItem::Adjust(by) => put_numbers(out, [*by]),
                    }
                }
                out.extend_from_slice(b"] ");
                "TJ"
            }
            Self::NextLineShow(text) => {
                put_string(out, text);
                "'"
            }
            Self::NextLineShowSpaced {
                word_spacing,
                char_spacing,
                text,
            } => {
                put_numbers(out, [*word_spacing, *char_spacing]);
                put_string(out, text);
                "\""
            }
            Self::GlyphWidth(advance) => {
                put_points(out, [*advance]);
                "d0"
            }
            Self::GlyphShape { advance, bbox } => {
                put_points(out, [*advance]);
                put_numbers(out, [bbox.x0, bbox.y0, bbox.x1, bbox.y1]);
                "d1"
            }
            Self::ColorSpace(target, name) => {
                put_name(out, name);
                by_target(*target, "cs", "CS")
            }
            Self::Color {
                target,
                components,
                pattern,
            } => {
                put_numbers(out, components.iter().copied());
                if let Some(pattern) = pattern {
                    put_name(out, pattern);
                }
                by_target(*target, "scn", "SCN")
            }
            Self::Gray(target, level) => {
                put_numbers(out, [*level]);
                by_target(*target, "g", "G")
            }
            Self::Rgb(target, components) => {
                put_numbers(out, *components);
                by_target(*target, "rg", "RG")
            }
            Self::Cmyk(target, components) => {
                put_numbers(out, *components);
                by_target(*target, "k", "K")
            }
            Self::Shading(name) => {
                put_name(out, name);
                "sh"
            }
            Self::InlineImage(image) => {
                put_inline_image(out, image);
                "EI"
            }
            Self::XObject(name) => {
                put_name(out, name);
                "Do"
            }
            Self::MarkPoint { tag, properties } => {
                put_marked(out, tag, properties.as_ref(), ("MP", "DP"))
            }
            Self::BeginMarked { tag, properties } => {
                put_marked(out, tag, properties.as_ref(), ("BMC", "BDC"))
            }
            Self::EndMarked => "EMC",
            Self::BeginCompatibility => "BX",
            Self::EndCompatibility => "EX",
            Self::Other { operator, operands } => {
                for operand in operands {
                    put_object(out, operand, 0);
                }
                out.extend_from_slice(operator.as_bytes());
                ""
            }
            // `write_operands` handles all others.
            _ => "",
        }
    }

    /// Returns whether this shows text.
    #[must_use]
    pub const fn shows_text(&self) -> bool {
        matches!(
            self,
            Self::ShowText(_)
                | Self::ShowAdjusted(_)
                | Self::NextLineShow(_)
                | Self::NextLineShowSpaced { .. }
        )
    }

    /// Returns whether this adds to the current path.
    #[must_use]
    pub const fn builds_path(&self) -> bool {
        matches!(
            self,
            Self::MoveTo(_)
                | Self::LineTo(_)
                | Self::CurveTo(..)
                | Self::CurveFromCurrent(..)
                | Self::CurveToFinal(..)
                | Self::ClosePath
                | Self::Rectangle { .. }
        )
    }

    /// Returns whether this sets a color or a color space, and which one.
    #[must_use]
    pub const fn color_target(&self) -> Option<PaintTarget> {
        match self {
            Self::ColorSpace(target, _)
            | Self::Color { target, .. }
            | Self::Gray(target, _)
            | Self::Rgb(target, _)
            | Self::Cmyk(target, _) => Some(*target),
            _ => None,
        }
    }
}

/// Writes an inline image up to its data. The length tells readers where the data ends.
fn put_inline_image(out: &mut Vec<u8>, image: &Stream) {
    out.extend_from_slice(b"BI ");
    for (key, value) in image.dict.iter() {
        if *key != "Length" && *key != "L" {
            put_name(out, key);
            put_object(out, value, 0);
        }
    }
    let data = image.data.stored();
    out.extend_from_slice(format!("/L {} ID ", data.len()).as_bytes());
    out.extend_from_slice(data);
    out.push(b'\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8]) -> Vec<Operation> {
        OperationParser::new(data, 64).collect()
    }

    /// One sound use of every operator but `BI`, `ID`, and `EI`, which come together.
    const ALL: &str = "q Q 1 0 0 1 5 6.5 cm 2 w 1 J 2 j 4 M [3 1] 0 d /Perceptual ri 1 i /G gs \
        1 2 m 3 4 l 1 2 3 4 5 6 c 1 2 3 4 v 1 2 3 4 y h 1 2 -3 4 re S s f F f* B B* b b* n W W* \
        BT ET 1 Tc 1 Tw 90 Tz 12 TL /F 9 Tf 7 Tr 1 Ts 1 2 Td 1 2 TD 1 0 0 1 0 0 Tm T* (a) Tj \
        [(a) -20 <62>] TJ (b) ' 1 2 (c) \" 5 0 d0 5 0 0 0 1 1 d1 /C CS /C cs 1 SC 1 sc /P SCN \
        1 2 /P scn 1 G 0 g 1 0 0 RG 1 0 0 rg 0 0 0 1 K 0 0 0 1 k /S sh /X Do /T MP /T /P DP \
        /T BMC /T <</MCID 1/L [1 (x) true null]>> BDC EMC BX EX";

    #[test]
    fn every_operator_is_known_and_reads_back() {
        let operations = parse(ALL.as_bytes());
        assert_eq!(operations.len(), 70);
        for operation in &operations {
            assert!(
                !matches!(operation, Operation::Other { .. }),
                "{operation:?}"
            );
        }
        let written = write_operations(&operations);
        assert_eq!(parse(&written), operations);
    }

    #[test]
    fn wrong_operands_are_kept_but_have_no_effect() {
        let operations = parse(b"1 w (x) w 3 4 5 m /N 1 0 0 cm 9 Tr zz");
        assert_eq!(operations[0], Operation::LineWidth(1.0));
        assert!(matches!(operations[1], Operation::Other { .. }));
        // Extra operands before the needed ones are ignored.
        assert_eq!(operations[2], Operation::MoveTo(Point::new(4.0, 5.0)));
        for operation in &operations[3..] {
            assert!(matches!(operation, Operation::Other { .. }));
        }
        assert_eq!(write_operations(&operations[1..2]), b"(x) w\n");
    }

    #[test]
    fn operators_without_a_space_between_them() {
        assert_eq!(
            parse(b"1 wQqBT"),
            [
                Operation::LineWidth(1.0),
                Operation::Restore,
                Operation::Save,
                Operation::BeginText
            ]
        );
        assert!(matches!(&parse(b"Quux")[..], [Operation::Other { .. }]));
    }

    #[test]
    fn marked_content_stays_paired_without_operands() {
        assert_eq!(
            parse(b"BDC EMC")[0],
            Operation::BeginMarked {
                tag: Name::new(""),
                properties: None
            }
        );
    }

    #[test]
    fn inline_images_survive_even_with_ei_in_their_data() {
        let operations = parse(b"BI /W 3 /H 2 /BPC 8 /CS /G ID \nEI Q EI Q");
        assert_eq!(operations.len(), 2, "{operations:?}");
        let written = write_operations(&operations);
        let again = parse(&written);
        assert_eq!(again.len(), 2, "{again:?}");
        let (Operation::InlineImage(before), Operation::InlineImage(after)) =
            (&operations[0], &again[0])
        else {
            panic!("images");
        };
        assert_eq!(before.data, after.data);
        assert_eq!(before.dict.get("Width"), after.dict.get("Width"));
    }

    #[test]
    fn text_modes_have_the_numbers_of_the_standard() {
        for number in 0..8 {
            let mode = TextMode::from_number(number).expect("a mode");
            assert_eq!(i64::from(mode.number()), number);
        }
        assert_eq!(TextMode::from_number(8), None);
        assert_eq!(TextMode::from_number(-1), None);
        let mode = TextMode::from_number(6).expect("a mode");
        assert!(mode.fills() && mode.strokes() && mode.clips);
    }
}
