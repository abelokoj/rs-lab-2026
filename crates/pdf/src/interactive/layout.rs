//! Lays out styled text: line breaks, direction, alignment, and the places of the caret.

use std::ops::Range;

use rupdf_core::text::{BaseDirection, BidiParagraph, BreakKind, line_breaks};
use rupdf_core::{Matrix, Rect};
use rupdf_font::ShapeDirection;

use super::canvas::{Canvas, Paint};
use super::fonts::{Face, Fonts, Glyph, same_face};
use super::style::{Color, TextAlign};
use crate::syntax::{Edit, Object, PdfString};

/// The least height of a line, relative to the size of its text.
const LINE_HEIGHT: f32 = 1.15;

/// How far artificial italics lean, about 12 degrees.
const SLANT: f32 = 0.212_56;

/// The line around letters that makes them look bold, relative to the size of the text.
const EMBOLDEN: f32 = 0.03;

/// How a stretch of text looks.
#[derive(Debug, Clone)]
pub(super) struct TextStyle {
    pub(super) face: Face,
    /// In points.
    pub(super) size: f32,
    pub(super) color: Color,
    pub(super) underline: bool,
    pub(super) strikeout: bool,
    /// How far the text is above the baseline, in points.
    pub(super) rise: f32,
    /// Extra space after each character, in points.
    pub(super) spacing: f32,
}

impl TextStyle {
    pub(super) fn new(face: Face, size: f32, color: Color) -> Self {
        Self {
            face,
            size,
            color,
            underline: false,
            strikeout: false,
            rise: 0.0,
            spacing: 0.0,
        }
    }
}

/// Text in one style.
#[derive(Debug, Clone)]
pub(super) struct Span {
    pub(super) text: String,
    pub(super) style: TextStyle,
}

/// Text between two line ends.
#[derive(Debug, Clone)]
pub(super) struct Paragraph {
    pub(super) spans: Vec<Span>,
    /// The style of a paragraph without text.
    pub(super) base: TextStyle,
    pub(super) align: TextAlign,
    pub(super) direction: BaseDirection,
    /// The distance of baselines; `None` takes it from the fonts.
    pub(super) line_height: Option<f32>,
    /// Space at the left and right.
    pub(super) margins: (f32, f32),
    /// Space above and below.
    pub(super) gaps: (f32, f32),
}

impl Paragraph {
    pub(super) fn plain(text: &str, style: TextStyle, align: TextAlign) -> Self {
        Self {
            spans: vec![Span {
                text: text.to_owned(),
                style: style.clone(),
            }],
            base: style,
            align,
            direction: BaseDirection::Auto,
            line_height: None,
            margins: (0.0, 0.0),
            gaps: (0.0, 0.0),
        }
    }

    /// Makes a paragraph of each line of a text.
    pub(super) fn lines(text: &str, style: &TextStyle, align: TextAlign) -> Vec<Self> {
        text.split('\n')
            .map(|line| Self::plain(line, style.clone(), align))
            .collect()
    }
}

/// Glyphs in one style and direction.
#[derive(Debug, Clone)]
struct Run {
    /// The left edge, from the left edge of the layout.
    x: f32,
    width: f32,
    style: TextStyle,
    glyphs: Vec<Glyph>,
    range: Range<usize>,
    is_rtl: bool,
}

#[derive(Debug, Clone)]
struct Line {
    range: Range<usize>,
    /// The distance of the baseline from the top of the layout.
    baseline: f32,
    top: f32,
    bottom: f32,
    /// Where the caret goes in a line without text.
    x: f32,
    runs: Vec<Run>,
}

/// Text with a place for every glyph. The origin is the top left corner, with y pointing down.
#[derive(Debug, Clone, Default)]
pub(super) struct TextLayout {
    /// The paragraphs, joined by line feeds. All offsets count in this text.
    text: String,
    lines: Vec<Line>,
    /// The width of the longest line.
    pub(super) width: f32,
    pub(super) height: f32,
}

