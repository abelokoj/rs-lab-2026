//! Lines of text: shaping, breaking, and placing.

use std::sync::{Arc, OnceLock};

use rupdf_core::text::{BaseDirection, BidiParagraph, line_breaks, visual_order};
use rupdf_font::{
    Caps, FeatureSetting, Font, FontMetrics, ShapeDirection, ShapeOptions, ShapedGlyph, shape,
    shape_with_fallback,
};

use super::{
    Around, Flow, Fragment, FragmentKind, Gap, Layouter, Margin, Pending, Placed, SLACK, Sizing,
    Space, margin, relative_shift,
};
use crate::html::boxes::{BoxId, BoxKind, InlineItem, Paragraph, is_ideographic};
use crate::html::css::{
    Clear, FontCaps, Hyphens, Leading, LineHeight, Overflow, OverflowWrap, Position, Sides, Style,
    TabSize, TextAlign, TextAlignLast, TextOrientation, UnicodeBidi, VerticalAlign, WhiteSpace,
    WordBreak,
};
use crate::html::dom::NodeId;
use crate::html::resource::{ChosenFont, Fonts};

/// Longest word that is hyphenated, in bytes.
const MAX_WORD: usize = 128;

/// How far spaces may shrink in justified text, relative to their width.
const SHRINK: f32 = 0.2;

/// How far spaces may grow before a justified line counts as bad.
const STRETCH: f32 = 0.5;

/// The content of one line. Positions are relative to the line.
#[derive(Debug)]
pub(in crate::html) struct LineContent {
    /// The text of the whole paragraph, for the ranges in the runs.
    pub(in crate::html) text: Arc<str>,
    pub(in crate::html) boxes: Vec<InlineBox>,
    pub(in crate::html) runs: Vec<TextRun>,
    /// Elements that start in this line, with their position.
    pub(in crate::html) starts: Vec<(NodeId, f32)>,
}

/// The background and border of an inline element in one line.
#[derive(Debug)]
pub(in crate::html) struct InlineBox {
    pub(in crate::html) style: Arc<Style>,
    pub(in crate::html) x: f32,
    pub(in crate::html) y: f32,
    pub(in crate::html) width: f32,
    pub(in crate::html) height: f32,
    /// Whether the left and the right border are in this line.
    pub(in crate::html) has_left: bool,
    pub(in crate::html) has_right: bool,
}

/// Glyphs with one font and style.
#[derive(Debug)]
pub(in crate::html) struct TextRun {
    pub(in crate::html) font: Font,
    pub(in crate::html) style: Arc<Style>,
    /// The element the text is in.
    pub(in crate::html) node: Option<NodeId>,
    /// The text node, and the offset of the first glyph in its collapsed text.
    pub(in crate::html) source: Option<(NodeId, usize)>,
    pub(in crate::html) level: u8,
    /// Whether the glyphs stand upright in vertical text.
    pub(in crate::html) is_upright: bool,
    /// Whether this is a hyphen that is not in the text.
    pub(in crate::html) is_hyphen: bool,
    pub(in crate::html) x: f32,
    pub(in crate::html) width: f32,
    pub(in crate::html) baseline: f32,
    /// Baseline of the line, which decorations of outer elements follow.
    pub(in crate::html) line_baseline: f32,
    pub(in crate::html) glyphs: Vec<RunGlyph>,
}

/// A glyph with its position relative to the start of the run on the baseline, `y` pointing down.
///
/// For upright glyphs `y` is the distance to the right of the middle of the line instead.
#[derive(Debug, Clone, Copy)]
pub(in crate::html) struct RunGlyph {
    pub(in crate::html) glyph: rupdf_font::GlyphId,
    pub(in crate::html) x: f32,
    pub(in crate::html) y: f32,
    /// Distance to the next glyph in points.
    pub(in crate::html) advance: f32,
    pub(in crate::html) scale: f32,
    /// Bytes of the paragraph that the glyph stands for; none for all but the first of a cluster.
    pub(in crate::html) text: (u32, u32),
}

/// A paragraph with its glyphs, before it is broken into lines.
#[derive(Debug)]
pub(super) struct Shaped {
    text: Arc<str>,
    atoms: Vec<Atom>,
    glyphs: Vec<ShapedGlyph>,
    runs: Vec<Run>,
    spans: Vec<SpanInfo>,
    /// Places where lines may end, in order.
    breaks: Vec<Opportunity>,
    base_level: u8,
}

#[derive(Debug)]
struct Run {
    font: Font,
    level: u8,
    is_upright: bool,
    /// The text node, the offset in it, and where that offset is in the paragraph.
    source: Option<(NodeId, usize, usize)>,
}

/// The smallest part of a paragraph that stays together.
#[derive(Debug, Clone, Copy)]
struct Atom {
    start: u32,
    end: u32,
    span: u32,
    width: f32,
    level: u8,
    kind: AtomKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum AtomKind {
    Glyphs {
        run: u32,
        first: u32,
        count: u32,
        is_space: bool,
    },
    Tab,
    /// A character that shows nothing.
    Invisible,
    Object(BoxId),
    Float(BoxId),
    Absolute(BoxId),
    Open,
    Close,
    /// The line ends here.
    End(Clear),
}

impl AtomKind {
    const fn is_space(self) -> bool {
        matches!(self, Self::Glyphs { is_space: true, .. })
    }

