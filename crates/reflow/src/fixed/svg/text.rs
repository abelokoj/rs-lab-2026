//! Text: which character goes where, and with which font.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use rupdf_core::text::{BaseDirection, BidiParagraph};
use rupdf_core::xml::{Node, NodeKind};
use rupdf_core::{Cancelled, Matrix, Path, Point, Quad, Rect};
use rupdf_display::{BlendMode, Event, FillRule, Paint, Text, TextFont, TextSpan};
use rupdf_font::{
    Caps, FallbackQuery, FeatureSetting, Font, GlyphId, ShapeDirection, ShapeOptions,
    SyntheticStyle, WritingMode, shape_with_fallback,
};

use super::drawing::{Mode, Painter, State, address, is_svg, own_transform};
use super::paint::{Surface, stroke_style};
use super::shapes::{Axis, is_shape, outline};
use super::style::{Anchor, Baseline, Decoration, Family, Layer, Length, Style};
use crate::fixed::geometry::{flatten, numbers, parse_path};
use crate::html::css::sheet::FontSource;

/// Distance between lines of `white-space: pre` text, as a part of the text size.
const LINE_HEIGHT: f32 = 1.2;
/// Weight from which on a font counts as bold.
const BOLD: u16 = 600;

type FontKey = (Rc<[Family]>, u16, bool);

/// The fonts that were looked up so far.
#[derive(Default)]
pub(super) struct Fonts {
    known: HashMap<FontKey, Option<Font>>,
    /// Fonts from style sheets by their number there; `None` for unreadable ones.
    faces: HashMap<usize, Option<Font>>,
}

/// Characters of one element.
struct Part {
    style: Rc<Style>,
    /// How far the text is raised by the elements around it.
    raise: f32,
    baseline: Baseline,
    /// Opacity accumulated from nested text elements such as `tspan`.
    opacity: f32,
    /// Number of the link that the characters belong to.
    link: Option<usize>,
    /// Number of the path that the characters follow.
    track: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct Char {
    c: char,
    part: usize,
    /// Where the character is placed, if that is not after the one before it.
    x: Option<f32>,
    y: Option<f32>,
    dx: f32,
    dy: f32,
    /// Degrees by which the character is turned.
    angle: f32,
}

impl Char {
    fn is_moved(&self) -> bool {
        self.dx != 0.0 || self.dy != 0.0 || self.angle != 0.0
    }
}

/// Characters that together get a certain length.
struct Fitting {
    chars: Range<usize>,
    length: f32,
    /// Whether the glyphs are stretched too, not only the space between them.
    stretches: bool,
}

/// Positions for the characters of an element and those inside it.
struct Lists {
    /// Number of the first character.
    start: usize,
    x: Vec<f32>,
    y: Vec<f32>,
    dx: Vec<f32>,
    dy: Vec<f32>,
    rotate: Vec<f32>,
}

/// A path that text follows.
struct Track {
    /// Lines with their distance from the start of the path.
    lines: Vec<(Point, Point, f32)>,
    length: f32,
    /// Where on the path the text starts.
    offset: f32,
}

impl Track {
    fn new(path: &Path) -> Self {
        let mut length = 0.0;
        let lines = flatten(path)
            .iter()
            .flat_map(|points| points.windows(2))
            .filter_map(|line| {
                let &[from, to] = line else {
                    return None;
                };
                let start = length;
                let own = (to.x - from.x).hypot(to.y - from.y);
                length += own;
                (own > 0.0).then_some((from, to, start))
            })
            .collect();
        Self {
            lines,
            length,
            offset: 0.0,
        }
    }

    /// Returns the point at a distance from the start, and the direction there in degrees.
    fn at(&self, distance: f32) -> Option<(Point, f32)> {
        if !(0.0..=self.length).contains(&distance) {
            return None;
        }
        let after = self
            .lines
            .partition_point(|(_, _, start)| *start <= distance);
        let (from, to, start) = *self.lines.get(after.saturating_sub(1))?;
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        let part = ((distance - start) / dx.hypot(dy)).min(1.0);
        Some((
            Point::new(from.x + dx * part, from.y + dy * part),
            dy.atan2(dx).to_degrees(),
        ))
    }
}

/// The characters of a `text` element with everything that decides where they go.
#[derive(Default)]
struct Story<'a> {
    parts: Vec<Part>,
    chars: Vec<Char>,
    fittings: Vec<Fitting>,
    tracks: Vec<Track>,
    links: Vec<Node<'a>>,
    lists: Vec<Lists>,
    /// Where lines start.
    margin: f32,
    has_space: bool,
    breaks_line: bool,
}