/// Where the caret stands, in the coordinates of the layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CaretPlace {
    pub(super) x: f32,
    pub(super) top: f32,
    pub(super) bottom: f32,
}

/// Lays out paragraphs in a column of this width. Without a width, lines end only where
/// paragraphs do.
pub(super) fn lay_out(
    fonts: &mut Fonts,
    paragraphs: &[Paragraph],
    width: Option<f32>,
) -> TextLayout {
    let mut layout = TextLayout::default();
    for (index, paragraph) in paragraphs.iter().enumerate() {
        if index > 0 {
            layout.text.push('\n');
        }
        layout.add(fonts, paragraph, width);
    }
    // Without a column, lines are aligned to the longest one.
    if width.is_none() {
        let longest = layout.width;
        for (line, align) in layout
            .lines
            .iter_mut()
            .zip(paragraphs.iter().map(|p| p.align))
        {
            let own = line.runs.iter().map(|run| run.width).sum::<f32>();
            line.shift(align_offset(align, longest - own));
        }
    }
    layout
}

fn align_offset(align: TextAlign, free: f32) -> f32 {
    match align {
        TextAlign::Left | TextAlign::Justify => 0.0,
        TextAlign::Center => free / 2.0,
        TextAlign::Right => free,
    }
}

impl Line {
    fn shift(&mut self, by: f32) {
        self.x += by;
        for run in &mut self.runs {
            run.x += by;
        }
    }
}

impl Run {
    /// Returns the x coordinate of the edge before the character at `offset`.
    fn edge(&self, offset: usize) -> f32 {
        let before: f32 = self
            .glyphs
            .iter()
            .filter(|glyph| glyph.cluster < offset)
            .map(|glyph| self.advance(glyph))
            .sum();
        if self.is_rtl {
            self.x + self.width - before
        } else {
            self.x + before
        }
    }

    fn advance(&self, glyph: &Glyph) -> f32 {
        glyph.advance * self.style.size + self.style.spacing
    }
}

/// Splits a range of a paragraph by style and direction, in the order of the text.
fn segments(
    spans: &[(Range<usize>, &TextStyle)],
    range: &Range<usize>,
) -> Vec<(Range<usize>, TextStyle)> {
    spans
        .iter()
        .filter_map(|(span, style)| {
            let part = span.start.max(range.start)..span.end.min(range.end);
            (part.start < part.end).then(|| (part, (*style).clone()))
        })
        .collect()
}

fn direction_of(is_rtl: bool) -> ShapeDirection {
    if is_rtl {
        ShapeDirection::RightToLeft
    } else {
        ShapeDirection::LeftToRight
    }
}

