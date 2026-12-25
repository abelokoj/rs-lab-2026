//! Drawing events as text.

use std::fmt::Write as _;
use std::io::Write;

use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::number::format_real_f32;
use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};

use crate::{
    Backdrop, Device, DeviceError, Event, FillRule, Image, ImageKind, MaskKind, MeshPart, Paint,
    ShadingKind, StrokeStyle, Text,
};

/// Writes each event as an XML element, for finding out how a page is drawn.
#[derive(Debug)]
pub struct TraceDevice<W> {
    output: W,
    depth: usize,
}

/// Deepest indentation; hostile pages can nest much deeper.
const MAX_INDENT: usize = 32;

impl<W: Write> TraceDevice<W> {
    /// Creates a device that writes to `output`.
    #[must_use]
    pub const fn new(output: W) -> Self {
        Self { output, depth: 0 }
    }

    /// Returns the output.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.output
    }

    fn write(&mut self, element: &Element) -> Result<(), DeviceError> {
        let indent = "    ".repeat(self.depth.min(MAX_INDENT));
        let Element {
            name,
            attributes,
            children,
        } = element;
        if children.is_empty() {
            writeln!(self.output, "{indent}<{name}{attributes}/>")?;
        } else {
            writeln!(self.output, "{indent}<{name}{attributes}>")?;
            for child in children {
                writeln!(self.output, "{indent}    {child}")?;
            }
            writeln!(self.output, "{indent}</{name}>")?;
        }
        Ok(())
    }

    fn open(&mut self, element: &Element) -> Result<(), DeviceError> {
        let indent = "    ".repeat(self.depth.min(MAX_INDENT));
        writeln!(
            self.output,
            "{indent}<{}{}>",
            element.name, element.attributes
        )?;
        self.depth += 1;
        Ok(())
    }

    fn close(&mut self, name: &str) -> Result<(), DeviceError> {
        self.depth = self.depth.saturating_sub(1);
        let indent = "    ".repeat(self.depth.min(MAX_INDENT));
        writeln!(self.output, "{indent}</{name}>")?;
        Ok(())
    }
}

impl<W: Write> Device for TraceDevice<W> {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        match event {
            Event::FillPath {
                path,
                rule,
                transform,
                paint,
            } => self.write(
                &Element::new("fill_path")
                    .rule(*rule)
                    .paint(paint)
                    .matrix(*transform)
                    .path(path),
            ),
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => self.write(
                &Element::new("stroke_path")
                    .stroke(style)
                    .paint(paint)
                    .matrix(*transform)
                    .path(path),
            ),
            Event::ClipPath {
                path,
                rule,
                transform,
            } => self.write(
                &Element::new("clip_path")
                    .rule(*rule)
                    .matrix(*transform)
                    .path(path),
            ),
            Event::ClipStrokePath {
                path,
                style,
                transform,
            } => self.write(
                &Element::new("clip_stroke_path")
                    .stroke(style)
                    .matrix(*transform)
                    .path(path),
            ),
            Event::FillText {
                text,
                transform,
                paint,
            } => self.write(
                &Element::new("fill_text")
                    .paint(paint)
                    .matrix(*transform)
                    .text(text),
            ),
            Event::StrokeText {
                text,
                style,
                transform,
                paint,
            } => self.write(
                &Element::new("stroke_text")
                    .stroke(style)
                    .paint(paint)
                    .matrix(*transform)
                    .text(text),
            ),
            Event::ClipText { text, transform } => {
                self.write(&Element::new("clip_text").matrix(*transform).text(text))
            }
            Event::ClipStrokeText {
                text,
                style,
                transform,
            } => self.write(
                &Element::new("clip_stroke_text")
                    .stroke(style)
                    .matrix(*transform)
                    .text(text),
            ),
            Event::IgnoreText { text, transform } => {
                self.write(&Element::new("ignore_text").matrix(*transform).text(text))
            }
            Event::FillShading {
                shading,
                transform,
                alpha,
                params,
            } => {
                let element = Element::new("fill_shading")
                    .number("alpha", *alpha)
                    .params(*params)
                    .space(&shading.space)
                    .matrix(shading.matrix.concat(*transform));
                self.write(&element.shading(&shading.kind))
            }
            Event::FillImage {
                image,
                transform,
                alpha,
                params,
            } => self.write(
                &Element::new("fill_image")
                    .number("alpha", *alpha)
                    .params(*params)
                    .image(image)
                    .matrix(*transform),
            ),
            Event::FillStencil {
                image,
                transform,
                paint,
            } => self.write(
                &Element::new("fill_stencil")
                    .paint(paint)
                    .image(image)
                    .matrix(*transform),
            ),
            Event::ClipStencil { image, transform } => {
                self.write(&Element::new("clip_stencil").image(image).matrix(*transform))
            }
            Event::PopClip => self.write(&Element::new("pop_clip")),
            Event::BeginMask(mask) => {
                let element = Element::new("mask")
                    .rect("area", mask.area)
                    .matrix(mask.transform)
                    .word("transfer", yes_no(mask.transfer.is_some()));
                self.open(&match &mask.kind {
                    MaskKind::Alpha => element.word("kind", "alpha"),
                    MaskKind::Luminosity(backdrop) => {
                        let element = element.word("kind", "luminosity");
                        match backdrop {
                            Some(Backdrop { space, components }) => {
                                element.space(space).numbers("backdrop", components)
                            }
                            None => element,
                        }
                    }
                })
            }
            Event::EndMask => self.close("mask"),
            Event::BeginGroup(group) => {
                let mut element = Element::new("group")
                    .rect("area", group.area)
                    .matrix(group.transform)
                    .word("isolated", yes_no(group.isolated))
                    .word("knockout", yes_no(group.knockout))
                    .word("blend", group.blend_mode.name())
                    .number("alpha", group.alpha);
                if let Some(space) = &group.space {
                    element = element.space(space);
                }
                self.open(&element)
            }
            Event::EndGroup => self.close("group"),
            Event::BeginTile(tile) => self.open(
                &Element::new("tile")
                    .rect("area", tile.area)
                    .rect("cell", tile.cell)
                    .number("x_step", tile.x_step)
                    .number("y_step", tile.y_step)
                    .matrix(tile.transform),
            ),
            Event::EndTile => self.close("tile"),
            Event::SetHints(hints) => self
                .write(&Element::new("hints").word("image_fit", &format!("{:?}", hints.image_fit))),
            Event::SetDefaultColorSpaces(defaults) => {
                let mut element = Element::new("default_color_spaces");
                for (name, space) in [
                    ("gray", &defaults.gray),
                    ("rgb", &defaults.rgb),
                    ("cmyk", &defaults.cmyk),
                    ("output_intent", &defaults.output_intent),
                ] {
                    if let Some(space) = space {
                        element = element.word(name, &space_name(space));
                    }
                }
                self.write(&element)
            }
            // Layers, structure, and metatext may overlap groups, so they are not nested.
            Event::BeginLayer(name) => self.write(&Element::new("begin_layer").word("name", name)),
            Event::EndLayer => self.write(&Element::new("end_layer")),
            Event::BeginStructure { role, name, index } => self.write(
                &Element::new("begin_structure")
                    .word("role", role.map_or("", |role| role.name()))
                    .word("name", name)
                    .word("index", &index.to_string()),
            ),
            Event::EndStructure => self.write(&Element::new("end_structure")),
            Event::BeginMetatext { kind, text } => self.write(
                &Element::new("begin_metatext")
                    .word("kind", &format!("{kind:?}"))
                    .word("text", text),
            ),
            Event::EndMetatext => self.write(&Element::new("end_metatext")),
        }
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        self.output.flush()?;
        Ok(())
    }
}

const fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn space_name(space: &ColorSpace) -> String {
    let kind = format!("{:?}", space.kind());
    if space.colorants().is_empty() {
        kind
    } else {
        format!("{kind}({})", space.colorants().join(","))
    }
}

fn join(values: impl IntoIterator<Item = f32>) -> String {
    let values: Vec<String> = values.into_iter().map(format_real_f32).collect();
    values.join(" ")
}

/// Escapes text for use inside a quoted attribute.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // XML 1.0 cannot hold these at all.
            c if c.is_control() && !matches!(c, '\t' | '\n' | '\r') => out.push('\u{FFFD}'),
            '\t' | '\n' | '\r' => {
                out.push_str("&#");
                out.push_str(&u32::from(c).to_string());
                out.push(';');
            }
            c => out.push(c),
        }
    }
    out
}

/// One XML element under construction.
struct Element {
    name: &'static str,
    attributes: String,
    children: Vec<String>,
}

impl Element {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            attributes: String::new(),
            children: Vec::new(),
        }
    }

    fn word(mut self, name: &str, value: &str) -> Self {
        write!(self.attributes, " {name}=\"{}\"", escape(value))
            .expect("writing to a string cannot fail");
        self
    }

    fn number(self, name: &str, value: f32) -> Self {
        self.word(name, &format_real_f32(value))
    }

    fn numbers(self, name: &str, values: &[f32]) -> Self {
        self.word(name, &join(values.iter().copied()))
    }

    fn rect(self, name: &str, area: Rect) -> Self {
        if area.is_infinite() {
            return self.word(name, "infinite");
        }
        self.numbers(name, &[area.x0, area.y0, area.x1, area.y1])
    }

    fn matrix(self, m: Matrix) -> Self {
        self.numbers("transform", &[m.a, m.b, m.c, m.d, m.e, m.f])
    }

    fn rule(self, rule: FillRule) -> Self {
        self.word(
            "winding",
            match rule {
                FillRule::NonZero => "nonzero",
                FillRule::EvenOdd => "evenodd",
            },
        )
    }

    fn space(self, space: &ColorSpace) -> Self {
        self.word("space", &space_name(space))
    }

    /// Writes only the settings that differ from the defaults.
    fn params(mut self, params: ColorParams) -> Self {
        let default = ColorParams::default();
        if params.intent != default.intent {
            self = self.word("intent", &format!("{:?}", params.intent));
        }
        if params.black_point != default.black_point {
            self = self.word("black_point", &format!("{:?}", params.black_point));
        }
        if params.overprint != default.overprint {
            self = self.word("overprint", &format!("{:?}", params.overprint));
        }
        self
    }

    fn paint(self, paint: &Paint) -> Self {
        self.space(&paint.space)
            .numbers("color", &paint.components)
            .number("alpha", paint.alpha)
            .params(paint.params)
    }

    fn stroke(self, style: &StrokeStyle) -> Self {
        let caps = format!(
            "{:?} {:?} {:?}",
            style.start_cap, style.dash_cap, style.end_cap
        );
        let element = self
            .number("width", style.width)
            .number("miter_limit", style.miter_limit)
            .word("caps", &caps)
            .word("join", &format!("{:?}", style.join));
        if style.dashes.is_empty() {
            element
        } else {
            element
                .number("dash_phase", style.dash_phase)
                .numbers("dashes", &style.dashes)
        }
    }

    fn image(self, image: &Image) -> Self {
        let kind = match image.kind() {
            ImageKind::Color(space) => space_name(space),
            ImageKind::Stencil => "Stencil".to_owned(),
        };
        self.word("space", &kind)
            .word("width", &image.width().to_string())
            .word("height", &image.height().to_string())
            .word("bits", &image.bits_per_component().to_string())
            .word("soft_mask", yes_no(image.soft_mask().is_some()))
    }

    fn path(mut self, path: &Path) -> Self {
        let line = |name: &str, points: &[Point]| {
            let values = join(points.iter().flat_map(|point| [point.x, point.y]));
            format!("<{name} to=\"{values}\"/>")
        };
        self.children
            .extend(path.segments().iter().map(|segment| match *segment {
                PathSegment::MoveTo(point) => line("move", &[point]),
                PathSegment::LineTo(point) => line("line", &[point]),
                PathSegment::CurveTo(first, second, end) => line("curve", &[first, second, end]),
                PathSegment::Close => "<close/>".to_owned(),
            }));
        self
    }

    fn text(mut self, text: &Text) -> Self {
        for span in &text.spans {
            let m = span.matrix;
            self.children.push(format!(
                "<span font=\"{}\" mode=\"{:?}\" bidi=\"{}\" transform=\"{}\">",
                escape(span.font.name()),
                span.writing_mode,
                span.bidi_level,
                join([m.a, m.b, m.c, m.d]),
            ));
            for glyph in &span.glyphs {
                self.children.push(format!(
                    "    <g text=\"{}\" glyph=\"{}\" x=\"{}\" y=\"{}\" advance=\"{}\"/>",
                    escape(span.glyph_text(glyph)),
                    glyph.id.map_or_else(String::new, |id| id.0.to_string()),
                    format_real_f32(glyph.origin.x),
                    format_real_f32(glyph.origin.y),
                    format_real_f32(glyph.advance),
                ));
            }
            self.children.push("</span>".to_owned());
        }
        self
    }

    fn shading(self, kind: &ShadingKind) -> Self {
        match kind {
            ShadingKind::Function { domain, .. } => {
                self.word("kind", "function").rect("domain", *domain)
            }
            ShadingKind::Axial {
                start,
                end,
                extend_start,
                extend_end,
                ..
            } => self
                .word("kind", "axial")
                .numbers("line", &[start.x, start.y, end.x, end.y])
                .word("extend_start", yes_no(*extend_start))
                .word("extend_end", yes_no(*extend_end)),
            ShadingKind::Radial {
                start,
                start_radius,
                end,
                end_radius,
                extend_start,
                extend_end,
                ..
            } => self
                .word("kind", "radial")
                .numbers("from", &[start.x, start.y, *start_radius])
                .numbers("to", &[end.x, end.y, *end_radius])
                .word("extend_start", yes_no(*extend_start))
                .word("extend_end", yes_no(*extend_end)),
            ShadingKind::Mesh(mesh) => {
                let patches = mesh
                    .parts
                    .iter()
                    .filter(|part| matches!(part, MeshPart::Patch { .. }))
                    .count();
                self.word("kind", "mesh")
                    .word("patches", &patches.to_string())
                    .word("triangles", &(mesh.parts.len() - patches).to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn events_are_written_as_elements() {
        let mut path = Path::new();
        path.move_to(Point::new(1.0, 2.0));
        path.line_to(Point::new(3.5, 4.0));
        let mut device = TraceDevice::new(Vec::new());
        device
            .event(&Event::ClipPath {
                path: Arc::new(path),
                rule: FillRule::EvenOdd,
                transform: Matrix::IDENTITY,
            })
            .expect("writing to memory cannot fail");
        let text = String::from_utf8(device.into_inner()).expect("output is UTF-8");
        assert_eq!(
            text,
            "<clip_path winding=\"evenodd\" transform=\"1 0 0 1 0 0\">\n    \
             <move to=\"1 2\"/>\n    <line to=\"3.5 4\"/>\n</clip_path>\n"
        );
    }

    #[test]
    fn names_are_escaped() {
        assert_eq!(escape("a<b>&\"\0\n"), "a&lt;b&gt;&amp;&quot;\u{FFFD}&#10;");
    }
}
