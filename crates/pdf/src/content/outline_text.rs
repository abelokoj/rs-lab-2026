//! Turning text into paths, for output that must not depend on fonts.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind, Converter};
use rupdf_core::{Matrix, Path, PathSegment, Point};
use rupdf_display::{FillRule, LineCap, LineJoin};
use rupdf_font::GlyphId;

use super::error::ContentError;
use super::operation::{
    Operation, OperationParser, PaintTarget, PathPainting, TextMode, write_operations,
};
use super::rewrite::{ContentFilter, FilterContext, Step, StreamKind};
use super::state::CurrentColor;
use crate::resource::{Loader, PdfFont};
use crate::syntax::{Dict, Object, Stream};

/// Half the width of the bounding box of a glyph, which is not to be clipped.
const GLYPH_REACH: i64 = 10_000_000;

/// A [`ContentFilter`] that draws text as paths.
///
/// The page looks the same without its fonts, but its text can no longer be selected or searched.
/// Invisible text goes away. Glyphs of Type 3 fonts become forms. Glyphs without an outline, such
/// as bitmaps, are left out with a warning.
///
/// See [`rewrite_pages`](super::rewrite_pages) for how to use a filter.
#[derive(Debug, Default)]
pub struct TextOutliner {
    /// Outlines that clip at the end of their text object, with the depth of the stream.
    clips: Vec<(usize, Path)>,
    glyphs: HashMap<GlyphKey, GlyphForm>,
    has_warned: bool,
}

/// The addresses of a Type 3 font and of the resources it borrows, and a glyph.
type GlyphKey = (usize, usize, GlyphId);

/// A glyph of a Type 3 font as a form.
#[derive(Debug)]
struct GlyphForm {
    form: Arc<Stream>,
    /// Whether it takes the color of the text.
    is_shape: bool,
    /// Keep the addresses in the key from being used again.
    _font: Arc<PdfFont>,
    _resources: Arc<Dict>,
}

impl TextOutliner {
    /// Creates the filter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns what draws the glyphs of an operation that shows text.
    fn outline(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Vec<Operation> {
        let mut text = context.state().text.clone();
        let Some(font) = text.font.clone() else {
            return Vec::new();
        };
        if font.is_type3() {
            return self.draw_glyphs(operation, &font, context);
        }
        let mode = text.mode;
        let mut outlines = Path::new();
        let mut is_incomplete = false;
        text.show(operation, |code, matrix| {
            let (Some(font), Some(glyph)) = (font.font(), code.glyph) else {
                return;
            };
            match font.outline(glyph) {
                Some(outline) => {
                    outlines.append(&outline.transformed(matrix));
                }
                None => is_incomplete = true,
            }
        });
        if is_incomplete && !self.has_warned {
            self.has_warned = true;
            let message = format!("some glyphs of {} have no outline", font.name());
            context.loader().diagnostics().warn(message);
        }
        if mode.clips {
            self.add_clip(&outlines, context.depth());
        }
        // shortcut: text that is shown by several operators and is not opaque is no longer
        // knocked out as a whole, until a filter can put a group around a text object.
        let mut out = Vec::new();
        if let Some(painting) = painting(mode)
            && !outlines.is_empty()
        {
            add_path(&mut out, &outlines);
            out.push(Operation::PaintPath(painting));
        }
        out
    }

    fn add_clip(&mut self, outlines: &Path, depth: usize) {
        match self.clips.last_mut() {
            Some((known, clip)) if *known == depth => {
                clip.append(outlines);
            }
            _ => self.clips.push((depth, outlines.clone())),
        }
    }

    /// Returns what clips to the text shown in the text object that ends.
    fn clip(&mut self, depth: usize) -> Vec<Operation> {
        let Some((_, clip)) = self.clips.pop_if(|(known, _)| *known == depth) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if clip.is_empty() {
            // Nothing but spaces: nothing shows any more.
            out.push(Operation::Rectangle {
                origin: Point::new(0.0, 0.0),
                width: 0.0,
                height: 0.0,
            });
        } else {
            add_path(&mut out, &clip);
        }
        out.push(Operation::Clip(FillRule::NonZero));
        out.push(Operation::PaintPath(PathPainting::Discard));
        out
    }

    /// Draws glyphs of a Type 3 font as forms.
    fn draw_glyphs(
        &mut self,
        operation: &Operation,
        font: &Arc<PdfFont>,
        context: &mut FilterContext<'_>,
    ) -> Vec<Operation> {
        let state = context.state();
        let mut text = state.text.clone();
        if !text.mode.fills() && !text.mode.strokes() {
            return Vec::new();
        }
        let mut out = Vec::new();
        text.show(operation, |code, matrix| {
            let Some(glyph) = code.glyph else {
                return;
            };
            let Some(form) = self.glyph_form(font, glyph, context) else {
                return;
            };
            let is_shape = form.is_shape;
            let name = context.add_form(Arc::clone(&form.form));
            out.extend([Operation::Save, Operation::Concat(matrix)]);
            if is_shape {
                // All of the glyph has the color for filling.
                out.extend(stroke_like(&state.fill));
            }
            out.extend([Operation::XObject(name), Operation::Restore]);
        });
        out
    }

    fn glyph_form(
        &mut self,
        font: &Arc<PdfFont>,
        glyph: GlyphId,
        context: &FilterContext<'_>,
    ) -> Option<&GlyphForm> {
        let type3 = font.type3()?;
        let outside = context.resources();
        let outside_key = match type3.resources {
            Some(_) => 0,
            None => Arc::as_ptr(&outside) as usize,
        };
        let key = (Arc::as_ptr(font) as usize, outside_key, glyph);
        Some(match self.glyphs.entry(key) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(free) => {
                let procedure = type3.procedure(glyph)?;
                let resources = match &type3.resources {
                    Some(own) => Arc::new(own.clone()),
                    None => outside,
                };
                let (form, is_shape) =
                    form_from_glyph(context.loader(), &procedure, type3.matrix, &resources);
                free.insert(GlyphForm {
                    form: Arc::new(form),
                    is_shape,
                    _font: Arc::clone(font),
                    _resources: resources,
                })
            }
        })
    }
}