impl TextLayout {
    fn add(&mut self, fonts: &mut Fonts, paragraph: &Paragraph, width: Option<f32>) {
        let base = self.text.len();
        let mut spans: Vec<(Range<usize>, &TextStyle)> = Vec::new();
        let mut text = String::new();
        for span in &paragraph.spans {
            let start = text.len();
            // Control characters have no glyphs. Each is one byte long, like a space.
            text.extend(
                span.text
                    .chars()
                    .map(|c| if c.is_ascii_control() { ' ' } else { c }),
            );
            spans.push((start..text.len(), &span.style));
        }
        let bidi = BidiParagraph::new(&text, paragraph.direction);
        let column =
            width.map(|width| (width - paragraph.margins.0 - paragraph.margins.1).max(1.0));
        let ranges = match column {
            Some(column) => {
                let advances = measure(fonts, &text, &spans, &bidi);
                break_lines(&text, &advances, column)
            }
            None => std::iter::once(0..text.len()).collect(),
        };
        self.height += paragraph.gaps.0;
        let last = ranges.len().saturating_sub(1);
        for (index, range) in ranges.into_iter().enumerate() {
            let mut line = make_line(fonts, &text, &spans, &bidi, &range);
            let content = text.get(range.clone()).unwrap_or_default();
            let visible = range.start + content.trim_end_matches(' ').len();
            let hidden: f32 = line
                .runs
                .iter()
                .flat_map(|run| run.glyphs.iter().map(move |glyph| (run, glyph)))
                .filter(|(_, glyph)| glyph.cluster >= visible)
                .map(|(run, glyph)| run.advance(glyph))
                .sum();
            let own = line.runs.iter().map(|run| run.width).sum::<f32>();
            if let Some(column) = column {
                let mut free = column - (own - hidden);
                if paragraph.align == TextAlign::Justify && index < last && free > 0.0 {
                    justify(&mut line, &text, visible, free);
                    free = 0.0;
                }
                // Spaces at the end hang out of the column, on the left in right-to-left text.
                let hanging = if bidi.base_level() % 2 == 1 {
                    hidden
                } else {
                    0.0
                };
                line.shift(paragraph.margins.0 + align_offset(paragraph.align, free) - hanging);
            }
            self.place(line, base, paragraph);
            self.width = self.width.max(own - hidden);
        }
        self.height += paragraph.gaps.1;
        self.text.push_str(&text);
    }

    /// Puts a line below the others.
    fn place(&mut self, mut line: Line, base: usize, paragraph: &Paragraph) {
        let empty = [&paragraph.base];
        let styles: Vec<&TextStyle> = if line.runs.is_empty() {
            empty.to_vec()
        } else {
            line.runs.iter().map(|run| &run.style).collect()
        };
        let (mut above, mut below) = (0.0_f32, 0.0_f32);
        for style in styles {
            let (up, down) = (
                style.face.ascent() * style.size,
                -style.face.descent() * style.size,
            );
            let lead = (style.size * LINE_HEIGHT - up - down).max(0.0) / 2.0;
            above = above.max(up + lead + style.rise);
            below = below.max(down + lead - style.rise);
        }
        if let Some(height) = paragraph.line_height {
            let lead = (height - above - below) / 2.0;
            above += lead;
            below += lead;
        }
        line.top = self.height;
        line.baseline = self.height + above;
        line.bottom = line.baseline + below;
        line.range = line.range.start + base..line.range.end + base;
        for run in &mut line.runs {
            run.range = run.range.start + base..run.range.end + base;
            for glyph in &mut run.glyphs {
                glyph.cluster += base;
            }
        }
        self.height = line.bottom;
        self.lines.push(line);
    }

    fn line_at(&self, offset: usize) -> Option<&Line> {
        // Where a line was broken inside a paragraph, the caret stands before the next line.
        let line = self.lines.iter().rfind(|line| line.range.start <= offset);
        line.or(self.lines.first())
    }

    /// Returns the place of the caret before the character at `offset`.
    pub(super) fn caret(&self, offset: usize) -> CaretPlace {
        let Some(line) = self.line_at(offset) else {
            return CaretPlace {
                x: 0.0,
                top: 0.0,
                bottom: self.height,
            };
        };
        let inside = line.runs.iter().find(|run| run.range.contains(&offset));
        let ending = || line.runs.iter().find(|run| run.range.end == offset);
        let x = inside
            .or_else(ending)
            .map_or(line.x, |run| run.edge(offset));
        CaretPlace {
            x,
            top: line.top,
            bottom: line.bottom,
        }
    }

    /// Returns the offset whose caret is nearest to a point.
    pub(super) fn offset_at(&self, x: f32, y: f32) -> usize {
        let line = self.lines.iter().find(|line| y < line.bottom);
        let Some(line) = line.or(self.lines.last()) else {
            return 0;
        };
        let mut best = (f32::INFINITY, line.range.start);
        for run in &line.runs {
            let clusters = run.glyphs.iter().map(|glyph| glyph.cluster);
            for offset in clusters.chain([run.range.end]) {
                let distance = (run.edge(offset) - x).abs();
                if distance < best.0 {
                    best = (distance, offset);
                }
            }
        }
        best.1
    }