    /// Whether it has a place in the text.
    const fn is_text(self) -> bool {
        !matches!(
            self,
            Self::Float(_) | Self::Absolute(_) | Self::Open | Self::Close
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Allowed,
    /// The line ends with a hyphen.
    Hyphen,
    Forced,
    /// The paragraph ends.
    Last,
}

#[derive(Debug, Clone, Copy)]
struct Opportunity {
    /// The first atom of the next line.
    atom: usize,
    end: LineEnd,
}

/// What lines need to know about an inline element.
#[derive(Debug)]
struct SpanInfo {
    style: Arc<Style>,
    node: Option<NodeId>,
    parent: Option<usize>,
    is_start: bool,
    is_end: bool,
    font: Option<Font>,
    ascent: f32,
    /// Depth below the baseline, as a positive number.
    descent: f32,
    /// Distance from the baseline to the edges of the inline box, which has the line height.
    above: f32,
    below: f32,
    /// How far the baseline is above that of the paragraph, or of `anchor`.
    raise: f32,
    /// The element at the top or bottom of the line that this one belongs to.
    anchor: Option<usize>,
    /// How far `position: relative` moves it.
    shift: (f32, f32),
    /// The nearest element with a background or border, beginning with this one.
    drawn: Option<usize>,
    hyphen: Option<Hyphen>,
}

#[derive(Debug)]
struct Hyphen {
    font: Font,
    glyphs: Vec<ShapedGlyph>,
    width: f32,
}

/// A box among the text, with its size.
struct Object {
    fragment: Arc<Fragment>,
    margin: Sides<f32>,
    /// Distance of the baseline from the top of the margin box.
    baseline: f32,
}

/// A piece of a line that is moved as a whole when text of both directions is mixed.
struct Piece {
    /// Atoms of a run, or one other atom.
    first: usize,
    last: usize,
    kind: PieceKind,
    width: f32,
    level: u8,
    span: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum PieceKind {
    Run(usize),
    Object,
    /// A tab, or the edge of an element.
    Blank,
    Open,
    Close,
    Hyphen,
}

/// A line that was chosen but not placed yet.
#[derive(Clone, Copy)]
struct Line {
    start: usize,
    end: usize,
    kind: LineEnd,
    /// Left edge, and the space for text.
    x: f32,
    room: f32,
}

impl<'l> Layouter<'l> {
    fn paragraph(&self, id: BoxId) -> Option<&'l Paragraph> {
        let tree = self.tree;
        match &tree.get(id).kind {
            BoxKind::Lines(paragraph) => Some(paragraph),
            _ => None,
        }
    }

    fn shaped(&mut self, id: BoxId) -> Option<Arc<Shaped>> {
        if let Some(shaped) = self.shaped.get(&id) {
            return Some(Arc::clone(shaped));
        }
        let paragraph = self.paragraph(id)?;
        let styles = paragraph.spans.iter().map(|span| Arc::clone(&span.style));
        let shaped = Arc::new(Shaped::new(paragraph, styles.collect(), self.fonts));
        self.shaped.insert(id, Arc::clone(&shaped));
        Some(shaped)
    }

    /// Returns the smallest and the largest useful width of a paragraph.
    pub(super) fn line_widths(&mut self, id: BoxId) -> (f32, f32) {
        let Some(shaped) = self.shaped(id) else {
            return (0.0, 0.0);
        };
        let indent = shaped.spans.first().map_or(0.0, |root| {
            let length = &root.style.text_indent.length;
            if length.has_percent() {
                0.0
            } else {
                length.resolve(0.0)
            }
        });
        let (mut least, mut most) = (0.0_f32, 0.0_f32);
        // Width of the line and of the part without a break, with and without spaces at the end.
        let mut line = (indent, indent);
        let mut part = (indent, indent);
        let mut floating = 0.0;
        let mut breaks = shaped.breaks.iter().peekable();
        for (index, atom) in shaped.atoms.iter().enumerate() {
            if let Some(found) = breaks.next_if(|found| found.atom <= index) {
                let hyphen = match found.end {
                    LineEnd::Hyphen => shaped.hyphen_width(index),
                    _ => 0.0,
                };
                least = least.max(part.1 + hyphen);
                part = (0.0, 0.0);
                if found.end == LineEnd::Forced {
                    most = most.max(line.1);
                    line = (0.0, 0.0);
                }
            }
            let (mut smallest, mut width) = (atom.width, atom.width);
            match atom.kind {
                AtomKind::Object(child) => (smallest, width) = self.outer_intrinsic(child),
                AtomKind::Float(child) => {
                    let widths = self.outer_intrinsic(child);
                    least = least.max(widths.0);
                    floating += widths.1;
                    continue;
                }
                AtomKind::Glyphs { .. } => {
                    let style = &shaped.spans[atom.span as usize].style;
                    let is_loose = style.overflow_wrap == OverflowWrap::Anywhere
                        || style.word_break == WordBreak::BreakWord;
                    if is_loose && style.white_space.wraps() {
                        least = least.max(part.1);
                        part = (0.0, 0.0);
                    }
                }
                _ => {}
            }
            line.0 += width;
            part.0 += smallest;
            if !atom.kind.is_space() {
                line.1 = line.0;
                part.1 = part.0;
            }
        }
        least = least.max(part.1);
        most = most.max(line.1) + floating;
        // Rounding must not break the line that this width is made for.
        (least + SLACK, most + SLACK)
    }

    /// Lays out the text of a box.
    pub(super) fn lines(&mut self, id: BoxId, space: Space, around: &mut Around<'_>) -> Flow {
        let mut flow = Flow::default();
        let (Some(paragraph), Some(shaped)) = (self.paragraph(id), self.shaped(id)) else {
            return flow;
        };
        self.shaped.remove(&id);
        let Some(root) = shaped.spans.first() else {
            return flow;
        };
        let style = Arc::clone(&root.style);
        let indent = style.text_indent.length.resolve(space.width);
        let mut run = LineRun {
            widths: shaped.atoms.iter().map(|atom| atom.width).collect(),
            objects: self.objects(&shaped, space),
            shaped: Arc::clone(&shaped),
            floats_done: 0,
        };
        run.measure_objects();
        let mut start = 0;
        let mut y = 0.0_f32;
        let mut after_break = true;
        if let Some(first_line) = &self.tree.get(id).first_line {
            // The first line has a style of its own. Lay it out with that style, then go on at
            // the same place in the text with the usual one.
            let styles = paragraph
                .spans
                .iter()
                .map(|span| Arc::new(span.style.with_changes(&style, first_line)))
                .collect();
            let own = Arc::new(Shaped::new(paragraph, styles, self.fonts));
            let mut first = LineRun {
                widths: own.atoms.iter().map(|atom| atom.width).collect(),
                objects: self.objects(&own, space),
                shaped: Arc::clone(&own),
                floats_done: 0,
            };
            first.measure_objects();
            let mut next = 0;
            self.line(
                &mut first, &mut next, &mut y, indent, space, around, &mut flow,
            );
            // Both have the same items, so counting positions in the text finds the place.
            let at = own
                .atoms
                .get(next)
                .map(|atom| (atom.start, atom.kind.is_text()));
            start = match at {
                Some((at, is_text)) => shaped
                    .atoms
                    .iter()
                    .position(|atom| atom.start >= at && (atom.kind.is_text() || !is_text))
                    .unwrap_or(shaped.atoms.len()),
                None => shaped.atoms.len(),
            };
            run.floats_done = start;
            after_break = false;
        }
        let is_justified = style.text_align == TextAlign::Justify;
        let has_floats = around.floats.bottom() > around.y + y
            || shaped
                .atoms
                .iter()
                .any(|atom| matches!(atom.kind, AtomKind::Float(_) | AtomKind::Tab));
        let mut planned = Vec::new();
        if is_justified && !has_floats && start == 0 && shaped.breaks.len() > 1 {
            let first = if style.text_indent.is_hanging {
                0.0
            } else {
                indent
            };
            let later = if style.text_indent.is_hanging {
                indent
            } else {
                0.0
            };
            planned =
                best_lines(&run, space.width - first, space.width - later).unwrap_or_default();
        }
        let mut planned = planned.into_iter();
        while run.has_line(start) {
            if self.is_stopped() {
                break;
            }
            let is_first = after_break && (start == 0 || style.text_indent.is_each_line);
            let is_indented = is_first != style.text_indent.is_hanging;
            let indent = if is_indented { indent } else { 0.0 };
            if let Some(line) = planned.next() {
                let line = Line {
                    x: if root.style.is_right_to_left() {
                        0.0
                    } else {
                        indent
                    },
                    room: space.width - indent,
                    ..line
                };
                self.place_line(&run, line, &mut y, space, around, &mut flow);
                after_break = line.kind == LineEnd::Forced;
                start = line.end;
            } else {
                let end = self.line(
                    &mut run, &mut start, &mut y, indent, space, around, &mut flow,
                );
                after_break = end == LineEnd::Forced;
            }
        }
        // Floats and positioned boxes after the last line, or without any line.
        for (index, atom) in shaped.atoms.iter().enumerate().skip(start) {
            match atom.kind {
                AtomKind::Float(child) if index >= run.floats_done => {
                    let placed = self.float(child, space, around, y);
                    flow.children.push(placed);
                }
                AtomKind::Absolute(child) => flow.pending.push(Pending { child, x: 0.0, y }),
                _ => {}
            }
        }
        flow.height = y;
        flow.margin = Margin::default();
        flow
    }

    /// Lays out the boxes among the text.
    fn objects(&mut self, shaped: &Shaped, space: Space) -> Vec<(usize, Object)> {
        let mut objects = Vec::new();
        for (index, atom) in shaped.atoms.iter().enumerate() {
            let AtomKind::Object(child) = atom.kind else {
                continue;
            };
            let item = self.tree.get(child);
            let style = &item.style;
            let margin = style
                .margin
                .map(|side| margin(side, space.width).unwrap_or(0.0));
            let available = space.width - margin.width();
            let width = self.border_width(child, space, available, Sizing::Shrink);
            let fragment = self.independent(child, width, None, space);
            let is_block = matches!(item.kind, BoxKind::Blocks(_) | BoxKind::Lines(_));
            let own = if is_block {
                fragment.last_baseline
            } else {
                fragment.first_baseline
            };
            let baseline = own
                .filter(|_| style.overflow == Overflow::Visible)
                .map_or(fragment.height + margin.height(), |own| margin.top + own);
            objects.push((
                index,
                Object {
                    fragment,
                    margin,
                    baseline,
                },
            ));
        }
        objects
    }

    /// Finds the end of the next line with regard to floats, and places the line.
    #[expect(
        clippy::too_many_arguments,
        reason = "the state of the paragraph changes in place"
    )]
    fn line(
        &mut self,
        run: &mut LineRun,
        start: &mut usize,
        y: &mut f32,
        indent: f32,
        space: Space,
        around: &mut Around<'_>,
        flow: &mut Flow,
    ) -> LineEnd {
        let shaped = Arc::clone(&run.shaped);
        let is_mirrored = shaped.base_level % 2 == 1;
        let strut = shaped
            .spans
            .first()
            .map_or(0.0, |root| root.above + root.below);
        let mut deferred: Vec<BoxId> = Vec::new();
        let edges = (around.x, around.x + space.width);
        let line = loop {
            let top = around.y + *y;
            let (left, right) = if around.floats.is_empty() {
                edges
            } else {
                around.floats.band(top, top + strut, edges.0, edges.1)
            };
            let room = right - left - indent;
            let found = run.fill(*start, room, indent);
            match found {
                Found::Float { atom, child, used } => {
                    run.floats_done = atom + 1;
                    let own = self.outer_float_width(child, space);
                    // It goes beside the text before it if there is room, or else below.
                    if deferred.is_empty() && (used <= 0.0 || own <= room - used + SLACK) {
                        let placed = self.float(child, space, around, *y);
                        flow.children.push(placed);
                    } else {
                        deferred.push(child);
                    }
                }
                Found::Line {
                    end,
                    kind,
                    is_too_wide,
                } => {
                    let is_narrowed = left > edges.0 || right < edges.1;
                    if is_too_wide
                        && is_narrowed
                        && let Some(next) = around.floats.next_edge(top)
                    {
                        *y = next - around.y;
                        continue;
                    }
                    let x = left - around.x;
                    break Line {
                        start: *start,
                        end,
                        kind,
                        x: if is_mirrored { x } else { x + indent },
                        room,
                    };
                }
            }
        };
        self.place_line(run, line, y, space, around, flow);
        for child in deferred {
            let placed = self.float(child, space, around, *y);
            flow.children.push(placed);
        }
        *start = line.end;
        line.kind
    }