impl Story<'_> {
    fn push_text(&mut self, text: &str, part: usize) {
        let Some(style) = self.parts.get(part).map(|part| Rc::clone(&part.style)) else {
            return;
        };
        for c in text.chars() {
            let c = match c {
                '\n' if style.keeps_lines => {
                    self.breaks_line = true;
                    self.has_space = !style.keeps_space;
                    continue;
                }
                '\n' | '\r' | '\t' => ' ',
                c => c,
            };
            if c == ' ' && self.has_space && !style.keeps_space {
                continue;
            }
            self.has_space = c == ' ' && !style.keeps_space;
            self.push(c, part, style.font_size);
        }
    }

    fn push(&mut self, c: char, part: usize, font_size: f32) {
        let mut new = Char {
            c,
            part,
            x: None,
            y: None,
            dx: 0.0,
            dy: 0.0,
            angle: 0.0,
        };
        // Lists of inner elements come later and win.
        for list in &self.lists {
            let index = self.chars.len() - list.start;
            let own = |values: &[f32]| values.get(index).copied();
            new.x = own(&list.x).or(new.x);
            new.y = own(&list.y).or(new.y);
            new.dx = own(&list.dx).unwrap_or(new.dx);
            new.dy = own(&list.dy).unwrap_or(new.dy);
            // The last angle holds for the rest.
            new.angle = own(&list.rotate)
                .or(list.rotate.last().copied())
                .unwrap_or(new.angle);
        }
        if let Some(x) = new.x {
            self.margin = x;
        }
        if std::mem::take(&mut self.breaks_line) && new.y.is_none() {
            new.x = Some(new.x.unwrap_or(self.margin));
            new.dy += LINE_HEIGHT * font_size;
        }
        self.chars.push(new);
    }

    fn part(&self, char: usize) -> Option<&Part> {
        self.parts.get(self.chars.get(char)?.part)
    }

    fn track(&self, char: usize) -> Option<usize> {
        self.part(char)?.track
    }
}

/// What an element inside a text takes over from the one around it.
#[derive(Clone, Copy)]
struct Inherited {
    raise: f32,
    opacity: f32,
    link: Option<usize>,
    track: Option<usize>,
}

/// A shaped glyph before it has a place. Lengths are in pixels.
struct Item {
    font: Font,
    glyph: GlyphId,
    /// Text size, with the scale of small capitals.
    size: f32,
    /// Characters that this glyph and its neighbors stand for together.
    chars: Range<usize>,
    /// Whether this is the first and the last glyph for its characters, from left to right.
    is_first: bool,
    is_last: bool,
    /// How far the position moves along the line.
    advance: f32,
    /// Where the glyph is drawn relative to the position, with y pointing down.
    offset: Point,
    level: u8,
    /// Factor by which the glyph is widened.
    stretch: f32,
    layout: GlyphLayout,
}

/// How a glyph stands in its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlyphLayout {
    Horizontal,
    /// Upright in a vertical line.
    Upright,
    /// Turned to the right in a vertical line.
    Turned,
}

/// A glyph with its place.
struct Placed {
    font: Font,
    glyph: GlyphId,
    /// Maps em with y up to the coordinates of the text element.
    matrix: Matrix,
    /// In em of `matrix`.
    advance: f32,
    /// Characters whose text this glyph has; empty if another glyph has it.
    chars: Range<usize>,
    part: usize,
    level: u8,
    mode: WritingMode,
    /// The area of the glyph in its line, and how that is placed in the text element.
    cell: Rect,
    frame: Matrix,
    size: f32,
    /// How far the baseline is moved down in `cell`.
    baseline: f32,
}

impl<'a> Painter<'a> {
    pub(super) fn text(
        &mut self,
        node: Node<'a>,
        style: &Rc<Style>,
        state: State,
    ) -> Result<(), Cancelled> {
        let mut story = Story {
            has_space: true,
            ..Story::default()
        };
        let around = Inherited {
            raise: 0.0,
            opacity: 1.0,
            link: None,
            track: None,
        };
        self.collect(&mut story, node, style, around, state.viewport)?;
        // The space at the end is not shown.
        if story.has_space && story.chars.last().is_some_and(|last| last.c == ' ') {
            story.chars.pop();
        }
        let language = language(node);
        let mut placed = Vec::new();
        let mut at = Point::default();
        let mut start = 0;
        for index in 1..=story.chars.len() {
            let ends = story.chars.get(index).is_none_or(|next| {
                next.x.is_some() || next.y.is_some() || story.track(index) != story.track(index - 1)
            });
            if ends {
                self.options.cancel.check()?;
                self.place_chunk(&story, start..index, style, language, &mut at, &mut placed);
                start = index;
            }
        }
        let bounds = placed
            .iter()
            .fold(Rect::INVALID, |area, glyph| area.enclose(glyph.area()));
        if let Mode::Measure(area) = &mut self.mode {
            for glyph in &placed {
                let to_page = glyph.frame.concat(state.transform);
                *area = area.enclose(to_page.transform_rect(glyph.cell));
            }
            return Ok(());
        }
        let surface = Surface { bounds, state };
        for run in placed.chunk_by(|a, b| a.part == b.part) {
            self.paint_run(&story, run, surface)?;
        }
        for (number, link) in story.links.iter().enumerate() {
            let area = placed
                .iter()
                .filter(|glyph| {
                    let part = story.parts.get(glyph.part);
                    part.is_some_and(|part| part.link == Some(number))
                })
                .fold(Rect::INVALID, |area, glyph| area.enclose(glyph.area()));
            if area.is_valid() && self.mode == Mode::Draw {
                self.add_link(*link, state.transform.transform_quad(Quad::from_rect(area)));
            }
        }
        Ok(())
    }