    /// Returns the offset one line up (-1) or down (1) from `offset`, at the coordinate `x`.
    pub(super) fn offset_beside(&self, offset: usize, lines: isize, x: f32) -> Option<usize> {
        let current = self
            .lines
            .iter()
            .rposition(|line| line.range.start <= offset)?;
        let line = self.lines.get(current.checked_add_signed(lines)?)?;
        Some(self.offset_at(x, line.baseline))
    }

    /// Returns the range of the line that holds `offset`.
    pub(super) fn line_range(&self, offset: usize) -> Range<usize> {
        self.line_at(offset).map_or(0..0, |line| line.range.clone())
    }

    /// Returns the areas behind selected text.
    pub(super) fn selection(&self, range: &Range<usize>) -> Vec<Rect> {
        let mut areas = Vec::new();
        for line in &self.lines {
            for run in &line.runs {
                let start = range.start.max(run.range.start);
                let end = range.end.min(run.range.end);
                if start < end {
                    let (from, to) = (run.edge(start), run.edge(end));
                    areas.push(Rect::new(from, line.top, to, line.bottom));
                }
            }
        }
        areas
    }

    /// Draws the text with its top left corner at `(left, top)`, in a space where y points up.
    pub(super) fn draw(
        &self,
        canvas: &mut Canvas,
        fonts: &mut Fonts,
        edit: &mut Edit,
        left: f32,
        top: f32,
    ) {
        let runs = || {
            self.lines
                .iter()
                .flat_map(|line| line.runs.iter().map(move |run| (line, run)))
        };
        if runs().next().is_none() {
            return;
        }
        canvas.word("BT");
        let mut pen = Pen::default();
        for (line, run) in runs() {
            let (name, font) = fonts.use_glyphs(
                edit,
                &run.style.face,
                &run.glyphs,
                &self.text,
                run.range.end,
            );
            pen.set_style(canvas, &run.style, &name, &font);
            let (x, y) = (left + run.x, top - line.baseline + run.style.rise);
            pen.move_to(canvas, x, y, &run.style.face);
            pen.show(canvas, run);
        }
        pen.leave(canvas);
        canvas.word("ET");
        for (line, run) in runs() {
            let size = run.style.size;
            let thickness = (size * 0.06).max(0.3);
            let mut stroke = |height: f32| {
                let y = top - line.baseline + run.style.rise + height * size;
                canvas.fill_color(run.style.color);
                let x = left + run.x;
                canvas.rect(Rect::new(x, y, x + run.width, y + thickness));
                canvas.paint(Paint::Fill);
            };
            if run.style.underline {
                stroke(-0.13);
            }
            if run.style.strikeout {
                stroke(0.26);
            }
        }
    }
}

/// Finds the advance of each character, stored at its first byte.
fn measure(
    fonts: &mut Fonts,
    text: &str,
    spans: &[(Range<usize>, &TextStyle)],
    bidi: &BidiParagraph<'_>,
) -> Vec<f32> {
    let mut advances = vec![0.0; text.len()];
    for run in bidi.visual_runs(0..text.len()) {
        for (range, style) in segments(spans, &run.range) {
            let part = text.get(range.clone()).unwrap_or_default();
            let direction = direction_of(run.is_rtl());
            for piece in fonts.shape(&style.face, part, range.start, direction) {
                for glyph in piece.glyphs {
                    if let Some(advance) = advances.get_mut(glyph.cluster) {
                        *advance += glyph.advance * style.size + style.spacing;
                    }
                }
            }
        }
    }
    advances
}