    fn outer_float_width(&mut self, id: BoxId, space: Space) -> f32 {
        let style = &self.tree.get(id).style;
        let margin = style
            .margin
            .map(|side| margin(side, space.width).unwrap_or(0.0));
        let available = space.width - margin.width();
        self.border_width(id, space, available, Sizing::Shrink) + margin.width()
    }

    /// Places the content of a line and moves `y` below it.
    fn place_line(
        &mut self,
        run: &LineRun,
        line: Line,
        y: &mut f32,
        space: Space,
        around: &Around<'_>,
        flow: &mut Flow,
    ) {
        let (mut fragment, clear) = run.build(line, space, *y, &mut flow.pending);
        fragment.width = space.width;
        let height = fragment.height;
        let has_lines = flow.first_baseline.is_some();
        flow.push(Placed {
            x: 0.0,
            y: *y,
            fragment: Arc::new(fragment),
            gap: if has_lines { Gap::Allowed } else { Gap::None },
        });
        *y += height;
        if clear != Clear::None {
            *y = y.max(around.floats.clear(clear) - around.y);
        }
    }
}

/// A paragraph while it is broken into lines.
struct LineRun {
    shaped: Arc<Shaped>,
    /// Width of each atom, with those of boxes and tabs filled in.
    widths: Vec<f32>,
    /// Boxes with the index of their atom, in order.
    objects: Vec<(usize, Object)>,
    /// Floats before this atom are placed.
    floats_done: usize,
}

enum Found {
    Line {
        end: usize,
        kind: LineEnd,
        is_too_wide: bool,
    },
    /// A float comes first. `used` is the width of the text before it.
    Float {
        atom: usize,
        child: BoxId,
        used: f32,
    },
}

impl LineRun {
    fn measure_objects(&mut self) {
        for (index, object) in &self.objects {
            self.widths[*index] = object.fragment.width + object.margin.width();
        }
    }

    fn object(&self, atom: usize) -> Option<&Object> {
        let index = self
            .objects
            .binary_search_by_key(&atom, |(index, _)| *index);
        self.objects.get(index.ok()?).map(|(_, object)| object)
    }

    /// Whether anything from this atom on needs a line.
    fn has_line(&self, start: usize) -> bool {
        let atoms = self.shaped.atoms.get(start..).unwrap_or_default();
        atoms.iter().any(|atom| match atom.kind {
            AtomKind::Glyphs { is_space, .. } => {
                !is_space
                    || self.shaped.spans[atom.span as usize].style.white_space == WhiteSpace::Pre
            }
            AtomKind::Tab | AtomKind::Object(_) | AtomKind::End(_) => true,
            AtomKind::Open => atom.width != 0.0,
            _ => false,
        })
    }

    /// Finds the end of the line that starts at an atom.
    fn fill(&mut self, start: usize, room: f32, indent: f32) -> Found {
        let shaped = Arc::clone(&self.shaped);
        let first_break = shaped.breaks.partition_point(|found| found.atom <= start);
        let mut breaks = shaped.breaks[first_break..].iter().copied().peekable();
        // Width with and without the spaces at the end.
        let (mut width, mut inked) = (0.0_f32, 0.0_f32);
        let mut last: Option<Opportunity> = None;
        let mut is_too_wide = false;
        let mut has_text = false;
        for (index, atom) in shaped.atoms.iter().enumerate().skip(start) {
            if let Some(found) = breaks.next_if(|found| found.atom <= index) {
                let hyphen = match found.end {
                    LineEnd::Hyphen => shaped.hyphen_width(index),
                    _ => 0.0,
                };
                if is_too_wide || inked + hyphen <= room + SLACK {
                    last = Some(found);
                }
                if is_too_wide || found.end == LineEnd::Forced {
                    let is_over = is_too_wide || inked > room + SLACK;
                    return Found::Line {
                        end: found.atom,
                        kind: found.end,
                        is_too_wide: is_over,
                    };
                }
            }
            if let AtomKind::Float(child) = atom.kind
                && index >= self.floats_done
            {
                return Found::Float {
                    atom: index,
                    child,
                    used: inked,
                };
            }
            if atom.kind == AtomKind::Tab {
                let style = &shaped.spans[atom.span as usize].style;
                let stop = match style.tab_size {
                    TabSize::Points(points) => points,
                    TabSize::Spaces(count) => count * atom.width,
                };
                let at = width + indent;
                self.widths[index] = if stop > 0.0 {
                    ((at / stop + 0.001).floor() + 1.0) * stop - at
                } else {
                    0.0
                };
            }
            width += self.widths[index];
            if !atom.kind.is_space() {
                inked = width;
            }
            if is_too_wide || inked <= room + SLACK {
                has_text |= matches!(atom.kind, AtomKind::Glyphs { .. } | AtomKind::Object(_));
                continue;
            }
            if let Some(last) = last {
                return Found::Line {
                    end: last.atom,
                    kind: last.end,
                    is_too_wide: false,
                };
            }
            let style = &shaped.spans[atom.span as usize].style;
            let is_loose = style.overflow_wrap != OverflowWrap::Normal
                || style.word_break == WordBreak::BreakWord;
            if has_text
                && is_loose
                && style.white_space.wraps()
                && matches!(atom.kind, AtomKind::Glyphs { .. })
            {
                return Found::Line {
                    end: index,
                    kind: LineEnd::Allowed,
                    is_too_wide: false,
                };
            }
            is_too_wide = true;
        }
        Found::Line {
            end: shaped.atoms.len(),
            kind: LineEnd::Last,
            is_too_wide,
        }
    }

    /// Returns the end of the content of a line, without the spaces at its end.
    fn content_end(&self, start: usize, end: usize) -> usize {
        let atoms = self.shaped.atoms.get(start..end).unwrap_or_default();
        let last = atoms.iter().rposition(|atom| match atom.kind {
            AtomKind::Glyphs { is_space, .. } => !is_space,
            AtomKind::Tab | AtomKind::Object(_) => true,
            _ => false,
        });
        last.map_or(start, |last| start + last + 1)
    }