    /// Adds the characters of an element and of those inside it to the story.
    fn collect(
        &mut self,
        story: &mut Story<'a>,
        node: Node<'a>,
        style: &Rc<Style>,
        around: Inherited,
        viewport: (f32, f32),
    ) -> Result<(), Cancelled> {
        let start = story.chars.len();
        let number = story.parts.len();
        let inherited = Inherited {
            raise: around.raise + style.own.baseline_shift,
            ..around
        };
        story.parts.push(Part {
            style: Rc::clone(style),
            raise: inherited.raise,
            baseline: match style.own.alignment_baseline {
                Baseline::Auto => style.dominant_baseline,
                own => own,
            },
            opacity: inherited.opacity,
            link: inherited.link,
            track: inherited.track,
        });
        let list = |name, axis: Axis| lengths(node, style, name, axis.whole(viewport));
        story.lists.push(Lists {
            start,
            x: list("x", Axis::Across),
            y: list("y", Axis::Down),
            dx: list("dx", Axis::Across),
            dy: list("dy", Axis::Down),
            rotate: numbers(node.attr("rotate").unwrap_or_default()),
        });
        for child in node.children() {
            match child.kind() {
                NodeKind::Text | NodeKind::CData => {
                    story.push_text(child.value().unwrap_or_default(), number);
                }
                NodeKind::Element if is_svg(child) => {
                    let name = child.local_name();
                    if !matches!(name, "tspan" | "a" | "textPath") || !self.enter()? {
                        continue;
                    }
                    let style = self.style(child, style);
                    let mut inherited = inherited;
                    inherited.opacity *= style.own.opacity;
                    if name == "a" {
                        inherited.link = Some(story.links.len());
                        story.links.push(child);
                    }
                    let mut is_shown = style.own.is_displayed;
                    if name == "textPath" && is_shown {
                        match self.track(child, &style, viewport) {
                            Some(track) => {
                                inherited.track = Some(story.tracks.len());
                                story.tracks.push(track);
                            }
                            // Text without its path is not shown.
                            None => is_shown = false,
                        }
                    }
                    if is_shown {
                        self.collect(story, child, &style, inherited, viewport)?;
                    }
                    self.leave();
                }
                _ => {}
            }
        }
        story.lists.pop();
        let length = node
            .attr("textLength")
            .and_then(|length| Length::parse(length, style.font_size))
            .map(|length| length.resolve(Axis::Across.whole(viewport)));
        if let Some(length) = length.filter(|length| *length >= 0.0) {
            story.fittings.push(Fitting {
                chars: start..story.chars.len(),
                length,
                stretches: node.attr("lengthAdjust") == Some("spacingAndGlyphs"),
            });
        }
        Ok(())
    }

    /// Finds the path that a `textPath` element follows.
    fn track(&mut self, node: Node<'a>, style: &Style, viewport: (f32, f32)) -> Option<Track> {
        let mut units = 1.0;
        let path = if let Some(data) = node.attr("path") {
            parse_path(data).path
        } else {
            let Some(shape) = self
                .referenced(node)
                .filter(|node| is_shape(node.local_name()))
            else {
                let address = address(node).unwrap_or_default().to_owned();
                self.warn(format!("there is no path {address} for text"));
                return None;
            };
            let shape_style = self.tree_style(shape);
            let path = outline(shape, &shape_style, viewport)?.path;
            let path = path.transformed(own_transform(&shape_style, viewport));
            // Distances count in the length that the author gives.
            if let Some(&length) = numbers(shape.attr("pathLength").unwrap_or_default()).first()
                && length > 0.0
            {
                units = Track::new(&path).length / length;
            }
            path
        };
        let mut track = Track::new(&path);
        if node.attr("side") == Some("right") {
            let length = track.length;
            track.lines.reverse();
            for (from, to, start) in &mut track.lines {
                std::mem::swap(from, to);
                *start = (length - *start - (to.x - from.x).hypot(to.y - from.y)).max(0.0);
            }
        }
        track.offset = match Length::parse(node.attr("startOffset").unwrap_or("0"), style.font_size)
        {
            Some(Length::Px(offset)) => offset * units,
            Some(Length::Part(part)) => part * track.length,
            None => 0.0,
        };
        Some(track)
    }

    /// Shapes characters that are placed together, and moves `at` to their end.
    fn place_chunk(
        &mut self,
        story: &Story<'a>,
        chars: Range<usize>,
        root: &Style,
        language: Option<&str>,
        at: &mut Point,
        placed: &mut Vec<Placed>,
    ) {
        let Some(first) = story.chars.get(chars.start).copied() else {
            return;
        };
        let mut items = self.shape_chunk(story, chars.clone(), root, language);
        for fitting in &story.fittings {
            fit(&mut items, fitting, &chars, story);
        }
        let is_vertical = root.is_vertical;
        let along = |x: f32, y: f32| if is_vertical { y } else { x };
        let across = |x: f32, y: f32| if is_vertical { x } else { y };

        // Positions along and across the line, seen from the start of the chunk.
        let mut positions = Vec::with_capacity(items.len());
        let (mut pen, mut drift) = (0.0, 0.0);
        let (mut low, mut high) = (f32::INFINITY, f32::NEG_INFINITY);
        for item in &items {
            if item.is_first {
                for moved in story.chars.get(item.chars.clone()).unwrap_or_default() {
                    pen += along(moved.dx, moved.dy);
                    drift += across(moved.dx, moved.dy);
                }
            }
            positions.push((pen, drift));
            low = low.min(pen).min(pen + item.advance);
            high = high.max(pen).max(pen + item.advance);
            pen += item.advance;
        }
        let Some(style) = story.part(chars.start).map(|part| Rc::clone(&part.style)) else {
            return;
        };
        let shift = if items.is_empty() {
            0.0
        } else {
            let anchor = along(first.dx, first.dy);
            match (style.anchor, style.is_leftward && !is_vertical) {
                (Anchor::Middle, _) => anchor - f32::midpoint(low, high),
                (Anchor::Start, false) | (Anchor::End, true) => anchor - low,
                (Anchor::End, false) | (Anchor::Start, true) => anchor - high,
            }
        };
        let track = story
            .track(chars.start)
            .and_then(|track| story.tracks.get(track));
        let origin = match track {
            // Only the position along the path can be set.
            Some(_) => Point::new(along(first.x.unwrap_or(0.0), first.y.unwrap_or(0.0)), 0.0),
            None => Point::new(first.x.unwrap_or(at.x), first.y.unwrap_or(at.y)),
        };
        for (item, (pen, drift)) in items.iter().zip(positions) {
            let Some(char) = story.chars.get(item.chars.start) else {
                continue;
            };
            let Some(part) = story.parts.get(char.part) else {
                continue;
            };
            let pen = pen + shift;
            let turned = match item.layout {
                GlyphLayout::Turned => 90.0,
                GlyphLayout::Horizontal | GlyphLayout::Upright => 0.0,
            };
            let frame = if let Some(track) = track {
                let half = item.advance / 2.0;
                // Glyphs whose middle is not on the path are not shown.
                let Some((point, angle)) = track.at(track.offset + origin.x + pen + half) else {
                    continue;
                };
                Matrix::translate(-half, drift)
                    .concat(Matrix::rotate(angle + char.angle))
                    .concat(Matrix::translate(point.x, point.y))
            } else {
                Matrix::rotate(char.angle + turned).concat(if is_vertical {
                    Matrix::translate(origin.x + drift, origin.y + pen)
                } else {
                    Matrix::translate(origin.x + pen, origin.y + drift)
                })
            };
            placed.push(item.place(part, char.part, frame));
        }
        *at = match track {
            Some(track) => track.lines.last().map_or(*at, |(_, to, _)| *to),
            None if is_vertical => Point::new(origin.x + drift, origin.y + shift + pen),
            None => Point::new(origin.x + shift + pen, origin.y + drift),
        };
    }