/// Breaks a paragraph into lines that fit the column. A word that is too long is broken anywhere.
fn break_lines(text: &str, advances: &[f32], column: f32) -> Vec<Range<usize>> {
    /// Room for rounding, so that text which fits exactly stays on its line.
    const TOLERANCE: f32 = 0.01;
    let mut lines = Vec::new();
    let mut start = 0;
    // The last break, and the width of the line up to there.
    let mut measured = 0;
    let mut width = 0.0;
    let breaks = line_breaks(text)
        .into_iter()
        .map(|found| (found.offset, found.kind));
    for (offset, kind) in breaks.chain([(text.len(), BreakKind::Allowed)]) {
        let word = text.get(measured..offset).unwrap_or_default();
        let visible = measured + word.trim_end_matches(' ').len();
        let sum =
            |range: Range<usize>| -> f32 { advances.get(range).unwrap_or_default().iter().sum() };
        let mut word_width = sum(measured..visible);
        if width + word_width > column + TOLERANCE && measured > start {
            lines.push(start..measured);
            start = measured;
            width = 0.0;
        }
        if width + word_width > column + TOLERANCE {
            // The word is alone on its line and still does not fit.
            for (at, _) in word.char_indices() {
                let at = measured + at;
                let advance = advances.get(at).copied().unwrap_or(0.0);
                if advance == 0.0 {
                    // Part of the character before it.
                    continue;
                }
                if width + advance > column + TOLERANCE && at > start && at < visible {
                    lines.push(start..at);
                    start = at;
                    width = 0.0;
                }
                if at < visible {
                    width += advance;
                }
            }
            word_width = 0.0;
        }
        width += word_width + sum(visible..offset);
        measured = offset;
        if kind == BreakKind::Mandatory {
            lines.push(start..offset);
            start = offset;
            width = 0.0;
        }
    }
    if start < text.len() || lines.is_empty() {
        lines.push(start..text.len());
    }
    lines
}

fn make_line(
    fonts: &mut Fonts,
    text: &str,
    spans: &[(Range<usize>, &TextStyle)],
    bidi: &BidiParagraph<'_>,
    range: &Range<usize>,
) -> Line {
    let mut runs: Vec<Run> = Vec::new();
    let mut x = 0.0;
    for visual in bidi.visual_runs(range.clone()) {
        let mut parts = segments(spans, &visual.range);
        if visual.is_rtl() {
            parts.reverse();
        }
        for (range, style) in parts {
            let part = text.get(range.clone()).unwrap_or_default();
            let direction = direction_of(visual.is_rtl());
            let pieces = fonts.shape(&style.face, part, range.start, direction);
            // Each piece covers the text up to the start of the piece after it in the text.
            let mut starts: Vec<usize> = pieces
                .iter()
                .filter_map(|piece| piece.glyphs.iter().map(|glyph| glyph.cluster).min())
                .collect();
            starts.sort_unstable();
            for piece in pieces {
                let clusters = piece.glyphs.iter().map(|glyph| glyph.cluster);
                let start = clusters.min().unwrap_or(range.start);
                let next = starts.partition_point(|other| *other <= start);
                let mut run = Run {
                    x,
                    width: 0.0,
                    style: TextStyle {
                        face: piece.face,
                        ..style.clone()
                    },
                    glyphs: piece.glyphs,
                    range: start..starts.get(next).copied().unwrap_or(range.end),
                    is_rtl: visual.is_rtl(),
                };
                run.width = run.glyphs.iter().map(|glyph| run.advance(glyph)).sum();
                x += run.width;
                runs.push(run);
            }
        }
    }
    Line {
        range: range.clone(),
        baseline: 0.0,
        top: 0.0,
        bottom: 0.0,
        x: 0.0,
        runs,
    }
}