    /// Builds the fragment of a line. Also returns the floats that the next line must clear.
    fn build(
        &self,
        line: Line,
        space: Space,
        y: f32,
        pending: &mut Vec<Pending>,
    ) -> (Fragment, Clear) {
        let shaped = &*self.shaped;
        let root = &shaped.spans[0];
        let content_end = self.content_end(line.start, line.end);
        let pieces = self.pieces(line, content_end);
        let levels: Vec<u8> = pieces.iter().map(|piece| piece.level).collect();
        let order = if levels.iter().all(|&level| level == 0) {
            (0..pieces.len()).collect()
        } else {
            visual_order(&levels)
        };
        let used: f32 = pieces.iter().map(|piece| piece.width).sum();
        let free = line.room - used;
        let is_mirrored = shaped.base_level % 2 == 1;
        let is_last = matches!(line.kind, LineEnd::Forced | LineEnd::Last);
        let align = alignment(&root.style, is_last);
        let mut stretch = Stretch::default();
        if align == TextAlign::Justify {
            stretch = self.stretch(line.start, content_end, free);
        }
        let is_filled = stretch.by_space != 0.0 || stretch.by_letter != 0.0;
        let free = if is_filled { 0.0 } else { free };
        let is_end = |align: TextAlign| match align {
            TextAlign::Right => true,
            TextAlign::Left => false,
            TextAlign::End => !is_mirrored,
            _ => is_mirrored,
        };
        // Lines that are too long stick out at their end.
        let align = if free < 0.0 { TextAlign::Start } else { align };
        let left = match align {
            TextAlign::Center => free / 2.0,
            align if is_end(align) => free,
            _ => 0.0,
        };

        let (above, below, groups) = self.extents(&pieces);
        let height = above + below;
        let anchor_baseline = |anchor: Option<usize>| {
            let Some(anchor) = anchor else {
                return above;
            };
            let group = groups.iter().find(|group| group.0 == anchor);
            let (up, down) = group.map_or((0.0, 0.0), |group| (group.1, group.2));
            match shaped.spans[anchor].style.vertical_align {
                VerticalAlign::Top => up,
                _ => height - down,
            }
        };

        let mut content = LineContent {
            text: Arc::clone(&shaped.text),
            boxes: Vec::new(),
            runs: Vec::new(),
            starts: Vec::new(),
        };
        let mut children = Vec::new();
        let mut areas: Vec<(usize, SpanArea)> = Vec::new();
        let mut x = line.x + left;
        for index in order {
            let piece = &pieces[index];
            let info = &shaped.spans[piece.span];
            let baseline = anchor_baseline(info.anchor) - info.raise + info.shift.1;
            let start_x = x;
            let mut width = piece.width;
            match piece.kind {
                PieceKind::Run(run) => {
                    let placed = self.text_run(piece, run, x, stretch, content_end);
                    width = placed.width;
                    content.runs.push(TextRun {
                        x: x + info.shift.0,
                        baseline,
                        line_baseline: above,
                        ..placed
                    });
                }
                PieceKind::Hyphen => {
                    if let Some(hyphen) = &info.hyphen {
                        let size = info.style.font_size;
                        content.runs.push(TextRun {
                            font: hyphen.font.clone(),
                            style: Arc::clone(&info.style),
                            node: info.node,
                            source: None,
                            level: piece.level,
                            is_upright: false,
                            is_hyphen: true,
                            x: x + info.shift.0,
                            width,
                            baseline,
                            line_baseline: above,
                            glyphs: place_glyphs(&hyphen.glyphs, size, 0.0),
                        });
                    }
                }
                PieceKind::Object => {
                    if let Some(object) = self.object(piece.first) {
                        let (up, _, shift_up) = self.object_extent(piece, object);
                        let anchor = match object.fragment.style.vertical_align {
                            VerticalAlign::Top => up,
                            VerticalAlign::Bottom => {
                                height - (object.fragment.height + object.margin.height() - up)
                            }
                            _ => anchor_baseline(info.anchor) - shift_up,
                        };
                        let own = relative_shift(&object.fragment.style, space);
                        children.push(Placed {
                            x: x + object.margin.left + info.shift.0 + own.0,
                            y: anchor - up + object.margin.top + info.shift.1 + own.1,
                            fragment: Arc::clone(&object.fragment),
                            gap: Gap::None,
                        });
                    }
                }
                PieceKind::Blank | PieceKind::Open | PieceKind::Close => {}
            }
            x += width;
            // Widen the areas of the elements around the piece.
            let is_edge = matches!(piece.kind, PieceKind::Open | PieceKind::Close);
            let mut drawn = info.drawn;
            while let Some(span) = drawn {
                let (mut from, mut to) = (start_x, x);
                let own = &shaped.spans[span];
                if is_edge && span == piece.span {
                    // Margins are outside.
                    let is_left = (piece.kind == PieceKind::Open) != own.style.is_right_to_left();
                    let side = if is_left {
                        &own.style.margin.left
                    } else {
                        &own.style.margin.right
                    };
                    let margin = margin(side, 0.0).unwrap_or(0.0);
                    if is_left {
                        from += margin;
                    } else {
                        to -= margin;
                    }
                }
                let position = areas.iter().position(|(known, _)| *known == span);
                let position = position.unwrap_or_else(|| {
                    areas.push((span, SpanArea::default()));
                    areas.len() - 1
                });
                let area = &mut areas[position].1;
                area.from = area.from.min(from);
                area.to = area.to.max(to);
                if is_edge && span == piece.span {
                    let is_start = piece.kind == PieceKind::Open && own.is_start;
                    area.has_start |= is_start;
                    area.has_end |= piece.kind == PieceKind::Close && own.is_end;
                }
                drawn = own.parent.and_then(|parent| shaped.spans[parent].drawn);
            }
            if piece.kind == PieceKind::Open
                && info.is_start
                && let Some(node) = info.node
            {
                content.starts.push((node, start_x));
            }
        }
        areas.sort_by_key(|(span, _)| *span);
        for (span, area) in areas {
            let info = &shaped.spans[span];
            let baseline = anchor_baseline(info.anchor) - info.raise + info.shift.1;
            let style = &info.style;
            let edges = style
                .border_width
                .plus(&style.padding.map(|side| side.resolve(0.0)));
            let (has_left, has_right) = if style.is_right_to_left() {
                (area.has_end, area.has_start)
            } else {
                (area.has_start, area.has_end)
            };
            content.boxes.push(InlineBox {
                style: Arc::clone(style),
                x: area.from + info.shift.0,
                y: baseline - info.ascent - edges.top,
                width: (area.to - area.from).max(0.0),
                height: info.ascent + info.descent + edges.height(),
                has_left,
                has_right,
            });
        }

        let mut clear = Clear::None;
        for atom in &shaped.atoms[line.start..line.end] {
            match atom.kind {
                AtomKind::Absolute(child) => pending.push(Pending {
                    child,
                    x: line.x + left + self.offset_of(line, atom),
                    y,
                }),
                AtomKind::End(sides) => clear = sides,
                _ => {}
            }
        }
        for child in &children {
            let waiting = &child.fragment.pending;
            pending.extend(waiting.iter().map(|own| Pending {
                child: own.child,
                x: own.x + child.x,
                y: own.y + child.y + y,
            }));
        }
        let fragment = Fragment {
            style: Arc::clone(&root.style),
            node: None,
            width: space.width,
            height,
            border: Sides::default(),
            padding: Sides::default(),
            first_baseline: Some(above),
            last_baseline: Some(above),
            kind: FragmentKind::Line(content),
            children,
            pending: Vec::new(),
            extent: OnceLock::new(),
        };
        (fragment, clear)
    }

    /// Returns the width of the text in a line before an atom.
    fn offset_of(&self, line: Line, atom: &Atom) -> f32 {
        let atoms = self.shaped.atoms.iter().zip(&self.widths);
        atoms
            .skip(line.start)
            .take_while(|(other, _)| !std::ptr::eq(*other, atom))
            .map(|(_, width)| *width)
            .sum()
    }

    /// Splits a line into pieces that keep their order inside.
    fn pieces(&self, line: Line, content_end: usize) -> Vec<Piece> {
        let shaped = &*self.shaped;
        let mut pieces: Vec<Piece> = Vec::new();
        let mut last_level = shaped.base_level;
        // Edges in front of text go where the text goes.
        let mut waiting = 0;
        for index in line.start..line.end {
            let atom = &shaped.atoms[index];
            let kind = match atom.kind {
                AtomKind::Glyphs { run, .. } => {
                    if index >= content_end {
                        continue;
                    }
                    PieceKind::Run(run as usize)
                }
                AtomKind::Tab => PieceKind::Blank,
                AtomKind::Object(_) => PieceKind::Object,
                AtomKind::Open => PieceKind::Open,
                AtomKind::Close => PieceKind::Close,
                _ => continue,
            };
            let width = self.widths[index];
            let span = atom.span as usize;
            if let PieceKind::Run(_) = kind
                && let Some(piece) = pieces.last_mut()
                && piece.kind == kind
                && piece.span == span
            {
                piece.last = index;
                piece.width += width;
                continue;
            }
            let level = match kind {
                PieceKind::Open => {
                    waiting += 1;
                    shaped.base_level
                }
                PieceKind::Close => last_level,
                _ => atom.level,
            };
            if !matches!(kind, PieceKind::Open | PieceKind::Close) {
                last_level = level;
                let count = pieces.len();
                for piece in pieces.iter_mut().skip(count - waiting.min(count)) {
                    piece.level = level;
                }
                waiting = 0;
            } else if kind == PieceKind::Close {
                waiting = 0;
            }
            pieces.push(Piece {
                first: index,
                last: index,
                kind,
                width,
                level,
                span,
            });
        }
        if line.kind == LineEnd::Hyphen {
            let last = shaped.hyphen_span(line.end);
            if let Some(hyphen) = &shaped.spans[last].hyphen {
                // It follows the text, inside the elements that end here.
                let at = pieces
                    .iter()
                    .rposition(|piece| matches!(piece.kind, PieceKind::Run(_)))
                    .map_or(pieces.len(), |last| last + 1);
                pieces.insert(
                    at,
                    Piece {
                        first: line.end,
                        last: line.end,
                        kind: PieceKind::Hyphen,
                        width: hyphen.width,
                        level: last_level,
                        span: last,
                    },
                );
            }
        }
        pieces
    }

    /// Says how much space to add between words or letters to fill a line.
    fn stretch(&self, start: usize, end: usize, free: f32) -> Stretch {
        let shaped = &*self.shaped;
        let atoms = shaped.atoms.get(start..end).unwrap_or_default();
        let (mut spaces, mut width) = (0_u32, 0.0);
        let mut joints = 0_u32;
        let mut previous = None;
        for atom in atoms {
            match atom.kind {
                AtomKind::Glyphs { .. } => {
                    let c = shaped.char_at(atom);
                    if is_word_space(c) {
                        spaces += 1;
                        width += atom.width;
                    } else if previous.is_some_and(is_ideographic)
                        || is_ideographic(c) && previous.is_some_and(|c| !is_word_space(c))
                    {
                        joints += 1;
                    }
                    previous = Some(c);
                }
                AtomKind::Object(_) | AtomKind::Tab => previous = None,
                _ => {}
            }
        }
        // Lines that are a little too long were chosen to be pressed together.
        if free < -SLACK && -free > width * SHRINK * 1.05 {
            return Stretch::default();
        }
        if joints > spaces && free > 0.0 {
            let by = free / (joints + spaces) as f32;
            return Stretch {
                by_space: by,
                by_letter: by,
            };
        }
        if spaces == 0 {
            return Stretch::default();
        }
        Stretch {
            by_space: free / spaces as f32,
            by_letter: 0.0,
        }
    }