    /// Turns characters into glyphs in the order in which they are seen.
    fn shape_chunk(
        &mut self,
        story: &Story<'a>,
        chars: Range<usize>,
        root: &Style,
        language: Option<&str>,
    ) -> Vec<Item> {
        let mut text = String::new();
        // Where each character starts in the text.
        let mut offsets = Vec::with_capacity(chars.len());
        for char in story.chars.get(chars.clone()).unwrap_or_default() {
            offsets.push(text.len());
            text.push(char.c);
        }
        let number_of =
            |offset: usize| chars.start + offsets.partition_point(|start| *start < offset);
        let is_leftward = story
            .part(chars.start)
            .is_some_and(|part| part.style.is_leftward);
        let runs: Vec<(Range<usize>, u8)> = if root.is_vertical {
            vec![(chars.clone(), 0)]
        } else {
            let direction = if is_leftward {
                BaseDirection::RightToLeft
            } else {
                BaseDirection::LeftToRight
            };
            BidiParagraph::new(&text, direction)
                .visual_runs(0..text.len())
                .into_iter()
                .map(|run| {
                    (
                        number_of(run.range.start)..number_of(run.range.end),
                        run.level,
                    )
                })
                .collect()
        };
        let mut items = Vec::new();
        for (run, level) in runs {
            let is_rtl = level % 2 == 1;
            let mut pieces = pieces(story, run, root.is_vertical);
            if is_rtl {
                pieces.reverse();
            }
            for (piece, layout) in pieces {
                let start = piece.start - chars.start;
                let end = offsets
                    .get(piece.end - chars.start)
                    .copied()
                    .unwrap_or(text.len());
                let Some(part) = story.part(piece.start) else {
                    continue;
                };
                let Some(text) = offsets.get(start).and_then(|start| text.get(*start..end)) else {
                    continue;
                };
                let direction = match layout {
                    GlyphLayout::Upright => ShapeDirection::TopToBottom,
                    _ if is_rtl => ShapeDirection::RightToLeft,
                    _ => ShapeDirection::LeftToRight,
                };
                let style = Rc::clone(&part.style);
                let own = story.chars.get(piece.clone()).unwrap_or_default();
                let piece = Piece {
                    text,
                    chars: own,
                    start: piece.start,
                    style: &style,
                    level,
                    layout,
                    direction,
                };
                self.shape_piece(&piece, language, &mut items);
            }
        }
        items
    }

    fn shape_piece(&mut self, piece: &Piece<'_>, language: Option<&str>, items: &mut Vec<Item>) {
        type SubPiece = ((usize, usize), usize, usize, Option<Font>);
        let style = piece.style;
        if self.has_ranged_faces() {
            let mut sub_pieces: Vec<SubPiece> = Vec::new();
            for (char_idx, (byte_offset, c)) in piece.text.char_indices().enumerate() {
                let byte_end = byte_offset + c.len_utf8();
                let font = match sub_pieces.last() {
                    Some((_, _, _, prev)) if c.is_whitespace() => prev.clone(),
                    _ => self.font_for_char(style, c),
                };
                let same_font = sub_pieces.last().is_some_and(|(_, _, _, prev)| {
                    prev.as_ref().map(Font::id) == font.as_ref().map(Font::id)
                });
                if let Some((bytes, _, char_end, _)) = sub_pieces.last_mut()
                    && same_font
                {
                    bytes.1 = byte_end;
                    *char_end = char_idx + 1;
                } else {
                    sub_pieces.push(((byte_offset, byte_end), char_idx, char_idx + 1, font));
                }
            }
            if piece.direction == ShapeDirection::RightToLeft {
                sub_pieces.reverse();
            }
            for ((byte_start, byte_end), char_start, char_end, font) in sub_pieces {
                let Some(font) = font else {
                    self.warn("there is no font for text");
                    continue;
                };
                let sub = Piece {
                    text: &piece.text[byte_start..byte_end],
                    chars: piece.chars.get(char_start..char_end).unwrap_or_default(),
                    start: piece.start + char_start,
                    style: piece.style,
                    level: piece.level,
                    layout: piece.layout,
                    direction: piece.direction,
                };
                self.shape_piece_with_font(&sub, &font, language, items);
            }
            return;
        }
        let Some(font) = self.font(style, piece.text) else {
            self.warn("there is no font for text");
            return;
        };
        self.shape_piece_with_font(piece, &font, language, items);
    }

