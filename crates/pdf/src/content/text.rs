//! Showing text (ISO 32000-2, 9.4).

use std::mem;
use std::sync::Arc;

use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{BlendMode, Event, GlyphProgram, Group, Text, TextFont, TextSpan};
use rupdf_font::WritingMode;

use super::interpret::Interpreter;
use super::operation::{GlyphPainting, Operation, TextMode};
use super::paint::Shape;
use super::type3::{GlyphKind, NoGlyphs};
use crate::resource::{CharCode, PdfFont};

/// Glyphs that are painted by one event.
pub(super) struct Run {
    text: Text,
    mode: TextMode,
    knockout: bool,
    glyphs: usize,
    /// Font of the last span.
    font: Arc<PdfFont>,
}

/// Glyphs that wait for `ET` to be added to the clip.
pub(super) struct TextClip {
    text: Arc<Text>,
    transform: Matrix,
}

/// Glyphs of a text object that must not show through each other.
pub(super) struct TextGroup {
    /// Where the events of the group begin.
    start: usize,
    glyphs: usize,
}

impl Interpreter<'_> {
    /// Handles an operator that shows text.
    pub(super) fn show_text(&mut self, operation: &Operation) {
        let Some(font) = self.state().text.font.clone() else {
            return;
        };
        let program = font.is_type3().then(|| self.program(&font));
        let text_font = match (&program, font.font()) {
            (Some(program), _) => TextFont::Program(Arc::clone(program) as Arc<dyn GlyphProgram>),
            (None, Some(font)) => TextFont::Font(font.clone()),
            // Only the text is known.
            (None, None) => TextFont::Program(Arc::new(NoGlyphs::new(font.name()))),
        };
        // The text state is taken out while it advances, because glyphs may be content too.
        let mut text = mem::take(&mut self.state_mut().text);
        let knockout = text.knockout;
        let font_size = text.size;
        let word_spacing = match operation {
            Operation::NextLineShowSpaced { word_spacing, .. } => *word_spacing,
            _ => text.word_spacing,
        };
        let mut mode = text.mode;
        if program.is_some() {
            // The rendering mode does not apply, except that text can be invisible.
            mode.clips = false;
            if mode.painting != GlyphPainting::Invisible {
                mode.painting = GlyphPainting::Fill;
            }
        }
        text.show(operation, |code, matrix| {
            if self.stopped.is_some() {
                return;
            }
            let mut mode = mode;
            if let (Some(program), Some(glyph)) = (&program, code.glyph)
                && mode.painting != GlyphPainting::Invisible
                && self.glyph_kind(program, glyph) == GlyphKind::Mixed
            {
                // The glyph mixes the text color with its own, which a glyph program cannot.
                self.flush_text();
                self.draw_glyph(program, glyph, matrix);
                mode.painting = GlyphPainting::Invisible;
            }
            self.add_glyph(
                &font,
                &text_font,
                code,
                matrix,
                (mode, knockout),
                (font_size, word_spacing),
            );
        });
        self.state_mut().text = text;
    }

    fn add_glyph(
        &mut self,
        font: &Arc<PdfFont>,
        text_font: &TextFont,
        code: &CharCode,
        matrix: Matrix,
        (mode, knockout): (TextMode, bool),
        (font_size, word_spacing): (f32, f32),
    ) {
        if self.frame.run.as_ref().is_some_and(|run| run.mode != mode) {
            self.flush_text();
        }
        let language = self.tags.language();
        let linear = Matrix {
            e: 0.0,
            f: 0.0,
            ..matrix
        };
        let run = self.frame.run.get_or_insert_with(|| Run {
            text: Text::default(),
            mode,
            knockout,
            glyphs: 0,
            font: Arc::clone(font),
        });
        let last = run.text.spans.last();
        let continues = Arc::ptr_eq(&run.font, font)
            && last.is_some_and(|span| span.matrix == linear && span.language == language);
        if !continues {
            let mut span = TextSpan::new(text_font.clone(), linear, font.writing_mode());
            span.language = language;
            run.text.spans.push(span);
            run.font = Arc::clone(font);
        }
        // The advance is measured in the em of the glyph, which may be drawn narrower.
        // For single-byte space (`0x20`) representing `' '`, include `Tw` in the span's space
        // advance so text extraction sees the true visual span of the space glyph.
        let advance = match (font.writing_mode(), &code.vertical) {
            (WritingMode::Vertical, Some(vertical)) => -vertical.advance,
            _ => {
                let mut width = code.width;
                if code.is_space && code.text.as_ref() == " " && font_size.abs() > 1e-6 {
                    width = (width + word_spacing / font_size).max(0.0);
                }
                if code.scale_x > 0.0 {
                    width / code.scale_x
                } else {
                    width
                }
            }
        };
        if let Some(span) = run.text.spans.last_mut() {
            let origin = Point::new(matrix.e, matrix.f);
            span.push(code.glyph, origin, advance, code.code, code.text.as_ref());
            run.glyphs += 1;
        }
    }

    /// Records the glyphs shown since the last call.
    pub(super) fn flush_text(&mut self) {
        let Some(run) = self.frame.run.take() else {
            return;
        };
        let text = Arc::new(run.text);
        let transform = self.state().ctm;
        let style = Arc::clone(&self.state().line);
        if self.hidden == 0 {
            if run.mode.painting == GlyphPainting::Invisible {
                self.sync_tags();
                self.emit(Event::IgnoreText {
                    text: Arc::clone(&text),
                    transform,
                });
            } else {
                self.enter_text_group(run.mode, run.knockout, run.glyphs);
                let fill = run.mode.fills().then(|| Shape::Text(Arc::clone(&text)));
                let stroke = run.mode.strokes().then(|| Shape::StrokeText {
                    text: Arc::clone(&text),
                    style: Arc::clone(&style),
                });
                self.paint_shapes(fill.as_ref(), stroke.as_ref(), transform);
            }
        }
        if run.mode.clips {
            self.frame.text_clips.push(TextClip { text, transform });
        }
    }

    /// Starts to collect the glyphs of a text object if they could show through each other.
    fn enter_text_group(&mut self, mode: TextMode, knockout: bool, glyphs: usize) {
        if let Some(group) = &mut self.frame.text_group {
            group.glyphs += glyphs;
            return;
        }
        let state = self.state();
        let is_opaque = state.blend_mode == BlendMode::Normal
            && state.soft_mask.is_none()
            && !(mode.fills() && state.fill_alpha < 1.0)
            && !(mode.strokes() && state.stroke_alpha < 1.0);
        if !knockout || is_opaque {
            return;
        }
        self.close_mask();
        self.frame.text_group = Some(TextGroup {
            start: self.events.len(),
            glyphs,
        });
    }

    /// Puts the collected glyphs in a knockout group, where the last of them wins.
    pub(super) fn end_text_group(&mut self) {
        let Some(group) = self.frame.text_group.take() else {
            return;
        };
        self.close_mask();
        if group.glyphs < 2 {
            return;
        }
        let events = self.events.get(group.start..).unwrap_or_default();
        let area = events
            .iter()
            .fold(Rect::INVALID, |area, event| area.enclose(event.bounds()));
        self.uses_transparency = true;
        let begin = Event::BeginGroup(Arc::new(Group {
            area: self.group_area(area),
            transform: Matrix::IDENTITY,
            space: None,
            isolated: false,
            knockout: true,
            blend_mode: BlendMode::Normal,
            alpha: 1.0,
        }));
        self.events
            .insert(group.start.min(self.events.len()), begin);
        self.emit(Event::EndGroup);
    }

    /// Ends a text object: the glyphs shown in a clipping mode narrow the clip together.
    pub(super) fn end_text(&mut self) {
        self.end_text_group();
        let clips = mem::take(&mut self.frame.text_clips);
        let Some(first) = clips.first() else {
            return;
        };
        let transform = first.transform;
        // Glyphs that were only outlined clip to their inside too (ISO 32000-2, 9.3.6).
        let text = if clips.len() == 1 {
            Arc::clone(&first.text)
        } else {
            Arc::new(join(&clips, transform))
        };
        self.push_clip(Shape::Text(text).clip(transform));
    }
}

/// Joins texts into one in the space that `transform` maps to the page.
fn join(clips: &[TextClip], transform: Matrix) -> Text {
    let inverse = transform.invert().unwrap_or_default();
    let mut joined = Text::default();
    for clip in clips {
        let change = clip.transform.concat(inverse);
        for span in &clip.text.spans {
            let mut span = span.clone();
            if clip.transform != transform {
                span.matrix = span.matrix.concat(change);
                (span.matrix.e, span.matrix.f) = (0.0, 0.0);
                for glyph in &mut span.glyphs {
                    glyph.origin = change.transform_point(glyph.origin);
                }
            }
            joined.spans.push(span);
        }
    }
    joined
}