    /// Places the glyphs of a piece of text.
    fn text_run(
        &self,
        piece: &Piece,
        run_index: usize,
        x: f32,
        stretch: Stretch,
        content_end: usize,
    ) -> TextRun {
        let shaped = &*self.shaped;
        let run = &shaped.runs[run_index];
        let info = &shaped.spans[piece.span];
        let size = info.style.font_size;
        let is_mirrored = run.level % 2 == 1;
        let mut glyphs = Vec::new();
        let mut position = 0.0;
        let mut place = |index: usize, has_next: bool| {
            let atom = &shaped.atoms[index];
            let AtomKind::Glyphs { first, count, .. } = atom.kind else {
                return;
            };
            let range = first as usize..(first + count) as usize;
            let own = shaped.glyphs.get(range).unwrap_or_default();
            let mut at = position;
            for (order, glyph) in own.iter().enumerate() {
                let advance = if run.is_upright {
                    -glyph.y_advance * size
                } else {
                    glyph.x_advance * size
                };
                let (dx, dy) = if run.is_upright {
                    (-glyph.y_offset * size, glyph.x_offset * size)
                } else {
                    (glyph.x_offset * size, -glyph.y_offset * size)
                };
                glyphs.push(RunGlyph {
                    glyph: glyph.glyph,
                    x: at + dx,
                    y: dy,
                    advance,
                    scale: glyph.scale,
                    text: if order == 0 {
                        (atom.start, atom.end)
                    } else {
                        (0, 0)
                    },
                });
                at += advance;
            }
            position += self.widths[index];
            let c = shaped.char_at(atom);
            if is_word_space(c) {
                position += stretch.by_space;
            } else if stretch.by_letter != 0.0 && has_next {
                position += stretch.by_letter;
            }
        };
        let is_joint = |index: usize| {
            // Letters of Latin words stay together.
            let char_of = |index: usize| shaped.atoms.get(index).map(|atom| shaped.char_at(atom));
            let next = char_of(index + 1).filter(|_| index + 1 < content_end);
            next.is_some_and(|next| {
                let is_wide = is_ideographic(next) || char_of(index).is_some_and(is_ideographic);
                is_wide && !is_word_space(next)
            })
        };
        if is_mirrored {
            for index in (piece.first..=piece.last).rev() {
                place(index, is_joint(index));
            }
        } else {
            for index in piece.first..=piece.last {
                place(index, is_joint(index));
            }
        }
        let start = shaped
            .atoms
            .get(piece.first)
            .map_or(0, |atom| atom.start as usize);
        TextRun {
            font: run.font.clone(),
            style: Arc::clone(&info.style),
            node: info.node,
            source: run
                .source
                .map(|(node, offset, from)| (node, offset + start.saturating_sub(from))),
            level: run.level,
            is_upright: run.is_upright,
            is_hyphen: false,
            x,
            width: position,
            baseline: 0.0,
            line_baseline: 0.0,
            glyphs,
        }
    }

    /// Returns the height of a line above and below its baseline, and that of each group of
    /// elements that are aligned to its top or bottom.
    fn extents(&self, pieces: &[Piece]) -> (f32, f32, Vec<(usize, f32, f32)>) {
        let shaped = &*self.shaped;
        let root = &shaped.spans[0];
        let (mut above, mut below) = (root.above, root.below);
        let mut groups: Vec<(usize, f32, f32)> = Vec::new();
        // Heights of boxes at the top and the bottom.
        let (mut at_top, mut at_bottom) = (0.0_f32, 0.0_f32);
        let mut seen = usize::MAX;
        for piece in pieces {
            let info = &shaped.spans[piece.span];
            let (up, down) = match piece.kind {
                PieceKind::Object => {
                    let Some(object) = self.object(piece.first) else {
                        continue;
                    };
                    let height = object.fragment.height + object.margin.height();
                    match object.fragment.style.vertical_align {
                        VerticalAlign::Top => {
                            at_top = at_top.max(height);
                            continue;
                        }
                        VerticalAlign::Bottom => {
                            at_bottom = at_bottom.max(height);
                            continue;
                        }
                        _ => {}
                    }
                    let (up, down, raise) = self.object_extent(piece, object);
                    (up + raise, down - raise)
                }
                PieceKind::Run(run) => {
                    let font = &shaped.runs[run].font;
                    let is_own = info.font.as_ref().is_some_and(|own| own.id() == font.id());
                    let is_normal = match info.style.leading {
                        Leading::Auto => info.style.line_height == LineHeight::Normal,
                        Leading::Exact => false,
                        Leading::Height(height) => height == LineHeight::Normal,
                    };
                    if !is_own && is_normal {
                        let (ascent, descent, natural) = heights(font);
                        let size = info.style.font_size;
                        let half = (natural - ascent - descent) / 2.0;
                        (
                            (ascent + half) * size + info.raise,
                            (descent + half) * size - info.raise,
                        )
                    } else if seen == piece.span {
                        continue;
                    } else {
                        seen = piece.span;
                        (info.above + info.raise, info.below - info.raise)
                    }
                }
                // An element with an edge has a height even without text.
                PieceKind::Open if piece.width != 0.0 => {
                    (info.above + info.raise, info.below - info.raise)
                }
                _ => continue,
            };
            let Some(anchor) = info.anchor else {
                above = above.max(up);
                below = below.max(down);
                continue;
            };
            match groups.iter_mut().find(|group| group.0 == anchor) {
                Some(group) => {
                    group.1 = group.1.max(up);
                    group.2 = group.2.max(down);
                }
                None => groups.push((anchor, up, down)),
            }
        }
        for (anchor, up, down) in &groups {
            let height = up + down;
            if shaped.spans[*anchor].style.vertical_align == VerticalAlign::Top {
                at_top = at_top.max(height);
            } else {
                at_bottom = at_bottom.max(height);
            }
        }
        below = below.max(at_top - above);
        above = above.max(at_bottom - below);
        (above, below, groups)
    }