    fn shape_piece_with_font(
        &mut self,
        piece: &Piece<'_>,
        font: &Font,
        language: Option<&str>,
        items: &mut Vec<Item>,
    ) {
        let style = piece.style;
        let size = style.font_size;
        // Joined letters could not be spaced or moved one by one.
        let is_loose =
            style.letter_spacing != 0.0 || piece.chars.iter().skip(1).any(|char| char.is_moved());
        let features = if is_loose {
            [*b"liga", *b"clig"]
                .map(|tag| FeatureSetting {
                    tag,
                    value: 0,
                    range: None,
                })
                .to_vec()
        } else {
            Vec::new()
        };
        let options = ShapeOptions {
            direction: Some(piece.direction),
            script: None,
            language: language.map(str::to_owned),
            features,
            caps: if style.has_small_caps {
                Caps::Small
            } else {
                Caps::Normal
            },
        };
        let library = Arc::clone(&self.options.fonts);
        let mut runs = shape_with_fallback(&library, font, piece.text, &options, &query(style));
        if piece.direction == ShapeDirection::RightToLeft {
            runs.reverse();
        }
        // Where each character starts.
        let offsets: Vec<usize> = piece
            .text
            .char_indices()
            .map(|(offset, _)| offset)
            .collect();
        let number_of =
            |offset: usize| piece.start + offsets.partition_point(|start| *start < offset);
        for run in runs {
            let mut clusters: Vec<usize> = run.glyphs.iter().map(|glyph| glyph.cluster).collect();
            clusters.sort_unstable();
            clusters.dedup();
            for (index, glyph) in run.glyphs.iter().enumerate() {
                let next = clusters.partition_point(|cluster| *cluster <= glyph.cluster);
                let end = clusters.get(next).copied().unwrap_or(run.range.end);
                let chars = number_of(glyph.cluster)..number_of(end);
                let is_same = |other: Option<usize>| {
                    other
                        .and_then(|other| run.glyphs.get(other))
                        .is_some_and(|other| other.cluster == glyph.cluster)
                };
                let is_last = !is_same(Some(index + 1));
                let mut advance = size
                    * if piece.layout == GlyphLayout::Upright {
                        -glyph.y_advance
                    } else {
                        glyph.x_advance
                    };
                if is_last {
                    advance += style.letter_spacing;
                    let own = piece
                        .chars
                        .get(chars.start - piece.start..chars.end - piece.start);
                    let has_space = own
                        .unwrap_or_default()
                        .iter()
                        .any(|char| matches!(char.c, ' ' | '\u{a0}'));
                    if has_space {
                        advance += style.word_spacing;
                    }
                }
                items.push(Item {
                    font: run.font.clone(),
                    glyph: glyph.glyph,
                    size: size * glyph.scale,
                    is_first: !is_same(index.checked_sub(1)),
                    is_last,
                    chars,
                    advance,
                    offset: Point::new(glyph.x_offset * size, -glyph.y_offset * size),
                    level: piece.level,
                    stretch: 1.0,
                    layout: piece.layout,
                });
            }
        }
    }

    fn has_ranged_faces(&self) -> bool {
        self.font_faces()
            .iter()
            .any(|face| !face.unicode_range.is_empty())
    }

    fn imitate_font(style: &Style, font: Font) -> Font {
        let is_thin = style.weight >= BOLD && !font.is_bold();
        let is_upright = style.is_italic && !font.is_italic();
        if !is_thin && !is_upright {
            return font;
        }
        font.with_synthetic(SyntheticStyle {
            embolden: if is_thin {
                SyntheticStyle::BOLD_STRENGTH
            } else {
                0.0
            },
            slant: if is_upright {
                SyntheticStyle::ITALIC_SLANT
            } else {
                0.0
            },
        })
    }

    /// Finds the font for a style.
    fn font(&mut self, style: &Style, sample: &str) -> Option<Font> {
        let key = (Rc::clone(&style.families), style.weight, style.is_italic);
        if let Some(known) = self.fonts.known.get(&key)
            && known.is_some()
        {
            return known.clone();
        }
        let font = self
            .find_font(style, sample)
            .map(|font| Self::imitate_font(style, font));
        if font.is_some() {
            self.fonts.known.insert(key, font.clone());
        }
        font
    }

    fn font_for_char(&mut self, style: &Style, c: char) -> Option<Font> {
        let library = Arc::clone(&self.options.fonts);
        let query = query(style);
        let fallback = || {
            library
                .fallback(c, &query)
                .or_else(|| library.fallback('a', &query))
        };
        for family in &*style.families {
            let found = match family {
                Family::Named(name) => {
                    let has_named_face = self
                        .font_faces()
                        .iter()
                        .any(|face| face.family.eq_ignore_ascii_case(name));
                    if has_named_face {
                        self.own_face(name, style, Some(c))
                    } else {
                        library
                            .find(name, &query)
                            .filter(|font| font.glyph_for_char(c).is_some())
                    }
                }
                Family::Serif | Family::SansSerif | Family::Monospace => fallback(),
            };
            if let Some(font) = found {
                return Some(Self::imitate_font(style, font));
            }
        }
        fallback().map(|font| Self::imitate_font(style, font))
    }