/// Widens the spaces of a line by `free` points in all.
fn justify(line: &mut Line, text: &str, visible: usize, free: f32) {
    let is_space = |glyph: &Glyph| {
        glyph.cluster < visible && text.as_bytes().get(glyph.cluster) == Some(&b' ')
    };
    let glyphs = line.runs.iter().flat_map(|run| &run.glyphs);
    let count = glyphs.filter(|glyph| is_space(glyph)).count();
    if count == 0 {
        return;
    }
    let extra = free / count as f32;
    let mut moved = 0.0;
    for run in &mut line.runs {
        run.x += moved;
        for glyph in run.glyphs.iter_mut().filter(|glyph| is_space(glyph)) {
            if run.style.size > 0.0 {
                glyph.advance += extra / run.style.size;
                run.width += extra;
                moved += extra;
            }
        }
    }
}

/// What the text operators have set so far.
#[derive(Default)]
struct Pen {
    style: Option<TextStyle>,
    is_bold: bool,
    /// The start of the current text line, unless its matrix is slanted.
    origin: Option<(f32, f32)>,
}

impl Pen {
    fn set_style(&mut self, canvas: &mut Canvas, style: &TextStyle, name: &str, font: &Object) {
        let old = self.style.as_ref();
        if old.is_none_or(|old| old.size != style.size || !same_face(&old.face, &style.face)) {
            canvas.font(name, font, style.size);
        }
        if old.is_none_or(|old| old.color != style.color) {
            canvas.fill_color(style.color);
        }
        let is_bold = matches!(&style.face, Face::Program(program) if program.embolden);
        if is_bold {
            canvas.stroke_color(style.color);
            canvas.op(&[style.size * EMBOLDEN], "w");
        }
        if is_bold != self.is_bold {
            canvas.raw(if is_bold { "2 Tr" } else { "0 Tr" });
            self.is_bold = is_bold;
        }
        self.style = Some(style.clone());
    }

    fn move_to(&mut self, canvas: &mut Canvas, x: f32, y: f32, face: &Face) {
        if matches!(face, Face::Program(program) if program.slant) {
            canvas.matrix(Matrix::new(1.0, 0.0, SLANT, 1.0, x, y), "Tm");
            self.origin = None;
            return;
        }
        match self.origin {
            Some((from_x, from_y)) => canvas.op(&[x - from_x, y - from_y], "Td"),
            // Right after `BT`, moving is the same as setting the matrix, and shorter.
            None => canvas.matrix(Matrix::translate(x, y), "Tm"),
        }
        self.origin = Some((x, y));
    }

    fn show(&mut self, canvas: &mut Canvas, run: &Run) {
        let is_wide = matches!(run.style.face, Face::Program(_));
        let size = run.style.size.max(0.001);
        let mut items: Vec<Object> = Vec::new();
        let mut codes: Vec<u8> = Vec::new();
        // Thousandths of an em to move left before the next glyph.
        let mut pending = 0.0;
        let mut rise = 0.0;
        let string =
            |codes: &mut Vec<u8>| -> Object { PdfString::from(std::mem::take(codes)).into() };
        for glyph in &run.glyphs {
            let before: f32 = pending - glyph.dx * 1000.0;
            if before.abs() >= 0.5 {
                if !codes.is_empty() {
                    items.push(string(&mut codes));
                }
                items.push(Object::Int(before.round() as i64));
            }
            if glyph.dy != rise {
                if !codes.is_empty() {
                    items.push(string(&mut codes));
                }
                show_items(canvas, &mut items);
                canvas.op(&[glyph.dy * size], "Ts");
                rise = glyph.dy;
            }
            // Codes of simple fonts are below 256, and glyph numbers below 65,536.
            let code = (glyph.code as u16).to_be_bytes();
            codes.extend_from_slice(if is_wide { &code } else { &code[1..] });
            let advance = glyph.advance + run.style.spacing / size;
            let left = if before.abs() >= 0.5 {
                before - before.round()
            } else {
                before
            };
            pending = left + (glyph.native + glyph.dx - advance) * 1000.0;
        }
        if !codes.is_empty() {
            items.push(string(&mut codes));
        }
        show_items(canvas, &mut items);
        if rise != 0.0 {
            canvas.raw("0 Ts");
        }
    }