    /// Returns the height of a box above and below its own baseline, and how far that baseline is
    /// raised above that of the paragraph.
    fn object_extent(&self, piece: &Piece, object: &Object) -> (f32, f32, f32) {
        let parent = &self.shaped.spans[piece.span];
        let height = object.fragment.height + object.margin.height();
        let up = object.baseline;
        let down = height - up;
        let style = &object.fragment.style;
        let line_height = parent.above + parent.below;
        let raise = raise(&style.vertical_align, parent, up, down, line_height);
        (up, down, parent.raise + raise)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Stretch {
    by_space: f32,
    by_letter: f32,
}

struct SpanArea {
    from: f32,
    to: f32,
    has_start: bool,
    has_end: bool,
}

impl Default for SpanArea {
    fn default() -> Self {
        Self {
            from: f32::INFINITY,
            to: f32::NEG_INFINITY,
            has_start: false,
            has_end: false,
        }
    }
}

fn alignment(style: &Style, is_last: bool) -> TextAlign {
    if !is_last {
        return style.text_align;
    }
    match style.text_align_last {
        TextAlignLast::Auto if style.text_align == TextAlign::Justify => TextAlign::Start,
        TextAlignLast::Auto => style.text_align,
        TextAlignLast::Start => TextAlign::Start,
        TextAlignLast::End => TextAlign::End,
        TextAlignLast::Left => TextAlign::Left,
        TextAlignLast::Right => TextAlign::Right,
        TextAlignLast::Center => TextAlign::Center,
        TextAlignLast::Justify => TextAlign::Justify,
    }
}

const fn is_word_space(c: char) -> bool {
    matches!(c, ' ' | '\u{a0}')
}

/// Returns ascent, descent (positive), and line height of a font in em.
fn heights(font: &Font) -> (f32, f32, f32) {
    let FontMetrics {
        ascent,
        descent,
        line_gap,
        ..
    } = font.metrics();
    let descent = -descent;
    (ascent, descent, ascent + descent + line_gap.max(0.0))
}

/// Returns how far `vertical-align` raises a box above the baseline of its parent.
fn raise(align: &VerticalAlign, parent: &SpanInfo, up: f32, down: f32, line_height: f32) -> f32 {
    let size = parent.style.font_size;
    match align {
        VerticalAlign::Baseline | VerticalAlign::Top | VerticalAlign::Bottom => 0.0,
        VerticalAlign::Sub => -0.2 * size,
        VerticalAlign::Super => 0.34 * size,
        VerticalAlign::TextTop => parent.ascent - up,
        VerticalAlign::TextBottom => down - parent.descent,
        VerticalAlign::Middle => {
            let metrics = parent.font.as_ref().map(Font::metrics);
            let x_height = metrics.and_then(|metrics| metrics.x_height).unwrap_or(0.5);
            x_height * size / 2.0 - (up - down) / 2.0
        }
        VerticalAlign::Raise(length) => length.resolve(line_height),
    }
}

fn place_glyphs(glyphs: &[ShapedGlyph], size: f32, start: f32) -> Vec<RunGlyph> {
    let mut x = start;
    glyphs
        .iter()
        .map(|glyph| {
            let placed = RunGlyph {
                glyph: glyph.glyph,
                x: x + glyph.x_offset * size,
                y: -glyph.y_offset * size,
                advance: glyph.x_advance * size,
                scale: glyph.scale,
                text: (0, 0),
            };
            x += placed.advance;
            placed
        })
        .collect()
}

/// Chooses the breaks of a whole paragraph so that spaces are as even as possible, after Knuth and
/// Plass. Returns `None` if there is no good way.
fn best_lines(run: &LineRun, first_room: f32, room: f32) -> Option<Vec<Line>> {
    struct Node {
        /// The first atom of the line after this break.
        atom: usize,
        end: LineEnd,
        demerits: f32,
        previous: usize,
        is_first_line: bool,
    }
    /// Lines looser than this are not accepted.
    const LOOSEST: f32 = 6.0;

    let shaped = &*run.shaped;
    let count = shaped.atoms.len();
    let mut widths = Vec::with_capacity(count + 1);
    let mut spaces = Vec::with_capacity(count + 1);
    let (mut width, mut space) = (0.0_f64, 0.0_f64);
    for (atom, own) in shaped.atoms.iter().zip(&run.widths) {
        widths.push(width);
        spaces.push(space);
        width += f64::from(*own);
        if matches!(atom.kind, AtomKind::Glyphs { .. }) && is_word_space(shaped.char_at(atom)) {
            space += f64::from(*own);
        }
    }
    widths.push(width);
    spaces.push(space);
    let mut nodes = vec![Node {
        atom: 0,
        end: LineEnd::Forced,
        demerits: 0.0,
        previous: usize::MAX,
        is_first_line: true,
    }];
    let mut active = vec![0_usize];
    let last = Opportunity {
        atom: count,
        end: LineEnd::Last,
    };
    for found in shaped.breaks.iter().copied().chain([last]) {
        let is_end = matches!(found.end, LineEnd::Forced | LineEnd::Last);
        let hyphen = match found.end {
            LineEnd::Hyphen => shaped.hyphen_width(found.atom),
            _ => 0.0,
        };
        let from = active.first().map_or(0, |&index| nodes[index].atom);
        let content_end = run.content_end(from, found.atom);
        let mut best: Option<(f32, usize)> = None;
        active.retain(|&index| {
            let node = &nodes[index];
            let end = content_end.max(node.atom);
            let used = (widths[end] - widths[node.atom]) as f32 + hyphen;
            let space = (spaces[end] - spaces[node.atom]) as f32;
            let room = if node.is_first_line { first_room } else { room };
            let free = room - used;
            if free < -space * SHRINK - SLACK {
                return false;
            }
            let ratio = if free >= 0.0 {
                if is_end {
                    0.0
                } else {
                    free / (space * STRETCH).max(0.001)
                }
            } else {
                free / (space * SHRINK).max(0.001)
            };
            if ratio > LOOSEST {
                return true;
            }
            let badness = 100.0 * ratio.abs().powi(3);
            let mut demerits = (10.0 + badness).powi(2);
            if found.end == LineEnd::Hyphen {
                demerits += 2500.0;
                if node.end == LineEnd::Hyphen {
                    demerits += 10_000.0;
                }
            }
            let total = node.demerits + demerits;
            if best.is_none_or(|(least, _)| total < least) {
                best = Some((total, index));
            }
            true
        });
        if is_end {
            active.clear();
        }
        if let Some((demerits, previous)) = best {
            active.push(nodes.len());
            nodes.push(Node {
                atom: found.atom,
                end: found.end,
                demerits,
                previous,
                is_first_line: false,
            });
        }
        if active.is_empty() {
            return None;
        }
    }
    let mut lines = Vec::new();
    let mut index = nodes.len() - 1;
    while let Some(previous) = nodes.get(nodes[index].previous) {
        lines.push(Line {
            start: previous.atom,
            end: nodes[index].atom,
            kind: nodes[index].end,
            x: 0.0,
            room: 0.0,
        });
        index = nodes[index].previous;
    }
    lines.reverse();
    Some(lines)
}

impl Shaped {
    fn char_at(&self, atom: &Atom) -> char {
        let text = self.text.get(atom.start as usize..).unwrap_or_default();
        text.chars().next().unwrap_or(' ')
    }

    /// Returns the element whose hyphen ends a line before this atom.
    fn hyphen_span(&self, atom: usize) -> usize {
        let before = self.atoms.get(..atom).unwrap_or_default();
        let last = before.iter().rev().find(|atom| atom.kind.is_text());
        last.map_or(0, |atom| atom.span as usize)
    }

    fn hyphen_width(&self, atom: usize) -> f32 {
        let hyphen = &self.spans[self.hyphen_span(atom)].hyphen;
        hyphen.as_ref().map_or(0.0, |hyphen| hyphen.width)
    }

    /// Shapes a paragraph whose elements have the given styles.
    fn new(paragraph: &Paragraph, styles: Vec<Arc<Style>>, fonts: &Fonts) -> Self {
        let text: Arc<str> = Arc::from(paragraph.text.as_str());
        let mut chosen: Vec<Arc<[ChosenFont]>> = Vec::with_capacity(styles.len());
        let mut spans: Vec<SpanInfo> = Vec::with_capacity(styles.len());
        for (span, style) in paragraph.spans.iter().zip(styles) {
            let own = fonts.choose(&style);
            let info = SpanInfo::new(span, style, own.first().map(|cf| &cf.font), &spans);
            spans.push(info);
            chosen.push(own);
        }
        let mut shaper = Shaper {
            text: &text,
            fonts,
            chosen,
            atoms: Vec::with_capacity(text.len() + paragraph.items.len()),
            glyphs: Vec::with_capacity(text.len()),
            runs: Vec::new(),
        };
        let is_mirrored = spans
            .first()
            .is_some_and(|root| root.style.is_right_to_left());
        let base = match spans.first() {
            Some(root) if root.style.unicode_bidi == UnicodeBidi::Plaintext => BaseDirection::Auto,
            _ if is_mirrored => BaseDirection::RightToLeft,
            _ => BaseDirection::LeftToRight,
        };
        let is_simple = base == BaseDirection::LeftToRight && !text.chars().any(may_reorder);
        let bidi = (!is_simple).then(|| BidiParagraph::new(&text, base));
        let base_level = bidi.as_ref().map_or(0, BidiParagraph::base_level);
        let level_at = |offset: usize| {
            let level = bidi.as_ref().and_then(|bidi| bidi.level_at(offset));
            level.unwrap_or(base_level)
        };
        for item in &paragraph.items {
            let at = item.at() as u32;
            let mut add = |span: usize, width: f32, end: u32, kind: AtomKind| {
                shaper.atoms.push(Atom {
                    start: at,
                    end,
                    span: span as u32,
                    width,
                    level: level_at(at as usize),
                    kind,
                });
            };
            match item {
                InlineItem::Text {
                    start,
                    end,
                    span,
                    source,
                } => {
                    let source = source.map(|(node, offset)| (node, offset, *start));
                    shaper.text((*start, *end), *span, &spans[*span], source, &level_at);
                }
                InlineItem::Object { span, child, .. } => {
                    let end = at + super::super::boxes::OBJECT.len_utf8() as u32;
                    add(*span, 0.0, end, AtomKind::Object(*child));
                }
                InlineItem::Float { child, .. } => add(0, 0.0, at, AtomKind::Float(*child)),
                InlineItem::Absolute { child, .. } => add(0, 0.0, at, AtomKind::Absolute(*child)),
                InlineItem::Open { span, .. } => {
                    let width = if spans[*span].is_start {
                        edge_width(&spans[*span].style, true)
                    } else {
                        0.0
                    };
                    add(*span, width, at, AtomKind::Open);
                }
                InlineItem::Close { span, .. } => {
                    let width = if spans[*span].is_end {
                        edge_width(&spans[*span].style, false)
                    } else {
                        0.0
                    };
                    add(*span, width, at, AtomKind::Close);
                }
                InlineItem::Break { span, clear, .. } => {
                    add(*span, 0.0, at + 1, AtomKind::End(*clear));
                }
            }
        }
        let Shaper {
            atoms,
            glyphs,
            runs,
            chosen,
            ..
        } = shaper;
        let breaks = find_breaks(&text, paragraph, &atoms, &spans);
        for found in &breaks {
            if found.end != LineEnd::Hyphen {
                continue;
            }
            let before = atoms[..found.atom].iter().rev();
            let span = before
                .map(|atom| (atom.kind.is_text(), atom.span as usize))
                .find(|(is_text, _)| *is_text)
                .map_or(0, |(_, span)| span);
            if spans[span].hyphen.is_none() {
                spans[span].hyphen = hyphen(&spans[span].style, &chosen[span]);
            }
        }
        Self {
            text: Arc::clone(&text),
            atoms,
            glyphs,
            runs,
            spans,
            breaks,
            base_level,
        }
    }
}

impl SpanInfo {
    fn new(
        span: &crate::html::boxes::Span,
        style: Arc<Style>,
        font: Option<&Font>,
        outer: &[Self],
    ) -> Self {
        let (ascent, descent, natural) = font.map_or((0.8, 0.2, 1.2), heights);
        let size = style.font_size;
        let (ascent, descent) = (ascent * size, descent * size);
        let leading = match style.leading {
            Leading::Exact if style.line_height == LineHeight::Normal => 0.0,
            _ => style.line_height_with(natural) - ascent - descent,
        };
        let (above, below) = (ascent + leading / 2.0, descent + leading / 2.0);
        let parent = span.parent.and_then(|parent| outer.get(parent));
        let mut raised = 0.0;
        let mut anchor = None;
        let mut shift = (0.0, 0.0);
        let index = outer.len();
        if let Some(parent) = parent {
            raised = raise(&style.vertical_align, parent, above, below, above + below);
            anchor = parent.anchor;
            if matches!(
                style.vertical_align,
                VerticalAlign::Top | VerticalAlign::Bottom
            ) {
                anchor = Some(index);
                raised = 0.0;
            } else {
                raised += parent.raise;
            }
            shift = parent.shift;
            if style.position == Position::Relative {
                let own = relative_shift(
                    &style,
                    Space {
                        width: 0.0,
                        height: None,
                        offset: 0.0,
                    },
                );
                shift = (shift.0 + own.0, shift.1 + own.1);
            }
        }
        let is_drawn = parent.is_some() && has_box(&style);
        Self {
            node: span.node,
            parent: span.parent,
            is_start: span.is_start,
            is_end: span.is_end,
            font: font.cloned(),
            ascent,
            descent,
            above,
            below,
            raise: raised,
            anchor,
            shift,
            drawn: if is_drawn {
                Some(index)
            } else {
                parent.and_then(|parent| parent.drawn)
            },
            hyphen: None,
            style,
        }
    }
}

/// Whether an inline element has a background or border to draw.
fn has_box(style: &Style) -> bool {
    let border = &style.border_width;
    border.width() + border.height() > 0.0
        || style.background_color.or_current(style.color).alpha > 0.0
        || style
            .background_image
            .iter()
            .any(|image| *image != crate::html::css::CssImage::None)
        || !style.box_shadow.is_empty()
        || style.outline_style.is_visible()
}

/// Returns the width of the margin, border, and padding where an element starts or ends.
fn edge_width(style: &Style, is_start: bool) -> f32 {
    if is_start != style.is_right_to_left() {
        margin(&style.margin.left, 0.0).unwrap_or(0.0)
            + style.border_width.left
            + style.padding.left.resolve(0.0)
    } else {
        margin(&style.margin.right, 0.0).unwrap_or(0.0)
            + style.border_width.right
            + style.padding.right.resolve(0.0)
    }
}

/// Whether a character can make a paragraph run in two directions.
const fn may_reorder(c: char) -> bool {
    matches!(c,
        '\u{590}'..='\u{8ff}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}'
        | '\u{fb1d}'..='\u{fdff}'
        | '\u{fe70}'..='\u{feff}'
        | '\u{10800}'..='\u{10fff}'
        | '\u{1e800}'..='\u{1efff}')
}

/// Whether a character shows nothing and must not reach the shaper.
const fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}'
        | '\u{200b}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{2069}'
        | '\u{feff}'
        | '\0'..='\u{8}'
        | '\u{b}'..='\u{1f}'
        | '\u{7f}'..='\u{9f}')
}