    fn find_font(&mut self, style: &Style, sample: &str) -> Option<Font> {
        let library = Arc::clone(&self.options.fonts);
        let query = query(style);
        let fallback = || {
            library
                .fallback('a', &query)
                .or_else(|| sample.chars().find_map(|c| library.fallback(c, &query)))
        };
        for family in &*style.families {
            let found = match family {
                Family::Named(name) => self
                    .own_face(name, style, None)
                    .or_else(|| library.find(name, &query)),
                Family::Serif | Family::SansSerif | Family::Monospace => fallback(),
            };
            if found.is_some() {
                return found;
            }
        }
        fallback()
    }

    /// Finds a font that a style sheet of the drawing brings along.
    fn own_face(&mut self, name: &str, style: &Style, target: Option<char>) -> Option<Font> {
        let weight = f32::from(style.weight);
        let mut candidates: Vec<(usize, bool, f32)> = self
            .font_faces()
            .iter()
            .enumerate()
            .filter(|(_, face)| {
                face.family.eq_ignore_ascii_case(name) && target.is_none_or(|c| face.covers_char(c))
            })
            .map(|(number, face)| {
                let distance = (face.weight.0 - weight)
                    .max(weight - face.weight.1)
                    .max(0.0);
                (number, face.is_italic != style.is_italic, distance)
            })
            .collect();
        candidates.sort_by(|a, b| a.1.cmp(&b.1).then(a.2.total_cmp(&b.2)));
        candidates.into_iter().find_map(|(number, ..)| {
            self.load_face(number)
                .filter(|font| target.is_none_or(|c| font.glyph_for_char(c).is_some()))
        })
    }

    fn load_face(&mut self, number: usize) -> Option<Font> {
        if let Some(known) = self.fonts.faces.get(&number) {
            return known.clone();
        }
        let face = self.font_faces().get(number)?;
        let addresses: Vec<String> = face
            .sources
            .iter()
            .filter_map(|source| match source {
                FontSource::Url(address) => Some(address.clone()),
                FontSource::Local(_) => None,
            })
            .collect();
        let font = addresses.iter().find_map(|address| {
            let data = self.read(address)?;
            match Font::from_bytes(Arc::from(data), 0) {
                Ok(font) => Some(font),
                Err(error) => {
                    self.warn(format!("unreadable font: {error}"));
                    None
                }
            }
        });
        self.fonts.faces.insert(number, font.clone());
        font
    }

    /// Paints neighboring glyphs of one element.
    fn paint_run(
        &mut self,
        story: &Story<'a>,
        run: &[Placed],
        surface: Surface,
    ) -> Result<(), Cancelled> {
        let part = run.first().and_then(|glyph| story.parts.get(glyph.part));
        let Some((style, opacity)) = part.map(|part| (Rc::clone(&part.style), part.opacity)) else {
            return Ok(());
        };
        if !style.is_visible {
            return Ok(());
        }
        let transform = surface.state.transform;
        let text = Arc::new(Text {
            spans: spans(story, run),
        });
        if self.mode == Mode::Clip {
            self.out.push(Event::FillText {
                text,
                transform,
                paint: Paint::gray(0.0),
            });
            return Ok(());
        }
        if opacity <= 0.0 {
            self.out.push(Event::IgnoreText { text, transform });
            return Ok(());
        }
        let has_group = opacity < 1.0;
        if has_group {
            self.begin_group(surface.state.clip, BlendMode::Normal, opacity);
        }
        let area = run
            .iter()
            .fold(Rect::INVALID, |area, glyph| area.enclose(glyph.area()));
        for decoration in &*style.decorations {
            if decoration.has_underline {
                self.decorate(run, Line::Under, decoration, surface)?;
            }
            if decoration.has_overline {
                self.decorate(run, Line::Over, decoration, surface)?;
            }
        }
        let mut is_painted = false;
        for layer in style.paint_order {
            match layer {
                Layer::Fill => {
                    let ink = self.ink(&style.fill, style.fill_opacity, style.color, surface)?;
                    let Some(ink) = ink else {
                        continue;
                    };
                    is_painted = true;
                    let clip = Event::ClipText {
                        text: Arc::clone(&text),
                        transform,
                    };
                    // Glyphs can reach a little out of their cells.
                    let margin = style.font_size;
                    let area = transform.transform_rect(area.inset(-margin, -margin));
                    self.paint(ink, area, surface.state, clip, |paint| Event::FillText {
                        text: Arc::clone(&text),
                        transform,
                        paint,
                    })?;
                }
                Layer::Stroke => {
                    let Some(line) = stroke_style(&style, surface.state.viewport) else {
                        continue;
                    };
                    let ink =
                        self.ink(&style.stroke, style.stroke_opacity, style.color, surface)?;
                    let Some(ink) = ink else {
                        continue;
                    };
                    is_painted = true;
                    let margin = style.font_size + line.reach();
                    let area = transform.transform_rect(area.inset(-margin, -margin));
                    let line = Arc::new(line);
                    let clip = Event::ClipStrokeText {
                        text: Arc::clone(&text),
                        style: Arc::clone(&line),
                        transform,
                    };
                    self.paint(ink, area, surface.state, clip, |paint| Event::StrokeText {
                        text: Arc::clone(&text),
                        style: line,
                        transform,
                        paint,
                    })?;
                }
                Layer::Markers => {}
            }
        }
        if !is_painted {
            // Such text can still be searched and copied.
            self.out.push(Event::IgnoreText { text, transform });
        }
        for decoration in &*style.decorations {
            if decoration.has_strike {
                self.decorate(run, Line::Through, decoration, surface)?;
            }
        }
        if has_group {
            self.out.push(Event::EndGroup);
        }
        Ok(())
    }