    /// Restores what lasts longer than the text object.
    fn leave(&self, canvas: &mut Canvas) {
        if self.is_bold {
            canvas.raw("0 Tr");
        }
    }
}

fn show_items(canvas: &mut Canvas, items: &mut Vec<Object>) {
    let items = std::mem::take(items);
    if let [text @ Object::String(_)] = items.as_slice() {
        canvas.operand(text);
        canvas.word("Tj");
    } else if !items.is_empty() {
        canvas.operand(&items.into());
        canvas.word("TJ");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_font::{FallbackQuery, FontLibrary};

    use super::*;
    use crate::resource::LoaderOptions;
    use crate::syntax::File;

    /// Lays out text in Helvetica at 10 points.
    fn laid_out(text: &str, align: TextAlign, width: Option<f32>) -> (Fonts, TextLayout) {
        let mut fonts = Fonts::new(LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            ..LoaderOptions::default()
        });
        let face = fonts.find("Helvetica", &FallbackQuery::default());
        let style = TextStyle::new(face, 10.0, Color::BLACK);
        let layout = lay_out(&mut fonts, &Paragraph::lines(text, &style, align), width);
        (fonts, layout)
    }

    fn ranges(layout: &TextLayout) -> Vec<Range<usize>> {
        layout.lines.iter().map(|line| line.range.clone()).collect()
    }

    #[test]
    fn lines_break_between_words_and_inside_long_ones() {
        // Each digit is 5.56 wide and each space 2.78.
        let (_, layout) = laid_out("11 22 33", TextAlign::Left, Some(26.0));
        assert_eq!(ranges(&layout), [0..6, 6..8]);
        let (_, layout) = laid_out("12345", TextAlign::Left, Some(12.0));
        assert_eq!(ranges(&layout), [0..2, 2..4, 4..5]);
        let (_, layout) = laid_out("a\n\nb", TextAlign::Left, Some(100.0));
        assert_eq!(ranges(&layout), [0..1, 2..2, 3..4]);
        assert!((layout.height - 34.5).abs() < 0.01);
    }

    #[test]
    fn caret_and_offsets_agree() {
        let (_, layout) = laid_out("11 22 33", TextAlign::Right, Some(26.0));
        for offset in [0, 1, 4, 6, 7, 8] {
            let caret = layout.caret(offset);
            let y = f32::midpoint(caret.top, caret.bottom);
            assert_eq!(layout.offset_at(caret.x, y), offset);
        }
        assert_eq!(layout.offset_beside(7, -1, 0.0), Some(0));
        assert_eq!(layout.offset_beside(7, 1, 0.0), None);
        assert_eq!(layout.selection(&(4..7)).len(), 2);
    }

    #[test]
    fn right_to_left_text_starts_at_the_right() {
        let (_, layout) = laid_out("\u{5d0}\u{5d1}", TextAlign::Left, Some(100.0));
        assert!(layout.caret(0).x > layout.caret(2).x);
    }

    #[test]
    fn drawing_moves_between_lines() {
        let (mut fonts, layout) = laid_out("a\nb", TextAlign::Left, None);
        let mut canvas = Canvas::new();
        let mut edit = Edit::new(&File::empty());
        layout.draw(&mut canvas, &mut fonts, &mut edit, 5.0, 40.0);
        let stream = canvas.into_stream(Rect::new(0.0, 0.0, 50.0, 50.0), Matrix::IDENTITY);
        let content = edit.file().stream_bytes(&stream).data;
        let content = String::from_utf8(content).expect("plain text");
        assert!(content.contains("/Helv 10 Tf"), "{content}");
        assert!(content.contains("(a)Tj"), "{content}");
        assert!(content.contains("0 -11.5 Td"), "{content}");
    }
}