/// Whether a character should have the font of the one before it.
fn follows_font(c: char) -> bool {
    c.is_whitespace()
        || matches!(c,
            '\u{300}'..='\u{36f}'
            | '\u{200c}'
            | '\u{200d}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{1f3fb}'..='\u{1f3ff}'
            | '\u{e0100}'..='\u{e01ef}')
}

/// Whether a character stands upright in vertical text, after the property `Vertical_Orientation`
/// of Unicode in outline.
fn is_upright(c: char) -> bool {
    matches!(c,
        '\u{1100}'..='\u{11ff}'
        | '\u{2460}'..='\u{24ff}'
        | '\u{25a0}'..='\u{27bf}'
        | '\u{2e80}'..='\u{2fff}'
        | '\u{3001}'..='\u{303f}'
        | '\u{3040}'..='\u{a4cf}'
        | '\u{a960}'..='\u{a97f}'
        | '\u{ac00}'..='\u{d7ff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe10}'..='\u{fe1f}'
        | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff01}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe7}'
        | '\u{1b000}'..='\u{1b2ff}'
        | '\u{1f000}'..='\u{1faff}'
        | '\u{20000}'..='\u{3fffd}')
}

struct Shaper<'s> {
    text: &'s str,
    fonts: &'s Fonts,
    /// The fonts of each element.
    chosen: Vec<Arc<[ChosenFont]>>,
    atoms: Vec<Atom>,
    glyphs: Vec<ShapedGlyph>,
    runs: Vec<Run>,
}

/// Text that is shaped in one go.
#[derive(Clone, Copy, PartialEq)]
struct Segment {
    level: u8,
    font: Option<usize>,
    is_upright: bool,
}

impl Shaper<'_> {
    fn text(
        &mut self,
        (start, end): (usize, usize),
        span: usize,
        info: &SpanInfo,
        source: Option<(NodeId, usize, usize)>,
        level_at: &impl Fn(usize) -> u8,
    ) {
        let style = &info.style;
        let fonts = Arc::clone(&self.chosen[span]);
        let text = self.text.get(start..end).unwrap_or_default();
        let is_vertical = style.writing_mode.is_vertical();
        let mut open: Option<(usize, Segment)> = None;
        for (offset, c) in text.char_indices() {
            let at = start + offset;
            let level = level_at(at);
            let single = match c {
                '\t' => Some(AtomKind::Tab),
                '\n' => Some(AtomKind::End(Clear::None)),
                c if is_invisible(c) || fonts.is_empty() => Some(AtomKind::Invisible),
                _ => None,
            };
            if let Some(kind) = single {
                if let Some((from, segment)) = open.take() {
                    self.segment((from, at), segment, span, info, source);
                }
                // The width of a space, which `tab-size` counts.
                let width = match kind {
                    AtomKind::Tab => fonts
                        .iter()
                        .find(|cf| cf.covers(' '))
                        .or_else(|| fonts.first())
                        .map_or(0.0, |cf| {
                            let space = cf.font.glyph_for_char(' ');
                            let em = space.map_or(0.25, |glyph| {
                                cf.font.advance(glyph, rupdf_font::WritingMode::Horizontal)
                            });
                            em * style.font_size
                        }),
                    _ => 0.0,
                };
                self.atoms.push(Atom {
                    start: at as u32,
                    end: (at + c.len_utf8()) as u32,
                    span: span as u32,
                    width,
                    level,
                    kind,
                });
                continue;
            }
            let own_font = match &open {
                Some((_, segment)) if follows_font(c) => segment.font,
                _ => fonts.iter().position(|cf| cf.covers(c)),
            };
            let segment = Segment {
                level,
                font: own_font,
                is_upright: is_vertical
                    && match style.text_orientation {
                        TextOrientation::Mixed => {
                            is_upright(c)
                                || follows_font(c) && open.is_some_and(|(_, open)| open.is_upright)
                        }
                        TextOrientation::Upright => true,
                        TextOrientation::Sideways => false,
                    },
            };
            match open {
                Some((_, known)) if known == segment => {}
                Some((from, known)) => {
                    self.segment((from, at), known, span, info, source);
                    open = Some((at, segment));
                }
                None => open = Some((at, segment)),
            }
        }
        if let Some((from, segment)) = open {
            self.segment((from, end), segment, span, info, source);
        }
    }

    fn segment(
        &mut self,
        (start, end): (usize, usize),
        segment: Segment,
        span: usize,
        info: &SpanInfo,
        source: Option<(NodeId, usize, usize)>,
    ) {
        let style = &info.style;
        let text = self.text.get(start..end).unwrap_or_default();
        let font = segment
            .font
            .and_then(|index| self.chosen[span].get(index).map(|cf| cf.font.clone()))
            .or_else(|| self.fonts.fallback_font(style, text));
        let Some(font) = font else {
            return;
        };
        let is_mirrored = segment.level % 2 == 1;
        let options = shape_options(
            style,
            if segment.is_upright {
                ShapeDirection::TopToBottom
            } else if is_mirrored {
                ShapeDirection::RightToLeft
            } else {
                ShapeDirection::LeftToRight
            },
        );
        let query = Fonts::fallback_query(style);
        let size = style.font_size;
        for shaped in shape_with_fallback(self.fonts.library(), &font, text, &options, &query) {
            let run = self.runs.len() as u32;
            self.runs.push(Run {
                font: shaped.font,
                level: segment.level,
                is_upright: segment.is_upright,
                source,
            });
            let first_glyph = self.glyphs.len();
            // Glyphs that belong together, in the order of the text.
            let mut clusters: Vec<(usize, usize, usize)> = Vec::new();
            for (index, glyph) in shaped.glyphs.iter().enumerate() {
                match clusters.last_mut() {
                    Some((cluster, _, count)) if *cluster == glyph.cluster => *count += 1,
                    _ => clusters.push((glyph.cluster, first_glyph + index, 1)),
                }
            }
            clusters.sort_by_key(|(cluster, ..)| *cluster);
            self.glyphs.extend(shaped.glyphs);
            for (index, &(cluster, first, count)) in clusters.iter().enumerate() {
                let next = clusters
                    .get(index + 1)
                    .map_or(shaped.range.end, |(next, ..)| *next);
                let own = self.glyphs.get(first..first + count).unwrap_or_default();
                let mut width: f32 = own
                    .iter()
                    .map(|glyph| {
                        if segment.is_upright {
                            -glyph.y_advance
                        } else {
                            glyph.x_advance
                        }
                    })
                    .sum::<f32>()
                    * size;
                let c = text.get(cluster..).and_then(|text| text.chars().next());
                let c = c.unwrap_or(' ');
                width += style.letter_spacing;
                if is_word_space(c) {
                    width += style.word_spacing;
                }
                let can_hang = !matches!(style.white_space, WhiteSpace::Pre);
                self.atoms.push(Atom {
                    start: (start + cluster) as u32,
                    end: (start + next.max(cluster)) as u32,
                    span: span as u32,
                    width,
                    level: segment.level,
                    kind: AtomKind::Glyphs {
                        run,
                        first: first as u32,
                        count: count as u32,
                        is_space: c == ' ' && can_hang,
                    },
                });
            }
        }
    }
}