    fn decorate(
        &mut self,
        run: &[Placed],
        line: Line,
        decoration: &Decoration,
        surface: Surface,
    ) -> Result<(), Cancelled> {
        let opacity = decoration.fill_opacity;
        let ink = self.ink(&decoration.fill, opacity, decoration.color, surface)?;
        let Some(ink) = ink else {
            return Ok(());
        };
        let path = Arc::new(line_path(run, line));
        let transform = surface.state.transform;
        let area = transform.transform_rect(path.bounds());
        let clip = Event::ClipPath {
            path: Arc::clone(&path),
            rule: FillRule::NonZero,
            transform,
        };
        self.paint(ink, area, surface.state, clip, |paint| Event::FillPath {
            path,
            rule: FillRule::NonZero,
            transform,
            paint,
        })
    }
}

/// Characters that are shaped together.
struct Piece<'s> {
    text: &'s str,
    chars: &'s [Char],
    /// Number of the first character.
    start: usize,
    style: &'s Style,
    level: u8,
    layout: GlyphLayout,
    direction: ShapeDirection,
}

/// Splits characters where the element or the way they stand changes.
fn pieces(
    story: &Story<'_>,
    run: Range<usize>,
    is_vertical: bool,
) -> Vec<(Range<usize>, GlyphLayout)> {
    let mut pieces: Vec<(Range<usize>, GlyphLayout)> = Vec::new();
    let mut last_part = None;
    for number in run {
        let Some(char) = story.chars.get(number) else {
            break;
        };
        let layout = match (is_vertical, is_upright(char.c)) {
            (false, _) => GlyphLayout::Horizontal,
            (true, true) => GlyphLayout::Upright,
            (true, false) => GlyphLayout::Turned,
        };
        match pieces.last_mut() {
            Some((chars, known)) if *known == layout && last_part == Some(char.part) => {
                chars.end = number + 1;
            }
            _ => pieces.push((number..number + 1, layout)),
        }
        last_part = Some(char.part);
    }
    pieces
}

/// Whether a character stands upright in vertical lines: East Asian writing and symbols.
fn is_upright(c: char) -> bool {
    matches!(u32::from(c),
        0x1100..=0x11ff | 0x2e80..=0xa4cf | 0xa960..=0xa97f | 0xac00..=0xd7ff | 0xf900..=0xfaff
        | 0xfe10..=0xfe1f | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6
        | 0x1_f000..=0x1_faff | 0x2_0000..=0x3_ffff)
}

/// Gives characters the length that `textLength` asks for.
///
/// shortcut: characters that are spread over several separately placed chunks keep their length;
/// fit all chunks together if drawings need it.
fn fit(items: &mut [Item], fitting: &Fitting, chunk: &Range<usize>, story: &Story<'_>) {
    let end = fitting.chars.end.min(story.chars.len());
    if fitting.chars.start < chunk.start || end > chunk.end || fitting.chars.start >= end {
        return;
    }
    let is_inside = |item: &Item| fitting.chars.contains(&item.chars.start);
    let moved: f32 = story
        .chars
        .get(fitting.chars.start + 1..end)
        .unwrap_or_default()
        .iter()
        .map(|char| char.dx)
        .sum();
    let inside = || items.iter().filter(|item| is_inside(item));
    let current: f32 = inside().map(|item| item.advance).sum::<f32>() + moved;
    let gaps = inside()
        .filter(|item| item.is_last)
        .count()
        .saturating_sub(1);
    if fitting.stretches {
        let factor = fitting.length / current;
        if !(factor.is_finite() && factor > 0.0) {
            return;
        }
        for item in items.iter_mut().filter(|item| is_inside(item)) {
            item.advance *= factor;
            item.offset.x *= factor;
            item.stretch *= factor;
        }
    } else if gaps > 0 {
        let gap = (fitting.length - current) / gaps as f32;
        let spaced = items
            .iter_mut()
            .filter(|item| item.is_last && is_inside(item));
        for item in spaced.take(gaps) {
            item.advance += gap;
        }
    }
}