impl ContentFilter for TextOutliner {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        Ok(match operation {
            Operation::BeginText => {
                // An earlier text object may lack its end; flush any pending text clip.
                let clip = self.clip(context.depth());
                if clip.is_empty() {
                    Step::Drop
                } else {
                    Step::Replace(clip)
                }
            }
            Operation::CharSpacing(_)
            | Operation::WordSpacing(_)
            | Operation::HorizontalScale(_)
            | Operation::Leading(_)
            | Operation::Font { .. }
            | Operation::TextMode(_)
            | Operation::Rise(_)
            | Operation::MoveText(_)
            | Operation::MoveTextSetLeading(_)
            | Operation::TextMatrix(_)
            | Operation::NextLine => Step::Drop,
            Operation::EndText => Step::Replace(self.clip(context.depth())),
            _ if operation.shows_text() => Step::Replace(self.outline(operation, context)),
            _ => Step::Keep,
        })
    }

    fn enters(&self, kind: StreamKind) -> bool {
        // Glyphs come in as forms.
        kind != StreamKind::Glyph
    }

    fn needs_position(&self) -> bool {
        false
    }

    fn finish(
        &mut self,
        operations: Vec<Operation>,
        context: &mut FilterContext<'_>,
    ) -> Result<Vec<Operation>, ContentError> {
        // A text object without an end does not clip.
        let depth = context.depth();
        self.clips.retain(|(known, _)| *known < depth);
        Ok(operations)
    }
}

const fn painting(mode: TextMode) -> Option<PathPainting> {
    match (mode.fills(), mode.strokes()) {
        (true, false) => Some(PathPainting::Fill(FillRule::NonZero)),
        (false, true) => Some(PathPainting::Stroke),
        (true, true) => Some(PathPainting::FillStroke(FillRule::NonZero)),
        (false, false) => None,
    }
}

/// Adds the operators that build a path.
fn add_path(out: &mut Vec<Operation>, path: &Path) {
    out.extend(path.segments().iter().map(|segment| match *segment {
        PathSegment::MoveTo(to) => Operation::MoveTo(to),
        PathSegment::LineTo(to) => Operation::LineTo(to),
        PathSegment::CurveTo(first, second, to) => Operation::CurveTo(first, second, to),
        PathSegment::Close => Operation::ClosePath,
    }));
}

/// Returns an operator that gives strokes the color for filling.
fn stroke_like(fill: &CurrentColor) -> Option<Operation> {
    // shortcut: strokes of glyphs keep the color for stroking when the text is filled with a
    // pattern, until patterns can be selected without knowing their name in the resources.
    if fill.pattern.is_some() {
        return None;
    }
    let space = fill.color_space()?;
    let target = PaintTarget::Stroke;
    let color = &fill.components;
    match (space.kind(), &color[..]) {
        (ColorSpaceKind::Gray, [level]) => Some(Operation::Gray(target, *level)),
        (ColorSpaceKind::Cmyk, [c, m, y, k]) => Some(Operation::Cmyk(target, [*c, *m, *y, *k])),
        _ => {
            let rgb = ColorSpace::device_rgb();
            let converter = Converter::new(space, &rgb, ColorParams::default()).ok()?;
            let mut components = [0.0; 3];
            converter.convert(color, &mut components);
            Some(Operation::Rgb(target, components))
        }
    }
}

/// Makes a form from a glyph description. Also returns whether it takes the color of the text.
fn form_from_glyph(
    loader: &Loader,
    procedure: &Stream,
    matrix: Matrix,
    resources: &Arc<Dict>,
) -> (Stream, bool) {
    let content = loader.file().stream_bytes(procedure).data;
    let mut is_shape = false;
    // Glyphs do not inherit how lines look, but forms do.
    let mut operations = vec![
        Operation::LineWidth(1.0),
        Operation::LineCap(LineCap::Butt),
        Operation::LineJoin(LineJoin::Miter),
        Operation::MiterLimit(10.0),
        Operation::Dash {
            lengths: Arc::default(),
            phase: 0.0,
        },
    ];
    for operation in OperationParser::new(&content, loader.limits().max_depth) {
        match operation {
            Operation::GlyphShape { .. } => is_shape = true,
            Operation::GlyphWidth(_) => {}
            _ if is_shape && operation.color_target().is_some() => {}
            _ => operations.push(operation),
        }
    }

    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Form"));
    let bbox = [-GLYPH_REACH, -GLYPH_REACH, GLYPH_REACH, GLYPH_REACH];
    dict.set("BBox", bbox.map(Object::from).to_vec());
    let matrix = [matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f];
    let matrix = matrix.map(|value| Object::from(f64::from(value)));
    dict.set("Matrix", matrix.to_vec());
    dict.set("Resources", Object::Dict(Arc::clone(resources)));
    // Parts of a glyph do not show through each other.
    let mut group = Dict::new();
    group.set("S", Object::name("Transparency"));
    dict.set("Group", group);
    (Stream::new(dict, write_operations(&operations)), is_shape)
}