fn shape_options(style: &Style, direction: ShapeDirection) -> ShapeOptions {
    let mut features: Vec<FeatureSetting> = Vec::new();
    let mut set = |tag: [u8; 4], value: u32| {
        features.push(FeatureSetting {
            tag,
            value,
            range: None,
        });
    };
    if style.letter_spacing != 0.0 {
        // Letters that are spaced out must not be joined.
        set(*b"liga", 0);
        set(*b"clig", 0);
    }
    for list in [
        &style.font_ligatures,
        &style.font_numeric,
        &style.font_position,
        &style.font_kerning,
        &style.font_features,
    ] {
        for (tag, value) in list.iter() {
            set(*tag, *value);
        }
    }
    ShapeOptions {
        direction: Some(direction),
        script: None,
        language: style.language.as_deref().map(str::to_owned),
        features,
        caps: match style.font_caps {
            FontCaps::Normal => Caps::Normal,
            FontCaps::Small => Caps::Small,
        },
    }
}

/// Shapes the hyphen of a style.
fn hyphen(style: &Style, fonts: &[ChosenFont]) -> Option<Hyphen> {
    let first = fonts.first()?;
    let (font, text) = match &style.hyphen_text {
        Some(text) => {
            let preferred = text
                .chars()
                .next()
                .and_then(|c| fonts.iter().find(|cf| cf.covers(c)))
                .unwrap_or(first);
            (&preferred.font, &**text)
        }
        None => {
            if let Some(cf) = fonts.iter().find(|cf| cf.covers('\u{2010}')) {
                (&cf.font, "\u{2010}")
            } else if let Some(cf) = fonts.iter().find(|cf| cf.covers('-')) {
                (&cf.font, "-")
            } else if first.font.glyph_for_char('\u{2010}').is_some() {
                (&first.font, "\u{2010}")
            } else {
                (&first.font, "-")
            }
        }
    };
    let options = shape_options(style, ShapeDirection::LeftToRight);
    let glyphs = shape(font, text, &options);
    let width: f32 = glyphs.iter().map(|glyph| glyph.x_advance).sum();
    Some(Hyphen {
        font: font.clone(),
        glyphs,
        width: width * style.font_size,
    })
}

/// Finds all places where a line may end.
fn find_breaks(
    text: &str,
    paragraph: &Paragraph,
    atoms: &[Atom],
    spans: &[SpanInfo],
) -> Vec<Opportunity> {
    let regular = line_breaks(text);
    let mut regular = regular.iter().map(|found| found.offset).peekable();
    let syllables = hyphenate(text, paragraph, spans);
    let mut syllables = syllables.into_iter().peekable();
    let char_at = |atom: &Atom| {
        let text = text.get(atom.start as usize..).unwrap_or_default();
        text.chars().next().unwrap_or(' ')
    };
    let mut breaks = Vec::new();
    let mut previous: Option<&Atom> = None;
    for (index, atom) in atoms.iter().enumerate() {
        if !atom.kind.is_text() {
            continue;
        }
        let Some(before) = previous.replace(atom) else {
            continue;
        };
        while regular
            .next_if(|&offset| offset <= before.start as usize)
            .is_some()
        {}
        while syllables
            .next_if(|&offset| offset < atom.start as usize)
            .is_some()
        {}
        let mut is_allowed = regular
            .peek()
            .is_some_and(|&offset| offset <= atom.start as usize);
        let is_syllable = syllables.peek() == Some(&(atom.start as usize));
        let style = &spans[before.span as usize].style;
        let (left, right) = (char_at(before), char_at(atom));
        let is_letter = |atom: &Atom, c: char| {
            matches!(atom.kind, AtomKind::Glyphs { .. }) && c.is_alphanumeric()
        };
        let are_letters = is_letter(before, left) && is_letter(atom, right);
        match style.word_break {
            WordBreak::BreakAll if are_letters => is_allowed = true,
            WordBreak::KeepAll if are_letters => is_allowed = false,
            _ => {}
        }
        let end = if matches!(before.kind, AtomKind::End(_)) {
            LineEnd::Forced
        } else if !style.white_space.wraps() {
            continue;
        } else if left == '\u{ad}' {
            if style.hyphens == Hyphens::None {
                continue;
            }
            LineEnd::Hyphen
        } else if is_allowed {
            LineEnd::Allowed
        } else if is_syllable {
            LineEnd::Hyphen
        } else {
            continue;
        };
        // Elements that start here belong to the next line.
        let opened = atoms[..index]
            .iter()
            .rev()
            .take_while(|atom| atom.kind == AtomKind::Open)
            .count();
        breaks.push(Opportunity {
            atom: index - opened,
            end,
        });
    }
    breaks
}

/// Returns the offsets where words may be hyphenated.
fn hyphenate(text: &str, paragraph: &Paragraph, spans: &[SpanInfo]) -> Vec<usize> {
    let mut offsets = Vec::new();
    for item in &paragraph.items {
        let InlineItem::Text {
            start, end, span, ..
        } = *item
        else {
            continue;
        };
        let style = &spans[span].style;
        if style.hyphens != Hyphens::Auto || !style.white_space.wraps() {
            continue;
        }
        let language = style.language.as_deref().and_then(|language| {
            let code: [u8; 2] = language.as_bytes().get(..2)?.try_into().ok()?;
            hypher::Lang::from_iso(code.map(|byte| byte.to_ascii_lowercase()))
        });
        let Some(language) = language else {
            continue;
        };
        let [least, before, after] = style.hyphen_limits.map(usize::from);
        let part = text.get(start..end).unwrap_or_default();
        let mut offset = start;
        for word in part.split_inclusive(|c: char| !c.is_alphabetic()) {
            let letters = word.trim_end_matches(|c: char| !c.is_alphabetic());
            // Words with soft hyphens say themselves where they break.
            let is_marked = word.ends_with('\u{ad}') || text[..offset].ends_with('\u{ad}');
            if letters.len() <= MAX_WORD && !is_marked && letters.chars().count() >= least {
                let mut at = offset;
                for syllable in hypher::hyphenate_bounded(letters, language, before, after) {
                    at += syllable.len();
                    if at < offset + letters.len() {
                        offsets.push(at);
                    }
                }
            }
            offset += word.len();
        }
    }
    offsets
}