impl Item {
    fn place(&self, part: &Part, number: usize, frame: Matrix) -> Placed {
        let metrics = self.font.metrics();
        let size = part.style.font_size;
        let raised = match part.baseline {
            Baseline::Auto | Baseline::Alphabetic => 0.0,
            Baseline::Middle => metrics.x_height.unwrap_or(0.5) / 2.0,
            Baseline::Central => f32::midpoint(metrics.ascent, metrics.descent),
            Baseline::Hanging => metrics.ascent * 0.8,
            Baseline::Mathematical => metrics.ascent * 0.5,
            Baseline::Before => metrics.ascent,
            Baseline::Ideographic | Baseline::After => metrics.descent,
        };
        let baseline = match self.layout {
            GlyphLayout::Horizontal => raised * size - part.raise,
            // The middle of the letters is on the line.
            GlyphLayout::Turned => {
                f32::midpoint(metrics.ascent, metrics.descent) * size - part.raise
            }
            GlyphLayout::Upright => 0.0,
        };
        let cell = match self.layout {
            GlyphLayout::Upright => {
                let middle = part.raise;
                Rect::new(middle - size / 2.0, 0.0, middle + size / 2.0, self.advance)
            }
            GlyphLayout::Horizontal | GlyphLayout::Turned => Rect::new(
                0.0,
                baseline - metrics.ascent * size,
                self.advance,
                baseline - metrics.descent * size,
            ),
        };
        let offset = match self.layout {
            GlyphLayout::Upright => Point::new(self.offset.x + part.raise, self.offset.y),
            _ => Point::new(self.offset.x, self.offset.y + baseline),
        };
        let width = self.size * self.stretch;
        let matrix = Matrix::new(width, 0.0, 0.0, -self.size, offset.x, offset.y).concat(frame);
        let (unit, mode) = match self.layout {
            GlyphLayout::Upright => (self.size, WritingMode::Vertical),
            _ => (width, WritingMode::Horizontal),
        };
        Placed {
            font: self.font.clone(),
            glyph: self.glyph,
            matrix,
            advance: if unit > 0.0 { self.advance / unit } else { 0.0 },
            chars: if self.is_first {
                self.chars.clone()
            } else {
                0..0
            },
            part: number,
            level: self.level,
            mode,
            cell,
            frame,
            size,
            baseline,
        }
    }
}

impl Placed {
    /// The area of the glyph in the coordinates of the text element.
    fn area(&self) -> Rect {
        self.frame.transform_rect(self.cell)
    }
}

/// Groups glyphs that share a font and a size.
fn spans(story: &Story<'_>, run: &[Placed]) -> Vec<TextSpan> {
    let linear = |glyph: &Placed| Matrix {
        e: 0.0,
        f: 0.0,
        ..glyph.matrix
    };
    run.chunk_by(|a, b| {
        a.font.id() == b.font.id()
            && linear(a) == linear(b)
            && (a.level, a.mode) == (b.level, b.mode)
    })
    .filter_map(|glyphs| {
        let first = glyphs.first()?;
        let font = TextFont::Font(first.font.clone());
        let mut span = TextSpan::new(font, linear(first), first.mode);
        span.bidi_level = first.level;
        for glyph in glyphs {
            let chars = story.chars.get(glyph.chars.clone()).unwrap_or_default();
            let text: String = chars.iter().map(|char| char.c).collect();
            let origin = Point::new(glyph.matrix.e, glyph.matrix.f);
            span.push(Some(glyph.glyph), origin, glyph.advance, 0, &text);
        }
        Some(span)
    })
    .collect()
}

/// Which line decorates text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    Under,
    Over,
    Through,
}

/// Returns the outline of a line along glyphs.
fn line_path(run: &[Placed], line: Line) -> Path {
    let mut bars: Vec<(Rect, Matrix)> = Vec::new();
    for glyph in run {
        if glyph.mode == WritingMode::Vertical {
            // shortcut: upright glyphs of vertical text have no lines beside them; add them when
            // decorated vertical drawings turn up.
            continue;
        }
        let metrics = glyph.font.metrics();
        let common = metrics.underline.map_or(0.05, |line| line.thickness);
        // Height of the top edge above the baseline, and thickness, in em.
        let (top, thickness) = match line {
            Line::Under => (metrics.underline.map_or(-0.1, |line| line.position), common),
            Line::Over => (metrics.ascent, common),
            Line::Through => metrics
                .strikeout
                .map_or((0.3, common), |line| (line.position, line.thickness)),
        };
        let top = glyph.baseline - top * glyph.size;
        let bar = Rect::new(
            glyph.cell.x0,
            top,
            glyph.cell.x1,
            top + thickness * glyph.size,
        );
        // Neighbors in a straight line share a bar, so that no seams show.
        if let Some((last, frame)) = bars.last_mut() {
            let is_straight = (frame.a, frame.b) == (glyph.frame.a, glyph.frame.b)
                && (frame.b == 0.0 && frame.f == glyph.frame.f)
                && (last.y0, last.y1) == (bar.y0, bar.y1);
            let start = glyph.frame.e - frame.e;
            if is_straight && (start - last.x1).abs() <= glyph.size * 0.01 {
                last.x1 = start + bar.x1;
                continue;
            }
        }
        bars.push((bar, glyph.frame));
    }
    let mut path = Path::new();
    for (bar, frame) in bars {
        let mut outline = Path::new();
        outline.rect(bar);
        path.append(&outline.transformed(frame));
    }
    path
}

fn query(style: &Style) -> FallbackQuery {
    let has = |family| style.families.contains(&family);
    FallbackQuery {
        weight: style.weight,
        italic: style.is_italic,
        serif: has(Family::Serif),
        monospace: has(Family::Monospace),
        ..FallbackQuery::default()
    }
}

/// Reads a list of lengths.
fn lengths(node: Node<'_>, style: &Style, name: &str, whole: f32) -> Vec<f32> {
    node.attr(name)
        .unwrap_or_default()
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|item| !item.is_empty())
        .map_while(|item| Length::parse(item, style.font_size))
        .map(|length| length.resolve(whole))
        .collect()
}

/// Returns the language of an element.
fn language(node: Node<'_>) -> Option<&str> {
    std::iter::successors(Some(node), |node| node.parent())
        .find_map(|node| node.attr("xml:lang").or_else(|| node.attr("lang")))
        .filter(|language| !language.trim().is_empty())
}
